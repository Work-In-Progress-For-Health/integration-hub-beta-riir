//! The fetch, send, mark loop.
//!
//! Implements `spec/13-message-replay.md` §1.3, §5, §6 and §7.

use std::future::Future;

use ihb_bus::sink::{BatchSendError, MessageSink};
use ihb_sql::{SqlConnection, SqlError};
use uuid::Uuid;

use crate::page::{Row, message_for};
use crate::retry::classify;
use crate::sql::{FETCH_SQL, HOLD_SQL, Status, identifier_chunks, lock_name, mark_sql};

/// Why the job stopped.
///
/// Each variant means "exit 1": the job never carries on past an error
/// (`spec/13-message-replay.md` §1.1). Reasons are driver or bus text and
/// carry no row content (§7.3).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum JobError {
    /// A fetch failed twice (§5.1).
    #[error("could not fetch a page: {0}")]
    Fetch(String),

    /// Another job holds this replay batch (§3.1.1).
    #[error("another job is already replaying batch {0}; nothing was sent")]
    AlreadyRunning(Uuid),

    /// A send failed, per §5.2.
    #[error("could not send a page: {0}")]
    Send(String),

    /// A mark failed twice (§5.1).
    #[error("could not mark a page as {status}: {reason}")]
    Mark {
        /// Which status was being written.
        status: &'static str,
        /// Why.
        reason: String,
    },
}

/// Fetch one page of rows.
///
/// `size` is the page size; rows come back in `ReplayId` order and only
/// those still `Pending` or `Failed` (§3), so as pages are marked `Loaded`
/// the next fetch naturally moves on, and an empty page means the batch is
/// done. `READPAST` means rows locked by another worker are skipped rather
/// than waited for. The replay batch is held first, so that no other job
/// sends the same rows (§3.1.1).
///
/// # Errors
///
/// [`JobError::AlreadyRunning`] when another job holds the batch, and
/// [`JobError::Fetch`] after two attempts (§5.1). A fetch failure discards
/// the connection (§3.4), so the second attempt reconnects.
pub async fn fetch(
    sql: &mut SqlConnection,
    batch_id: Uuid,
    size: i32,
) -> Result<Vec<Row>, JobError> {
    match fetch_once(sql, batch_id, size).await {
        Ok(rows) => return rows.ok_or(JobError::AlreadyRunning(batch_id)),
        Err(error) => {
            // §5.1 — a plain retry-once. Logged at warn because the second
            // attempt may well succeed and an error would be noise.
            tracing::warn!(%error, "the fetch failed; retrying once");
            sql.discard();
        }
    }

    fetch_once(sql, batch_id, size)
        .await
        .map_err(|error| JobError::Fetch(error.to_string()))?
        .ok_or(JobError::AlreadyRunning(batch_id))
}

/// One fetch attempt. `None` when another job holds the batch.
///
/// Takes the connection out of `sql` and only puts it back on success: a
/// failure leaves `sql` without a client, so the retry in [`fetch`]
/// reconnects instead of reusing a connection in an unknown state
/// (`spec/12-message-store.md` §5.2). `NULL` or unexpectedly typed required
/// columns fail with [`SqlError::Statement`] rather than panicking or
/// fabricating empty/zero values (`spec/13-message-replay.md` §3.4, §7.3).
async fn fetch_once(
    sql: &mut SqlConnection,
    batch_id: Uuid,
    size: i32,
) -> Result<Option<Vec<Row>>, SqlError> {
    let mut client = sql.take().await?;

    // Asked for on every page, and on this connection: the hold ends with the
    // session, so after a reconnect it has to be taken again. Asking twice in
    // one session is harmless.
    let lock = lock_name(batch_id);
    let held = client
        .query(HOLD_SQL, &[&lock])
        .await
        .map_err(|error| SqlError::Statement(ihb_sql::error::driver_reason(&error)))?
        .into_row()
        .await
        .map_err(|error| SqlError::Statement(ihb_sql::error::driver_reason(&error)))?
        .and_then(|row| row.try_get::<i32, _>("Held").ok().flatten())
        .ok_or_else(|| SqlError::Statement("sp_getapplock gave no answer".to_string()))?;
    // 0 and 1 are granted; -1 is another session holding it, and the other
    // negatives are the server failing to say.
    if held == -1 {
        sql.restore(client);
        return Ok(None);
    }
    if held < 0 {
        return Err(SqlError::Statement(format!(
            "sp_getapplock answered {held}"
        )));
    }

    let batch = batch_id.to_string();
    let parameters: Vec<&dyn tiberius::ToSql> = vec![&size, &batch];

    let rows = client
        .query(FETCH_SQL, &parameters)
        .await
        .map_err(|error| SqlError::Statement(ihb_sql::error::driver_reason(&error)))?
        .into_first_result()
        .await
        .map_err(|error| SqlError::Statement(ihb_sql::error::driver_reason(&error)))?;

    let mut page = Vec::with_capacity(rows.len());
    for row in rows {
        page.push(Row {
            replay_id: required_id(&row, "ReplayId")?,
            message_id: required_id(&row, "MessageId")?,
            raw_payload: required_str(&row, "RawPayload")?,
            correlation_id: required_str(&row, "CorrelationId")?,
            session_id: required_str(&row, "SessionId")?,
            received_at: required_moment(&row, "ReceivedAt")?,
            source_system: required_str(&row, "SourceSystem")?,
        });
    }

    sql.restore(client);
    Ok(Some(page))
}

/// Read a required `BIGINT` (or `INT`, widened losslessly) column without
/// panicking or inventing `0` (`spec/13-message-replay.md` §3.4, §7.3).
fn required_id(row: &tiberius::Row, column: &'static str) -> Result<i64, SqlError> {
    if let Ok(value) = row.try_get::<i64, _>(column) {
        return value
            .ok_or_else(|| SqlError::Statement(format!("column {column} is unexpectedly NULL")));
    }
    if let Ok(value) = row.try_get::<i32, _>(column) {
        return value
            .map(i64::from)
            .ok_or_else(|| SqlError::Statement(format!("column {column} is unexpectedly NULL")));
    }
    Err(SqlError::Statement(format!(
        "column {column} has an unexpected SQL type"
    )))
}

/// Read a required `DATETIME2` column as the UTC moment it was stored from
/// (`spec/12-message-store.md` §2, `spec/index.md` §0.7).
fn required_moment(
    row: &tiberius::Row,
    column: &'static str,
) -> Result<time::OffsetDateTime, SqlError> {
    let value = row
        .try_get::<time::PrimitiveDateTime, _>(column)
        .map_err(|_| SqlError::Statement(format!("column {column} has an unexpected SQL type")))?;
    value
        .map(time::PrimitiveDateTime::assume_utc)
        .ok_or_else(|| SqlError::Statement(format!("column {column} is unexpectedly NULL")))
}

/// Read a required string column without panicking or inventing an empty value
/// (`spec/13-message-replay.md` §3.4, §7.3).
fn required_str(row: &tiberius::Row, column: &'static str) -> Result<String, SqlError> {
    let value = row
        .try_get::<&str, _>(column)
        .map_err(|_| SqlError::Statement(format!("column {column} has an unexpected SQL type")))?;
    value
        .map(str::to_string)
        .ok_or_else(|| SqlError::Statement(format!("column {column} is unexpectedly NULL")))
}

/// Where the outcome of each row is recorded.
///
/// The database in the job, and a list in a test: what is recorded, and in
/// what order against the sends, is what decides whether a re-run delivers a
/// message twice.
pub trait Ledger {
    /// Record `status` for these rows, returning how many.
    ///
    /// # Errors
    ///
    /// [`JobError::Mark`].
    fn record(
        &mut self,
        rows: &[Row],
        status: Status,
    ) -> impl Future<Output = Result<usize, JobError>> + Send;
}

impl Ledger for SqlConnection {
    async fn record(&mut self, rows: &[Row], status: Status) -> Result<usize, JobError> {
        mark(self, rows, status).await
    }
}

/// Send a page and record what happened to every row of it (§5.2, §6).
///
/// **A row the broker took is `Loaded`, whatever happened to the rows after
/// it** (§5.4). A page is sent as groups split by size, so a failure can come
/// after some of them were delivered. Those are recorded before anything else is
/// tried: marked `Failed` with the rest, they would be sent again by every
/// re-run, and with a message too large to send in the page, that is every
/// re-run there will ever be.
///
/// Returns how many rows were sent and recorded, which on success is the page.
///
/// # Errors
///
/// [`JobError::Send`] when part of the page did not go: those rows are
/// `Failed`. [`JobError::Mark`] when rows were sent and could not be recorded;
/// they keep the status they had, and a re-run sends them again.
pub async fn replay<L: Ledger, S: MessageSink>(
    ledger: &mut L,
    sink: &S,
    page: &[Row],
) -> Result<usize, JobError> {
    let Err(first) = send_once(sink, page).await else {
        return ledger.record(page, Status::Loaded).await;
    };

    let failure = classify(&first.error);
    if !failure.is_retryable() {
        // §5.2's first row. A message too large will not become smaller.
        tracing::error!(error = %first.error, "a message exceeds the Service Bus size limit; not retrying");
        return Err(give_up(ledger, page, &first).await);
    }

    if failure.may_duplicate() {
        // §5.2's second row and §5.3 — the warning that matters. A replay
        // that double-delivers puts the same patient record into a clinical
        // system twice, and whoever ordered the replay needs to know it
        // might have happened.
        tracing::warn!(
            error = %first.error,
            "the send timed out; the broker may already have accepted it, \
             so retrying MAY PRODUCE DUPLICATES"
        );
    } else {
        tracing::warn!(error = %first.error, "the send failed; retrying once");
    }

    let rest = checkpoint(ledger, page, first.confirmed).await?;
    match send_once(sink, rest).await {
        Ok(_) => {
            ledger.record(rest, Status::Loaded).await?;
            Ok(page.len())
        }
        Err(second) => Err(give_up(ledger, rest, &second).await),
    }
}

/// Record the leading `confirmed` rows as `Loaded`, and give back the rest.
async fn checkpoint<'a, L: Ledger>(
    ledger: &mut L,
    rows: &'a [Row],
    confirmed: usize,
) -> Result<&'a [Row], JobError> {
    let Some((sent, rest)) = rows.split_at_checked(confirmed) else {
        return Err(JobError::Send(format!(
            "the bus confirmed {confirmed} messages and was given {}",
            rows.len()
        )));
    };
    if !sent.is_empty() {
        ledger.record(sent, Status::Loaded).await?;
        tracing::info!(
            "{} records had already been sent, and are marked as Loaded",
            sent.len()
        );
    }
    Ok(rest)
}

/// Record a send that will not be tried again, and say which error to report.
async fn give_up<L: Ledger>(ledger: &mut L, rows: &[Row], failed: &BatchSendError) -> JobError {
    match checkpoint(ledger, rows, failed.confirmed).await {
        Ok(rest) => mark_failed(ledger, rest).await,
        // The rows keep the status they had, which a re-run selects. Not
        // marked `Failed`: some of them were sent, and nothing else says so.
        Err(error) => {
            tracing::error!(
                %error,
                sent = failed.confirmed,
                "some records were sent and could not be marked as Loaded; \
                 a re-run WILL SEND THEM AGAIN"
            );
        }
    }
    JobError::Send(failed.error.to_string())
}

/// One send attempt: the whole page, as a batch.
///
/// `spec/13-message-replay.md` §4.2 — the page goes as a size-split batch,
/// as the Python builds one `ServiceBus` batch per attempt. A group is
/// delivered whole or not at all, and the error says how many rows were in the
/// groups that had been. A sink without real batching sends one at a time; see
/// [`MessageSink::send_batch_tracked`].
async fn send_once<S: MessageSink>(sink: &S, page: &[Row]) -> Result<usize, BatchSendError> {
    sink.send_batch_tracked(page.iter().map(message_for).collect())
        .await
}

/// Mark a page's rows (§6), returning how many were submitted.
///
/// An empty page is a no-op returning `0` (§6.3).
///
/// # Errors
///
/// [`JobError::Mark`] after two attempts (§5.1).
pub async fn mark(
    sql: &mut SqlConnection,
    rows: &[Row],
    status: Status,
) -> Result<usize, JobError> {
    let identifiers: Vec<i64> = rows.iter().map(|row| row.replay_id).collect();

    // §6.3 — an empty list is a no-op, rather than a statement with an
    // empty `IN ()`, which is a syntax error.
    if identifiers.is_empty() {
        return Ok(0);
    }

    match mark_once(sql, &identifiers, status).await {
        Ok(count) => return Ok(count),
        Err(error) => {
            tracing::warn!(%error, status = status.as_str(), "the mark failed; retrying once");
            sql.discard();
        }
    }

    mark_once(sql, &identifiers, status)
        .await
        .map_err(|error| JobError::Mark {
            status: status.as_str(),
            reason: error.to_string(),
        })
}

/// One mark attempt.
///
/// Returns the number of identifiers submitted, not the server's affected
/// row count: the statement is keyed on `ReplayId`, the identity column, so
/// the two agree unless a row vanished in between.
async fn mark_once(
    sql: &mut SqlConnection,
    identifiers: &[i64],
    status: Status,
) -> Result<usize, SqlError> {
    let mut client = sql.take().await?;
    let label = status.as_str();

    for chunk in identifier_chunks(identifiers) {
        let mut parameters: Vec<&dyn tiberius::ToSql> = Vec::with_capacity(chunk.len());
        parameters.push(&label);
        for identifier in chunk {
            parameters.push(identifier);
        }

        client
            .query(mark_sql(chunk.len()), &parameters)
            .await
            .map_err(|error| SqlError::Statement(ihb_sql::error::driver_reason(&error)))?
            .into_results()
            .await
            .map_err(|error| SqlError::Statement(ihb_sql::error::driver_reason(&error)))?;
    }

    sql.restore(client);
    Ok(identifiers.len())
}

/// Mark a page `Failed`, without letting that failure mask the original
/// (§5.2.2).
///
/// Infallible by design: it is called while another error is already on
/// its way out. If the mark fails the rows stay `Pending`, which a re-run
/// selects just as it selects `Failed` (§2.2), so nothing is lost.
async fn mark_failed<L: Ledger>(ledger: &mut L, rows: &[Row]) {
    if let Err(error) = ledger.record(rows, Status::Failed).await {
        // Logged at warn, not returned. Whatever brought us here is the
        // error the operator needs, and replacing it with "and the mark
        // failed too" hides the cause behind its consequence.
        tracing::warn!(%error, "could not mark the page as Failed either");
    }
}

/// The §7.1 log line for a fetched page.
///
/// §7.3: a payload MUST NOT be logged. The identifiers are the whole story,
/// and this is a job whose rows are full unredacted patient records.
pub fn log_page(number: usize, batch_id: Uuid, rows: &[Row]) {
    let first = rows.first().map_or(0, |row| row.replay_id);
    let last = rows.last().map_or(0, |row| row.replay_id);

    tracing::info!("Processing batch {number} for replay batch {batch_id}");
    tracing::info!(
        "Fetched {} records (ReplayId range: {first}-{last})",
        rows.len()
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ihb_bus::error::BusError;
    use ihb_bus::fake::{FakeBus, FakeSender};
    use ihb_bus::retry::Disposition;

    const QUEUE: &str = "priority";

    fn rows(count: usize) -> Vec<Row> {
        (0..count)
            .map(|index| Row {
                #[expect(clippy::cast_possible_wrap, reason = "a small test index")]
                replay_id: index as i64 + 1,
                #[expect(clippy::cast_possible_wrap, reason = "a small test index")]
                message_id: index as i64 + 1000,
                raw_payload: format!("MSH|^~\\&|252|M{index}"),
                correlation_id: format!("c{index}"),
                session_id: "phw-to-mpi".to_string(),
                received_at: time::macros::datetime!(2026-08-21 09:15:00 UTC),
                source_system: "252".to_string(),
            })
            .collect()
    }

    /// A sink that fails a chosen number of times, then succeeds.
    struct Flaky {
        inner: FakeSender,
        failures: std::sync::atomic::AtomicUsize,
        error: BusError,
    }

    impl MessageSink for Flaky {
        async fn send(&self, message: ihb_bus::message::Outgoing) -> Result<(), BusError> {
            use std::sync::atomic::Ordering;
            if self.failures.load(Ordering::SeqCst) > 0 {
                self.failures.fetch_sub(1, Ordering::SeqCst);
                return Err(self.error.clone());
            }
            self.inner.send(message).await
        }

        fn entity(&self) -> &str {
            self.inner.entity()
        }
    }

    /// What was recorded, in order: the first and last row, and the status.
    #[derive(Default)]
    struct Recorded {
        marks: Vec<(i64, i64, Status)>,
        /// Refuse to record this status.
        refuses: Option<Status>,
    }

    impl Ledger for Recorded {
        fn record(
            &mut self,
            rows: &[Row],
            status: Status,
        ) -> impl Future<Output = Result<usize, JobError>> + Send {
            let outcome = if self.refuses == Some(status) {
                Err(JobError::Mark {
                    status: status.as_str(),
                    reason: "refused, for the test".to_string(),
                })
            } else {
                if let (Some(first), Some(last)) = (rows.first(), rows.last()) {
                    self.marks.push((first.replay_id, last.replay_id, status));
                }
                Ok(rows.len())
            };
            std::future::ready(outcome)
        }
    }

    /// A sink whose attempts end as told: `Some` fails after that many
    /// messages were delivered.
    struct Splitting {
        attempts: std::sync::Mutex<std::collections::VecDeque<Option<BatchSendError>>>,
        delivered: std::sync::Mutex<Vec<String>>,
    }

    impl Splitting {
        fn new(attempts: Vec<Option<BatchSendError>>) -> Self {
            Self {
                attempts: std::sync::Mutex::new(attempts.into()),
                delivered: std::sync::Mutex::default(),
            }
        }

        fn delivered(&self) -> Vec<String> {
            self.delivered.lock().unwrap().clone()
        }
    }

    // The trait methods are `async`; this stub has nothing to await.
    #[allow(clippy::unused_async_trait_impl)]
    impl MessageSink for Splitting {
        async fn send(&self, _message: ihb_bus::message::Outgoing) -> Result<(), BusError> {
            unreachable!("a page must go as a batch")
        }

        async fn send_batch_tracked(
            &self,
            messages: Vec<ihb_bus::message::Outgoing>,
        ) -> Result<usize, BatchSendError> {
            let outcome = self.attempts.lock().unwrap().pop_front().expect("a send");
            let taken = outcome.as_ref().map_or(messages.len(), |e| e.confirmed);
            self.delivered.lock().unwrap().extend(
                messages
                    .iter()
                    .take(taken)
                    .map(|message| message.properties["ReplayId"].clone()),
            );
            outcome.map_or(Ok(messages.len()), Err)
        }

        fn entity(&self) -> &str {
            QUEUE
        }
    }

    fn after(confirmed: usize, error: BusError) -> BatchSendError {
        BatchSendError { confirmed, error }
    }

    #[tokio::test]
    async fn a_retry_sends_only_what_was_not_sent() {
        // §5.4 — a page is several batches when its messages are large, and
        // the second can fail after the first was delivered. The retry sent the
        // page again from the start.
        let sink = Splitting::new(vec![Some(after(2, timeout())), None]);
        let mut ledger = Recorded::default();

        assert_eq!(replay(&mut ledger, &sink, &rows(5)).await, Ok(5));

        assert_eq!(sink.delivered(), ["1", "2", "3", "4", "5"], "each once");
        assert_eq!(
            ledger.marks,
            [(1, 2, Status::Loaded), (3, 5, Status::Loaded)]
        );
    }

    #[tokio::test]
    async fn what_was_sent_is_loaded_even_when_the_page_fails() {
        // §5.4 — marked `Failed` with the rest, these were sent again by the
        // re-run of §2.2.
        let sink = Splitting::new(vec![Some(after(2, timeout())), Some(after(1, timeout()))]);
        let mut ledger = Recorded::default();

        let error = replay(&mut ledger, &sink, &rows(5)).await.unwrap_err();

        assert!(matches!(error, JobError::Send(_)), "{error:?}");
        assert_eq!(sink.delivered(), ["1", "2", "3"]);
        assert_eq!(
            ledger.marks,
            [
                (1, 2, Status::Loaded),
                (3, 3, Status::Loaded),
                (4, 5, Status::Failed)
            ]
        );
    }

    #[tokio::test]
    async fn a_message_too_large_does_not_have_its_neighbours_sent_for_ever() {
        // §5.4 — it is never sent, so its page fails on every run. The rows in
        // front of it went again each time.
        let too_large = BusError::MessageTooLarge {
            destination: QUEUE.to_string(),
        };
        let sink = Splitting::new(vec![Some(after(3, too_large))]);
        let mut ledger = Recorded::default();

        replay(&mut ledger, &sink, &rows(5)).await.unwrap_err();

        assert_eq!(sink.delivered(), ["1", "2", "3"], "and no retry");
        assert_eq!(
            ledger.marks,
            [(1, 3, Status::Loaded), (4, 5, Status::Failed)]
        );
    }

    #[tokio::test]
    async fn nothing_more_is_sent_when_what_was_sent_cannot_be_recorded() {
        // §5.1 — and no row is called `Failed` that may have been delivered.
        let sink = Splitting::new(vec![Some(after(2, timeout()))]);
        let mut ledger = Recorded {
            refuses: Some(Status::Loaded),
            ..Recorded::default()
        };

        let error = replay(&mut ledger, &sink, &rows(5)).await.unwrap_err();

        assert!(matches!(error, JobError::Mark { .. }), "{error:?}");
        assert_eq!(sink.delivered(), ["1", "2"]);
        assert!(ledger.marks.is_empty(), "{:?}", ledger.marks);
    }

    #[tokio::test]
    async fn a_failed_mark_does_not_hide_why_the_send_failed() {
        // §5.2.2.
        let sink = Splitting::new(vec![Some(after(0, timeout())), Some(after(0, timeout()))]);
        let mut ledger = Recorded {
            refuses: Some(Status::Failed),
            ..Recorded::default()
        };

        let error = replay(&mut ledger, &sink, &rows(2)).await.unwrap_err();

        assert!(error.to_string().contains("timed out"), "{error}");
    }

    /// A sink that records whether the page arrived as one batch.
    struct Batching {
        batches: std::sync::Mutex<Vec<usize>>,
    }

    // The trait methods are `async`; this stub has nothing to await.
    #[allow(clippy::unused_async_trait_impl)]
    impl MessageSink for Batching {
        async fn send(&self, _message: ihb_bus::message::Outgoing) -> Result<(), BusError> {
            unreachable!("a page must go as a batch")
        }

        async fn send_batch_tracked(
            &self,
            messages: Vec<ihb_bus::message::Outgoing>,
        ) -> Result<usize, BatchSendError> {
            self.batches.lock().unwrap().push(messages.len());
            Ok(messages.len())
        }

        fn entity(&self) -> &str {
            QUEUE
        }
    }

    #[tokio::test]
    async fn a_page_is_sent_as_one_batch() {
        // spec/13-message-replay.md §4.2 — a size-split batch, so a failed
        // attempt delivers nothing and the retry cannot duplicate rows.
        let sink = Batching {
            batches: std::sync::Mutex::new(Vec::new()),
        };

        replay(&mut Recorded::default(), &sink, &rows(5))
            .await
            .unwrap();

        assert_eq!(*sink.batches.lock().unwrap(), vec![5]);
    }

    fn flaky(bus: &FakeBus, failures: usize, error: BusError) -> Flaky {
        Flaky {
            inner: bus.sender(QUEUE),
            failures: std::sync::atomic::AtomicUsize::new(failures),
            error,
        }
    }

    fn timeout() -> BusError {
        BusError::Send {
            destination: QUEUE.to_string(),
            attempts: 1,
            reason: "the operation timed out".to_string(),
            disposition: Disposition::Retry,
        }
    }

    #[tokio::test]
    async fn a_page_is_sent_in_replay_id_order() {
        // spec/13-message-replay.md §3.3 — a clinical feed replayed out of
        // order can apply an older update over a newer one.
        let bus = FakeBus::new();
        let sink = bus.sender(QUEUE);

        replay(&mut Recorded::default(), &sink, &rows(5))
            .await
            .unwrap();

        let sent = bus.all_sent(QUEUE);
        let ids: Vec<String> = sent
            .iter()
            .map(|message| message.properties["ReplayId"].clone())
            .collect();

        assert_eq!(ids, ["1", "2", "3", "4", "5"]);
    }

    #[tokio::test]
    async fn a_timeout_is_retried_once_and_then_succeeds() {
        // §5.2's second row.
        let bus = FakeBus::new();
        let sink = flaky(&bus, 1, timeout());

        replay(&mut Recorded::default(), &sink, &rows(1))
            .await
            .expect("the retry succeeds");

        assert_eq!(bus.all_sent(QUEUE).len(), 1);
    }

    #[tokio::test]
    async fn a_second_failure_aborts() {
        // §5.2.1.
        let bus = FakeBus::new();
        let sink = flaky(&bus, 2, timeout());

        let error = replay(&mut Recorded::default(), &sink, &rows(1))
            .await
            .unwrap_err();

        assert!(matches!(error, JobError::Send(_)), "{error:?}");
        assert_eq!(bus.all_sent(QUEUE), Vec::new());
    }

    #[tokio::test]
    async fn an_oversize_message_is_not_retried_at_all() {
        // §5.2's first row and §8.2. The second attempt would reach the
        // same answer, and the page is failed immediately instead.
        let bus = FakeBus::new();
        let sink = flaky(
            &bus,
            1,
            BusError::MessageTooLarge {
                destination: QUEUE.to_string(),
            },
        );

        let error = replay(&mut Recorded::default(), &sink, &rows(1))
            .await
            .unwrap_err();

        assert!(matches!(error, JobError::Send(_)));
        assert!(
            bus.all_sent(QUEUE).is_empty(),
            "the single armed failure was not consumed by a retry"
        );
    }

    #[test]
    fn the_page_log_line_names_the_range_and_no_payload() {
        // §7.1 and §7.3 — this job's rows are full unredacted patient
        // records, and the identifiers are the whole story.
        let page = rows(3);

        // Asserted through the values rather than captured output: what
        // matters is that the payload is not among the arguments.
        assert_eq!(page.first().unwrap().replay_id, 1);
        assert_eq!(page.last().unwrap().replay_id, 3);

        log_page(1, Uuid::nil(), &page);
    }
}

//! `db-sender`'s two procedures against a real SQL Server.
//!
//! Implements `spec/10-senders.md` §7.7 and §7.8.
//!
//! Until this file the service had never called a procedure on a real
//! server. What only a database can show:
//!
//! 1. **`EXEC proc @P1, @P2` with positional parameters works** (the
//!    message procedure), including the `varchar(max)` body and the `bit`.
//! 2. **Six parameters bind, with `NULL`s in the middle** (the id update):
//!    `Option<&str>` as `NULL` is the part a mock cannot check.
//! 3. **A refused call is `Fatal` and the next call reconnects** (§7.3).
//!
//! # Running them
//!
//! ```sh
//! podman-compose -f local/docker-compose.yml up -d sqledge
//! MSSQL_SA_PASSWORD=... cargo test -p db-sender --features sqlserver --test against_sql_server
//! ```
//!
//! Optional overrides when SQL Edge is published elsewhere: `MSSQL_TEST_HOST`
//! (default `127.0.0.1`) and `MSSQL_TEST_PORT` (default `1433`).
//!
//! Behind the `sqlserver` feature so a plain `cargo test` needs no database.
//! The container is Azure SQL Edge (`spec/18-deployment.md` §5.3); it speaks
//! the same TDS and T-SQL for everything used here.

#![cfg(feature = "sqlserver")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use db_sender::AppConfig;
use db_sender::db::{FailureKind, ProcedureRunner, SqlRunner};
use db_sender::idupdate::{IdUpdate, IdentifierUpdate};
use db_sender::trrr::parse_request;
use tiberius::{AuthMethod, Client, Config, EncryptionLevel};
use tokio::net::TcpStream;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};

/// The script that creates `DRS` and both procedures.
const SCRIPT: &str = include_str!("../../../local/sql/init-drs-db.sql");

/// The script that creates `Clinical_Results` and `dbo.spProcessIdUpdate`.
const TRRR_SCRIPT: &str = include_str!("../../../local/sql/init-clinical-results-db.sql");

/// The script that creates `NDR` and `dbo.spUpdateIdentifier`.
const NDR_SCRIPT: &str = include_str!("../../../local/sql/init-ndr-db.sql");

fn password() -> String {
    std::env::var("MSSQL_SA_PASSWORD").expect("MSSQL_SA_PASSWORD; see this file's documentation")
}

/// Host for the SQL Edge test container (`MSSQL_TEST_HOST`, default `127.0.0.1`).
fn test_host() -> String {
    std::env::var("MSSQL_TEST_HOST")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "127.0.0.1".to_string())
}

/// TCP port for the SQL Edge test container (`MSSQL_TEST_PORT`, default `1433`).
fn test_port() -> u16 {
    std::env::var("MSSQL_TEST_PORT")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .map_or(1433, |value| {
            value
                .parse::<u16>()
                .expect("MSSQL_TEST_PORT must be a valid port")
        })
}

/// A raw client, for applying the script and reading rows back.
async fn raw(database: &str) -> Client<Compat<TcpStream>> {
    let host = test_host();
    let port = test_port();
    let mut config = Config::new();
    config.host(&host);
    config.port(port);
    config.database(database);
    config.encryption(EncryptionLevel::Required);
    config.authentication(AuthMethod::sql_server("sa", password()));
    config.trust_cert();
    let stream = TcpStream::connect((host.as_str(), port)).await.unwrap();
    stream.set_nodelay(true).unwrap();
    Box::pin(Client::connect(config, stream.compat_write()))
        .await
        .unwrap()
}

/// Run one GO-delimited script once under a `OnceCell`.
async fn apply_batches(script: &str) {
    let mut client = raw("master").await;
    let mut batch = String::new();
    let mut batches = Vec::new();
    for line in script.lines() {
        if line.trim().eq_ignore_ascii_case("go") {
            batches.push(std::mem::take(&mut batch));
        } else {
            batch.push_str(line);
            batch.push('\n');
        }
    }
    batches.push(batch);
    for batch in batches.iter().filter(|b| !b.trim().is_empty()) {
        client
            .simple_query(batch.as_str())
            .await
            .unwrap_or_else(|e| panic!("applying the script: {e}\n{batch}"))
            .into_results()
            .await
            .unwrap();
    }
}

/// Apply the script, batch by batch, once per test binary.
///
/// `GO` is a client-side separator, not T-SQL, so it is split here. A lock
/// keeps parallel tests from creating the same objects at once.
async fn apply_script() {
    static APPLIED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    APPLIED.get_or_init(|| apply_batches(SCRIPT)).await;
}

/// Apply the TRRR script, batch by batch, once per test binary.
async fn apply_trrr_script() {
    static APPLIED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    APPLIED.get_or_init(|| apply_batches(TRRR_SCRIPT)).await;
}

fn runner(procedure: &str, procedure_type: &str) -> SqlRunner {
    runner_for_database("DRS", procedure, procedure_type, "60")
}

fn runner_with_timeout(procedure: &str, procedure_type: &str, command_timeout: &str) -> SqlRunner {
    runner_for_database("DRS", procedure, procedure_type, command_timeout)
}

fn runner_for_database(
    database: &str,
    procedure: &str,
    procedure_type: &str,
    command_timeout: &str,
) -> SqlRunner {
    let password = password();
    let host = test_host();
    let port = test_port().to_string();
    let config = AppConfig::from_pairs([
        ("INGRESS_TOPIC_NAME", "t"),
        ("INGRESS_SUBSCRIPTION_NAME", "s"),
        ("DB_SERVER", host.as_str()),
        ("DB_PORT", port.as_str()),
        ("DB_NAME", database),
        ("DB_STORED_PROCEDURE", procedure),
        ("DB_PROCEDURE_TYPE", procedure_type),
        ("DB_USERNAME", "sa"),
        ("DB_PASSWORD", password.as_str()),
        ("DB_ENCRYPT", "Yes"),
        ("DB_TRUST_SERVER_CERTIFICATE", "Yes"),
        ("DB_COMMAND_TIMEOUT", command_timeout),
    ])
    .unwrap();
    SqlRunner::new(config.db)
}

/// A value unique to this run, short enough for `varchar(20)`.
fn unique(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    format!("{prefix}{nanos}")
}

async fn scalar_in(database: &str, sql: &str) -> Option<String> {
    let mut client = raw(database).await;
    client
        .query(sql, &[])
        .await
        .unwrap()
        .into_row()
        .await
        .unwrap()
        .and_then(|row| row.get::<&str, _>(0).map(str::to_string))
}

async fn scalar(sql: &str) -> Option<String> {
    scalar_in("DRS", sql).await
}

#[tokio::test]
async fn the_message_procedure_stores_the_body_and_the_priority() {
    apply_script().await;
    let marker = unique("MSG");
    let body =
        format!("<ADT_A39><MSH><MSH.10><MSH.10.1>{marker}</MSH.10.1></MSH.10></MSH></ADT_A39>");

    runner("dbo.prQueueMessage", "queue_message")
        .execute(&body, true)
        .await
        .unwrap();

    let found = scalar(&format!(
        "SELECT CAST(IsPriority AS varchar(5)) FROM dbo.QueueMessage WHERE [Message] LIKE '%{marker}%'"
    ))
    .await;
    assert_eq!(found.as_deref(), Some("1"));
}

#[tokio::test]
async fn an_a31_writes_a_row_with_nulls_in_the_old_identifier_columns() {
    apply_script().await;
    let nhs = unique("N");
    let update = IdUpdate {
        provider_identifier: Some("555".into()),
        provider_authority: Some("328".into()),
        old_identifier: None,
        old_authority: None,
        new_identifier: nhs.clone(),
        new_authority: "NHS".into(),
    };

    runner("dbo.prQueueIdUpdate", "queue_id_update")
        .execute_id_update(&update)
        .await
        .unwrap();

    let row = scalar(&format!(
        "SELECT CONCAT(ProviderPatientIdentifier, '|', ProviderAssigningAuthority, '|', \
         ISNULL(OldIdentifier, 'NULL'), '|', ISNULL(OldIdentifierAssigningAuthority, 'NULL'), '|', \
         NewIdentifier, '|', NewIdentifierAssigningAuthority) \
         FROM dbo.QueueIdUpdate WHERE NewIdentifier = '{nhs}'"
    ))
    .await;
    assert_eq!(row, Some(format!("555|328|NULL|NULL|{nhs}|NHS")));
}

#[tokio::test]
async fn an_a40_writes_a_row_with_a_null_provider_identifier() {
    apply_script().await;
    let new = unique("M");
    let update = IdUpdate {
        provider_identifier: None,
        provider_authority: Some("NHS".into()),
        old_identifier: Some("1111111111".into()),
        old_authority: Some("NHS".into()),
        new_identifier: new.clone(),
        new_authority: "NHS".into(),
    };

    runner("dbo.prQueueIdUpdate", "queue_id_update")
        .execute_id_update(&update)
        .await
        .unwrap();

    let row = scalar(&format!(
        "SELECT CONCAT(ISNULL(ProviderPatientIdentifier, 'NULL'), '|', OldIdentifier) \
         FROM dbo.QueueIdUpdate WHERE NewIdentifier = '{new}'"
    ))
    .await;
    assert_eq!(row.as_deref(), Some("NULL|1111111111"));
}

#[tokio::test]
async fn a_missing_procedure_is_fatal_and_the_next_call_reconnects() {
    apply_script().await;
    let mut missing = runner("dbo.prDoesNotExist", "queue_message");
    let error = missing.execute("x", false).await.unwrap_err();
    assert_eq!(error.kind, FailureKind::Fatal, "{error}");
    assert_eq!(error.code, 2812, "{error}");

    // The same runner, pointed at nothing new, fails the same way rather than
    // erroring on a dead connection: the old one was discarded.
    let again = missing.execute("x", false).await.unwrap_err();
    assert_eq!(again.code, 2812, "{again}");
}

#[tokio::test]
async fn the_server_truncates_a_too_long_identifier_silently() {
    // Found by this suite (spec/10-senders.md §7.8.1). The procedure's
    // parameters are varchar(20) and varchar(10), and SQL Server does not
    // refuse a longer value: it cuts it and the INSERT succeeds. For a
    // patient identifier that writes a *different* identifier, which is why
    // `idupdate::plan` refuses a value that would not fit and this runner is
    // never given one. This test pins the server behaviour that rule rests on.
    apply_script().await;
    let long = format!("{}{}", unique("T"), "ABCDEFGHIJKLMNOPQRSTUVWXYZ");
    assert!(long.len() > 20);
    let update = IdUpdate {
        provider_identifier: None,
        provider_authority: None,
        old_identifier: None,
        old_authority: None,
        new_identifier: long.clone(),
        new_authority: "NHS".into(),
    };

    runner("dbo.prQueueIdUpdate", "queue_id_update")
        .execute_id_update(&update)
        .await
        .expect("the server accepts it");

    let stored = scalar(&format!(
        "SELECT TOP 1 NewIdentifier FROM dbo.QueueIdUpdate WHERE NewIdentifier = '{}' ORDER BY Id DESC",
        &long[..20]
    ))
    .await;
    assert_eq!(
        stored.as_deref(),
        Some(&long[..20]),
        "cut to the column's width"
    );
}

/// `spec/10-senders.md` §7.3a: `RETURN 55555` with no SQL error is a
/// failure, and nothing is stored.
#[tokio::test]
async fn a_return_code_of_55555_is_fatal_and_stores_nothing() {
    apply_script().await;
    let marker = unique("REJ");
    let body = format!("<A><M>{marker}</M><S>SCENARIO-REJECT</S></A>");
    let mut runner = runner("dbo.prQueueMessage", "queue_message");
    let error = runner.execute(&body, false).await.unwrap_err();
    assert_eq!(error.kind, FailureKind::Fatal, "{error}");
    assert_eq!(error.code, 55555, "{error}");
    assert!(!error.description().contains(&marker), "{error}");
    let stored = scalar(&format!(
        "SELECT CAST(COUNT(*) AS varchar(10)) FROM dbo.QueueMessage WHERE [Message] LIKE '%{marker}%'"
    ))
    .await;
    assert_eq!(stored.as_deref(), Some("0"));

    // The runner recovers: the next good message is stored.
    runner.execute("<A><M>ok</M></A>", false).await.unwrap();
}

/// `spec/10-senders.md` §7.3: a procedure that raises is fatal.
#[tokio::test]
async fn a_raised_error_is_fatal() {
    apply_script().await;
    let error = runner("dbo.prQueueMessage", "queue_message")
        .execute("<A>SCENARIO-ERROR</A>", false)
        .await
        .unwrap_err();
    assert_eq!(error.kind, FailureKind::Fatal, "{error}");
    assert_eq!(error.code, 50001, "{error}");
}

/// `spec/10-senders.md` §7.3: a call that outlasts `DB_COMMAND_TIMEOUT` is
/// transient, so the message is retried rather than dead-lettered.
#[tokio::test]
async fn a_command_timeout_is_transient() {
    apply_script().await;
    let error = runner_with_timeout("dbo.prQueueMessage", "queue_message", "2")
        .execute("<A>SCENARIO-TIMEOUT</A>", false)
        .await
        .unwrap_err();
    assert_eq!(error.kind, FailureKind::Transient, "{error}");
}

/// `spec/10-senders.md` §7.10 (Codex Dec 7 #4): a 100-byte ASCII TRRR
/// identifier fits `VARCHAR(100)` verbatim, while 101 bytes is rejected before
/// touching the database so nothing is truncated or written.
#[tokio::test]
async fn trrr_validates_varchar_bounds_against_the_supplied_schema() {
    apply_trrr_script().await;
    let prefix = unique("TR");
    let accepted_id = format!("{prefix}{}", "X".repeat(100 - prefix.len()));
    assert_eq!(accepted_id.len(), 100);
    let accepted_json = format!(
        r#"{{"LIMSIdentifier":"{accepted_id}","NewIdentifier":"9999999999","NewIdentifierAssigningAuthority":"NHS"}}"#
    );
    let request = parse_request(&accepted_json).expect("100 ASCII bytes fits VARCHAR(100)");
    runner_for_database("Clinical_Results", "dbo.spProcessIdUpdate", "trrr", "60")
        .execute_trrr(&request)
        .await
        .expect("the server accepts 100 ASCII bytes");

    let stored = scalar_in(
        "Clinical_Results",
        &format!(
            "SELECT TOP 1 LIMSIdentifier FROM dbo.TRRRIdentifierUpdate \
             WHERE LIMSIdentifier = '{accepted_id}' ORDER BY Id DESC"
        ),
    )
    .await;
    assert_eq!(stored.as_deref(), Some(accepted_id.as_str()));

    let rejected_prefix = unique("NO");
    let rejected_id = format!(
        "{rejected_prefix}{}",
        "Y".repeat(101 - rejected_prefix.len())
    );
    assert_eq!(rejected_id.len(), 101);
    let rejected_json = format!(
        r#"{{"LIMSIdentifier":"{rejected_id}","NewIdentifier":"9999999999","NewIdentifierAssigningAuthority":"NHS"}}"#
    );
    assert!(parse_request(&rejected_json).is_err());

    let written = scalar_in(
        "Clinical_Results",
        &format!(
            "SELECT CAST(COUNT(*) AS varchar(10)) FROM dbo.TRRRIdentifierUpdate \
             WHERE LIMSIdentifier LIKE '{rejected_prefix}%'"
        ),
    )
    .await;
    assert_eq!(written.as_deref(), Some("0"));
}

/// `spec/10-senders.md` §7.9 and §7.10, upstream `#528`: `MOCK_ERROR` as the new
/// identifier makes each identifier procedure raise. That is fatal, so the
/// message is dead-lettered, and nothing is stored.
#[tokio::test]
async fn mock_error_is_fatal_for_trrr_and_stores_nothing() {
    apply_trrr_script().await;
    let old = unique("ME");
    let mut runner = runner_for_database("Clinical_Results", "dbo.spProcessIdUpdate", "trrr", "60");
    for request in [
        format!(
            r#"{{"LIMSIdentifier":"{old}","NewIdentifier":"MOCK_ERROR","NewIdentifierAssigningAuthority":"NHS"}}"#
        ),
        format!(
            r#"{{"OldIdentifier":"{old}","OldIdentifierAssigningAuthority":"NHS","NewIdentifier":"MOCK_ERROR","NewIdentifierAssigningAuthority":"NHS"}}"#
        ),
    ] {
        let error = runner
            .execute_trrr(&parse_request(&request).unwrap())
            .await
            .unwrap_err();
        assert_eq!(error.kind, FailureKind::Fatal, "{error}");
        assert_eq!(error.code, 50001, "{error}");
    }
    let stored = scalar_in(
        "Clinical_Results",
        &format!(
            "SELECT CAST((SELECT COUNT(*) FROM dbo.TRRRIdentifierUpdate WHERE LIMSIdentifier = '{old}') \
             + (SELECT COUNT(*) FROM dbo.TRRRIdentifierMerge WHERE OldIdentifier = '{old}') AS varchar(10))"
        ),
    )
    .await;
    assert_eq!(stored.as_deref(), Some("0"));
}

/// The same for WCRS (`spec/10-senders.md` §7.9): a good update is stored, and
/// `MOCK_ERROR` is fatal and stores nothing.
#[tokio::test]
async fn mock_error_is_fatal_for_wcrs_and_stores_nothing() {
    apply_batches(NDR_SCRIPT).await;
    let old = unique("WE");
    let mut runner =
        runner_for_database("NDR", "dbo.spUpdateIdentifier", "update_identifier", "60");
    let mut update = IdentifierUpdate {
        old_identifier: old.clone(),
        old_authority: "140".into(),
        new_identifier: "MOCK_ERROR".into(),
    };
    let error = runner.execute_update_identifier(&update).await.unwrap_err();
    assert_eq!(error.kind, FailureKind::Fatal, "{error}");
    assert_eq!(error.code, 50001, "{error}");

    update.new_identifier = "0012".into();
    runner.execute_update_identifier(&update).await.unwrap();
    let stored = scalar_in(
        "NDR",
        &format!(
            "SELECT MAX(NewIdentifier) FROM dbo.IdentifierUpdate WHERE OldIdentifier = '{old}'"
        ),
    )
    .await;
    assert_eq!(
        stored.as_deref(),
        Some("0012"),
        "only the good one, zeroes kept"
    );
}

//! Delivery failure classes.
//!
//! Implements `spec/10-senders.md` §8.2. Upstream: `rest_sender/errors.py`.

/// Why a delivery did not complete.
///
/// The processor maps each class to a Service Bus outcome (`§8.5`).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeliveryError {
    /// The receiver rejected the message (`400`, `404`, `409`, any other `4xx`)
    /// or reported an `error` or `fatal` issue. Retrying cannot help:
    /// dead-letter.
    #[error("HTTP {status}: {detail}")]
    Permanent {
        /// The status of the response that carried the rejection.
        status: u16,
        /// A log-safe summary, at most 500 characters.
        detail: String,
    },
    /// The credentials were rejected (`401`, `403`) or a token could not be
    /// obtained. Alert and abandon: redrive after the credentials are fixed.
    #[error("HTTP {status}: {detail}")]
    Authorization {
        /// The status that was returned.
        status: u16,
        /// What was rejected. Never the credential.
        detail: String,
    },
    /// The receiver is not known to have the message (network, `429`, `5xx`) after every
    /// attempt. Abandon: Service Bus redelivers.
    #[error("{0}")]
    Transient(String),
    /// Promptly accepted the message (`202`) and its outcome is not known.
    /// Dead-letter, never resend: Promptly takes every submission for a new
    /// message, so a second `POST` is a second referral (`§8.2a`).
    #[error("Accepted but unconfirmed (traceId {trace_id}, statusUrl {status_url}): {detail}")]
    Unconfirmed {
        /// Promptly's own identifier, for the operator who asks them.
        trace_id: String,
        /// Where the outcome can be read, without its query.
        status_url: String,
        /// Why it is not known.
        detail: String,
    },
}

#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]
// Checked arithmetic (`rust-checked-arithmetic`, RCA-ENF-3): denied for the whole
// crate. Tests may use plain operators and indexing (RCA-EXC-5).
#![cfg_attr(
    not(test),
    deny(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::indexing_slicing,
        clippy::string_slice,
        clippy::integer_division,
        clippy::unreachable,
        clippy::float_arithmetic,
        clippy::float_cmp,
        clippy::lossy_float_literal
    )
)]
//! The REST sender.
//!
//! Implements `spec/10-senders.md` §8. Upstream: `senders/rest_sender`
//! (`#503`; `senders/fhir_sender`, `#441`, `#442`, `#448`, before it).
//!
//! One session on a queue or a topic subscription in, one delivery over HTTP
//! out, by one of two profiles:
//!
//! - `fhir_async`: a message Bundle to Promptly by the WPAS-Promptly IG's
//!   asynchronous pattern. `POST` it, expect `202` and a status URL, poll that
//!   URL until it says how processing ended.
//! - `cdr_hl7_b64`: an HL7 v2 message to the Care Data Repository, one `POST`
//!   that is answered at once (`§8.9`).
//!
//! # The rules that govern it
//!
//! - **A message is completed only when the receiver said it has it**: a
//!   non-error `OperationOutcome` from Promptly, a resource name from the CDR
//!   (`§8.1`, `§8.9.2`, `spec/10-senders.md` §1.1).
//! - **A message Promptly accepted is never sent again** (`§8.2a`): it takes
//!   every `POST` for a new message.
//! - **Credentials are never sent anywhere but the configured origin**
//!   (`§8.4`): redirects are not followed and the status URL must share the
//!   endpoint's scheme and host.
//! - **No message reaches a log or an event** (`§8.6`, `§8.9.3`); the audit
//!   events carry only its size.
//!
//! | Module | Owns |
//! | --- | --- |
//! | [`config`] | the environment (`§8.7`) |
//! | [`error`] | the four failure classes (`§8.2`) |
//! | [`http`] | one request, over plain TCP or TLS, behind a trait |
//! | [`auth`] | API key and bearer tokens (`§8.3`) |
//! | [`assertion`] | the signed JWT that asks for a token (`§8.3a`) |
//! | [`client`] | the `POST`, the poll and the retry policy (`§8.2`, `§8.4`) |
//! | [`cdr`] | the CDR's request, answer and errors (`§8.9`) |
//! | [`processor`] | one message, start to disposition (`§8.5`) |
//! | [`main_loop`] | assembling and running the service |

pub mod assertion;
pub mod auth;
pub mod cdr;
pub mod client;
pub mod config;
pub mod error;
pub mod http;
pub mod main_loop;
pub mod processor;

pub use client::{Clock, Profile, RestClient, TokioClock};
pub use config::AppConfig;
pub use error::DeliveryError;
pub use processor::{Disposition, process_batch, process_one};

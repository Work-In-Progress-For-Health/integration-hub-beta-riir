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
//! The client for `lookup-service` that the transformers share.
//!
//! Implements `spec/20-lookup-service.md` §13. Upstream:
//! `shared_libs/lookup_client_lib` (`#518`), which took over what the PIMS
//! transformer had of its own.
//!
//! # Why the client is synchronous
//!
//! `ihb_transformer::Transformer::transform` is a plain function and the
//! receive loop processes one message of a session at a time, so there is
//! nothing to overlap a lookup with. A blocking `std` socket with a deadline is
//! the smallest thing that is correct; [`Client::get`] wraps the call in
//! `block_in_place` when it is on a multi-threaded runtime, so the session-lock
//! renewal task keeps a worker (§13.5).
//!
//! # What an error contains
//!
//! The failure, and never the key, the value, the token or the service's own
//! words (§13.4): the key comes out of a clinical message.
//!
//! # Examples
//!
//! ```
//! use ihb_lookup::{Error, interpret};
//!
//! assert_eq!(interpret(200, br#"{"value":"M"}"#), Ok("M".to_string()));
//! assert_eq!(
//!     interpret(404, br#"{"error":"key_not_found"}"#),
//!     Err(Error::KeyNotFound)
//! );
//! assert_eq!(interpret(503, b""), Err(Error::Status(503)));
//! ```

pub mod cache;
mod client;
mod config;
pub mod http;
pub mod token;

pub use client::{Client, Key, interpret, request_target};
pub use config::{Config, Names};
pub use http::{backoff_before, encode_component};
pub use token::Tokens;

/// Why a value could not be looked up (§13.4).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// No base URL. Tolerated at startup, so that a flow whose messages never
    /// need a lookup still runs.
    #[error("the lookup service is not configured (LOOKUP_SERVICE_URL is unset)")]
    NotConfigured,
    /// No answer, after every retry; the text is one of this crate's own.
    #[error("the request failed: {0}")]
    Request(String),
    /// No token could be had, so nothing was asked.
    #[error("no token for the lookup service: {0}")]
    Token(String),
    /// `404` `key_not_found`: the table has no such row.
    #[error("the table has no such key")]
    KeyNotFound,
    /// Any other `404`: a table that is not there, or an answer that is not
    /// the lookup service's at all.
    #[error("the lookup service answered HTTP 404 ({0})")]
    NotFound(String),
    /// Any other status but `200`.
    #[error("the lookup service answered HTTP {0}")]
    Status(u16),
    /// A `200` whose body is not JSON.
    #[error("the lookup service's answer could not be read")]
    Unparseable,
    /// A `200` with no string `value`.
    #[error("the lookup service's answer had no value")]
    NoValue,
}

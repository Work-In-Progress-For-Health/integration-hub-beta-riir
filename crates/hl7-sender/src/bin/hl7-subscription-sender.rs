//! The `hl7-subscription-sender` binary.
//!
//! Implements `spec/10-senders.md` §3; this variant reads a topic subscription and does not write to the message store (§5.2).
//!
//! The two MLLP sender binaries differ in one argument. Everything else —
//! the pipeline, the throttle, the batch sizing, the connection handling —
//! is shared, because `spec/10-senders.md` §5.1 says the variants differ
//! only in where they read from.

// Checked arithmetic (`rust-checked-arithmetic`, RCA-ENF-3): see `lib.rs`.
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

use std::process::ExitCode;

use hl7_sender::MllpClient;
use ihb_sender::config::Variant;

fn main() -> ExitCode {
    // Before Tokio spawns any thread; see `ihb_fields::timestamp`.
    ihb_fields::timestamp::capture_local_offset();

    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("hl7-subscription-sender: could not start the async runtime: {error}");
            return ExitCode::FAILURE;
        }
    };

    runtime.block_on(ihb_sender::main_loop::run(
        Variant::Subscription,
        "hl7-subscription-sender",
        |_config| {
            // The MLLP destination is this service's own configuration
            // rather than the shared sender's, so it is read here.
            hl7_sender::config::destination_from_env()
                .map(MllpClient::new)
                .map_err(|error| error.to_string())
        },
    ))
}

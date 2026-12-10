//! The `soap-subscription-sender` binary.
//!
//! Implements `spec/10-senders.md` §4; this variant reads a topic subscription and does not write to the message store (§5.2).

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

use ihb_sender::config::Variant;

fn main() -> ExitCode {
    // Before Tokio spawns any thread: the local UTC offset can only be read
    // reliably while the process is single-threaded (`ihb_fields::timestamp`).
    ihb_fields::timestamp::capture_local_offset();

    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("soap-subscription-sender: could not start the async runtime: {error}");
            return ExitCode::FAILURE;
        }
    };

    runtime.block_on(ihb_sender::main_loop::run(
        Variant::Subscription,
        "soap-subscription-sender",
        |_config| soap_sender::config::client_from_env(false).map_err(|error| error.to_string()),
    ))
}

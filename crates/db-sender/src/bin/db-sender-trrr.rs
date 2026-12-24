//! The `db-sender-trrr` binary: `db-sender` with `trrr` as the default
//! `DB_PROCEDURE_TYPE`.
//!
//! Implements `spec/10-senders.md` §7.10.0. The containers it replaces run a
//! Python image of their own, whose environment does not name a procedure, so
//! in them plain `db-sender` would call the wrong one.

// See `../main_loop.rs`: `azservicebus` futures are large and one-per-process.
#![allow(clippy::large_futures)]
// Checked arithmetic (`rust-checked-arithmetic`, RCA-ENF-3): denied for the
// whole crate. Tests may use plain operators and indexing (RCA-EXC-5).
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

use db_sender::config::ProcedureType;

fn main() -> ExitCode {
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("db-sender-trrr: could not start the async runtime: {error}");
            return ExitCode::FAILURE;
        }
    };

    runtime.block_on(db_sender::main_loop::run(
        "db-sender-trrr",
        ProcedureType::Trrr,
    ))
}

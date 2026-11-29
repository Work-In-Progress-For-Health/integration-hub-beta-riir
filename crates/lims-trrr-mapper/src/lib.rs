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
//! The LIMS TRRR mapper.
//!
//! Implements `spec/09-transformers.md` §11. Upstream:
//! `transformers/lims_trrr_mapper` (`#467`).
//!
//! It consumes LIMS `A31`/`A40` messages from a filtered subscription on the
//! LIMS topic, maps each to the parameters of a TRRR stored procedure
//! (`TRRR_MAPPING_TYPE` selects the NHS-ID update or the merge) and publishes
//! them as JSON to the TRRR mapped topic. The per-board `db-sender`
//! instances subscribe to that topic and only execute the procedure, so the
//! HL7 mapping runs once per message instead of once per health board.
//!
//! | Module | Owns |
//! | --- | --- |
//! | [`mapping`] | the two mappings and the JSON they produce (`§11.3`) |
//! | [`msh`] | the only part of a message that may be logged (`§11.4`) |
//! | [`processor`] | one message to one publish or a dead letter (`§11.5`) |
//! | [`main_loop`] | assembling and running the service (`§11.2`) |

pub mod main_loop;
pub mod mapping;
pub mod msh;
pub mod processor;

pub use mapping::{Mapping, TrrrRequest, map};
pub use processor::{Disposition, process_batch, process_one};

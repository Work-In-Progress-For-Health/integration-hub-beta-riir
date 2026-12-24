//! `PromsLens`: what the PROMs transformer did with a message.
//!
//! Implements `spec/promslens.md`. A developer tool, ported from upstream's
//! `dev_tools/promslens` (`#511`) without its desktop window. [`reverse`] turns
//! a FHIR Bundle back into WPAS XML, and [`compare`] sets a Bundle beside what
//! the transformer makes of an XML message.
//!
//! # The transformer is the only authority
//!
//! Upstream keeps a second copy of the transformer's field aliases and a test
//! that it has not drifted. Here [`compare::effects`] finds which XML field
//! feeds which FHIR field by running the transformer without each field in
//! turn (`§4`), so there is no copy to keep.
//!
//! # Patient data
//!
//! Bundles and events hold patient data. Nothing here logs, no error quotes its
//! input, and a report gives paths and field names only unless values are asked
//! for (`§1.3`).

#![forbid(unsafe_code)]
// A test asserts; see spec/17-testing-and-quality.md §2.3.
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

pub mod bundle;
pub mod compare;
pub mod reverse;

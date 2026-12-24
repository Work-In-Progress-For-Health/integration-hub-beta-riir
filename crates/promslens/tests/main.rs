//! The integration tests of `promslens`, as one test binary
//! (`spec/17-testing-and-quality.md` §4.3a).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::assert_is_empty
)]

mod binary;
mod drift;
mod reversing;

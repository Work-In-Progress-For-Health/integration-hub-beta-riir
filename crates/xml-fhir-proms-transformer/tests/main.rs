//! The integration tests of `xml-fhir-proms-transformer`, as one test binary.
//!
//! Each file here is a module of this binary rather than a test target of
//! its own: every target is a separate link of the crate and all its
//! dependencies, and linking, not running, dominated integration-test time
//! (`spec/17-testing-and-quality.md` §4.3a). `Cargo.toml` sets
//! `autotests = false`, so a new file in `tests/` is compiled only once it is
//! declared below.

mod constants;
mod edge_cases;
mod fixtures;
mod golden;
mod payload_path;
mod revised_mapping;

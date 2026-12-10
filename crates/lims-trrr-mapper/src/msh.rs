//! Extracting only the MSH, for logging (`spec/09-transformers.md` §11.4).
//!
//! Re-exports the shared extractor of `spec/10-senders.md` §7.5 from
//! `ihb_fields::msh`.

pub use ihb_fields::msh::{MshInfo, UNKNOWN, extract_msh_for_logging};

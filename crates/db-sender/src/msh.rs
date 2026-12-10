//! Extracting only the MSH, for logging (`spec/10-senders.md` §7.5).
//!
//! Shared with `lims-trrr-mapper` (`spec/09-transformers.md` §11.4); the
//! implementation lives in `ihb_fields::msh`.

pub use ihb_fields::msh::{MshInfo, UNKNOWN, extract_msh_for_logging};

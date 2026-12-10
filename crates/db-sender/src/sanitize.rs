//! Redacting values SQL Server echoes into its own messages.
//!
//! Implements `spec/10-senders.md` §7.4 via the shared [`ihb_sql::sanitize_sql_error`]
//! implementation (`spec/12-message-store.md` §2.3, `spec/index.md` §0.8).

pub use ihb_sql::sanitize_sql_error as sanitize_error_message;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reexported_sanitizer_masks_values() {
        let raw =
            "Conversion failed when converting the varchar value '9999999999' to data type int.";
        assert_eq!(
            sanitize_error_message(raw),
            "Conversion failed when converting the varchar value '***' to data type int."
        );
    }
}

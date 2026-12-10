//! MLLP egress configuration.
//!
//! Implements `spec/02-configuration.md` §1.4, §6.1, and §6.2 for both MLLP
//! sender binaries.

use std::time::Duration;

use ihb_config::{ConfigErrors, Reader};
use ihb_sender::config::DEFAULT_ACK_TIMEOUT;

use crate::Destination;

/// Read the MLLP destination from the process environment.
///
/// Implements `spec/02-configuration.md` §1.4, §6.1, and §6.2.
///
/// # Errors
///
/// Every configuration error found, accumulated together (`§1.4`).
pub fn destination_from_env() -> Result<Destination, ConfigErrors> {
    read_destination(Reader::from_env())
}

/// Read the MLLP destination from explicit key/value pairs, for tests.
///
/// Implements `spec/02-configuration.md` §1.4, §6.1, and §6.2.
///
/// # Errors
///
/// Every configuration error found, accumulated together (`§1.4`).
pub fn destination_from_pairs<I, K, V>(pairs: I) -> Result<Destination, ConfigErrors>
where
    I: IntoIterator<Item = (K, V)>,
    K: Into<String>,
    V: Into<String>,
{
    read_destination(Reader::from_pairs(pairs))
}

/// Shared body of [`destination_from_env`] and [`destination_from_pairs`].
fn read_destination(mut reader: Reader) -> Result<Destination, ConfigErrors> {
    let host = reader.required_string("RECEIVER_MLLP_HOST");
    let port = if ihb_config::present(reader.raw("RECEIVER_MLLP_PORT")).is_none() {
        let _ = reader.required_string("RECEIVER_MLLP_PORT");
        0
    } else {
        reader
            .optional_positive_integer::<u16>("RECEIVER_MLLP_PORT")
            .unwrap_or(0)
    };
    let ack_timeout = reader
        .optional_positive_integer::<u64>("ACK_TIMEOUT_SECONDS")
        .map_or(DEFAULT_ACK_TIMEOUT, Duration::from_secs);

    reader.finish()?;
    Ok(Destination {
        host,
        port,
        ack_timeout,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_configuration_uses_defaults_and_trims_blanks() {
        // spec/02-configuration.md §1.1 and §6.1.
        let destination = destination_from_pairs([
            ("RECEIVER_MLLP_HOST", " mpi.example "),
            ("RECEIVER_MLLP_PORT", "2575"),
            ("ACK_TIMEOUT_SECONDS", "   "),
        ])
        .unwrap();

        assert_eq!(destination.host, "mpi.example");
        assert_eq!(destination.port, 2575);
        assert_eq!(destination.ack_timeout, DEFAULT_ACK_TIMEOUT);
    }

    #[test]
    fn explicit_ack_timeout_overrides_the_default() {
        let destination = destination_from_pairs([
            ("RECEIVER_MLLP_HOST", "mpi.example"),
            ("RECEIVER_MLLP_PORT", "2575"),
            ("ACK_TIMEOUT_SECONDS", "45"),
        ])
        .unwrap();

        assert_eq!(destination.ack_timeout, Duration::from_secs(45));
    }

    #[test]
    fn zero_port_or_zero_timeout_is_refused() {
        let zero_port = destination_from_pairs([
            ("RECEIVER_MLLP_HOST", "mpi.example"),
            ("RECEIVER_MLLP_PORT", "0"),
        ])
        .unwrap_err()
        .to_string();
        assert!(zero_port.contains("RECEIVER_MLLP_PORT"), "{zero_port}");

        let zero_timeout = destination_from_pairs([
            ("RECEIVER_MLLP_HOST", "mpi.example"),
            ("RECEIVER_MLLP_PORT", "2575"),
            ("ACK_TIMEOUT_SECONDS", "0"),
        ])
        .unwrap_err()
        .to_string();
        assert!(
            zero_timeout.contains("ACK_TIMEOUT_SECONDS"),
            "{zero_timeout}"
        );
    }

    #[test]
    fn every_problem_is_reported_at_once() {
        // spec/02-configuration.md §1.4.
        let errors =
            destination_from_pairs([("RECEIVER_MLLP_PORT", "   "), ("ACK_TIMEOUT_SECONDS", "0")])
                .unwrap_err();
        let rendered = errors.to_string();

        assert_eq!(errors.len(), 3, "{rendered}");
        assert!(rendered.contains("RECEIVER_MLLP_HOST"), "{rendered}");
        assert!(rendered.contains("RECEIVER_MLLP_PORT"), "{rendered}");
        assert!(rendered.contains("ACK_TIMEOUT_SECONDS"), "{rendered}");
    }
}

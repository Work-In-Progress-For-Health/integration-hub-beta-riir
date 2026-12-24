//! The reference-data client: PIMS codes to eMPI codes.
//!
//! Implements `spec/09-transformers.md` §5.10.
//!
//! Reference implementation:
//! `transformers/hl7_pims_transformer/hl7_pims_transformer/clients/reference_data_client.py`
//! (upstream `c1d2a74`, retargeted at `lookup_service` by `04b30e7`, #427).
//!
//! The request itself, its retries and its credential are [`ihb_lookup`]'s
//! (`spec/20-lookup-service.md` §13), shared with the core reference
//! transformer. This module says which table and key to ask for and which
//! answers a `PID` field may hold.
//!
//! # What an error contains
//!
//! `spec/index.md` §0.8 and `spec/09-transformers.md` §5.10.3: a
//! [`LookupError`] names the **dataset** and the failure, never the source
//! code or the target code. Upstream interpolates both; the source code
//! comes from a free-text field (`PID-16`, `PID-22`) in a clinical message,
//! so this port does not.
//!
//! # Examples
//!
//! The datasets, and the format a target code must have:
//!
//! ```
//! use hl7_pims_transformer::reference_data::Dataset;
//!
//! assert_eq!(Dataset::NhsStatus.code_type(), "nhs-status");
//! assert!(Dataset::NhsStatus.accepts("3"));
//! assert!(!Dataset::NhsStatus.accepts("NN"), "digits only, at most two");
//! assert!(Dataset::Gender.accepts("U"));
//! ```

use ihb_lookup::{Client, Config, Error, Key};

/// The lookup table that holds every translation (`§5.10.4`).
pub const LOOKUP_TABLE: &str = "pims_to_mpi_codes";

/// Which code system a lookup is in (`§5.10`).
///
/// Each variant names the `PID` field it translates; the same variant picks
/// the URL path segment ([`Dataset::code_type`]) and the shape the returned
/// code must have before it is accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dataset {
    /// `PID-8`.
    Gender,
    /// `PID-16.1`.
    MaritalStatus,
    /// `PID-22.1`.
    EthnicGroup,
    /// `PID-32`, from `PID-3`'s `NI` repetition.
    NhsStatus,
}

impl Dataset {
    /// The `code_type` key part (`§5.10`'s table): the dataset's name as it
    /// appears in the lookup URL, e.g. `marital-status`.
    #[must_use]
    pub const fn code_type(self) -> &'static str {
        match self {
            Self::Gender => "gender",
            Self::MaritalStatus => "marital-status",
            Self::EthnicGroup => "ethnic-group",
            Self::NhsStatus => "nhs-status",
        }
    }

    /// Whether a **non-blank** target code has the format the eMPI accepts.
    ///
    /// The eMPI rejects malformed codes, so one that does not match is
    /// treated as "returned in the incorrect format" (upstream's user-story
    /// Scenario 2) rather than forwarded. The patterns are short,
    /// delimiter-free tokens, which keeps HL7 separators out of the message.
    #[must_use]
    pub fn accepts(self, code: &str) -> bool {
        let (max, digits_only) = match self {
            Self::Gender => (3, false),
            Self::MaritalStatus | Self::EthnicGroup => (4, false),
            Self::NhsStatus => (2, true),
        };
        let length = code.chars().count();
        (1..=max).contains(&length)
            && code.chars().all(|c| {
                if digits_only {
                    c.is_ascii_digit()
                } else {
                    c.is_ascii_alphanumeric()
                }
            })
    }
}

/// Why a code could not be resolved (`§5.10.3`).
///
/// The text names a dataset and a failure and carries no code.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct LookupError(pub String);

/// Anything that can resolve a PIMS code.
///
/// A trait rather than the concrete client so the mapping is tested without
/// a socket, as upstream's `ReferenceDataLookup` protocol does.
pub trait ReferenceData: Send + Sync {
    /// Resolve `source_code` (already trimmed, never blank) in `dataset`.
    ///
    /// Returns `""` when the mapping deliberately has no target (`§5.10.2`).
    ///
    /// # Errors
    ///
    /// [`LookupError`], one of `§5.10.3`'s six.
    fn lookup(&self, dataset: Dataset, source_code: &str) -> Result<String, LookupError>;
}

/// The real source: `pims_to_mpi_codes` in `lookup-service` (`§5.10.4`).
#[derive(Debug)]
pub struct LookupClient(Client);

impl LookupClient {
    /// A client for `config`.
    ///
    /// # Errors
    ///
    /// [`ihb_tls::TrustError`] when `SSL_CERT_FILE` names an unusable bundle
    /// (`spec/18-deployment.md` §4.3: fatal, not a fallback).
    pub fn new(config: Config) -> Result<Self, ihb_tls::TrustError> {
        Client::new(config).map(Self)
    }
}

impl ReferenceData for LookupClient {
    fn lookup(&self, dataset: Dataset, source_code: &str) -> Result<String, LookupError> {
        let key = [
            ("code_type", dataset.code_type()),
            ("pims_code", source_code),
        ];
        target_code(dataset, self.0.get(LOOKUP_TABLE, Key::Named(&key)))
    }
}

/// Turn the lookup's answer into a target code (`§5.10.3`).
///
/// # Errors
///
/// [`LookupError`], one of `§5.10.3`'s.
///
/// # Examples
///
/// ```
/// use hl7_pims_transformer::reference_data::{Dataset, target_code};
/// use ihb_lookup::Error;
///
/// assert_eq!(target_code(Dataset::Gender, Ok(" F ".to_string()))?, "F");
///
/// // A blank target is a deliberate "leave unset" (`§5.10.2`).
/// assert_eq!(target_code(Dataset::MaritalStatus, Ok(String::new()))?, "");
///
/// assert!(target_code(Dataset::Gender, Err(Error::KeyNotFound)).is_err());
/// assert!(target_code(Dataset::Gender, Ok("A|B".to_string())).is_err());
/// # Ok::<(), hl7_pims_transformer::reference_data::LookupError>(())
/// ```
pub fn target_code(dataset: Dataset, answer: Result<String, Error>) -> Result<String, LookupError> {
    let name = dataset.code_type();
    let value = answer.map_err(|error| {
        LookupError(match error {
            Error::KeyNotFound => {
                format!("No reference-data mapping found for dataset '{name}'.")
            }
            error => format!("Reference-data API lookup failed for dataset '{name}': {error}"),
        })
    })?;
    let value = value.trim();
    if !value.is_empty() && !dataset.accepts(value) {
        return Err(LookupError(format!(
            "Reference-data API returned a target code for dataset '{name}' \
             in an unexpected format."
        )));
    }
    Ok(value.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_request_names_the_table_and_both_key_parts() {
        // spec/09-transformers.md §5.10.4, over a socket.
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let served = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut buffer = [0_u8; 4096];
            let n = socket.read(&mut buffer).unwrap();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\n\r\n{\"value\":\"F\"}")
                .unwrap();
            String::from_utf8_lossy(&buffer[..n]).into_owned()
        });
        let client = LookupClient::new(Config {
            base_url: Some(base),
            ..Config::default()
        })
        .unwrap();

        assert_eq!(client.lookup(Dataset::Gender, "a/b").unwrap(), "F");
        let request = served.join().unwrap();
        assert!(
            request.starts_with(
                "GET /api/v1/lookup/pims_to_mpi_codes?key.code_type=gender&key.pims_code=a%2Fb "
            ),
            "{request}"
        );
    }

    #[test]
    fn an_unset_base_url_fails_the_lookup_not_the_start() {
        // spec/09-transformers.md §5.10.3 item 1.
        let client = LookupClient::new(Config::default()).unwrap();
        let error = client.lookup(Dataset::Gender, "F").unwrap_err();
        assert!(error.0.contains("LOOKUP_SERVICE_URL"), "{error}");
    }

    #[test]
    fn every_failure_names_the_dataset_and_no_code() {
        // spec/index.md §0.8 and spec/09-transformers.md §5.10.2, §5.10.3.
        for answer in [
            Err(Error::KeyNotFound),
            Err(Error::NotFound("table_not_found".to_owned())),
            Err(Error::Status(500)),
            Err(Error::Unparseable),
            Err(Error::NoValue),
            Ok("SECRET9".to_owned()),
            Ok("a^b".to_owned()),
        ] {
            let error = target_code(Dataset::Gender, answer).unwrap_err();
            assert!(error.0.contains("'gender'"), "{error}");
            assert!(!error.0.contains("SECRET9"), "{error}");
        }
        assert_eq!(
            target_code(Dataset::MaritalStatus, Ok("  ".to_owned())).unwrap(),
            ""
        );
    }

    #[test]
    fn the_patterns_are_the_documented_ones() {
        // spec/09-transformers.md §5.10's table.
        assert!(Dataset::Gender.accepts("ABC"));
        assert!(!Dataset::Gender.accepts("ABCD"));
        assert!(Dataset::MaritalStatus.accepts("AB12"));
        assert!(!Dataset::EthnicGroup.accepts("A B"));
        assert!(Dataset::NhsStatus.accepts("12"));
        assert!(!Dataset::NhsStatus.accepts("1A"));
        assert!(!Dataset::NhsStatus.accepts("123"));
        assert!(!Dataset::Gender.accepts(""), "blank is handled before this");
    }
}

//! SOAP egress configuration.
//!
//! Implements `spec/02-configuration.md` §1.4 and §6.3, and
//! `spec/10-senders.md` §4.5 and §4.6.1 for both SOAP sender binaries.

use std::path::PathBuf;
use std::time::Duration;

use ihb_config::{ConfigErrors, Reader};

use crate::{Endpoint, Format, SoapClient};

/// Default `SOAP_TIMEOUT_SECONDS`: thirty seconds (`spec/02-configuration.md` §6.3).
pub const DEFAULT_SOAP_TIMEOUT: Duration = Duration::from_secs(30);

/// Read the SOAP client configuration from the process environment.
///
/// Implements `spec/02-configuration.md` §1.4 and §6.3, and
/// `spec/10-senders.md` §4.5 and §4.6.1. Pass `true` for
/// `read_envelope_format` only for `soap-sender`, never
/// for `soap-subscription-sender` (`spec/10-senders.md` §4.6.1).
///
/// # Errors
///
/// Every configuration error found, accumulated together (`§1.4`), including
/// `WS_SECURITY_ENABLED=true` (`§4.5`) or `SOAP_CLIENT_CERT_PATH` when mTLS is
/// not implemented.
pub fn client_from_env(read_envelope_format: bool) -> Result<SoapClient, ConfigErrors> {
    read_client(read_envelope_format, Reader::from_env())
}

/// Read the SOAP client configuration from explicit key/value pairs, for tests.
///
/// Implements `spec/02-configuration.md` §1.4 and §6.3, and
/// `spec/10-senders.md` §4.5 and §4.6.1.
///
/// # Errors
///
/// Every configuration error found, accumulated together (`§1.4`).
pub fn client_from_pairs<I, K, V>(
    read_envelope_format: bool,
    pairs: I,
) -> Result<SoapClient, ConfigErrors>
where
    I: IntoIterator<Item = (K, V)>,
    K: Into<String>,
    V: Into<String>,
{
    read_client(read_envelope_format, Reader::from_pairs(pairs))
}

/// Shared body of [`client_from_env`] and [`client_from_pairs`].
fn read_client(read_envelope_format: bool, mut reader: Reader) -> Result<SoapClient, ConfigErrors> {
    // §4.5 — reserved, and a `true` value is a startup failure until this
    // section specifies the header. Accepting it silently would mean posting
    // without the security header the operator believes is there.
    if reader.lenient_bool_or("WS_SECURITY_ENABLED", false) {
        reader
            .conflict("WS_SECURITY_ENABLED is reserved and must be false; spec/10-senders.md §4.5");
    }

    let client_cert_path = reader
        .optional_string("SOAP_CLIENT_CERT_PATH")
        .map(PathBuf::from);

    let url = reader.required_string("SOAP_ENDPOINT_URL");
    if !url.is_empty() && crate::client::validate_endpoint_url(&url).is_err() {
        ihb_config::invalid_url(
            &mut reader,
            "SOAP_ENDPOINT_URL",
            "an http:// or https:// URL without embedded credentials",
            &url,
        );
    }
    let timeout = reader
        .optional_positive_integer::<u64>("SOAP_TIMEOUT_SECONDS")
        .map_or(DEFAULT_SOAP_TIMEOUT, Duration::from_secs);
    let api_key = ihb_config::optional_secret(&mut reader, "SOAP_API_KEY");
    // §4.6.1 — anything but `wis` is the default envelope; the subscription
    // variant does not read `SOAP_ENVELOPE_FORMAT`.
    let format = if read_envelope_format {
        reader
            .optional_string("SOAP_ENVELOPE_FORMAT")
            .map_or(Format::Default, |value| Format::parse(&value))
    } else {
        Format::Default
    };

    reader.finish()?;
    Ok(SoapClient::new(Endpoint {
        url,
        timeout,
        api_key,
        client_cert_path,
    })
    .with_format(format))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_configuration_uses_defaults() {
        // spec/02-configuration.md §6.3 and spec/10-senders.md §4.5–§4.6.
        let client =
            client_from_pairs(true, [("SOAP_ENDPOINT_URL", " http://mpi.example/soap ")]).unwrap();

        assert_eq!(client.endpoint().url, "http://mpi.example/soap");
        assert_eq!(client.endpoint().timeout, DEFAULT_SOAP_TIMEOUT);
        assert!(client.endpoint().api_key.is_none());
        assert_eq!(client.format(), Format::Default);
    }

    #[test]
    fn false_ish_ws_security_and_blank_optionals_are_accepted() {
        for value in ["false", "FALSE", "0", "no", "off", "   "] {
            let client = client_from_pairs(
                true,
                [
                    ("SOAP_ENDPOINT_URL", "http://mpi.example/soap"),
                    ("WS_SECURITY_ENABLED", value),
                    ("SOAP_CLIENT_CERT_PATH", "  "),
                    ("SOAP_API_KEY", "  "),
                ],
            )
            .unwrap();
            assert!(client.endpoint().api_key.is_none(), "{value}");
        }
    }

    #[test]
    fn reserved_or_unimplemented_security_options_fail_startup() {
        // spec/10-senders.md §4.5 — `WS_SECURITY_ENABLED=true` or non-false-ish
        // fails loudly rather than posting without WS-Security.
        for value in ["true", "1", "yes", "disabled"] {
            let error = client_from_pairs(
                true,
                [
                    ("SOAP_ENDPOINT_URL", "http://mpi.example/soap"),
                    ("WS_SECURITY_ENABLED", value),
                ],
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains("WS_SECURITY_ENABLED"), "{value}: {error}");
        }

        let cert_client = client_from_pairs(
            false,
            [
                ("SOAP_ENDPOINT_URL", "https://mpi.example/soap"),
                ("SOAP_CLIENT_CERT_PATH", "/certs/client.pem"),
            ],
        )
        .unwrap();
        assert_eq!(
            cert_client.endpoint().client_cert_path,
            Some(PathBuf::from("/certs/client.pem"))
        );

        for bad_url in [
            "ftp://mpi.example/soap",
            "https://user:pass@mpi.example/soap",
            "/relative",
        ] {
            let err = client_from_pairs(true, [("SOAP_ENDPOINT_URL", bad_url)])
                .unwrap_err()
                .to_string();
            assert!(err.contains("SOAP_ENDPOINT_URL"), "{bad_url}: {err}");
            assert!(!err.contains("user:pass"), "{err}");
        }
    }

    #[test]
    fn zero_timeout_is_refused_and_all_errors_accumulate() {
        // spec/02-configuration.md §1.4 and §6.3.
        let errors = client_from_pairs(
            true,
            [
                ("WS_SECURITY_ENABLED", "true"),
                ("SOAP_TIMEOUT_SECONDS", "0"),
            ],
        )
        .unwrap_err();
        let rendered = errors.to_string();

        assert_eq!(errors.len(), 3, "{rendered}");
        assert!(rendered.contains("WS_SECURITY_ENABLED"), "{rendered}");
        assert!(rendered.contains("SOAP_ENDPOINT_URL"), "{rendered}");
        assert!(rendered.contains("SOAP_TIMEOUT_SECONDS"), "{rendered}");
    }

    #[test]
    fn envelope_format_is_read_only_for_queue_variant() {
        // spec/10-senders.md §4.6.1 — `soap-sender` honours
        // `SOAP_ENVELOPE_FORMAT=wis`; `soap-subscription-sender` ignores it.
        let queue_client = client_from_pairs(
            true,
            [
                ("SOAP_ENDPOINT_URL", "http://mpi.example/soap"),
                ("SOAP_ENVELOPE_FORMAT", " WIS "),
            ],
        )
        .unwrap();
        assert_eq!(queue_client.format(), Format::Wis);

        let subscription_client = client_from_pairs(
            false,
            [
                ("SOAP_ENDPOINT_URL", "http://mpi.example/soap"),
                ("SOAP_ENVELOPE_FORMAT", "wis"),
            ],
        )
        .unwrap();
        assert_eq!(subscription_client.format(), Format::Default);
    }
}

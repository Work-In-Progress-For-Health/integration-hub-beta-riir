//! Configuration for the HTTP/FHIR mock receiver.
//!
//! Implements `spec/02-configuration.md` §1.4 and §8.2, and
//! `spec/11-mock-receivers.md` §3.1 and §3.9.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use ihb_config::{ConfigErrors, Reader, Secret};

/// Default port for `PORT` (`spec/02-configuration.md` §8.2, `spec/11-mock-receivers.md` §3.1).
pub const DEFAULT_PORT: u16 = 8080;

/// What `http-mock-receiver` reads from the environment (`spec/02-configuration.md` §8.2).
#[derive(Debug, Clone)]
pub struct Config {
    /// `HOST` / `PORT`: where the HTTP listener binds.
    pub listen: SocketAddr,
    /// `EGRESS_QUEUE_NAME`: optional forwarding destination (`spec/11-mock-receivers.md` §3.9).
    pub egress_queue_name: Option<String>,
    /// `EGRESS_SESSION_ID`: optional session stamped on forwarded messages.
    pub egress_session_id: Option<String>,
    /// `SERVICE_BUS_CONNECTION_STRING`.
    pub connection_string: Option<Secret>,
    /// `SERVICE_BUS_NAMESPACE`.
    pub namespace: Option<String>,
}

impl Config {
    /// Read from the process environment (`spec/02-configuration.md` §1.4, §8.2).
    ///
    /// # Errors
    ///
    /// Every configuration error found, accumulated together.
    pub fn from_env() -> Result<Self, ConfigErrors> {
        Self::read(Reader::from_env())
    }

    /// Read from explicit pairs, for tests (`spec/02-configuration.md` §1.4, §8.2).
    ///
    /// # Errors
    ///
    /// Every configuration error found, accumulated together.
    pub fn from_pairs<I, K, V>(pairs: I) -> Result<Self, ConfigErrors>
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        Self::read(Reader::from_pairs(pairs))
    }

    /// Shared body of [`Self::from_env`] and [`Self::from_pairs`].
    fn read(mut reader: Reader) -> Result<Self, ConfigErrors> {
        let host = reader.string_or("HOST", "127.0.0.1");
        let port = reader.integer_or("PORT", DEFAULT_PORT);

        let listen = SocketAddr::new(
            host.parse::<IpAddr>()
                .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            port,
        );

        let config = Self {
            listen,
            egress_queue_name: reader.optional_string("EGRESS_QUEUE_NAME"),
            egress_session_id: reader.optional_string("EGRESS_SESSION_ID"),
            connection_string: reader.optional_secret("SERVICE_BUS_CONNECTION_STRING"),
            namespace: reader.optional_string("SERVICE_BUS_NAMESPACE"),
        };

        reader.finish()?;
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_bind_loopback_and_run_without_egress() {
        // spec/02-configuration.md §8.2 and spec/11-mock-receivers.md §3.1, §3.9.
        let config = Config::from_pairs([] as [(&str, &str); 0]).unwrap();

        assert_eq!(config.listen, "127.0.0.1:8080".parse().unwrap());
        assert_eq!(config.egress_queue_name, None);
        assert_eq!(config.egress_session_id, None);
        assert!(config.connection_string.is_none());
        assert_eq!(config.namespace, None);
    }

    #[test]
    fn blank_variables_are_treated_as_absent_and_hostnames_fall_back_to_loopback() {
        // spec/02-configuration.md §1.1.
        let config = Config::from_pairs([
            ("HOST", "not-an-ip"),
            ("PORT", "   "),
            ("EGRESS_QUEUE_NAME", "  "),
            ("EGRESS_SESSION_ID", "\t"),
        ])
        .unwrap();

        assert_eq!(config.listen, "127.0.0.1:8080".parse().unwrap());
        assert_eq!(config.egress_queue_name, None);
        assert_eq!(config.egress_session_id, None);
    }

    #[test]
    fn invalid_port_is_a_startup_failure() {
        // spec/02-configuration.md §1.6.
        let errors = Config::from_pairs([("PORT", "http")]).unwrap_err();
        assert!(errors.to_string().contains("PORT"), "{errors}");
    }

    #[test]
    fn secrets_never_appear_in_debug_output() {
        // spec/02-configuration.md §10.4.
        let config = Config::from_pairs([(
            "SERVICE_BUS_CONNECTION_STRING",
            "Endpoint=sb://x;SharedAccessKey=hunter2",
        )])
        .unwrap();

        let rendered = format!("{config:?}");
        assert!(!rendered.contains("hunter2"), "{rendered}");
    }
}

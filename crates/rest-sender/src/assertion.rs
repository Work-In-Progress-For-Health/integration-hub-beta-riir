//! The signed client assertion of the JWT bearer mode.
//!
//! Implements `spec/10-senders.md` §8.3a. Upstream: `rest_sender/auth.py ::
//! OAuth2JwtBearerAuth`. NHS Wales' Apigee gateway takes RFC 7523's form: the
//! client proves who it is with a short-lived JWT it signs, so no shared
//! secret crosses the wire.

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::rsa::KeyPair;
use aws_lc_rs::signature::RSA_PKCS1_SHA512;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ihb_config::Secret;
use rustls_pki_types::PrivateKeyDer;
use rustls_pki_types::pem::PemObject as _;

/// How long an assertion may be used. The gateway accepts five minutes.
pub const ASSERTION_LIFETIME_SECONDS: u64 = 300;

/// `client_assertion_type` for a JWT (RFC 7523 §2.2).
pub const ASSERTION_TYPE: &str = "urn:ietf:params:oauth:client-assertion-type:jwt-bearer";

/// An RSA key that signs assertions with `RS512`.
pub struct Signer(KeyPair);

/// The key is never printed, and neither is anything derived from it.
impl std::fmt::Debug for Signer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Signer(redacted)")
    }
}

impl Signer {
    /// Read a PKCS#8 or PKCS#1 RSA private key in PEM form.
    ///
    /// A key that came through an environment variable or a key vault often has
    /// `\n` spelt out where its line breaks were, so that spelling is read too.
    ///
    /// # Errors
    ///
    /// A message that says what is wanted and nothing about what was given:
    /// this is a private key.
    pub fn from_pem(pem: &Secret) -> Result<Self, String> {
        const WANTED: &str =
            "an unencrypted RSA private key of 2048 to 8192 bits, in PEM form (PKCS#8 or PKCS#1)";
        let text = pem.expose().replace("\\n", "\n");
        let key = match PrivateKeyDer::from_pem_slice(text.trim().as_bytes()) {
            Ok(PrivateKeyDer::Pkcs8(der)) => KeyPair::from_pkcs8(der.secret_pkcs8_der()),
            Ok(PrivateKeyDer::Pkcs1(der)) => KeyPair::from_der(der.secret_pkcs1_der()),
            Ok(_) | Err(_) => return Err(WANTED.to_string()),
        };
        key.map(Self).map_err(|_| WANTED.to_string())
    }

    /// A compact JWT saying that `consumer_key` asks `audience` for a token,
    /// valid from `now` (Unix seconds) for [`ASSERTION_LIFETIME_SECONDS`].
    ///
    /// No `kid`: the gateway finds the key by the issuer.
    ///
    /// # Errors
    ///
    /// A message when the expiry cannot be computed or signing fails.
    pub fn assertion(
        &self,
        consumer_key: &str,
        audience: &str,
        now: u64,
    ) -> Result<String, String> {
        let expires = now
            .checked_add(ASSERTION_LIFETIME_SECONDS)
            .ok_or("the assertion's expiry cannot be computed")?;
        let header = serde_json::json!({ "alg": "RS512", "typ": "JWT" });
        let claims = serde_json::json!({
            "aud": audience,
            "iss": consumer_key,
            "sub": consumer_key,
            "iat": now,
            "nbf": now,
            "exp": expires,
            // Unique, so the gateway can refuse a replayed assertion.
            "jti": uuid::Uuid::new_v4().to_string(),
        });
        let signed = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(header.to_string()),
            URL_SAFE_NO_PAD.encode(claims.to_string())
        );
        let mut signature = vec![0_u8; self.0.public_modulus_len()];
        self.0
            .sign(
                &RSA_PKCS1_SHA512,
                &SystemRandom::new(),
                signed.as_bytes(),
                &mut signature,
            )
            .map_err(|_| "the assertion could not be signed")?;
        Ok(format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature)))
    }
}

/// A key made for one test run, so that no private key, not even a throwaway
/// one, is in the repository.
#[cfg(test)]
#[allow(
    clippy::missing_panics_doc,
    clippy::must_use_candidate,
    reason = "test support: a panic is a failed test"
)]
pub mod test_support {
    use aws_lc_rs::encoding::{AsDer as _, Pkcs8V1Der};
    use aws_lc_rs::rsa::{KeyPair, KeySize};
    use aws_lc_rs::signature::KeyPair as _;
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;

    /// A 2048-bit PKCS#8 key and its public half (PKCS#1 DER).
    pub fn key() -> (Vec<u8>, Vec<u8>) {
        let pair = KeyPair::generate(KeySize::Rsa2048).unwrap();
        let der: Pkcs8V1Der<'_> = pair.as_der().unwrap();
        (der.as_ref().to_vec(), pair.public_key().as_ref().to_vec())
    }

    /// `der` as PEM with this label.
    pub fn pem(label: &str, der: &[u8]) -> String {
        let text = STANDARD.encode(der);
        let lines: Vec<&str> = text
            .as_bytes()
            .chunks(64)
            .map(|line| std::str::from_utf8(line).unwrap())
            .collect();
        format!(
            "-----BEGIN {label}-----\n{}\n-----END {label}-----\n",
            lines.join("\n")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{key, pem};
    use super::*;
    use aws_lc_rs::signature::{RSA_PKCS1_2048_8192_SHA512, UnparsedPublicKey};

    #[test]
    fn an_assertion_is_an_rs512_jwt_the_public_key_verifies() {
        // spec/10-senders.md §8.3a, upstream
        // `test_signs_rs512_jwt_without_kid_and_sends_jwt_bearer_form`.
        let (private, public) = key();
        let signer = Signer::from_pem(&Secret::new(pem("PRIVATE KEY", &private))).unwrap();
        let jwt = signer
            .assertion("consumer", "https://gateway.example/token", 1_700_000_000)
            .unwrap();

        let (content, signature) = jwt.rsplit_once('.').unwrap();
        UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA512, &public)
            .verify(
                content.as_bytes(),
                &URL_SAFE_NO_PAD.decode(signature).unwrap(),
            )
            .expect("signed with the private key");

        let (header, claims) = content.split_once('.').unwrap();
        let read = |part: &str| -> serde_json::Value {
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(part).unwrap()).unwrap()
        };
        assert_eq!(
            read(header),
            serde_json::json!({ "alg": "RS512", "typ": "JWT" })
        );
        let claims = read(claims);
        assert_eq!(claims["iss"], "consumer");
        assert_eq!(claims["sub"], "consumer");
        assert_eq!(claims["aud"], "https://gateway.example/token");
        assert_eq!(claims["iat"], 1_700_000_000_u64);
        assert_eq!(claims["nbf"], 1_700_000_000_u64);
        assert_eq!(claims["exp"], 1_700_000_300_u64);

        let again = signer
            .assertion("consumer", "https://gateway.example/token", 1_700_000_000)
            .unwrap();
        assert_ne!(jwt, again, "each has its own jti");
    }

    #[test]
    fn both_pem_forms_and_written_out_line_breaks_are_read() {
        let (pkcs8, _) = key();
        // A 2048-bit PKCS#8 key is its PKCS#1 form behind a 26-byte header.
        let pkcs1 = &pkcs8[26..];
        for text in [
            pem("PRIVATE KEY", &pkcs8),
            pem("RSA PRIVATE KEY", pkcs1),
            pem("RSA PRIVATE KEY", pkcs1).replace('\n', "\\n"),
        ] {
            Signer::from_pem(&Secret::new(text)).unwrap();
        }
    }

    #[test]
    fn a_key_that_cannot_be_used_is_refused_without_quoting_it() {
        for text in [
            "",
            "PRIVATE-MATERIAL",
            "-----BEGIN PRIVATE KEY-----\nUFJJVkFURQ==\n-----END PRIVATE KEY-----",
            "-----BEGIN EC PRIVATE KEY-----\nUFJJVkFURQ==\n-----END EC PRIVATE KEY-----",
        ] {
            let error = Signer::from_pem(&Secret::new(text)).unwrap_err();
            assert!(error.starts_with("an unencrypted RSA"), "{error}");
            assert!(!error.contains("UFJJ") && !error.contains("MATERIAL"));
        }
    }

    #[test]
    fn an_expiry_past_the_end_of_time_is_an_error() {
        let (private, _) = key();
        let signer = Signer::from_pem(&Secret::new(pem("PRIVATE KEY", &private))).unwrap();
        assert!(signer.assertion("c", "a", u64::MAX).is_err());
        assert_eq!(format!("{signer:?}"), "Signer(redacted)");
    }
}

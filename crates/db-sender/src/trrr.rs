//! The TRRR request published by `lims-trrr-mapper`.
//!
//! Implements `spec/10-senders.md` §7.10. Upstream:
//! `senders/db_sender_trrr/db_sender_trrr/request_payload.py` (`#467`).
//!
//! The HL7 mapping now happens once, in `lims-trrr-mapper`
//! (`spec/09-transformers.md` §11), and the body this sender receives is a
//! JSON object holding the stored procedure parameters. One sender per health
//! board receives **every** request, so the request type is read from the
//! body itself: only a merge carries `OldIdentifier`. The payload must then
//! have exactly the parameters that type needs; anything else is refused
//! rather than half-written.
//!
//! **No refusal contains a value**: the values include the NHS number
//! (`spec/10` §7.5), so each message names fields and never what they held.

use serde_json::Value;

use crate::idupdate::Rejected;

/// Dead-letter reason for a body that is not a valid request.
pub const INVALID_PAYLOAD: &str = "InvalidPayload";

/// `NHS_ID_UPDATE`, as a mapper names it and as a log line says it.
pub const NHS_ID_UPDATE: &str = "NHS_ID_UPDATE";

/// `MERGE`.
pub const MERGE: &str = "MERGE";

/// The field only a merge carries; the discriminator.
const MERGE_DISCRIMINATOR: &str = "OldIdentifier";

/// Association fields, in procedure call order.
const ASSOCIATION_FIELDS: [&str; 3] = [
    "LIMSIdentifier",
    "NewIdentifier",
    "NewIdentifierAssigningAuthority",
];

/// Merge fields, in procedure call order.
const MERGE_FIELDS: [&str; 4] = [
    "OldIdentifier",
    "OldIdentifierAssigningAuthority",
    "NewIdentifier",
    "NewIdentifierAssigningAuthority",
];

/// The parameters of one TRRR procedure call, all text, as received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrrrRequest {
    /// `(LIMSIdentifier, NewIdentifier, NewIdentifierAssigningAuthority)`.
    Association {
        /// The sending LIMS's local identifier.
        lims_identifier: String,
        /// The NHS number.
        new_identifier: String,
        /// Always `NHS` from the mapper.
        new_authority: String,
    },
    /// `(OldIdentifier, OldIdentifierAssigningAuthority, NewIdentifier,
    /// NewIdentifierAssigningAuthority)`.
    Merge {
        /// `MRG-1.1`, as received.
        old_identifier: String,
        /// `MRG-1.4.1`, as received.
        old_authority: String,
        /// The `PID-3` identifier of the old authority.
        new_identifier: String,
        /// The same authority.
        new_authority: String,
    },
}

impl TrrrRequest {
    /// `NHS_ID_UPDATE` or `MERGE`: for a log line, a metric and a dead letter.
    #[must_use]
    pub const fn request_type(&self) -> &'static str {
        match self {
            Self::Association { .. } => NHS_ID_UPDATE,
            Self::Merge { .. } => MERGE,
        }
    }
}

/// A refusal with the fixed reason.
fn refuse(description: impl Into<String>) -> Rejected {
    Rejected {
        reason: INVALID_PAYLOAD,
        description: description.into(),
    }
}

/// Read and validate a mapper payload.
///
/// Every parameter for the request type must be present **as a string**;
/// values may be blank (the source message did not map them) and
/// `spProcessIdUpdate` accepts blanks. A request whose parameters are all
/// blank carries nothing to process and is refused.
///
/// # Errors
///
/// [`Rejected`] with reason [`INVALID_PAYLOAD`] for text that is not JSON, a
/// JSON value that is not an object, a missing or non-string field, a field
/// the type does not have, or an all-blank request.
///
/// # Examples
///
/// ```
/// use db_sender::trrr::{TrrrRequest, parse_request};
///
/// let merge = r#"{"OldIdentifier":"7","OldIdentifierAssigningAuthority":"A",
///                 "NewIdentifier":"9","NewIdentifierAssigningAuthority":"A"}"#;
/// assert_eq!(parse_request(merge)?.request_type(), "MERGE");
/// assert!(parse_request("[]").is_err());
/// # Ok::<(), db_sender::idupdate::Rejected>(())
/// ```
pub fn parse_request(body: &str) -> Result<TrrrRequest, Rejected> {
    let payload: Value =
        serde_json::from_str(body).map_err(|_| refuse("Payload is not valid JSON"))?;
    let Value::Object(object) = payload else {
        return Err(refuse("Payload must be a JSON object"));
    };

    let (request_type, required): (&str, &[&str]) = if object.contains_key(MERGE_DISCRIMINATOR) {
        (MERGE, &MERGE_FIELDS)
    } else {
        (NHS_ID_UPDATE, &ASSOCIATION_FIELDS)
    };

    let text = |name: &str| object.get(name).and_then(Value::as_str);

    let missing: Vec<&str> = required
        .iter()
        .copied()
        .filter(|name| text(name).is_none())
        .collect();
    if !missing.is_empty() {
        return Err(refuse(format!(
            "Missing or invalid {request_type} fields: {}",
            missing.join(", ")
        )));
    }

    let mut unexpected: Vec<&str> = object
        .keys()
        .map(String::as_str)
        .filter(|name| !required.contains(name))
        .collect();
    unexpected.sort_unstable();
    if !unexpected.is_empty() {
        return Err(refuse(format!(
            "Unexpected fields for {request_type}: {}",
            unexpected.join(", ")
        )));
    }

    let value = |name: &str| text(name).unwrap_or_default().to_string();
    if required
        .iter()
        .all(|name| text(name).is_none_or(|v| v.trim().is_empty()))
    {
        return Err(refuse(format!("All {request_type} fields are blank")));
    }

    Ok(if request_type == MERGE {
        TrrrRequest::Merge {
            old_identifier: value("OldIdentifier"),
            old_authority: value("OldIdentifierAssigningAuthority"),
            new_identifier: value("NewIdentifier"),
            new_authority: value("NewIdentifierAssigningAuthority"),
        }
    } else {
        TrrrRequest::Association {
            lims_identifier: value("LIMSIdentifier"),
            new_identifier: value("NewIdentifier"),
            new_authority: value("NewIdentifierAssigningAuthority"),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const UPDATE: &str = r#"{"LIMSIdentifier":"0000123","NewIdentifier":"9999999999","NewIdentifierAssigningAuthority":"NHS"}"#;
    const MERGE_BODY: &str = r#"{"OldIdentifier":"0007","OldIdentifierAssigningAuthority":"SENDER","NewIdentifier":"0042","NewIdentifierAssigningAuthority":"SENDER"}"#;

    fn description(body: &str) -> String {
        parse_request(body).unwrap_err().description
    }

    #[test]
    fn an_association_is_read_in_call_order_keeping_leading_zeroes() {
        assert_eq!(
            parse_request(UPDATE).unwrap(),
            TrrrRequest::Association {
                lims_identifier: "0000123".into(),
                new_identifier: "9999999999".into(),
                new_authority: "NHS".into(),
            }
        );
    }

    #[test]
    fn only_a_merge_carries_old_identifier_and_that_is_how_it_is_told() {
        let request = parse_request(MERGE_BODY).unwrap();
        assert_eq!(request.request_type(), "MERGE");
        assert_eq!(
            request,
            TrrrRequest::Merge {
                old_identifier: "0007".into(),
                old_authority: "SENDER".into(),
                new_identifier: "0042".into(),
                new_authority: "SENDER".into(),
            }
        );
        assert_eq!(
            parse_request(UPDATE).unwrap().request_type(),
            "NHS_ID_UPDATE"
        );
    }

    #[test]
    fn a_blank_parameter_is_accepted_but_an_all_blank_request_is_not() {
        let partly = r#"{"LIMSIdentifier":"","NewIdentifier":"9999999999","NewIdentifierAssigningAuthority":"NHS"}"#;
        assert!(parse_request(partly).is_ok());
        let none =
            r#"{"LIMSIdentifier":" ","NewIdentifier":"","NewIdentifierAssigningAuthority":""}"#;
        assert_eq!(description(none), "All NHS_ID_UPDATE fields are blank");
    }

    #[test]
    fn what_is_not_a_request_is_named_by_field_never_by_value() {
        assert_eq!(description("{not json"), "Payload is not valid JSON");
        assert_eq!(description("[1]"), "Payload must be a JSON object");
        assert_eq!(description(""), "Payload is not valid JSON");
        assert_eq!(
            description(r#"{"LIMSIdentifier":"1","NewIdentifier":2}"#),
            "Missing or invalid NHS_ID_UPDATE fields: NewIdentifier, NewIdentifierAssigningAuthority"
        );
        assert_eq!(
            description(r#"{"OldIdentifier":"1"}"#),
            "Missing or invalid MERGE fields: OldIdentifierAssigningAuthority, NewIdentifier, NewIdentifierAssigningAuthority"
        );
        let extra = UPDATE.replace('}', r#","Zeta":"9999999999","Alpha":"1"}"#);
        assert_eq!(
            description(&extra),
            "Unexpected fields for NHS_ID_UPDATE: Alpha, Zeta"
        );
        // An association with an extra merge field is a merge missing fields.
        assert!(
            description(&UPDATE.replace('}', r#","OldIdentifier":"1"}"#))
                .starts_with("Missing or invalid MERGE")
        );
    }

    #[test]
    fn no_refusal_contains_a_value() {
        for body in [
            r#"{"LIMSIdentifier":"SECRET99","NewIdentifier":5}"#,
            r#"{"OldIdentifier":"SECRET98","NewIdentifier":"SECRET97"}"#,
            r#"{"LIMSIdentifier":"SECRET99","NewIdentifier":"SECRET98","NewIdentifierAssigningAuthority":"NHS","Extra":"SECRET97"}"#,
        ] {
            let text = description(body);
            assert!(!text.contains("SECRET9"), "{text}");
        }
    }
}

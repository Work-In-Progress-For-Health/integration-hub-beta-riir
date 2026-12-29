//! What can go wrong mapping a message.
//!
//! Implements `spec/09-transformers.md` §1.6.

/// A message that could not be mapped.
///
/// `spec/index.md` §0.8: an error type carries a **structural location** —
/// a segment, a field path — and a reason, never a value. That rule is
/// sharper here than almost anywhere else, because a transform error is
/// logged with the field it failed on, and the fields a transformer touches
/// are names, addresses and dates of birth.
///
/// [`TransformError::Datetime`] carries normative text
/// (`spec/09-transformers.md` §3.4, §5.6) that names the field, never the
/// value: the same mapper reads a date of birth.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransformError {
    /// A field could not be read or written.
    #[error("could not map {path}: {reason}")]
    Field {
        /// The HL7 path, e.g. `PID-3[2].1`.
        path: String,
        /// What went wrong, structurally.
        reason: String,
    },

    /// A timestamp did not parse.
    ///
    /// The text is normative; see the type documentation.
    #[error("{0}")]
    Datetime(String),

    /// The transformer declined the message, with its own normative text.
    ///
    /// `spec/09-transformers.md` §7.3: the WDS filter's wording is matched on
    /// by operators, so it travels verbatim like [`Self::Datetime`]'s. §1.6's
    /// first row, not its second: refusing a message is a decision, not a
    /// surprise.
    #[error("{0}")]
    Rejected(String),

    /// The transformer refused the message, and no redelivery can change that.
    ///
    /// `spec/09-transformers.md` §1.6a: dead-lettered at once under `reason`,
    /// so it neither uses up its deliveries nor holds up the messages behind it.
    /// Only for a decision that depends on the message alone. The description
    /// reaches the dead-letter queue, so it carries codes, never patient data.
    #[error("{description}")]
    DeadLetter {
        /// The dead-letter reason, e.g. `UnsupportedTriggerEvent`.
        reason: &'static str,
        /// Why, for whoever triages the dead-letter queue.
        description: String,
    },

    /// The message could not be re-parsed.
    ///
    /// PIMS re-parses flat before mapping
    /// (`spec/09-transformers.md` §5.0), which is the only place this
    /// arises.
    #[error("could not re-parse the message: {0}")]
    Parse(String),

    /// The payload was not the shape this transformer's runtime expects.
    ///
    /// `spec/09-transformers.md` §1.6's **second** row rather than its
    /// first, and the two are logged differently: a transformer receives
    /// what an ingress server already parsed and forwarded, so a payload
    /// it cannot even read means the two disagree. That is worth the
    /// "unexpected" wording it gets, and worth keeping distinct from an
    /// ordinary mapping failure.
    #[error("{0}")]
    Unexpected(String),
}

impl TransformError {
    /// A field-level failure at `path`.
    #[must_use]
    pub fn field(path: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::Field {
            path: path.into(),
            reason: reason.into(),
        }
    }
}

impl From<hl7_2::Error> for TransformError {
    /// Keep parser input and diagnostic detail out of `§1.6` events.
    fn from(error: hl7_2::Error) -> Self {
        use hl7_2::Error;
        let (path, reason) = match error {
            Error::Empty => ("message", "no segments"),
            Error::MissingMsh => ("MSH", "missing header"),
            Error::BadMshHeader(_) => ("MSH", "malformed header"),
            Error::MissingVersion => ("MSH-12", "missing version"),
            Error::BadVersion(_) => ("MSH-12", "unrecognised version"),
            Error::Path(_) => ("a field", "invalid path"),
            Error::UnwritablePath(_) => ("a field", "cannot write to this path"),
            Error::NoSuchSegment { .. } => ("a segment", "segment missing"),
            Error::MissingField { .. } => ("a field", "required field missing"),
            Error::BadValue { .. } => ("a field", "invalid value"),
            Error::Dictionary(_) => ("message", "cannot load dictionary"),
            Error::Invalid(_) => ("message", "validation failed"),
        };
        Self::field(path, reason)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_names_a_place_and_not_a_value() {
        // spec/index.md §0.8 clause 3, and clause 4's test.
        let error = TransformError::field("PID-3[2].1", "no such repetition");

        let rendered = error.to_string();
        assert!(rendered.contains("PID-3[2].1"));
        assert!(!rendered.contains("8888888"), "{rendered}");
    }

    #[test]
    fn parser_errors_discard_the_rejected_input() {
        // spec/index.md §0.8. A BadVersion error stores the input verbatim.
        let marker = "QXMARK7";
        let raw = format!("MSH|^~\\&|252||||20261229||ADT^A31|M1|P|{marker}");
        let error = hl7_2::parse(&raw).unwrap_err();
        assert!(matches!(&error, hl7_2::Error::BadVersion(text) if text == marker));
        let rejection = TransformError::from(error);
        assert!(rejection.to_string().contains("MSH-12"));
        assert!(!format!("{rejection:?} {rejection}").contains(marker));
    }

    #[test]
    fn the_datetime_message_is_carried_verbatim() {
        // spec/09-transformers.md §5.6 — normative text, matched on by the
        // source systems' support teams.
        let text = "Invalid datetime format after timezone removal in PID-7.1. \
                    Expected format: YYYYMMDD (8 digits) or YYYYMMDDHHMMSS (14 digits)";

        assert_eq!(TransformError::Datetime(text.to_string()).to_string(), text);
    }
}

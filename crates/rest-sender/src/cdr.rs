//! The CDR profile's wire format.
//!
//! Implements `spec/10-senders.md` §8.9. Upstream: `rest_sender_client.py ::
//! send_cdr_hl7`. The Care Data Repository sits behind NHS Wales' Apigee
//! gateway and is a Google Cloud Healthcare HL7 v2 store: it takes the ER7
//! message base64-encoded in JSON, and answers at once with the resource it
//! made.
//!
//! **Nothing here returns the receiver's own words** (`§8.9.3`). Its answer
//! carries the message back (`data`, `patientIds`, `schematizedData`), and its
//! errors quote the field they refuse.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use crate::client::token;
use crate::error::DeliveryError;
use crate::http::Response;

/// The media type of the request and of the answer.
pub const JSON: &str = "application/json";

/// What the store said it made, in shapes that cannot hold patient data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Accepted {
    /// The gateway's `x-request-id`, to look the request up by.
    pub request_id: String,
    /// The resource's `name`.
    pub name: String,
    /// `messageType`, such as `ADT`.
    pub message_type: String,
    /// `createTime`.
    pub create_time: String,
}

/// Check that `body` is an ER7 message, before spending a request on it.
///
/// # Errors
///
/// The reason, in upstream's words.
///
/// # Examples
///
/// ```
/// use rest_sender::cdr::validate_message;
///
/// assert!(validate_message(r"MSH|^~\&|WDS").is_ok());
/// assert!(validate_message("PID|1").is_err());
/// assert!(validate_message("  ").is_err());
/// ```
pub fn validate_message(body: &str) -> Result<(), String> {
    if body.trim().is_empty() {
        return Err("Message body is empty".to_string());
    }
    if !body.starts_with("MSH|") {
        return Err(
            "Message body is not a valid HL7v2 ER7 message (missing MSH| header)".to_string(),
        );
    }
    Ok(())
}

/// The request body for `message`: its UTF-8 bytes, base64, in JSON.
#[must_use]
pub fn envelope(message: &str) -> Vec<u8> {
    serde_json::json!({ "message": { "data": STANDARD.encode(message) } })
        .to_string()
        .into_bytes()
}

/// Read a `200` or `201`. Only a resource `name` says the message was stored.
///
/// # Errors
///
/// [`DeliveryError::Transient`] when there is none: a gateway can answer `200`
/// with a page of its own.
pub fn accepted(response: &Response) -> Result<Accepted, DeliveryError> {
    let unusable = |what: &str| {
        DeliveryError::Transient(format!("CDR HTTP {} response {what}", response.status))
    };
    let body = response
        .json()
        .ok_or_else(|| unusable("did not contain valid JSON"))?;
    let text = |field: &str| body.get(field).and_then(serde_json::Value::as_str);
    if text("name").is_none_or(|name| name.trim().is_empty()) {
        return Err(unusable("did not contain a non-empty 'name'"));
    }
    Ok(Accepted {
        request_id: request_id(response),
        name: text("name")
            .filter(|name| {
                name.len() <= 512
                    && name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "/_.=-".contains(c))
            })
            .unwrap_or("unrecognised")
            .to_string(),
        message_type: token(text("messageType"), |c| c.is_ascii_alphanumeric(), "n/a"),
        create_time: token(
            text("createTime"),
            |c| c.is_ascii_digit() || "TZ:.+-".contains(c),
            "n/a",
        ),
    })
}

/// A refusal, as the request id and the error's code
/// (`error.status`, `error.code` or `fault.detail.errorcode`).
///
/// Never `error.message` or `fault.faultstring`: they are sentences, and can
/// quote an identifier out of the message.
#[must_use]
pub fn summarise_error(response: &Response) -> String {
    let code = response.json().and_then(|body| {
        let error = body.get("error");
        let status = error
            .and_then(|error| error.get("status")?.as_str())
            .map(str::to_string);
        status
            .or_else(|| Some(error?.get("code")?.as_u64()?.to_string()))
            .or_else(|| {
                let detail = body.get("fault")?.get("detail")?;
                Some(detail.get("errorcode")?.as_str()?.to_string())
            })
    });
    let reason = hyper::StatusCode::from_u16(response.status)
        .ok()
        .and_then(|status| status.canonical_reason())
        .unwrap_or("error response");
    let code = token(
        code.as_deref(),
        |c| c.is_ascii_alphanumeric() || "._-".contains(c),
        reason,
    );
    format!("{code} (x-request-id {})", request_id(response))
}

/// The gateway's `x-request-id`.
fn request_id(response: &Response) -> String {
    token(
        response.header("x-request-id"),
        |c| c.is_ascii_alphanumeric() || "._:-".contains(c),
        "n/a",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(status: u16, body: &str) -> Response {
        Response {
            status,
            headers: vec![("x-request-id".into(), "req-1".into())],
            body: body.as_bytes().to_vec(),
        }
    }

    #[test]
    fn the_message_goes_in_base64_byte_for_byte() {
        // spec/10-senders.md §8.9.1.
        let message = "MSH|^~\\&|WDS\rPID|1||Si\u{f4}n\r";
        let body: serde_json::Value = serde_json::from_slice(&envelope(message)).unwrap();
        let data = body["message"]["data"].as_str().unwrap();
        assert_eq!(STANDARD.decode(data).unwrap(), message.as_bytes());
        assert_eq!(body.as_object().unwrap().len(), 1);
    }

    #[test]
    fn a_stored_message_is_described_without_its_content() {
        let answer = response(
            200,
            r#"{"name":"projects/p/locations/l/datasets/d/hl7V2Stores/s/messages/m_1=",
                "data":"U0VDUkVU","messageType":"ADT","createTime":"2026-12-24T01:02:03.5Z",
                "patientIds":[{"value":"9434765919"}]}"#,
        );
        let said = accepted(&answer).unwrap();
        assert_eq!(said.request_id, "req-1");
        assert!(said.name.ends_with("messages/m_1="));
        assert_eq!(said.message_type, "ADT");
        assert_eq!(said.create_time, "2026-12-24T01:02:03.5Z");
        let shown = format!("{said:?}");
        assert!(!shown.contains("9434765919") && !shown.contains("U0VDUkVU"));
    }

    #[test]
    fn a_name_that_is_not_a_resource_name_is_accepted_and_not_repeated() {
        let answer = response(201, r#"{"name":"for Sion Jones","messageType":"A B"}"#);
        let said = accepted(&answer).unwrap();
        assert_eq!(said.name, "unrecognised");
        assert_eq!(said.message_type, "n/a");
    }

    #[test]
    fn an_answer_that_names_no_resource_is_not_a_delivery() {
        // spec/10-senders.md §8.9.2.
        for body in [
            "<html>",
            "[]",
            "{}",
            r#"{"name":""}"#,
            r#"{"name":" "}"#,
            r#"{"name":7}"#,
        ] {
            assert!(
                matches!(
                    accepted(&response(200, body)),
                    Err(DeliveryError::Transient(_))
                ),
                "{body}"
            );
        }
    }

    #[test]
    fn a_refusal_is_described_by_its_code_and_never_by_its_sentence() {
        // spec/10-senders.md §8.9.3.
        for (body, code) in [
            (
                r#"{"error":{"code":400,"status":"INVALID_ARGUMENT","message":"bad PID-3 9434765919"}}"#,
                "INVALID_ARGUMENT",
            ),
            (r#"{"error":{"code":400,"message":"9434765919"}}"#, "400"),
            (
                r#"{"fault":{"faultstring":"9434765919","detail":{"errorcode":"oauth.v2.InvalidAccessToken"}}}"#,
                "oauth.v2.InvalidAccessToken",
            ),
            (
                r#"{"error":{"status":"patient 9434765919 refused"}}"#,
                "Bad Request",
            ),
            ("9434765919", "Bad Request"),
        ] {
            assert_eq!(
                summarise_error(&response(400, body)),
                format!("{code} (x-request-id req-1)")
            );
        }
    }
}

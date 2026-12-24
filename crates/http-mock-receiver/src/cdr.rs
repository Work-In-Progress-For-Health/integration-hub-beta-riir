//! A mock of the CDR behind NHS Wales' Apigee gateway.
//!
//! Implements `spec/11-mock-receivers.md` §3.11. Upstream:
//! `http_mock_receiver/cdr_handler.py` (`#503`).

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ihb_telemetry::clock::{Clock as _, SystemClock};
use serde_json::{Value, json};

use crate::fhir::MockResponse;

/// Where a token is asked for.
pub const TOKEN_PATH: &str = "/auth/oauth/v0/token";

/// Where a message is posted.
pub const MESSAGE_PATH: &str = "/cdr/hl7v2/v0";

/// The media type of every answer.
pub const JSON: &str = "application/json";

/// The `client_assertion_type` of a signed JWT, form-encoded as
/// `rest-sender` and every ordinary client writes it.
const ASSERTION_TYPE: &str =
    "client_assertion_type=urn%3Aietf%3Aparams%3Aoauth%3Aclient-assertion-type%3Ajwt-bearer";

/// Answer a token request.
///
/// The assertion has to look like a JWT; its signature is **not** checked,
/// because the mock has no key to check it with. `expires_in` is a string, as
/// Apigee's is.
#[must_use]
pub fn token(form: &str) -> MockResponse {
    let fields: Vec<&str> = form.trim().split('&').collect();
    if !fields.contains(&"grant_type=client_credentials") || !fields.contains(&ASSERTION_TYPE) {
        return answer(400, json!({ "error": "invalid_request" }));
    }
    let is_jwt = fields
        .iter()
        .filter_map(|field| field.strip_prefix("client_assertion="))
        .any(|assertion| {
            assertion.split('.').count() == 3 && assertion.split('.').all(|part| !part.is_empty())
        });
    if !is_jwt {
        return answer(401, json!({ "error": "invalid_client" }));
    }
    answer(
        200,
        json!({
            "access_token": format!("mock-apigee-token-{}", uuid::Uuid::new_v4().simple()),
            "expires_in": "3599",
            "token_type": "Bearer",
        }),
    )
}

/// Answer a posted message, and give back the ER7 text when it was accepted.
///
/// `authorised` is whether the request had a bearer token or an API key.
///
/// The answer carries the message back in `data`, as the real store's does, so
/// that a sender which logs the answer is caught by a test here.
#[must_use]
pub fn store(body: &str, authorised: bool) -> (MockResponse, Option<String>) {
    let refuse = |why: &str| {
        let error = json!({ "code": 400, "message": why, "status": "INVALID_ARGUMENT" });
        (answer(400, json!({ "error": error })), None)
    };
    if !authorised {
        let detail = json!({ "errorcode": "oauth.v2.InvalidAccessToken" });
        let fault = json!({ "faultstring": "Invalid Access Token", "detail": detail });
        return (answer(401, json!({ "fault": fault })), None);
    }
    let Ok(request) = serde_json::from_str::<Value>(body) else {
        return refuse("Body is not valid JSON");
    };
    let Some(data) = request
        .get("message")
        .and_then(|message| message.get("data")?.as_str())
    else {
        return refuse("Missing message.data field");
    };
    let Some(message) = STANDARD
        .decode(data)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
    else {
        return refuse("message.data is not valid base64 UTF-8");
    };
    if !message.starts_with("MSH|") {
        return refuse("Decoded payload does not start with MSH|");
    }
    let message_type = message
        .split('\r')
        .next()
        .and_then(|header| header.split('|').nth(8)?.split('^').next())
        .filter(|kind| !kind.is_empty())
        .unwrap_or("HL7");
    let id = uuid::Uuid::new_v4().simple();
    let stored = json!({
        "name": format!(
            "projects/mock/locations/europe-west2/datasets/cdr/hl7V2Stores/wds/messages/{id}"
        ),
        "data": data,
        "messageType": message_type,
        "createTime": SystemClock.now_iso8601(),
    });
    (answer(200, stored), Some(message))
}

/// A JSON answer with its own request id, as the gateway gives every one.
#[must_use]
pub fn answer(status: u16, body: Value) -> MockResponse {
    MockResponse {
        status,
        body: Some(body),
        headers: vec![(
            "x-request-id".into(),
            format!("mock-cdr-{}", uuid::Uuid::new_v4().simple()),
        )],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ER7: &str = "MSH|^~\\&|WDS|WDS|CDR|CDR|20261224||ADT^A28|1|P|2.5\rPID|1\r";

    fn wrapped(data: &str) -> String {
        json!({ "message": { "data": data } }).to_string()
    }

    #[test]
    fn a_token_is_given_for_an_assertion_that_looks_like_a_jwt() {
        // spec/11-mock-receivers.md §3.11.
        let ask = |assertion: &str| {
            token(&format!(
                "grant_type=client_credentials&{ASSERTION_TYPE}&client_assertion={assertion}"
            ))
        };
        let given = ask("a.b.c");
        assert_eq!(given.status, 200);
        assert_eq!(given.body.unwrap()["expires_in"], "3599");
        assert_eq!(ask("a.b").status, 401);
        assert_eq!(ask("a..c").status, 401);
        assert_eq!(token("grant_type=password").status, 400);
    }

    #[test]
    fn a_message_is_stored_and_given_back_decoded() {
        let (answer, message) = store(&wrapped(&STANDARD.encode(ER7)), true);
        assert_eq!(answer.status, 200);
        assert_eq!(message.as_deref(), Some(ER7));
        let body = answer.body.unwrap();
        assert_eq!(body["messageType"], "ADT");
        assert!(body["name"].as_str().unwrap().starts_with("projects/mock/"));
    }

    #[test]
    fn what_is_not_a_message_or_not_authorised_is_refused() {
        let good = wrapped(&STANDARD.encode(ER7));
        assert_eq!(store(&good, false).0.status, 401);
        for body in [
            "not json",
            "[1]",
            r#"{"message":"text"}"#,
            r#"{"message":null}"#,
            &wrapped("***"),
            &wrapped(&STANDARD.encode("PID|1")),
        ] {
            let (answer, message) = store(body, true);
            assert_eq!(answer.status, 400, "{body}");
            assert!(message.is_none());
        }
    }
}

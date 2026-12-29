//! Building the acknowledgement this mock sends back.
//!
//! The server and the mock echo the same header fields (`spec/07` `§4.4`).
//! The mock always writes `P` for the entire processing id (`spec/11` `§2.4`)
//! and frames even a last-resort NACK (`§2.5`).

use hl7_2::Message;
use hl7_2_mllp::{AckCode, encode};

/// The last-resort reply, for a message that cannot be read as HL7 at all.
///
/// Byte-for-byte the Python's fallback before framing,
/// and normative: `spec/11-mock-receivers.md` §2.5 gives these exact
/// characters. Public so a test asserts against the constant rather than
/// against a second copy of the string that could drift from it.
pub const FALLBACK: &str =
    "MSH|^~\\&|||||||NACK||P|2.5|||AL\rMSA|AE|UNKNOWN|Error processing message\r";

/// Build the framed reply to a received payload (`§2.3`–`§2.5`).
///
/// Never fails: a payload that cannot be parsed gets [`FALLBACK`], because
/// a mock that answers nothing looks like a hung endpoint rather than a
/// rejection, and that is the harder failure to diagnose.
#[must_use]
pub fn reply(payload: &[u8], code: AckCode, timestamp: &str) -> Vec<u8> {
    reply_to(parse(payload).as_ref(), code, timestamp)
}

/// Use the Hub parser for the queue id and the echoed fields (`§2.2`, `§2.4`).
pub(crate) fn parse(payload: &[u8]) -> Option<Message> {
    ihb_validation::parse(std::str::from_utf8(payload).ok()?).ok()
}

/// Frame the reply to the message we read for forwarding (`§2.3`–`§2.5`).
pub(crate) fn reply_to(message: Option<&Message>, code: AckCode, timestamp: &str) -> Vec<u8> {
    let Some(message) = message else {
        tracing::warn!("unreadable HL7 message; sending the fallback acknowledgement");
        return encode(FALLBACK.as_bytes());
    };
    let reply = ihb_validation::echo::acknowledgement(message, timestamp, code.as_str(), "P");
    encode(reply.as_bytes())
}

/// The negative acknowledgement this payload asks for, if any.
///
/// The mock's contract with its callers (`spec/11-mock-receivers.md` §1.1):
/// a message whose text contains `reject`, in any case, comes back `AR` (a
/// sender must dead-letter it); one containing `fail` comes back `AE` (a
/// sender must retry it). `reject` wins when both appear, as upstream does.
/// That is how a test drives either unhappy path without needing a
/// malformed message.
#[must_use]
pub fn requested_nack(payload: &[u8]) -> Option<AckCode> {
    // Not text: it cannot be a message this mock accepts, so it is
    // rejected rather than forwarded.
    let Ok(text) = std::str::from_utf8(payload) else {
        return Some(AckCode::Error);
    };
    let text = text.to_ascii_lowercase();

    if text.contains("reject") {
        Some(AckCode::Reject)
    } else if text.contains("fail") {
        Some(AckCode::Error)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MESSAGE: &str = "MSH|^~\\&|SENDAPP|SENDFAC|RECVAPP|RECVFAC|20250101120000||ADT^A01|MSG00001|T|2.5\rEVN|A01|20250101120000\r";

    fn text(frame: &[u8]) -> String {
        String::from_utf8(frame[1..frame.len() - 2].to_vec()).unwrap()
    }

    #[test]
    fn acknowledges_with_the_fields_the_python_mock_sent() {
        let frame = reply(MESSAGE.as_bytes(), AckCode::Accept, "20250102030405");
        let reply_text = text(&frame);
        let segments: Vec<&str> = reply_text.split('\r').collect();
        let msh: Vec<&str> = segments[0].split('|').collect();

        // Sender and receiver swap.
        assert_eq!(msh[2], "RECVAPP");
        assert_eq!(msh[3], "RECVFAC");
        assert_eq!(msh[4], "SENDAPP");
        assert_eq!(msh[5], "SENDFAC");
        assert_eq!(msh[6], "20250102030405");
        assert_eq!(msh[8], "ACK^A01^ACK");
        assert_eq!(msh[9], "MSG00001");
        // Always production, even though the message said T.
        assert_eq!(msh[10], "P");
        assert_eq!(msh[11], "2.5");
        assert_eq!(segments[1], "MSA|AA|MSG00001");
    }

    #[test]
    fn every_release_echoes_the_header_on_positive_and_negative_replies() {
        // spec/11-mock-receivers.md §2.4 and §4.1, spec/07 §4.4.
        for version in ["2.3.1", "2.4", "2.5", "2.5.1"] {
            let inbound = format!(
                "MSH|^~\\&|SEND^1.2^ISO|S|RECV|R|20250101||ADT^A01|A\\F\\B|T^D|{version}\r"
            );
            for (code, expected) in [
                (AckCode::Accept, "AA"),
                (AckCode::Error, "AE"),
                (AckCode::Reject, "AR"),
            ] {
                let frame = reply(inbound.as_bytes(), code, "20250102030405");
                assert_eq!(
                    text(&frame),
                    format!(
                        "MSH|^~\\&|RECV|R|SEND^1.2^ISO|S|20250102030405||ACK^A01^ACK|A\\F\\B|P|{version}\rMSA|{expected}|A\\F\\B"
                    )
                );
            }
        }
    }

    #[test]
    fn a_mock_reply_translates_the_senders_delimiters() {
        // spec/11 §2.4 and spec/07 §4.4. Literal | and & stay data.
        let inbound = b"MSH#*!?@#APP&1*1.2*ISO#FAC#R#RF#20250101##ADT*A31*ADT_A05#A|B#T#2.5";
        let frame = reply(inbound, AckCode::Accept, "20250102030405");
        assert_eq!(
            text(&frame),
            "MSH|^~\\&|R|RF|APP\\T\\1^1.2^ISO|FAC|20250102030405||ACK^A31^ACK|A\\F\\B|P|2.5\rMSA|AA|A\\F\\B"
        );
    }

    #[test]
    fn a_rejection_differs_only_in_the_code() {
        let frame = reply(MESSAGE.as_bytes(), AckCode::Error, "20250102030405");
        assert!(text(&frame).contains("MSA|AE|MSG00001"));
    }

    #[test]
    fn every_reply_is_framed() {
        for payload in [MESSAGE.as_bytes(), b"not a message at all", &[0xff, 0xfe]] {
            let frame = reply(payload, AckCode::Accept, "20250102030405");
            assert_eq!(frame.first(), Some(&hl7_2_mllp::START_BLOCK));
            assert_eq!(
                &frame[frame.len() - 2..],
                [hl7_2_mllp::END_BLOCK, hl7_2_mllp::CARRIAGE_RETURN]
            );
        }
    }

    #[test]
    fn an_unreadable_payload_gets_the_fallback() {
        let frame = reply(b"not a message at all", AckCode::Error, "20250102030405");
        assert!(text(&frame).contains("MSA|AE|UNKNOWN|Error processing message"));
    }

    #[test]
    fn fail_anywhere_in_the_text_asks_for_an_ae() {
        assert_eq!(
            requested_nack(b"MSH|^~\\&|...|please FAIL this"),
            Some(AckCode::Error)
        );
        assert_eq!(requested_nack(b"...Failure..."), Some(AckCode::Error));
        assert_eq!(requested_nack(MESSAGE.as_bytes()), None);
        // Bytes that are not text cannot be accepted.
        assert_eq!(requested_nack(&[0xff, 0xfe]), Some(AckCode::Error));
    }

    #[test]
    fn reject_anywhere_in_the_text_asks_for_an_ar_and_beats_fail() {
        // spec/11-mock-receivers.md §1.1.
        assert_eq!(requested_nack(b"...REJECT me"), Some(AckCode::Reject));
        assert_eq!(requested_nack(b"fail and reject"), Some(AckCode::Reject));
    }

    #[test]
    fn a_reject_differs_only_in_the_code() {
        let frame = reply(MESSAGE.as_bytes(), AckCode::Reject, "20250102030405");
        assert!(text(&frame).contains("MSA|AR|MSG00001"));
    }
}

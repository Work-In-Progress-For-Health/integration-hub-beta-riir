//! Header values on their way back out, in an acknowledgement.
//!
//! Implements `spec/07-hl7-server.md` §4.4.
//!
//! `ihb_fields::read` decodes what it reads, which is right for a comparison
//! and wrong for a copy: a control id sent as `A\F\B` comes back as `A|B`,
//! which is two fields. These return the ER7 text instead, for an
//! acknowledgement whose own `MSH-2` is `^~\&`.

use hl7_2::Message;
use hl7_2::er7::escape::{escape, unescape};
use hl7_2::er7::{Component, Separators};

/// The two segments of an MLLP reply with the original addressing reversed
/// (`spec/07-hl7-server.md` `§4` and `§4.4`, `spec/11-mock-receivers.md` `§2.4`).
///
/// `processing_id` is already ER7-encoded. The server echoes the inbound
/// field or supplies `P` when absent. The mock always supplies `P`.
#[must_use]
pub fn acknowledgement(
    inbound: &Message,
    timestamp: &str,
    code: &str,
    processing_id: &str,
) -> String {
    let control_id = field(inbound, 10);
    let header = [
        "MSH",
        "^~\\&",
        &field(inbound, 5),
        &field(inbound, 6),
        &field(inbound, 3),
        &field(inbound, 4),
        timestamp,
        "", // MSH-8, security, unused.
        &format!("ACK^{}^ACK", component(inbound, 9, 2)),
        &control_id,
        processing_id,
        &field(inbound, 12),
    ]
    .join("|");
    format!("{header}\rMSA|{code}|{control_id}")
}

/// One field of the `MSH` segment, whole, as ER7. Empty when absent.
///
/// `number` is the HL7 field number, so `MSH-10` is 10.
///
/// # Examples
///
/// ```
/// use ihb_validation::{echo, parse};
///
/// let usual = parse("MSH|^~\\&|APP^1.2^ISO|||||||A\\F\\B|P|2.5")?;
/// assert_eq!(echo::field(&usual, 3), "APP^1.2^ISO");
/// assert_eq!(echo::field(&usual, 10), "A\\F\\B");
///
/// // Other delimiters are translated: the reply declares its own.
/// let other = parse("MSH#*!?@#APP*1.2*ISO#######A|B#P#2.5")?;
/// assert_eq!(echo::field(&other, 3), "APP^1.2^ISO");
/// assert_eq!(echo::field(&other, 10), "A\\F\\B");
/// # Ok::<(), ihb_validation::ValidationError>(())
/// ```
#[must_use]
pub fn field(message: &Message, number: usize) -> String {
    let from = message.separators();
    let Some(field) = message.raw().header().and_then(|msh| msh.field(number)) else {
        return String::new();
    };
    let repetitions: Vec<String> = field
        .repetitions
        .iter()
        .map(|repetition| {
            let components: Vec<String> = repetition
                .components
                .iter()
                .map(|component| render(component, from))
                .collect();
            components.join("^")
        })
        .collect();
    repetitions.join("~")
}

/// One component of a field of the `MSH` segment, as ER7. Empty when absent.
#[must_use]
pub fn component(message: &Message, number: usize, component: usize) -> String {
    message
        .raw()
        .header()
        .and_then(|msh| msh.component(number, component))
        .map_or_default(|found| render(found, message.separators()))
}

/// A component's subcomponents, in the usual delimiters.
fn render(component: &Component, from: &Separators) -> String {
    let usual = Separators::default();
    // Truncation is only structural in `MSH-2`, so it does not count.
    let same = Separators {
        truncation: None,
        ..*from
    } == usual;
    let subcomponents: Vec<String> = component
        .subcomponents
        .iter()
        .map(|subcomponent| {
            if same {
                // Exactly the sender's bytes, whatever they are.
                subcomponent.raw.clone()
            } else {
                escape(&unescape(&subcomponent.raw, from), &usual).into_owned()
            }
        })
        .collect();
    subcomponents.join("&")
}

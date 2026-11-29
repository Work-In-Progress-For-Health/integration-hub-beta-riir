//! Synthetic NHS numbers with the Modulus 11 check.
//!
//! Implements `spec/ultra7-test-message-sender.md` `§4.4`. Generated numbers
//! begin `999`, a range reserved for test use, so one can never be a real
//! patient's.

/// How many random bodies to try before giving up. About one in eleven fails
/// the check, so this is never reached with a working source.
const MAX_ATTEMPTS: u32 = 1000;

/// The Modulus 11 check digit of nine digits, or `None` when the text is not
/// nine ASCII digits or the remainder is 10 (no valid number has that body).
///
/// # Examples
/// ```
/// use ultra7::nhs_number::compute_check_digit;
/// assert_eq!(compute_check_digit("943476591"), Some(9));
/// assert_eq!(compute_check_digit("12345"), None);
/// ```
#[must_use]
pub fn compute_check_digit(first_nine: &str) -> Option<u8> {
    if first_nine.len() != 9 {
        return None;
    }
    let mut total: u32 = 0;
    for (ch, weight) in first_nine.chars().zip((2_u32..=10).rev()) {
        let digit = ch.to_digit(10)?;
        total = total.checked_add(digit.checked_mul(weight)?)?;
    }
    let remainder = 11_u32.checked_sub(total.checked_rem(11)?)?;
    match remainder {
        11 => Some(0),
        10 => None,
        r => u8::try_from(r).ok(),
    }
}

/// Whether `value` is ten digits (spaces and hyphens ignored) whose last
/// digit is the check digit of the first nine.
#[must_use]
pub fn is_valid_nhs_number(value: &str) -> bool {
    if value
        .chars()
        .any(|c| !(c.is_ascii_digit() || c == ' ' || c == '-'))
    {
        return false;
    }
    let digits: String = value.chars().filter(char::is_ascii_digit).collect();
    if digits.len() != 10 {
        return false;
    }
    let (Some(body), Some(last)) = (digits.get(..9), digits.get(9..)) else {
        return false;
    };
    let last = last.chars().next().and_then(|c| c.to_digit(10));
    compute_check_digit(body).map(u32::from) == last
}

/// A valid `999` number, spaced `999 123 4567` when `spaced`.
///
/// `next_digit` yields digits 0 to 9 (anything larger is reduced), so a test
/// can supply a fixed sequence. Returns `None` if no valid number turned up
/// in a thousand tries, which only a constant source can cause.
#[must_use]
pub fn generate_nhs_number(next_digit: &mut dyn FnMut() -> u8, spaced: bool) -> Option<String> {
    for _ in 0..MAX_ATTEMPTS {
        let mut first_nine = String::from("999");
        for _ in 0..6 {
            let digit = next_digit().checked_rem(10)?;
            first_nine.push(char::from_digit(u32::from(digit), 10)?);
        }
        if let Some(check) = compute_check_digit(&first_nine) {
            let digits = format!("{first_nine}{check}");
            return Some(if spaced {
                let (a, rest) = digits.split_at_checked(3)?;
                let (b, c) = rest.split_at_checked(3)?;
                format!("{a} {b} {c}")
            } else {
                digits
            });
        }
    }
    None
}

/// Digits from the operating system's random source, through v4 UUIDs.
///
/// Synthetic test data needs no more than this, and `uuid` is already a
/// dependency of the crate.
pub fn system_digits() -> impl FnMut() -> u8 {
    let mut pool: Vec<u8> = Vec::new();
    move || {
        if pool.is_empty() {
            pool.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
        }
        pool.pop().unwrap_or(0)
    }
}

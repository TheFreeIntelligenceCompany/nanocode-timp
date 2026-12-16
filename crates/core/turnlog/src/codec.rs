use nanocode_durability_core::StoreError;
use nanocode_sys::base64::{STANDARD, STANDARD_NO_PAD};

const BASE64_CHARS: usize = 4;
const BASE85_CHARS: usize = 5;
const BASE85_RADIX: u64 = 85;
const BASE85_ALPHABET: &[u8; BASE85_RADIX as usize] =
    b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ.-:+=^!/*?&<>()[]{}@%$#";
const NOT_BASE85: u8 = u8::MAX;
const BYTE_BITS: usize = 8;
const SEXTET_BITS: usize = 6;
const PAD: char = '=';
const BASE85_DIGITS: [u8; 1 << BYTE_BITS] = {
    let mut digits = [NOT_BASE85; 1 << BYTE_BITS];
    let mut index = 0;
    while index < BASE85_ALPHABET.len() {
        digits[BASE85_ALPHABET[index] as usize] = index as u8;
        index += 1;
    }
    digits
};
const BASE85_TOP_DIGIT: u64 = BASE85_RADIX - 1;
const ALPHABET: &[u8; 1 << SEXTET_BITS] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const NOT_BASE64: u8 = u8::MAX;
const SEXTETS: [u8; 1 << BYTE_BITS] = {
    let mut sextets = [NOT_BASE64; 1 << BYTE_BITS];
    let mut index = 0;
    while index < ALPHABET.len() {
        sextets[ALPHABET[index] as usize] = index as u8;
        index += 1;
    }
    sextets
};

pub(crate) const SEGMENT: char = '~';
pub(crate) const ARCHIVE: char = 'a';
pub(crate) const RECORDS: char = 'r';
pub(crate) const SECTION: char = 'p';
pub(crate) const SNAPSHOT: char = 's';
pub(crate) const PART: char = '+';
pub(crate) const BOUNDARY: char = 'b';
pub(crate) const LINKED: char = 'P';
pub(crate) const STAMPED: char = 'w';

fn failed(step: &str, detail: &str) -> StoreError {
    StoreError::Backend(format!("turn log row failed {step}: {detail}"))
}

fn base85(segment: &str, bytes: &mut Vec<u8>) -> Result<(), StoreError> {
    for group in segment.as_bytes().chunks(BASE85_CHARS) {
        if group.len() == 1 {
            return Err(failed("decoding", "a base85 group holds one character"));
        }
        let mut value: u64 = 0;
        for index in 0..BASE85_CHARS {
            let digit = match group.get(index) {
                Some(&char) => match BASE85_DIGITS[usize::from(char)] {
                    NOT_BASE85 => return Err(failed("decoding", "a character is not base85")),
                    digit => u64::from(digit),
                },
                None => BASE85_TOP_DIGIT,
            };
            value = value * BASE85_RADIX + digit;
        }
        let word = u32::try_from(value)
            .map_err(|_| failed("decoding", "a base85 group overflows four bytes"))?;
        bytes.extend_from_slice(&word.to_be_bytes()[..group.len() - 1]);
    }
    Ok(())
}

fn decoded(text: &str) -> Result<Vec<u8>, StoreError> {
    let mut segments = text.split(SEGMENT);
    let first = segments.next().unwrap_or_default();
    let mut bytes = STANDARD_NO_PAD
        .decode(first)
        .map_err(|error| failed("decoding", &error.to_string()))?;
    for segment in segments {
        base85(segment, &mut bytes)?;
    }
    Ok(bytes)
}

pub(crate) fn padded(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let remainder = bytes.len() % BASE64_CHARS;
    if bytes.is_empty() || remainder == 1 {
        return None;
    }
    let mut last = 0;
    for &byte in bytes {
        last = SEXTETS[usize::from(byte)];
        if last == NOT_BASE64 {
            return None;
        }
    }
    let spare = (remainder * SEXTET_BITS) % BYTE_BITS;
    if last & ((1 << spare) - 1) != 0 {
        return None;
    }
    let mut padded = String::with_capacity(bytes.len() + BASE64_CHARS);
    padded.push_str(text);
    while !padded.len().is_multiple_of(BASE64_CHARS) {
        padded.push(PAD);
    }
    Some(padded)
}

fn binary(body: &str, whole: bool) -> Option<(&str, String)> {
    let tag = body
        .chars()
        .next()
        .filter(|tag| tag.is_ascii() && *tag != STAMPED)?;
    let (tag, text) = body.split_at(tag.len_utf8());
    if text.contains(SEGMENT) {
        return whole
            .then(|| tail(text))
            .flatten()
            .map(|padded| (tag, padded));
    }
    padded(text).map(|padded| (tag, padded))
}

pub(crate) fn binaries(rows: &[(u64, String)]) -> Vec<Option<(&str, String)>> {
    rows.iter()
        .enumerate()
        .map(|(index, (_, body))| {
            let whole = !body.starts_with(PART)
                && rows
                    .get(index + 1)
                    .is_none_or(|(_, next)| !next.starts_with(PART));
            binary(body, whole)
        })
        .collect()
}

pub(crate) fn same_rows(found: &[(u64, String)], rows: &[(u64, String)]) -> bool {
    found.len() == rows.len()
        && found.iter().zip(rows).zip(binaries(rows)).all(
            |(((found_seq, found), (seq, body)), binary)| {
                found_seq == seq
                    && (found == body
                        || binary.is_some_and(|(tag, padded)| {
                            found.strip_prefix(tag) == Some(padded.trim_end_matches('='))
                        }))
            },
        )
}

pub(crate) fn tail(text: &str) -> Option<String> {
    if !text.contains(SEGMENT) {
        return padded(text);
    }
    let bytes = decoded(text).ok().filter(|bytes| !bytes.is_empty())?;
    Some(STANDARD.encode(bytes))
}

pub(crate) fn decoded_bytes(chars: usize) -> usize {
    assert_ne!(
        chars % BASE64_CHARS,
        1,
        "a cut of whole base64 groups and a final partial group"
    );
    chars * SEXTET_BITS / BYTE_BITS
}

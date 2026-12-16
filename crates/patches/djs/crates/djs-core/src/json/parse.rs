//! `JSON.parse` without a reviver.
//!
//! The input is a heap string (Latin-1 or UTF-16, parsed in place) or host UTF-8 bytes.
//! The lexer is monomorphized per encoding (`E`). Heap input is read through a borrow of
//! the arena that is re-taken after every allocation (the arena may reallocate when it
//! grows), so the input is never copied. String values are scanned once to get their length
//! and width, then decoded directly into a freshly allocated flat string.
//!
//! Containers are parsed with an explicit stack: the keys and values of all open
//! containers sit in two Rust vectors, and a container's object or array is created in one
//! allocation when it closes. No Rust recursion, and the depth is limited by
//! [`ParseOptions::max_depth`].
//!
//! Memory: the heap grows by roughly the size of the parsed values (an object costs about
//! 24 + 24 per property bytes plus its strings). Transient Rust memory is 4 bytes per pending
//! key and 8 per pending value of all open containers (at most the number of values in
//! the input), plus the depth stack. The parse is not fuel-metered yet; it runs to
//! completion. Errors leave allocated garbage behind, which the next collection frees.
//!
//! Error messages and positions follow QuickJS' `json_next_token` / `json_parse_value`.

use alloc::string::String;
use alloc::vec::Vec;

use super::{DEFAULT_MAX_DEPTH, ParseError, SyntaxError};
use crate::compiler::IdentAtoms;
use crate::heap::{Atom, Heap, HeapError, atoms, string::MAX_LEN};
use crate::num;
use crate::value::{Obj, Str, Value};

/// Prototypes and limits for [`parse`].
#[derive(Clone, Copy, Debug)]
pub struct ParseOptions {
    /// Prototype of parsed objects (the realm's `%Object.prototype%`).
    pub object_proto: Option<Obj>,
    /// Prototype of parsed arrays (the realm's `%Array.prototype%`).
    pub array_proto: Option<Obj>,
    /// Maximum nesting of arrays and objects; deeper input is a `SyntaxError: stack
    /// overflow`, like QuickJS.
    pub max_depth: u32,
}

impl Default for ParseOptions {
    fn default() -> Self {
        ParseOptions {
            object_proto: None,
            array_proto: None,
            max_depth: DEFAULT_MAX_DEPTH,
        }
    }
}

/// Parses the JSON text in the heap string `input`.
pub fn parse(heap: &mut Heap, input: Str, opts: &ParseOptions) -> Result<Value, ParseError> {
    // Read in place (a slice too, D2542); long strings of a long one-byte text become
    // slices of it.
    let flat = heap.contiguous(input)?;
    let len = heap.str_len(flat);
    let (data, two_byte) = heap.contiguous_data(flat);
    let src = Src::Heap {
        data,
        nbytes: if two_byte { len * 2 } else { len },
    };
    let mut p = Parser::new(heap, src, opts);
    if len >= crate::heap::string::SLICE_PARENT_MIN_LEN {
        p.slices = p.heap.slice_source(flat);
    }
    let r = if two_byte {
        p.run::<UTF16>()
    } else {
        p.run::<LATIN1>()
    };
    p.release();
    r
}

/// Parses JSON text given as UTF-8 bytes (host input), transcoding strings as it goes.
/// Invalid UTF-8 inside a string is a `SyntaxError: Bad UTF-8 sequence`; outside strings
/// any non-ASCII byte is an unexpected character anyway.
pub fn parse_utf8(heap: &mut Heap, input: &[u8], opts: &ParseOptions) -> Result<Value, ParseError> {
    let mut p = Parser::new(heap, Src::Host(input), opts);
    let r = p.run::<UTF8>();
    p.release();
    r
}

// Input encodings, as const generic parameters.
const LATIN1: u8 = 0;
const UTF16: u8 = 1;
const UTF8: u8 = 2;

/// Number of code units (bytes, or UTF-16 units) in `b`.
#[inline(always)]
fn units_len<const E: u8>(b: &[u8]) -> usize {
    if E == UTF16 { b.len() / 2 } else { b.len() }
}

/// The code unit at `i`, or 0 past the end (QuickJS' input is NUL-terminated, and several
/// of its checks rely on that).
#[inline(always)]
fn peek<const E: u8>(b: &[u8], i: usize) -> u32 {
    if E == UTF16 {
        match b.get(2 * i..2 * i + 2) {
            Some(p) => u16::from_le_bytes([p[0], p[1]]) as u32,
            None => 0,
        }
    } else {
        b.get(i).map_or(0, |&c| c as u32)
    }
}

#[inline(always)]
fn is_digit(c: u32) -> bool {
    (b'0' as u32..=b'9' as u32).contains(&c)
}

fn hex(c: u32) -> Option<u32> {
    char::from_u32(c)?.to_digit(16)
}

/// Decodes one UTF-8 sequence at `i` (strict: no overlongs, no surrogates).
fn utf8_char(b: &[u8], i: usize) -> Option<(u32, usize)> {
    let b0 = *b.get(i)? as u32;
    let (len, min, init) = match b0 {
        0xC2..=0xDF => (2, 0x80, b0 & 0x1F),
        0xE0..=0xEF => (3, 0x800, b0 & 0x0F),
        0xF0..=0xF4 => (4, 0x10000, b0 & 0x07),
        _ => return None,
    };
    let mut cp = init;
    for k in 1..len {
        let c = *b.get(i + k)? as u32;
        if c & 0xC0 != 0x80 {
            return None;
        }
        cp = (cp << 6) | (c & 0x3F);
    }
    if cp < min || cp > 0x10FFFF || (0xD800..=0xDFFF).contains(&cp) {
        return None;
    }
    Some((cp, len))
}

/// A lexed string token: code units `start..end` of the input, between the quotes.
#[derive(Clone, Copy, Debug)]
struct StrTok {
    start: usize,
    end: usize,
    /// Length of the decoded string in UTF-16 code units.
    len: u32,
    /// Whether a decoded unit is above 0xFF.
    two_byte: bool,
    /// Whether the token has escapes (or, for UTF-8, multi-byte sequences): then the source
    /// cannot be copied as is.
    escaped: bool,
}

#[derive(Clone, Copy, Debug)]
enum Tok {
    LBrace,
    RBrace,
    LBrack,
    RBrack,
    Colon,
    Comma,
    Str(StrTok),
    Num(f64),
    True,
    False,
    Null,
    /// Any other identifier-like word.
    Word,
    /// Any other single ASCII character (including NUL).
    Other,
    Eof,
}

#[derive(Clone, Copy, Debug)]
struct Token {
    tok: Tok,
    start: usize,
    end: usize,
}

/// Error messages, rendered by [`Msg::text`].
#[derive(Clone, Copy, Debug)]
enum Msg {
    EndOfInput,
    BadControl,
    BadEscape,
    BadUnicode,
    BadUtf8,
    UnexpectedNumber,
    UnterminatedFraction,
    MissingExponent,
    /// From the number lexer: the character after a `-` (`None` at the end of input).
    UnexpectedChar(Option<u32>),
    UnexpectedCharacter,
    ExpectingPropertyName,
    Expecting(u8),
    /// The text of the current token.
    UnexpectedToken,
    DataAtEnd,
    StackOverflow,
}

enum Fail {
    At(Msg, usize, usize),
    Heap(HeapError),
}

impl From<HeapError> for Fail {
    fn from(e: HeapError) -> Fail {
        Fail::Heap(e)
    }
}

fn fail<T>(msg: Msg, pos: usize) -> Result<T, Fail> {
    Err(Fail::At(msg, pos, pos))
}

#[inline(always)]
fn lex<const E: u8>(b: &[u8], pos: &mut usize, dec: &mut Vec<u8>) -> Result<Token, Fail> {
    let n = units_len::<E>(b);
    let mut p = *pos;
    while p < n && matches!(peek::<E>(b, p), 0x20 | 0x09 | 0x0A | 0x0D) {
        p += 1;
    }
    let start = p;
    if p >= n {
        *pos = p;
        return Ok(Token {
            tok: Tok::Eof,
            start,
            end: p,
        });
    }
    let c = peek::<E>(b, p);
    p += 1;
    let tok = match c {
        0x7B => Tok::LBrace,
        0x7D => Tok::RBrace,
        0x5B => Tok::LBrack,
        0x5D => Tok::RBrack,
        0x3A => Tok::Colon,
        0x2C => Tok::Comma,
        0x22 => {
            let (s, end) = scan_string::<E>(b, p, start, dec)?;
            p = end;
            Tok::Str(s)
        }
        0x2D | 0x30..=0x39 => {
            let (v, end) = lex_number::<E>(b, start)?;
            p = end;
            Tok::Num(v)
        }
        _ if c < 0x80 && (c as u8).is_ascii_alphabetic() || c == 0x5F || c == 0x24 => {
            while p < n && {
                let d = peek::<E>(b, p);
                d < 0x80 && ((d as u8).is_ascii_alphanumeric() || d == 0x5F || d == 0x24)
            } {
                p += 1;
            }
            match word(b, E, start, p) {
                Some(w) => w,
                None => Tok::Word,
            }
        }
        _ if c >= 0x80 => return fail(Msg::UnexpectedCharacter, start),
        _ => Tok::Other,
    };
    *pos = p;
    Ok(Token { tok, start, end: p })
}

/// `true`, `false` or `null` for the word `start..end`.
fn word(b: &[u8], e: u8, start: usize, end: usize) -> Option<Tok> {
    let mut buf = [0u8; 5];
    let n = end - start;
    if n > 5 {
        return None;
    }
    for (k, slot) in buf[..n].iter_mut().enumerate() {
        *slot = if e == UTF16 {
            peek::<UTF16>(b, start + k) as u8
        } else {
            b[start + k]
        };
    }
    match &buf[..n] {
        b"true" => Some(Tok::True),
        b"false" => Some(Tok::False),
        b"null" => Some(Tok::Null),
        _ => None,
    }
}

/// Scans a string body starting after the opening quote at `quote`.
#[inline(always)]
fn scan_string<const E: u8>(
    b: &[u8],
    mut p: usize,
    quote: usize,
    dec: &mut Vec<u8>,
) -> Result<(StrTok, usize), Fail> {
    // (Two-byte input is rare: its strings take the one general loop, a smaller module.)
    if E == UTF16 {
        return scan_rest::<E>(b, p, quote, p, 0, false);
    }
    const HIGH: u64 = 0x8080_8080_8080_8080;
    let n = b.len();
    let start = p;
    while p + 8 <= n {
        let w = u64::from_le_bytes(b[p..p + 8].try_into().unwrap());
        let m = super::escape_mask8(w) | if E == UTF8 { w & HIGH } else { 0 };
        if m == 0 {
            p += 8;
            continue;
        }
        p += (m.trailing_zeros() >> 3) as usize;
        break;
    }
    loop {
        if p >= n {
            return fail(Msg::EndOfInput, quote);
        }
        let c = b[p];
        p += 1;
        match c {
            b'"' => break,
            0x00..=0x1F => return fail(Msg::BadControl, p - 1),
            b'\\' => return scan_one(b, p - 1, quote, start, E == UTF8, dec),
            0x80..=0xFF if E == UTF8 => return scan_one(b, p - 1, quote, start, true, dec),
            _ => {}
        }
    }
    let len = (p - 1 - start) as u64;
    if len > MAX_LEN as u64 {
        return Err(Fail::Heap(HeapError::StringTooLong));
    }
    let tok = StrTok {
        start,
        end: p - 1,
        len: len as u32,
        two_byte: false,
        escaped: false,
    };
    Ok((tok, p))
}

/// `scan_string` of two-byte input from `p` on, `start` .. `p` scanned already (`len`
/// units, `two_byte`).
#[inline(never)]
fn scan_rest<const E: u8>(
    b: &[u8],
    mut p: usize,
    quote: usize,
    start: usize,
    mut len: u64,
    mut two_byte: bool,
) -> Result<(StrTok, usize), Fail> {
    let n = units_len::<E>(b);
    let mut escaped = false;
    loop {
        if p >= n {
            return fail(Msg::EndOfInput, quote);
        }
        let c = peek::<E>(b, p);
        p += 1;
        match c {
            0x22 => break,
            0x00..=0x1F => return fail(Msg::BadControl, p - 1),
            0x5C => {
                escaped = true;
                if p >= n {
                    return fail(Msg::EndOfInput, quote);
                }
                let e = peek::<E>(b, p);
                p += 1;
                match e {
                    0x62 | 0x66 | 0x6E | 0x72 | 0x74 | 0x5C | 0x2F | 0x22 => {}
                    0x75 => {
                        let mut u = 0;
                        for _ in 0..4 {
                            let Some(h) = hex(peek::<E>(b, p)) else {
                                return fail(Msg::BadUnicode, p);
                            };
                            u = (u << 4) | h;
                            p += 1;
                        }
                        two_byte |= u > 0xFF;
                    }
                    _ => return fail(Msg::BadEscape, p - 1),
                }
                len += 1;
            }
            _ => {
                two_byte |= c > 0xFF;
                len += 1;
            }
        }
    }
    if len > MAX_LEN as u64 {
        return Err(Fail::Heap(HeapError::StringTooLong));
    }
    let tok = StrTok {
        start,
        end: p - 1,
        len: len as u32,
        two_byte,
        escaped,
    };
    Ok((tok, p))
}

/// `scan_string` of one-byte input (`utf8` tells UTF-8 apart) from the first escape or
/// multi-byte sequence at `p` on, `start` .. `p` plain: scans the rest and decodes it into
/// `dec` in the same pass, plain bytes 8 at a time. `dec[..len]` holds the decoded string
/// unless a unit is above 0xFF (`two_byte`).
#[inline(never)]
fn scan_one(
    b: &[u8],
    mut p: usize,
    quote: usize,
    start: usize,
    utf8: bool,
    dec: &mut Vec<u8>,
) -> Result<(StrTok, usize), Fail> {
    const HIGH: u64 = 0x8080_8080_8080_8080;
    let mut q = p - start;
    if dec.len() < q + 8 {
        dec.resize(2 * q + 8, 0);
    }
    dec[..q].copy_from_slice(&b[start..p]);
    loop {
        if dec.len() < q + 8 {
            dec.resize(2 * q + 8, 0);
        }
        if let Some(w) = b.get(p..p + 8) {
            let w = u64::from_le_bytes(w.try_into().unwrap());
            dec[q..q + 8].copy_from_slice(&w.to_le_bytes());
            let m = super::escape_mask8(w) | if utf8 { w & HIGH } else { 0 };
            if m == 0 {
                p += 8;
                q += 8;
                continue;
            }
            let k = (m.trailing_zeros() / 8) as usize;
            p += k;
            q += k;
        }
        let Some(&c) = b.get(p) else {
            return fail(Msg::EndOfInput, quote);
        };
        p += 1;
        let u = match c {
            b'"' => break,
            b'\\' => {
                let Some(&e) = b.get(p) else {
                    return fail(Msg::EndOfInput, quote);
                };
                p += 1;
                match UNESCAPE[e as usize] {
                    0 => return fail(Msg::BadEscape, p - 1),
                    1 => {
                        let mut u = 0;
                        for _ in 0..4 {
                            let Some(h) = hex(peek::<LATIN1>(b, p)) else {
                                return fail(Msg::BadUnicode, p);
                            };
                            u = (u << 4) | h;
                            p += 1;
                        }
                        if u > 0xFF {
                            return scan_wide(b, p, quote, start, q as u64 + 1, utf8);
                        }
                        u as u8
                    }
                    d => d,
                }
            }
            0x00..=0x1F => return fail(Msg::BadControl, p - 1),
            _ if utf8 && c >= 0x80 => {
                let Some((cp, l)) = utf8_char(b, p - 1) else {
                    return fail(Msg::BadUtf8, p - 1);
                };
                p += l - 1;
                if cp > 0xFF {
                    let len = q as u64 + if cp > 0xFFFF { 2 } else { 1 };
                    return scan_wide(b, p, quote, start, len, utf8);
                }
                cp as u8
            }
            _ => c,
        };
        dec[q] = u;
        q += 1;
    }
    if q > MAX_LEN as usize {
        return Err(Fail::Heap(HeapError::StringTooLong));
    }
    let tok = StrTok {
        start,
        end: p - 1,
        len: q as u32,
        two_byte: false,
        escaped: true,
    };
    Ok((tok, p))
}

const UNESCAPE: [u8; 256] = {
    let mut t = [0u8; 256];
    t[b'b' as usize] = 0x08;
    t[b'f' as usize] = 0x0C;
    t[b'n' as usize] = 0x0A;
    t[b'r' as usize] = 0x0D;
    t[b't' as usize] = 0x09;
    t[b'\\' as usize] = b'\\';
    t[b'/' as usize] = b'/';
    t[b'"' as usize] = b'"';
    t[b'u' as usize] = 1;
    t
};

#[cold]
#[inline(never)]
fn scan_wide(
    b: &[u8],
    mut p: usize,
    quote: usize,
    start: usize,
    mut len: u64,
    utf8: bool,
) -> Result<(StrTok, usize), Fail> {
    let n = b.len();
    loop {
        if p >= n {
            return fail(Msg::EndOfInput, quote);
        }
        let c = b[p];
        p += 1;
        match c {
            b'"' => break,
            0x00..=0x1F => return fail(Msg::BadControl, p - 1),
            b'\\' => {
                if p >= n {
                    return fail(Msg::EndOfInput, quote);
                }
                let e = b[p];
                p += 1;
                match UNESCAPE[e as usize] {
                    0 => return fail(Msg::BadEscape, p - 1),
                    1 => {
                        for _ in 0..4 {
                            if hex(peek::<LATIN1>(b, p)).is_none() {
                                return fail(Msg::BadUnicode, p);
                            }
                            p += 1;
                        }
                    }
                    _ => {}
                }
                len += 1;
            }
            _ if utf8 && c >= 0x80 => {
                let Some((cp, l)) = utf8_char(b, p - 1) else {
                    return fail(Msg::BadUtf8, p - 1);
                };
                p += l - 1;
                len += if cp > 0xFFFF { 2 } else { 1 };
            }
            _ => len += 1,
        }
    }
    if len > MAX_LEN as u64 {
        return Err(Fail::Heap(HeapError::StringTooLong));
    }
    let tok = StrTok {
        start,
        end: p - 1,
        len: len as u32,
        two_byte: true,
        escaped: true,
    };
    Ok((tok, p))
}

/// Calls `f` with every decoded code unit of a (validated) string token.
#[inline(always)]
fn decode_units<const E: u8>(b: &[u8], s: &StrTok, mut f: impl FnMut(u16)) {
    let mut i = s.start;
    while i < s.end {
        let c = peek::<E>(b, i);
        if c == 0x5C {
            let e = peek::<E>(b, i + 1);
            i += 2;
            let u = match e {
                0x62 => 0x08,
                0x66 => 0x0C,
                0x6E => 0x0A,
                0x72 => 0x0D,
                0x74 => 0x09,
                0x75 => {
                    let mut u = 0;
                    for k in 0..4 {
                        u = (u << 4) | hex(peek::<E>(b, i + k)).unwrap_or(0);
                    }
                    i += 4;
                    u
                }
                other => other,
            };
            f(u as u16);
        } else if E == UTF8 && c >= 0x80 {
            let (cp, l) = utf8_char(b, i).unwrap_or((0xFFFD, 1));
            i += l;
            if cp > 0xFFFF {
                let v = cp - 0x10000;
                f(0xD800 | (v >> 10) as u16);
                f(0xDC00 | (v & 0x3FF) as u16);
            } else {
                f(cp as u16);
            }
        } else {
            f(c as u16);
            i += 1;
        }
    }
}

/// Writes the decoded token into the data of a flat string (`dst`, exactly sized).
fn write_string<const E: u8>(b: &[u8], s: &StrTok, dst: &mut [u8], two_byte: bool) {
    if !s.escaped {
        // The source is the content: copy, narrow, or widen it.
        match (E, two_byte) {
            (UTF16, true) => {
                dst.copy_from_slice(&b[2 * s.start..2 * s.end]);
                return;
            }
            (UTF16, false) => {
                for (d, p) in dst
                    .iter_mut()
                    .zip(b[2 * s.start..2 * s.end].as_chunks::<2>().0)
                {
                    *d = p[0];
                }
                return;
            }
            (_, false) => {
                dst.copy_from_slice(&b[s.start..s.end]);
                return;
            }
            _ => {}
        }
    }
    let mut k = 0;
    if two_byte {
        decode_units::<E>(b, s, |u| {
            dst[k..k + 2].copy_from_slice(&u.to_le_bytes());
            k += 2;
        });
    } else {
        decode_units::<E>(b, s, |u| {
            dst[k] = u as u8;
            k += 1;
        });
    }
    debug_assert_eq!(k, dst.len());
}

const POW10: [f64; 16] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15,
];

/// Lexes a number at `start` (a `-` or a digit), as QuickJS' `json_parse_number`.
#[inline]
fn lex_number<const E: u8>(b: &[u8], start: usize) -> Result<(f64, usize), Fail> {
    let mut p = start;
    let neg = peek::<E>(b, p) == 0x2D;
    if neg {
        p += 1;
    }
    let first = peek::<E>(b, p);
    if !is_digit(first) {
        let c = if p < units_len::<E>(b) {
            Some(first)
        } else {
            None
        };
        return fail(Msg::UnexpectedChar(c), p);
    }
    if first == 0x30 && is_digit(peek::<E>(b, p + 1)) {
        return fail(Msg::UnexpectedNumber, p);
    }
    let int_start = p;
    let mut int: u64 = 0;
    loop {
        let c = peek::<E>(b, p);
        if !is_digit(c) {
            break;
        }
        int = int.wrapping_mul(10).wrapping_add((c - 0x30) as u64);
        p += 1;
    }
    let int_digits = p - int_start;
    let mut frac_digits = 0usize;
    let mut has_exp = false;
    if peek::<E>(b, p) == 0x2E {
        p += 1;
        let frac_start = p;
        let d = peek::<E>(b, p);
        if !is_digit(d) {
            return fail(Msg::UnterminatedFraction, p);
        }
        int = int.wrapping_mul(10).wrapping_add((d - 0x30) as u64);
        p += 1;
        loop {
            let c = peek::<E>(b, p);
            if !is_digit(c) {
                break;
            }
            int = int.wrapping_mul(10).wrapping_add((c - 0x30) as u64);
            p += 1;
        }
        frac_digits = p - frac_start;
    }
    if matches!(peek::<E>(b, p), 0x65 | 0x45) {
        p += 1;
        if matches!(peek::<E>(b, p), 0x2B | 0x2D) {
            p += 1;
        }
        if !is_digit(peek::<E>(b, p)) {
            return fail(Msg::MissingExponent, p);
        }
        while is_digit(peek::<E>(b, p)) {
            p += 1;
        }
        has_exp = true;
    }
    if !has_exp && int_digits + frac_digits <= 15 {
        let v = if frac_digits == 0 {
            int as f64
        } else {
            (int as f64) / POW10[frac_digits]
        };
        return Ok((if neg { -v } else { v }, p));
    }
    // The token is ASCII; hand it to the shared decimal parser (correctly rounded, D1041).
    let v = if E == UTF16 {
        let mut text = crate::buf::vec_with_capacity(p - start);
        text.extend((start..p).map(|i| peek::<E>(b, i) as u8));
        num::string_to_number(&text[..])
    } else {
        num::string_to_number(&b[start..p])
    };
    Ok((v, p))
}

/// Code units `start..end` of the input as a Rust string (token text for messages; the
/// lexer only produces ASCII there). Stops at a NUL, like QuickJS' `%.*s`.
fn token_text(b: &[u8], e: u8, start: usize, end: usize) -> String {
    let mut out = String::new();
    for i in start..end {
        let c = if e == UTF16 {
            peek::<UTF16>(b, i)
        } else {
            b[i] as u32
        };
        if c == 0 {
            break;
        }
        out.push(char::from_u32(c).unwrap_or(char::REPLACEMENT_CHARACTER));
    }
    out
}

/// QuickJS' line and column (1-based; lines end at `\n`; columns count code points).
fn line_col(b: &[u8], e: u8, pos: usize) -> (u32, u32) {
    let mut line = 1;
    let mut col = 0;
    let mut prev_high = false;
    for i in 0..pos.min(match e {
        UTF16 => b.len() / 2,
        _ => b.len(),
    }) {
        let c = if e == UTF16 {
            peek::<UTF16>(b, i)
        } else {
            b[i] as u32
        };
        if c == 0x0A {
            line += 1;
            col = 0;
            prev_high = false;
            continue;
        }
        let counts = match e {
            UTF8 => c & 0xC0 != 0x80,
            UTF16 => !(prev_high && (0xDC00..=0xDFFF).contains(&c)),
            _ => true,
        };
        prev_high = e == UTF16 && (0xD800..=0xDBFF).contains(&c) && counts;
        if counts {
            col += 1;
        }
    }
    (line, col + 1)
}

impl Msg {
    fn text(self, b: &[u8], e: u8, start: usize, end: usize) -> String {
        let s = match self {
            Msg::EndOfInput => "Unexpected end of JSON input",
            Msg::BadControl => "Bad control character in string literal",
            Msg::BadEscape => "Bad escaped character",
            Msg::BadUnicode => "Bad Unicode escape",
            Msg::BadUtf8 => "Bad UTF-8 sequence",
            Msg::UnexpectedNumber => "Unexpected number",
            Msg::UnterminatedFraction => "Unterminated fractional number",
            Msg::MissingExponent => "Exponent part is missing a number",
            Msg::UnexpectedCharacter => "unexpected character",
            Msg::ExpectingPropertyName => "expecting property name",
            Msg::DataAtEnd => "unexpected data at the end",
            Msg::StackOverflow => "stack overflow",
            Msg::UnexpectedChar(None) => "Unexpected token '",
            Msg::UnexpectedChar(Some(c)) => {
                let mut s = String::from("Unexpected token '");
                // QuickJS prints the first UTF-8 byte, which decodes to U+FFFD.
                let c = if c < 0x80 {
                    c as u8 as char
                } else {
                    char::REPLACEMENT_CHARACTER
                };
                s.push(c);
                s.push('\'');
                return s;
            }
            Msg::Expecting(c) => {
                let mut s = String::from("expecting '");
                s.push(c as char);
                s.push('\'');
                return s;
            }
            Msg::UnexpectedToken => {
                let mut s = String::from("unexpected token: '");
                s += &token_text(b, e, start, end);
                s.push('\'');
                return s;
            }
        };
        String::from(s)
    }
}

#[derive(Clone, Copy)]
enum Src<'a> {
    /// A flat heap string: the arena offset and byte length of its data.
    Heap { data: u32, nbytes: u32 },
    /// Host UTF-8 bytes.
    Host(&'a [u8]),
}

fn src_bytes<'s>(heap: &'s Heap, src: &Src<'s>) -> &'s [u8] {
    match *src {
        Src::Heap { data, nbytes } => heap.arena().slice(data, nbytes),
        Src::Host(b) => b,
    }
}

/// An open container.
struct Frame {
    is_obj: bool,
    keys: usize,
    raw_keys: usize,
    values: usize,
    spec_shape: u32,
    spec_idx: u32,
    spec_ok: bool,
}

#[derive(Default)]
struct ShapeHint {
    shape: u32,
    raw_keys: Vec<(u32, u32)>,
    atoms: Vec<Atom>,
}

const KEY_CACHE: usize = 64;
const STR_CACHE: usize = 128;
const STR_INTERN_MAX_LEN: u32 = 32;

#[derive(Default)]
pub struct Scratch {
    dec: Vec<u8>,
    key_buf: Vec<u16>,
    keys: Vec<Atom>,
    raw_keys: Vec<(u32, u32)>,
    shapes: Vec<ShapeHint>,
    stack: Vec<Frame>,
    values: Vec<Value>,
}

struct Parser<'a, 'o> {
    heap: &'a mut Heap,
    src: Src<'a>,
    opts: &'o ParseOptions,
    pos: usize,
    dec: Vec<u8>,
    stack: Vec<Frame>,
    keys: Vec<Atom>,
    raw_keys: Vec<(u32, u32)>,
    values: Vec<Value>,
    key_buf: Vec<u16>,
    key_cache: [(u32, u32, Atom); KEY_CACHE],
    str_cache: [(u32, u32, Str); STR_CACHE],
    slices: Option<(u32, u32)>,
    shapes: Vec<ShapeHint>,
}

#[inline]
fn cache_hash(raw: &[u8]) -> usize {
    let n = raw.len();
    let h = match n {
        0 => 0,
        _ => (n as u32)
            .wrapping_mul(31)
            .wrapping_add(raw[0] as u32 * 7)
            .wrapping_add(raw[n - 1] as u32 * 131)
            .wrapping_add(raw[n / 2] as u32 * 1031),
    };
    h as usize ^ (h as usize >> 6)
}

#[inline]
fn cache_slot(raw: &[u8]) -> usize {
    cache_hash(raw) & (KEY_CACHE - 1)
}

#[inline]
fn str_cache_slot(raw: &[u8]) -> usize {
    cache_hash(raw) & (STR_CACHE - 1)
}

impl<'a, 'o> Parser<'a, 'o> {
    fn new(heap: &'a mut Heap, src: Src<'a>, opts: &'o ParseOptions) -> Self {
        let mut s = core::mem::take(&mut heap.json_scratch);
        s.keys.clear();
        s.raw_keys.clear();
        for h in &mut s.shapes {
            h.shape = 0;
            h.raw_keys.clear();
            h.atoms.clear();
        }
        s.stack.clear();
        s.values.clear();
        Parser {
            heap,
            src,
            opts,
            pos: 0,
            dec: s.dec,
            stack: s.stack,
            keys: s.keys,
            raw_keys: s.raw_keys,
            values: s.values,
            key_buf: s.key_buf,
            key_cache: [(0, 0, Atom::NULL); KEY_CACHE],
            str_cache: [(0, 0, Str(0)); STR_CACHE],
            slices: None,
            shapes: s.shapes,
        }
    }

    fn release(self) {
        self.heap.json_scratch = Scratch {
            dec: self.dec,
            key_buf: self.key_buf,
            keys: self.keys,
            raw_keys: self.raw_keys,
            shapes: self.shapes,
            stack: self.stack,
            values: self.values,
        };
    }

    #[inline(always)]
    fn next<const E: u8>(&mut self) -> Result<Token, Fail> {
        let b = src_bytes(self.heap, &self.src);
        lex::<E>(b, &mut self.pos, &mut self.dec)
    }

    fn run<const E: u8>(&mut self) -> Result<Value, ParseError> {
        match self.parse::<E>() {
            Ok(v) => Ok(v),
            Err(Fail::Heap(e)) => Err(ParseError::Heap(e)),
            Err(Fail::At(msg, start, end)) => {
                let b = src_bytes(self.heap, &self.src);
                let (line, column) = line_col(b, E, start);
                Err(ParseError::Syntax(SyntaxError {
                    message: msg.text(b, E, start, end),
                    offset: start as u32,
                    line,
                    column,
                }))
            }
        }
    }

    #[inline(always)]
    fn spec_key_colon<const E: u8>(&mut self, depth: usize) -> Result<Token, Fail> {
        let idx = self.stack[depth].spec_idx as usize;
        let matched = {
            let hint = &self.shapes[depth];
            if idx < hint.raw_keys.len() {
                let (ks, ke) = hint.raw_keys[idx];
                let klen = (ke - ks) as usize;
                let b = src_bytes(self.heap, &self.src);
                let n = b.len();
                let mut p = self.pos;
                while p < n && matches!(b[p], 0x20 | 0x09 | 0x0A | 0x0D) {
                    p += 1;
                }
                if p + klen + 2 <= n
                    && b[p] == b'"'
                    && b[p + 1 + klen] == b'"'
                    && b[p + 1..p + 1 + klen] == b[ks as usize..ke as usize]
                {
                    p += klen + 2;
                    while p < n && matches!(b[p], 0x20 | 0x09 | 0x0A | 0x0D) {
                        p += 1;
                    }
                    if p < n && b[p] == b':' {
                        self.pos = p + 1;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            }
        };
        if matched {
            self.stack[depth].spec_idx = (idx + 1) as u32;
            return self.next::<E>();
        }
        self.stack[depth].spec_ok = false;
        let hint = &self.shapes[depth];
        self.keys.extend_from_slice(&hint.atoms[..idx]);
        self.raw_keys.extend_from_slice(&hint.raw_keys[..idx]);
        let tok = self.next::<E>()?;
        self.key_colon::<E>(tok)
    }

    fn parse<const E: u8>(&mut self) -> Result<Value, Fail> {
        let mut tok = self.next::<E>()?;
        'value: loop {
            let mut v = match tok.tok {
                Tok::LBrace => {
                    let depth = self.stack.len();
                    if depth as u32 >= self.opts.max_depth {
                        return fail(Msg::StackOverflow, tok.start);
                    }
                    if E != UTF16
                        && let Some(hint) = self.shapes.get(depth)
                        && hint.shape != 0
                        && !hint.raw_keys.is_empty()
                    {
                        let empty = {
                            let b = src_bytes(self.heap, &self.src);
                            let n = b.len();
                            let mut p = self.pos;
                            while p < n && matches!(b[p], 0x20 | 0x09 | 0x0A | 0x0D) {
                                p += 1;
                            }
                            if p < n && b[p] == b'}' {
                                self.pos = p + 1;
                                true
                            } else {
                                false
                            }
                        };
                        if empty {
                            tok = self.next::<E>()?;
                            let o = self.heap.new_object(self.opts.object_proto)?;
                            Value::object(o)
                        } else {
                            let spec_shape = self.shapes[depth].shape;
                            self.stack.push(Frame {
                                is_obj: true,
                                keys: self.keys.len(),
                                raw_keys: self.raw_keys.len(),
                                values: self.values.len(),
                                spec_shape,
                                spec_idx: 0,
                                spec_ok: true,
                            });
                            tok = self.spec_key_colon::<E>(depth)?;
                            continue 'value;
                        }
                    } else {
                        tok = self.next::<E>()?;
                        if matches!(tok.tok, Tok::RBrace) {
                            tok = self.next::<E>()?;
                            let o = self.heap.new_object(self.opts.object_proto)?;
                            Value::object(o)
                        } else {
                            self.stack.push(Frame {
                                is_obj: true,
                                keys: self.keys.len(),
                                raw_keys: self.raw_keys.len(),
                                values: self.values.len(),
                                spec_shape: 0,
                                spec_idx: 0,
                                spec_ok: false,
                            });
                            tok = self.key_colon::<E>(tok)?;
                            continue 'value;
                        }
                    }
                }
                Tok::LBrack => {
                    if self.stack.len() as u32 >= self.opts.max_depth {
                        return fail(Msg::StackOverflow, tok.start);
                    }
                    tok = self.next::<E>()?;
                    if matches!(tok.tok, Tok::RBrack) {
                        tok = self.next::<E>()?;
                        let o = self.heap.new_array(self.opts.array_proto, 0)?;
                        Value::object(o)
                    } else {
                        self.stack.push(Frame {
                            is_obj: false,
                            keys: self.keys.len(),
                            raw_keys: self.raw_keys.len(),
                            values: self.values.len(),
                            spec_shape: 0,
                            spec_idx: 0,
                            spec_ok: false,
                        });
                        continue 'value;
                    }
                }
                Tok::Str(s) => {
                    let v = self.string_value::<E>(&s)?;
                    tok = self.next::<E>()?;
                    v
                }
                Tok::Num(n) => {
                    tok = self.next::<E>()?;
                    number_value(n)
                }
                Tok::True | Tok::False | Tok::Null => {
                    let v = match tok.tok {
                        Tok::True => Value::TRUE,
                        Tok::False => Value::FALSE,
                        _ => Value::NULL,
                    };
                    tok = self.next::<E>()?;
                    v
                }
                Tok::Eof => return fail(Msg::EndOfInput, tok.start),
                _ => return Err(Fail::At(Msg::UnexpectedToken, tok.start, tok.end)),
            };
            // Attach `v` to the open container, closing containers as they end.
            loop {
                let Some(frame) = self.stack.last() else {
                    if !matches!(tok.tok, Tok::Eof) {
                        return fail(Msg::DataAtEnd, tok.start);
                    }
                    return Ok(v);
                };
                let depth = self.stack.len() - 1;
                let (is_obj, ks, rks, vs, spec_ok, spec_shape, spec_idx) = (
                    frame.is_obj,
                    frame.keys,
                    frame.raw_keys,
                    frame.values,
                    frame.spec_ok,
                    frame.spec_shape,
                    frame.spec_idx,
                );
                self.values.push(v);
                match (is_obj, tok.tok) {
                    (true, Tok::Comma) => {
                        if spec_ok {
                            tok = self.spec_key_colon::<E>(depth)?;
                        } else {
                            tok = self.next::<E>()?;
                            tok = self.key_colon::<E>(tok)?;
                        }
                        continue 'value;
                    }
                    (false, Tok::Comma) => {
                        tok = self.next::<E>()?;
                        continue 'value;
                    }
                    (true, Tok::RBrace) => {
                        self.stack.pop();
                        if spec_ok && spec_idx as usize == self.shapes[depth].atoms.len() {
                            let o = self.heap.new_object_with_shape(
                                self.opts.object_proto,
                                spec_shape,
                                &self.values[vs..],
                            )?;
                            self.values.truncate(vs);
                            v = Value::object(o);
                        } else {
                            if spec_ok {
                                let hint = &self.shapes[depth];
                                self.keys.extend_from_slice(&hint.atoms[..spec_idx as usize]);
                                self.raw_keys
                                    .extend_from_slice(&hint.raw_keys[..spec_idx as usize]);
                            }
                            v = self.build_obj::<E>(depth, ks, rks, vs)?;
                        }
                        tok = self.next::<E>()?;
                    }
                    (false, Tok::RBrack) => {
                        self.stack.pop();
                        let o = self
                            .heap
                            .new_array_from_values(self.opts.array_proto, &self.values[vs..])?;
                        self.values.truncate(vs);
                        v = Value::object(o);
                        tok = self.next::<E>()?;
                    }
                    (true, _) => return fail(Msg::Expecting(b'}'), tok.start),
                    (false, _) => return fail(Msg::Expecting(b']'), tok.start),
                }
            }
        }
    }

    fn build_obj<const E: u8>(
        &mut self,
        depth: usize,
        ks: usize,
        rks: usize,
        vs: usize,
    ) -> Result<Value, Fail> {
        if self.shapes.len() <= depth {
            self.shapes.resize_with(depth + 1, ShapeHint::default);
        }
        let mut last = self.shapes[depth].shape;
        let o = self.heap.new_object_from_entries_like(
            self.opts.object_proto,
            &self.keys[ks..],
            &self.values[vs..],
            &mut last,
        )?;
        let hint = &mut self.shapes[depth];
        if last != hint.shape {
            hint.shape = last;
            hint.raw_keys.clear();
            hint.atoms.clear();
            if E != UTF16
                && last != 0
                && self.raw_keys[rks..].iter().all(|&(_, e)| e != u32::MAX)
                && self.heap.shape_is(
                    last,
                    &self.keys[ks..],
                    crate::heap::PropFlags::ALL.bits() as u32,
                )
            {
                hint.raw_keys.extend_from_slice(&self.raw_keys[rks..]);
                hint.atoms.extend_from_slice(&self.keys[ks..]);
            }
        }
        self.keys.truncate(ks);
        self.raw_keys.truncate(rks);
        self.values.truncate(vs);
        Ok(Value::object(o))
    }

    /// Expects a property name and a colon; returns the token after the colon.
    #[inline(always)]
    fn key_colon<const E: u8>(&mut self, tok: Token) -> Result<Token, Fail> {
        let Tok::Str(s) = tok.tok else {
            return fail(Msg::ExpectingPropertyName, tok.start);
        };
        let key = self.key_atom::<E>(&s)?;
        self.keys.push(key);
        if E != UTF16 && !s.escaped {
            self.raw_keys.push((s.start as u32, s.end as u32));
        } else {
            self.raw_keys.push((0, u32::MAX));
        }
        let t = self.next::<E>()?;
        if !matches!(t.tok, Tok::Colon) {
            return fail(Msg::Expecting(b':'), t.start);
        }
        self.next::<E>()
    }

    fn key_atom<const E: u8>(&mut self, s: &StrTok) -> Result<Atom, Fail> {
        let w = if E == UTF16 { 2 } else { 1 };
        let slot = {
            let b = src_bytes(self.heap, &self.src);
            if !s.escaped {
                let raw = &b[w * s.start..w * s.end];
                let slot = cache_slot(raw);
                let (a, e, atom) = self.key_cache[slot];
                if !atom.is_null() && b[a as usize..e as usize] == *raw {
                    return Ok(atom);
                }
                Some(slot)
            } else {
                None
            }
        };
        let ascii = {
            let b = src_bytes(self.heap, &self.src);
            (E != UTF16 && slot.is_some() && b[s.start..s.end].is_ascii())
                .then(|| IdentAtoms::hash(&b[s.start..s.end]))
        };
        if let Some(h) = ascii
            && self.heap.ident_atoms_open()
        {
            let b = src_bytes(self.heap, &self.src);
            if let Some(atom) = self.heap.ident_atoms.get(&b[s.start..s.end], h) {
                if let Some(slot) = slot {
                    self.key_cache[slot] = (s.start as u32, s.end as u32, atom);
                }
                return Ok(atom);
            }
        }
        self.key_buf.clear();
        {
            let b = src_bytes(self.heap, &self.src);
            let buf = &mut self.key_buf;
            decode_units::<E>(b, s, |u| buf.push(u));
        }
        let atom = self.heap.atom_utf16(&self.key_buf)?;
        if let Some(h) = ascii
            && self.heap.ident_atoms_open()
        {
            self.heap.ident_atoms.insert_units(h, &self.key_buf, atom);
        }
        if let Some(slot) = slot {
            self.key_cache[slot] = ((w * s.start) as u32, (w * s.end) as u32, atom);
        }
        Ok(atom)
    }

    fn string_value<const E: u8>(&mut self, s: &StrTok) -> Result<Value, Fail> {
        if s.len == 0 {
            return Ok(Value::string(self.heap.atom_string(atoms::EMPTY)?));
        }
        let intern_slot = if E != UTF16 && !s.escaped && !s.two_byte && s.len <= STR_INTERN_MAX_LEN
        {
            let b = src_bytes(self.heap, &self.src);
            let raw = &b[s.start..s.end];
            let slot = str_cache_slot(raw);
            let (a, e, cached) = self.str_cache[slot];
            if cached.0 != 0 && b[a as usize..e as usize] == *raw {
                return Ok(Value::string(cached));
            }
            Some(slot)
        } else {
            None
        };
        if E == LATIN1
            && let Some((parent, base)) = self.slices
            && !s.escaped
            && s.len >= crate::heap::string::SLICE_MIN_LEN
        {
            // (One-byte input, so `start` counts units.)
            let v = self
                .heap
                .alloc_slice(parent, base + s.start as u32, s.len)?;
            return Ok(Value::string(v));
        }
        let dst = self.heap.alloc_str_uninit(s.len, s.two_byte)?;
        let data = Heap::str_data_offset(dst);
        let nbytes = if s.two_byte { s.len * 2 } else { s.len } as usize;
        let src = self.src;
        let (older, newer) = self.heap.arena_mut().split_mut(dst.offset());
        let b = match src {
            Src::Heap { data, nbytes } => &older[data as usize..(data + nbytes) as usize],
            Src::Host(h) => h,
        };
        let at = (data - dst.offset()) as usize;
        if E != UTF16 && s.escaped && !s.two_byte {
            newer[at..at + nbytes].copy_from_slice(&self.dec[..nbytes]);
        } else {
            write_string::<E>(b, s, &mut newer[at..at + nbytes], s.two_byte);
        }
        if let Some(slot) = intern_slot {
            self.str_cache[slot] = (s.start as u32, s.end as u32, dst);
        }
        Ok(Value::string(dst))
    }
}

/// Numbers that are small integers use the int32 form.
#[inline]
fn number_value(n: f64) -> Value {
    let i = n as i32;
    if i as f64 == n && !(i == 0 && n.is_sign_negative()) {
        Value::int(i)
    } else {
        Value::number(n)
    }
}

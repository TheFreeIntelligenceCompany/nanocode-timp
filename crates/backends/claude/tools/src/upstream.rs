use std::sync::{Arc, OnceLock};

use nanocode_types_core::responses::{JsonSchema, StaticSchema, compact_json, compact_json_length};
use serde_json::{Value, json};

pub const TOOL_DEFINITIONS: &str = include_str!("tools/upstream.json");

const LENGTH: usize = compact_json_length(TOOL_DEFINITIONS);
const JSON: [u8; LENGTH] = compact_json::<LENGTH>(TOOL_DEFINITIONS);
static COMPACT: [u8; LENGTH] = JSON;

pub struct Tool {
    pub description: Arc<str>,
    pub name: &'static str,
    schema: StaticSchema,
}

impl Tool {
    #[must_use]
    pub const fn input_schema(&'static self) -> JsonSchema {
        JsonSchema::from_static(&self.schema)
    }
}

#[derive(Clone, Copy)]
struct Span {
    start: usize,
    end: usize,
}

#[derive(Clone, Copy)]
struct Fields {
    name: Span,
    description: Span,
    schema: Span,
}

struct Shape {
    tools: usize,
    decoded_bytes: usize,
}

const ABSENT: Span = Span { start: 0, end: 0 };

const SHAPE: Shape = scan(&JSON, &mut [], &mut []);

const FIELDS: [Fields; SHAPE.tools] = fields();

static DECODED: [u8; SHAPE.decoded_bytes] = decoded();

const fn fields() -> [Fields; SHAPE.tools] {
    let mut fields = [Fields {
        name: ABSENT,
        description: ABSENT,
        schema: ABSENT,
    }; SHAPE.tools];
    let shape = scan(&JSON, &mut fields, &mut []);
    assert!(shape.tools == SHAPE.tools);
    fields
}

const fn decoded() -> [u8; SHAPE.decoded_bytes] {
    let mut decoded = [0; SHAPE.decoded_bytes];
    let shape = scan(&JSON, &mut [], &mut decoded);
    assert!(shape.decoded_bytes == SHAPE.decoded_bytes);
    decoded
}

const fn scan(json: &[u8], fields: &mut [Fields], decoded: &mut [u8]) -> Shape {
    let mut shape = Shape {
        tools: 0,
        decoded_bytes: 0,
    };
    assert!(json[0] == b'[', "the upstream Claude tools are a JSON array");
    let mut index = 1;
    if json[index] == b']' {
        assert!(index + 1 == json.len());
        return shape;
    }
    loop {
        let (entry, after) = entry(json, index, decoded, &mut shape.decoded_bytes);
        if shape.tools < fields.len() {
            fields[shape.tools] = entry;
        }
        shape.tools += 1;
        index = after;
        if json[index] == b',' {
            index += 1;
            continue;
        }
        assert!(json[index] == b']', "the upstream Claude tools separate entries with commas");
        assert!(index + 1 == json.len(), "the upstream Claude tools are one JSON array");
        return shape;
    }
}

const fn entry(json: &[u8], mut index: usize, decoded: &mut [u8], at: &mut usize) -> (Fields, usize) {
    assert!(json[index] == b'{', "an upstream Claude tool is a JSON object");
    index += 1;
    let mut fields = Fields {
        name: ABSENT,
        description: ABSENT,
        schema: ABSENT,
    };
    let mut seen = [false; 3];
    loop {
        assert!(json[index] == b'"', "an upstream Claude tool key is a string");
        let key = Span {
            start: index + 1,
            end: string_end(json, index + 1) - 1,
        };
        index = key.end + 1;
        assert!(json[index] == b':', "an upstream Claude tool key precedes a colon");
        index += 1;
        let start = index;
        if is(json, key, b"name") {
            assert!(!seen[0], "an upstream Claude tool has one name");
            seen[0] = true;
            assert!(json[index] == b'"', "an upstream Claude tool name is a string");
            index = string_end(json, index + 1);
            fields.name = Span {
                start: start + 1,
                end: index - 1,
            };
            assert!(unescaped(json, fields.name), "an upstream Claude tool name has no escapes");
        } else if is(json, key, b"description") {
            assert!(!seen[1], "an upstream Claude tool has one description");
            seen[1] = true;
            assert!(json[index] == b'"', "an upstream Claude tool description is a string");
            let first = *at;
            index = decode(json, index + 1, decoded, at);
            fields.description = Span {
                start: first,
                end: *at,
            };
        } else if is(json, key, b"input_schema") {
            assert!(!seen[2], "an upstream Claude tool has one input schema");
            seen[2] = true;
            index = value_end(json, index);
            fields.schema = Span { start, end: index };
        } else {
            index = value_end(json, index);
        }
        if json[index] == b',' {
            index += 1;
            continue;
        }
        assert!(json[index] == b'}', "an upstream Claude tool separates members with commas");
        assert!(seen[0], "an upstream Claude tool has a name");
        assert!(seen[1], "an upstream Claude tool has a description");
        assert!(seen[2], "an upstream Claude tool has an input schema");
        return (fields, index + 1);
    }
}

const fn is(json: &[u8], span: Span, word: &[u8]) -> bool {
    if span.end - span.start != word.len() {
        return false;
    }
    let mut offset = 0;
    while offset < word.len() {
        if json[span.start + offset] != word[offset] {
            return false;
        }
        offset += 1;
    }
    true
}

const fn unescaped(json: &[u8], span: Span) -> bool {
    let mut index = span.start;
    while index < span.end {
        if json[index] == b'\\' {
            return false;
        }
        index += 1;
    }
    true
}

const fn string_end(json: &[u8], mut index: usize) -> usize {
    loop {
        match json[index] {
            b'"' => return index + 1,
            b'\\' => index += ESCAPE_BYTES,
            _ => index += 1,
        }
    }
}

const fn value_end(json: &[u8], mut index: usize) -> usize {
    match json[index] {
        b'"' => string_end(json, index + 1),
        b'{' | b'[' => {
            let mut depth = 0_usize;
            loop {
                match json[index] {
                    b'"' => {
                        index = string_end(json, index + 1);
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return index + 1;
                        }
                    }
                    _ => {}
                }
                index += 1;
            }
        }
        _ => {
            while !matches!(json[index], b',' | b'}' | b']') {
                index += 1;
            }
            index
        }
    }
}

const fn put(decoded: &mut [u8], at: &mut usize, byte: u8) {
    if *at < decoded.len() {
        decoded[*at] = byte;
    }
    *at += 1;
}

const fn hex(json: &[u8], index: usize) -> u32 {
    let (_, rest) = json.split_at(index);
    let (digits, _) = rest.split_at(HEX_DIGITS);
    let Ok(digits) = core::str::from_utf8(digits) else {
        panic!("a JSON unicode escape has four hex digits")
    };
    let Ok(value) = u32::from_str_radix(digits, HEX_RADIX) else {
        panic!("a JSON unicode escape has four hex digits")
    };
    value
}

const fn put_char(decoded: &mut [u8], at: &mut usize, code: u32) {
    let Some(character) = char::from_u32(code) else {
        panic!("a JSON unicode escape names a scalar value")
    };
    let mut buffer = [0; 4];
    let encoded = character.encode_utf8(&mut buffer).as_bytes();
    let mut offset = 0;
    while offset < encoded.len() {
        put(decoded, at, encoded[offset]);
        offset += 1;
    }
}

const fn decode(json: &[u8], mut index: usize, decoded: &mut [u8], at: &mut usize) -> usize {
    loop {
        match json[index] {
            b'"' => return index + 1,
            b'\\' => {
                let byte = match json[index + 1] {
                    b'"' => b'"',
                    b'\\' => b'\\',
                    b'/' => b'/',
                    b'b' => 0x08,
                    b'f' => 0x0c,
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'u' => {
                        index = unicode(json, index + ESCAPE_BYTES, decoded, at);
                        continue;
                    }
                    _ => panic!("an upstream Claude tool string has a JSON escape"),
                };
                put(decoded, at, byte);
                index += ESCAPE_BYTES;
            }
            byte => {
                put(decoded, at, byte);
                index += 1;
            }
        }
    }
}

const HEX_DIGITS: usize = 4;
const HEX_RADIX: u32 = 16;
const ESCAPE_BYTES: usize = 2;
const SURROGATE_HIGH: u32 = 0xD800;
const SURROGATE_LOW: u32 = 0xDC00;
const SURROGATE_END: u32 = 0xE000;
const SURROGATE_BITS: u32 = 10;
const SUPPLEMENTARY: u32 = 0x1_0000;

const fn unicode(json: &[u8], index: usize, decoded: &mut [u8], at: &mut usize) -> usize {
    let code = hex(json, index);
    if code < SURROGATE_HIGH || code >= SURROGATE_END {
        put_char(decoded, at, code);
        return index + HEX_DIGITS;
    }
    assert!(code < SURROGATE_LOW, "a JSON surrogate pair starts high");
    let escape = index + HEX_DIGITS;
    assert!(json[escape] == b'\\', "a JSON high surrogate precedes a low one");
    assert!(json[escape + 1] == b'u', "a JSON high surrogate precedes a low one");
    let low = hex(json, escape + ESCAPE_BYTES);
    assert!(low >= SURROGATE_LOW, "a JSON surrogate pair ends low");
    assert!(low < SURROGATE_END, "a JSON surrogate pair ends low");
    let high = (code - SURROGATE_HIGH) << SURROGATE_BITS;
    put_char(decoded, at, SUPPLEMENTARY + high + (low - SURROGATE_LOW));
    escape + ESCAPE_BYTES + HEX_DIGITS
}

fn text(bytes: &'static [u8], span: Span) -> &'static str {
    let bytes = bytes
        .get(span.start..span.end)
        .expect("an upstream Claude tool field lies inside its JSON");
    core::str::from_utf8(bytes).expect("an upstream Claude tool field is UTF-8")
}

pub fn tools() -> &'static [Tool] {
    static TOOLS: OnceLock<Vec<Tool>> = OnceLock::new();
    TOOLS.get_or_init(|| {
        FIELDS
            .iter()
            .map(|fields| Tool {
                description: text(&DECODED, fields.description).into(),
                name: text(&COMPACT, fields.name),
                schema: StaticSchema::new(text(&COMPACT, fields.schema).as_bytes()),
            })
            .collect()
    })
}

pub fn tool(name: &str) -> &'static Tool {
    tools()
        .iter()
        .find(|tool| tool.name == name)
        .expect("verified upstream Claude tool name")
}

pub fn tool_value(name: &str) -> Value {
    let tool = tool(name);
    json!({"name": tool.name, "description": &*tool.description, "input_schema": tool.input_schema().as_value()})
}


use serde_json::{Map, Value};

use crate::cell::CellTools;
use crate::schema::{AdditionalProps, CompiledSchema};

pub(crate) fn precheck_source(source: &str, tools: &CellTools) -> Result<(), String> {
    let bytes = source.as_bytes();
    if !contains_tools_dot(bytes) {
        return Ok(());
    }
    if tools_is_shadowed(bytes) {
        return Ok(());
    }

    let mut p = Scanner::new(bytes);
    let mut brace_depth: u32 = 0;
    let mut try_braces: Vec<u32> = Vec::new();
    let mut prev_was_dot = false;
    let mut prev_ident_try = false;

    while let Some(b) = p.peek() {
        match b {
            b' ' | b'\t' | b'\r' | b'\n' => {
                p.advance();
            }
            b'/' if p.peek_at(1) == Some(b'/') => {
                p.skip_line_comment();
            }
            b'/' if p.peek_at(1) == Some(b'*') => {
                p.skip_block_comment();
            }
            b'\'' | b'"' => {
                p.skip_quoted(b);
                prev_was_dot = false;
                prev_ident_try = false;
            }
            b'`' => {
                p.skip_template();
                prev_was_dot = false;
                prev_ident_try = false;
            }
            b'{' => {
                p.advance();
                brace_depth += 1;
                if prev_ident_try {
                    try_braces.push(brace_depth);
                    prev_ident_try = false;
                }
                prev_was_dot = false;
            }
            b'}' => {
                p.advance();
                if try_braces.last().copied() == Some(brace_depth) {
                    try_braces.pop();
                }
                brace_depth = brace_depth.saturating_sub(1);
                prev_was_dot = false;
                prev_ident_try = false;
            }
            b'.' => {
                p.advance();
                prev_was_dot = true;
                prev_ident_try = false;
            }
            c if is_ident_start(c) => {
                let start = p.pos;
                let ident = p.scan_ident();
                if ident == "try" && !prev_was_dot {
                    prev_ident_try = true;
                    prev_was_dot = false;
                    continue;
                }
                prev_ident_try = false;
                if ident == "tools" && !prev_was_dot && try_braces.is_empty() {
                    let save = p.pos;
                    p.skip_ws_and_comments();
                    if p.peek() == Some(b'.') {
                        p.advance();
                        p.skip_ws_and_comments();
                        if p.peek().is_some_and(is_ident_start) {
                            let method = p.scan_ident();
                            p.skip_ws_and_comments();
                            if p.peek() == Some(b'(')
                                && let Some((schema, is_function)) = tools.schema_for(method)
                            {
                                let line = count_lines(&bytes[..start]);
                                p.advance();
                                if let Some(arg) = p.parse_call_first_arg() {
                                    validate_partial_root(schema, &arg, is_function, method, line)?;
                                }
                                prev_was_dot = false;
                                continue;
                            }
                        }
                    }
                    p.pos = save;
                }
                prev_was_dot = false;
            }
            _ => {
                p.advance();
                prev_was_dot = false;
                prev_ident_try = false;
            }
        }
    }

    Ok(())
}

#[inline]
fn contains_tools_dot(bytes: &[u8]) -> bool {
    if bytes.len() < 6 {
        return false;
    }
    let mut i = 0;
    let end = bytes.len() - 5;
    while i < end {
        if bytes[i] == b't' && &bytes[i..i + 6] == b"tools." {
            return true;
        }
        i += 1;
    }
    false
}

fn tools_is_shadowed(bytes: &[u8]) -> bool {
    let Ok(s) = std::str::from_utf8(bytes) else {
        return true;
    };
    s.contains("const tools") || s.contains("let tools") || s.contains("var tools")
}

#[inline]
fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

#[inline]
fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn count_lines(prefix: &[u8]) -> usize {
    prefix.iter().filter(|&&b| b == b'\n').count() + 1
}

enum PartialArg {
    Empty,
    Value(Value),
    PartialObject {
        fields: Vec<(String, Option<Value>)>,
        has_spread: bool,
    },
    Dynamic,
}

fn validate_partial_root(
    schema: &CompiledSchema,
    arg: &PartialArg,
    is_function: bool,
    method: &str,
    line: usize,
) -> Result<(), String> {
    match arg {
        PartialArg::Dynamic => Ok(()),
        PartialArg::Empty => {
            let v = if is_function {
                Value::Object(Map::new())
            } else {
                Value::Null
            };
            schema
                .validate_root(&v)
                .map_err(|e| format!("Invalid arguments for tools.{method}() at line {line}: {e}"))
        }
        PartialArg::Value(v) => schema
            .validate_root(v)
            .map_err(|e| format!("Invalid arguments for tools.{method}(...) at line {line}: {e}")),
        PartialArg::PartialObject { fields, has_spread } => {
            let dummy = Value::Object(Map::new());
            if !schema.types.matches_value(&dummy) {
                return Err(format!(
                    "Invalid arguments for tools.{method}(...) at line {line}: object literal passed where non-object is expected"
                ));
            }
            if !*has_spread {
                for req in schema.required.iter() {
                    if !fields.iter().any(|(k, _)| k.as_str() == req.as_ref()) {
                        return Err(format!(
                            "Invalid arguments for tools.{method}(...) at line {line}: missing required property '{req}'"
                        ));
                    }
                }
            }
            for (k, maybe_val) in fields {
                if let Some(prop_schema) = schema.lookup_property(k) {
                    if let Some(v) = maybe_val {
                        prop_schema.validate_root(v).map_err(|e| {
                            format!(
                                "Invalid arguments for tools.{method}(...) at line {line}: {k}: {e}"
                            )
                        })?;
                    }
                } else if !schema.declares_hand && k == "hand" {
                    if let Some(v) = maybe_val
                        && !v.is_string()
                    {
                        return Err(format!(
                            "Invalid arguments for tools.{method}(...) at line {line}: hand: expected string for hand routing"
                        ));
                    }
                } else {
                    match &schema.additional {
                        AdditionalProps::Allow | AdditionalProps::Implicit => {}
                        AdditionalProps::Deny => {
                            return Err(format!(
                                "Invalid arguments for tools.{method}(...) at line {line}: unknown property '{k}'"
                            ));
                        }
                        AdditionalProps::Schema(add_schema) => {
                            if let Some(v) = maybe_val {
                                add_schema.validate_root(v).map_err(|e| {
                                    format!(
                                        "Invalid arguments for tools.{method}(...) at line {line}: {k}: {e}"
                                    )
                                })?;
                            }
                        }
                    }
                }
            }
            Ok(())
        }
    }
}

struct Scanner<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Scanner<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    #[inline]
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    #[inline]
    fn peek_at(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.pos + offset).copied()
    }

    #[inline]
    fn advance(&mut self) {
        if self.pos < self.bytes.len() {
            self.pos += 1;
        }
    }

    fn skip_line_comment(&mut self) {
        while let Some(b) = self.peek() {
            self.advance();
            if b == b'\n' {
                break;
            }
        }
    }

    fn skip_block_comment(&mut self) {
        self.pos += 2;
        while self.pos + 1 < self.bytes.len() {
            if self.bytes[self.pos] == b'*' && self.bytes[self.pos + 1] == b'/' {
                self.pos += 2;
                return;
            }
            self.pos += 1;
        }
        self.pos = self.bytes.len();
    }

    fn skip_ws_and_comments(&mut self) {
        while let Some(b) = self.peek() {
            match b {
                b' ' | b'\t' | b'\r' | b'\n' => self.advance(),
                b'/' if self.peek_at(1) == Some(b'/') => self.skip_line_comment(),
                b'/' if self.peek_at(1) == Some(b'*') => self.skip_block_comment(),
                _ => break,
            }
        }
    }

    fn skip_quoted(&mut self, quote: u8) {
        self.advance();
        while let Some(b) = self.peek() {
            self.advance();
            if b == b'\\' {
                self.advance();
            } else if b == quote {
                break;
            }
        }
    }

    fn skip_template(&mut self) {
        self.advance();
        while let Some(b) = self.peek() {
            self.advance();
            if b == b'\\' {
                self.advance();
            } else if b == b'`' {
                break;
            } else if b == b'$' && self.peek() == Some(b'{') {
                self.advance();
                let mut depth = 1u32;
                while let Some(c) = self.peek() {
                    match c {
                        b'\'' | b'"' => self.skip_quoted(c),
                        b'`' => self.skip_template(),
                        b'{' => {
                            depth += 1;
                            self.advance();
                        }
                        b'}' => {
                            depth -= 1;
                            self.advance();
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => self.advance(),
                    }
                }
            }
        }
    }

    fn scan_ident(&mut self) -> &'a str {
        let start = self.pos;
        while self.peek().is_some_and(is_ident_continue) {
            self.advance();
        }
        std::str::from_utf8(&self.bytes[start..self.pos]).unwrap_or("")
    }

    fn parse_call_first_arg(&mut self) -> Option<PartialArg> {
        self.skip_ws_and_comments();
        if self.peek() == Some(b')') {
            self.advance();
            return Some(PartialArg::Empty);
        }
        if self.peek() == Some(b'{') {
            let obj = self.parse_partial_object()?;
            self.skip_ws_and_comments();
            if matches!(self.peek(), Some(b')' | b',')) {
                return Some(obj);
            }
            return Some(PartialArg::Dynamic);
        }
        if let Some(val) = self.parse_literal_value(0) {
            self.skip_ws_and_comments();
            if matches!(self.peek(), Some(b')' | b',')) {
                return Some(PartialArg::Value(val));
            }
        }
        Some(PartialArg::Dynamic)
    }

    fn parse_partial_object(&mut self) -> Option<PartialArg> {
        self.advance();
        let mut fields: Vec<(String, Option<Value>)> = Vec::new();
        let mut has_spread = false;
        let mut all_static = true;

        loop {
            self.skip_ws_and_comments();
            match self.peek()? {
                b'}' => {
                    self.advance();
                    break;
                }
                b'.' if self.peek_at(1) == Some(b'.') && self.peek_at(2) == Some(b'.') => {
                    has_spread = true;
                    all_static = false;
                    self.pos += 3;
                    self.skip_expr_until_comma_or_brace();
                    if self.peek() == Some(b',') {
                        self.advance();
                    }
                }
                b'[' => {
                    has_spread = true;
                    all_static = false;
                    self.skip_expr_until_comma_or_brace();
                    if self.peek() == Some(b',') {
                        self.advance();
                    }
                }
                _ => {
                    let key = self.parse_object_key()?;
                    self.skip_ws_and_comments();
                    match self.peek()? {
                        b':' => {
                            self.advance();
                            self.skip_ws_and_comments();
                            let save = self.pos;
                            let val = if let Some(v) = self.parse_literal_value(0) {
                                self.skip_ws_and_comments();
                                if matches!(self.peek(), Some(b',' | b'}')) {
                                    Some(v)
                                } else {
                                    self.pos = save;
                                    self.skip_expr_until_comma_or_brace();
                                    all_static = false;
                                    None
                                }
                            } else {
                                self.pos = save;
                                self.skip_expr_until_comma_or_brace();
                                all_static = false;
                                None
                            };
                            fields.push((key, val));
                        }
                        b',' | b'}' => {
                            all_static = false;
                            fields.push((key, None));
                        }
                        _ => {
                            has_spread = true;
                            all_static = false;
                            self.skip_expr_until_comma_or_brace();
                        }
                    }
                    self.skip_ws_and_comments();
                    if self.peek() == Some(b',') {
                        self.advance();
                    }
                }
            }
        }

        if all_static && !has_spread {
            let mut map = Map::with_capacity(fields.len());
            for (k, v) in fields {
                if let Some(val) = v {
                    map.insert(k, val);
                }
            }
            Some(PartialArg::Value(Value::Object(map)))
        } else {
            Some(PartialArg::PartialObject { fields, has_spread })
        }
    }

    fn parse_object_key(&mut self) -> Option<String> {
        match self.peek()? {
            b'"' | b'\'' => self.parse_string_literal(),
            c if is_ident_start(c) => Some(self.scan_ident().to_owned()),
            _ => None,
        }
    }

    fn parse_literal_value(&mut self, depth: usize) -> Option<Value> {
        if depth > 16 {
            return None;
        }
        self.skip_ws_and_comments();
        match self.peek()? {
            b'"' | b'\'' => self.parse_string_literal().map(Value::String),
            b'{' => {
                self.advance();
                let mut map = Map::new();
                loop {
                    self.skip_ws_and_comments();
                    if self.peek() == Some(b'}') {
                        self.advance();
                        return Some(Value::Object(map));
                    }
                    let key = self.parse_object_key()?;
                    self.skip_ws_and_comments();
                    if self.peek() != Some(b':') {
                        return None;
                    }
                    self.advance();
                    let val = self.parse_literal_value(depth + 1)?;
                    map.insert(key, val);
                    self.skip_ws_and_comments();
                    match self.peek()? {
                        b',' => self.advance(),
                        b'}' => {
                            self.advance();
                            return Some(Value::Object(map));
                        }
                        _ => return None,
                    }
                }
            }
            b'[' => {
                self.advance();
                let mut arr = Vec::new();
                loop {
                    self.skip_ws_and_comments();
                    if self.peek() == Some(b']') {
                        self.advance();
                        return Some(Value::Array(arr));
                    }
                    let val = self.parse_literal_value(depth + 1)?;
                    arr.push(val);
                    self.skip_ws_and_comments();
                    match self.peek()? {
                        b',' => self.advance(),
                        b']' => {
                            self.advance();
                            return Some(Value::Array(arr));
                        }
                        _ => return None,
                    }
                }
            }
            b'-' | b'0'..=b'9' => {
                let start = self.pos;
                if self.peek() == Some(b'-') {
                    self.advance();
                }
                while self.peek().is_some_and(|b| {
                    b.is_ascii_digit()
                        || b == b'.'
                        || b == b'e'
                        || b == b'E'
                        || b == b'+'
                        || b == b'-'
                }) {
                    self.advance();
                }
                let raw = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
                serde_json::from_str::<Value>(raw).ok()
            }
            c if is_ident_start(c) => {
                let ident = self.scan_ident();
                match ident {
                    "true" => Some(Value::Bool(true)),
                    "false" => Some(Value::Bool(false)),
                    "null" => Some(Value::Null),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn parse_string_literal(&mut self) -> Option<String> {
        let quote = self.peek()?;
        self.advance();
        let mut out = String::new();
        while let Some(b) = self.peek() {
            self.advance();
            if b == quote {
                return Some(out);
            }
            if b == b'\\' {
                let esc = self.peek()?;
                self.advance();
                match esc {
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'\\' => out.push('\\'),
                    b'"' => out.push('"'),
                    b'\'' => out.push('\''),
                    _ => return None,
                }
            } else if b.is_ascii() {
                out.push(b as char);
            } else {
                return None;
            }
        }
        None
    }

    fn skip_expr_until_comma_or_brace(&mut self) {
        let mut paren = 0u32;
        let mut bracket = 0u32;
        let mut brace = 0u32;
        while let Some(b) = self.peek() {
            match b {
                b'\'' | b'"' => self.skip_quoted(b),
                b'`' => self.skip_template(),
                b'/' if self.peek_at(1) == Some(b'/') => self.skip_line_comment(),
                b'/' if self.peek_at(1) == Some(b'*') => self.skip_block_comment(),
                b'(' => {
                    paren += 1;
                    self.advance();
                }
                b')' => {
                    paren = paren.saturating_sub(1);
                    self.advance();
                }
                b'[' => {
                    bracket += 1;
                    self.advance();
                }
                b']' => {
                    bracket = bracket.saturating_sub(1);
                    self.advance();
                }
                b'{' => {
                    brace += 1;
                    self.advance();
                }
                b'}' => {
                    if paren == 0 && bracket == 0 && brace == 0 {
                        return;
                    }
                    brace = brace.saturating_sub(1);
                    self.advance();
                }
                b',' if paren == 0 && bracket == 0 && brace == 0 => return,
                _ => self.advance(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::precheck_source;
    use crate::CellTools;
    use serde_json::json;

    fn sample_tools() -> CellTools {
        CellTools::encode(&[
            json!({
                "name": "read_file",
                "tool_name": "read_file",
                "kind": "function",
                "input_schema": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "offset": { "type": "integer" }
                    },
                    "required": ["path"],
                    "additionalProperties": false
                }
            }),
            json!({
                "name": "search",
                "tool_name": "search",
                "kind": "function",
                "input_schema": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "limit": { "type": "integer", "minimum": 1 }
                    },
                    "required": ["query"],
                    "additionalProperties": false
                }
            }),
        ])
        .expect("encode tools")
    }

    #[test]
    fn passes_valid_and_dynamic_calls() {
        let tools = sample_tools();
        assert!(precheck_source("const x = 1 + 2; text(x);", &tools).is_ok());
        assert!(
            precheck_source(
                "await tools.read_file({ path: 'a.rs', offset: 10, hand: 'mac' });",
                &tools
            )
            .is_ok()
        );
        assert!(
            precheck_source(
                "const opts = { path: 'a.rs' }; await tools.read_file({ ...opts });",
                &tools
            )
            .is_ok()
        );
        assert!(
            precheck_source(
                "const p = getPath(); await tools.read_file({ path: p, offset: 5 });",
                &tools
            )
            .is_ok()
        );
        assert!(precheck_source("await tools.phone_camera({ hand: 'ios' });", &tools).is_ok());
    }

    #[test]
    fn rejects_provably_invalid_literal_calls() {
        let tools = sample_tools();
        let err = precheck_source(
            "await tools.read_file({ path: 'a.rs', pathh: 'b.rs' });",
            &tools,
        )
        .unwrap_err();
        assert!(err.contains("read_file"), "{err}");
        assert!(err.contains("unknown property 'pathh'"), "{err}");

        let err = precheck_source("await tools.read_file({ path: 123 });", &tools).unwrap_err();
        assert!(err.contains("expected string"), "{err}");

        let err = precheck_source("await tools.search({});", &tools).unwrap_err();
        assert!(err.contains("missing required property 'query'"), "{err}");

        let err = precheck_source("await tools.search();", &tools).unwrap_err();
        assert!(err.contains("missing required property 'query'"), "{err}");
    }

    #[test]
    fn skips_calls_inside_try_blocks_and_shadowed_tools() {
        let tools = sample_tools();
        assert!(
            precheck_source(
                "try { await tools.read_file({ path: 123 }); } catch (e) { text(e.message); }",
                &tools
            )
            .is_ok()
        );
        assert!(
            precheck_source(
                "const tools = { read_file: (x: number) => x }; tools.read_file(123);",
                &tools
            )
            .is_ok()
        );
    }
}

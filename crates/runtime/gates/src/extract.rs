use std::borrow::Cow;

use nanocode_gatelog::{Block, Status};
use nanocode_tool_contracts::ToolOutput;
use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};
use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};

pub struct Extracted {
    pub blocks: Vec<Block>,
    pub cost: u64,
    pub retrievable: bool,
}

pub struct Intended {
    pub tool: String,
    pub block: u32,
}

pub struct Used {
    pub id: String,
    pub tool: String,
    pub block: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decided {
    Template,
    Compaction,
    Turn,
}

pub struct Summarized {
    pub decision: Box<RawValue>,
    pub response: Box<RawValue>,
}

pub trait Extract: Send + Sync {
    fn blocks(&self, response: &RawValue) -> Result<Extracted, String>;

    fn response(&self, blocks: &[Block]) -> Result<Box<RawValue>, String>;

    fn intended(&self, blocks: &[Block], block: usize) -> Option<Intended>;

    fn native(&self, _blocks: &[Block], _block: usize) -> Option<Used> {
        None
    }

    fn tools(&self) -> Option<&[String]> {
        None
    }

    fn arguments(&self, input: &[u8]) -> Result<Vec<u8>, String> {
        Ok(input.to_vec())
    }

    fn unlisted_arguments(&self, native: &[u8]) -> Result<Vec<u8>, String> {
        self.arguments(native)
    }

    fn unlisted(&self, _id: &str, _tool: &str, _input: &[u8]) -> Result<Block, String> {
        Err("this backend keeps no tool use outside its tool list".to_owned())
    }

    fn result(&self, output: &RawValue) -> Result<(Status, Vec<u8>), String> {
        Ok((Status::Ok, output.get().as_bytes().to_vec()))
    }

    fn result_bytes<'a>(
        &self,
        output: &'a RawValue,
    ) -> Result<(Status, std::borrow::Cow<'a, [u8]>), String> {
        self.result(output)
            .map(|(status, bytes)| (status, std::borrow::Cow::Owned(bytes)))
    }

    fn output(&self, _status: Status, bytes: &[u8]) -> Result<Box<RawValue>, String> {
        let text = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
        RawValue::from_string(text.to_owned()).map_err(|error| error.to_string())
    }

    fn content(&self, _output: &RawValue) -> Option<(Status, Vec<u8>)> {
        None
    }

    fn contained(&self, _status: Status, _bytes: &[u8]) -> Result<Box<RawValue>, String> {
        Err("this backend rebuilds no tool result from its content".to_owned())
    }

    fn recovered(&self, _output: &ToolOutput) -> Option<Box<RawValue>> {
        None
    }

    fn failed(&self, text: &str) -> Result<Box<RawValue>, String> {
        serde_json::value::to_raw_value(text).map_err(|error| error.to_string())
    }

    fn decided(&self, _decision: &RawValue) -> Decided {
        Decided::Template
    }

    fn settled_call(&self, _decision: &RawValue) -> Option<String> {
        None
    }

    fn clears_round(&self, _decision: &RawValue) -> bool {
        false
    }

    /// Transcript items from a spliced harness decision (migration seed).
    fn spliced(&self, _decision: &RawValue) -> Vec<serde_json::Value> {
        Vec::new()
    }

    fn compaction(&self, _decision: &RawValue, _response: &RawValue) -> Result<Vec<u8>, String> {
        Err("this backend writes no compaction summary to a gate log".to_owned())
    }

    fn summary(&self, _bytes: &[u8]) -> Result<Summarized, String> {
        Err("this backend rebuilds no compaction summary from a gate log".to_owned())
    }
}

const CONTENT: &str = "content";
const USAGE: &str = "usage";
const OUTPUT_TOKENS: &str = "output_tokens";
const INPUT_TOKENS: &str = "input_tokens";
const HEDGE_INPUT_TOKENS: &str = "hedge_input_tokens";
const COUNTED: [&str; 5] = [
    INPUT_TOKENS,
    "cache_read_input_tokens",
    "cache_creation_input_tokens",
    OUTPUT_TOKENS,
    HEDGE_INPUT_TOKENS,
];
const CACHE_CREATION: &str = "cache_creation";
const ESTIMATED_COST: &str = "estimated_cost";
const CREATED: [&str; 2] = ["ephemeral_5m_input_tokens", "ephemeral_1h_input_tokens"];
const KIND: &str = "type";
const TEXT_FIELDS: usize = 2;
const COMPACTING: &str = "compacting";
const RESULT_CONTENT: &str = "content";
const RESULT_ERROR: &str = "is_error";
const RESULT_FIELDS: usize = 2;
const TURN_DECISIONS: [&str; 6] = [
    "message", "admitted", "rendered", "splice", "carried", "indexed",
];

pub struct Messages {
    tools: Vec<String>,
}

#[must_use]
pub fn used(extract: &dyn Extract, blocks: &[Block], at: usize) -> Option<Used> {
    match blocks.get(at)? {
        Block::ToolUse { id, .. } => extract.intended(blocks, at).map(|intended| Used {
            id: id.clone(),
            tool: intended.tool,
            block: intended.block,
        }),
        Block::Native(_) => extract.native(blocks, at),
        _ => None,
    }
}

impl Messages {
    #[must_use]
    pub const fn new(tools: Vec<String>) -> Self {
        Self { tools }
    }

    fn tool(&self, name: &str) -> Option<u64> {
        self.tools
            .iter()
            .position(|known| known == name)
            .map(|index| index as u64)
    }

    fn raw_block(&self, raw: &RawValue) -> Result<Block, String> {
        let fields: Fields<'_> =
            serde_json::from_str(raw.get()).map_err(|error| error.to_string())?;
        match field_str_cow(&fields, KIND).as_deref() {
            Some("text") if fields.0.len() == TEXT_FIELDS => field_str(&fields, "text")
                .map(Block::Text)
                .ok_or_else(|| "a text block has no text".to_owned()),
            Some("tool_use") => {
                let id = field_str(&fields, "id");
                let tool = field_str_cow(&fields, "name").and_then(|name| self.tool(&name));
                match (id, tool) {
                    (Some(id), Some(tool)) => {
                        let input = field_raw(&fields, "input")
                            .map_or_else(|| b"null".to_vec(), |r| r.get().as_bytes().to_vec());
                        Ok(Block::ToolUse { id, tool, input })
                    }
                    _ => Ok(Block::Native(raw.get().as_bytes().to_vec())),
                }
            }
            Some("thinking") => Ok(Block::Thinking {
                text: field_str(&fields, "thinking").unwrap_or_default(),
                signature: field_str(&fields, "signature")
                    .unwrap_or_default()
                    .into_bytes(),
            }),
            Some("redacted_thinking") => Ok(Block::Redacted(
                field_str(&fields, "data").unwrap_or_default().into_bytes(),
            )),
            _ => Ok(Block::Native(raw.get().as_bytes().to_vec())),
        }
    }
}

#[derive(serde::Deserialize)]
struct UnlistedUse<'a> {
    #[serde(borrow)]
    input: &'a RawValue,
}

#[derive(serde::Deserialize)]
struct NativeUse<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(default, borrow)]
    id: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    name: Option<Cow<'a, str>>,
}

struct Key<'a>(Cow<'a, str>);

impl<'de> Deserialize<'de> for Key<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visit;
        impl<'de> Visitor<'de> for Visit {
            type Value = Key<'de>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("an object key")
            }

            fn visit_borrowed_str<E: serde::de::Error>(
                self,
                value: &'de str,
            ) -> Result<Key<'de>, E> {
                Ok(Key(Cow::Borrowed(value)))
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Key<'de>, E> {
                Ok(Key(Cow::Owned(value.to_owned())))
            }
        }
        deserializer.deserialize_str(Visit)
    }
}

struct Fields<'a>(Vec<(Cow<'a, str>, &'a RawValue)>);

impl<'de> Deserialize<'de> for Fields<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visit;
        impl<'de> Visitor<'de> for Visit {
            type Value = Fields<'de>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a response envelope object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut fields = Vec::new();
                while let Some((Key(field), value)) = map.next_entry::<Key<'de>, &'de RawValue>()? {
                    fields.push((field, value));
                }
                Ok(Fields(fields))
            }
        }
        deserializer.deserialize_map(Visit)
    }
}

fn json_str_cow(raw: &str) -> Option<Cow<'_, str>> {
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"' {
        let inner = &bytes[1..bytes.len() - 1];
        if !inner.contains(&b'\\') {
            return Some(Cow::Borrowed(&raw[1..raw.len() - 1]));
        }
    }
    serde_json::from_str::<String>(raw).ok().map(Cow::Owned)
}

fn field_str_cow<'a>(fields: &'a Fields<'a>, name: &str) -> Option<Cow<'a, str>> {
    fields
        .0
        .iter()
        .find(|(k, _)| k == name)
        .and_then(|(_, v)| json_str_cow(v.get()))
}

fn field_str(fields: &Fields<'_>, name: &str) -> Option<String> {
    field_str_cow(fields, name).map(Cow::into_owned)
}

fn field_raw<'a>(fields: &'a Fields<'a>, name: &str) -> Option<&'a RawValue> {
    fields.0.iter().find(|(k, _)| k == name).map(|(_, v)| *v)
}

fn usage_cost(raw: Option<&RawValue>) -> u64 {
    let Some(raw) = raw else {
        return 0;
    };
    let Ok(fields) = serde_json::from_str::<Fields<'_>>(raw.get()) else {
        return 0;
    };
    fields
        .0
        .iter()
        .find(|(k, _)| k == OUTPUT_TOKENS)
        .and_then(|(_, v)| serde_json::from_str(v.get()).ok())
        .unwrap_or_default()
}

fn tokens(raw: &RawValue) -> Option<u64> {
    serde_json::from_str::<u64>(raw.get())
        .ok()
        .filter(|tokens| *tokens > 0)
}

fn created(raw: &RawValue) -> Map<String, Value> {
    let mut kept = Map::new();
    let Ok(fields) = serde_json::from_str::<Fields<'_>>(raw.get()) else {
        return kept;
    };
    for (name, value) in fields.0 {
        if CREATED.contains(&name.as_ref())
            && let Some(tokens) = tokens(value)
        {
            kept.insert(name.into_owned(), tokens.into());
        }
    }
    kept
}

fn counted(raw: &RawValue) -> Option<Map<String, Value>> {
    let fields = serde_json::from_str::<Fields<'_>>(raw.get()).ok()?;
    let mut kept = Map::new();
    let mut cost = None;
    for (name, value) in fields.0 {
        if name == CACHE_CREATION {
            let created = created(value);
            if !created.is_empty() {
                kept.insert(name.into_owned(), Value::Object(created));
            }
        } else if name == ESTIMATED_COST {
            cost = serde_json::from_str::<Value>(value.get())
                .ok()
                .filter(|cost| !cost.is_null());
        } else if COUNTED.contains(&name.as_ref())
            && let Some(tokens) = tokens(value)
        {
            kept.insert(name.into_owned(), tokens.into());
        }
    }
    if kept.contains_key(HEDGE_INPUT_TOKENS)
        && let Some(cost) = cost
    {
        kept.insert(ESTIMATED_COST.to_owned(), cost);
    }
    (!kept.is_empty()).then_some(kept)
}

struct Envelope<'a> {
    fields: &'a [(String, &'a RawValue)],
    usage: Option<&'a Map<String, Value>>,
}

impl Serialize for Envelope<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let count = self.fields.len() + usize::from(self.usage.is_some());
        let mut map = serializer.serialize_map(Some(count))?;
        for (name, value) in self.fields {
            map.serialize_entry(name, value)?;
        }
        if let Some(usage) = self.usage {
            map.serialize_entry(USAGE, usage)?;
        }
        map.end()
    }
}

fn trailing_usage_object(inner: &str) -> Option<bool> {
    if !inner.contains("\"usage\"") {
        return Some(false);
    }
    let marker = "\"usage\":{";
    let pos = inner.rfind(marker)?;
    let prefix_ok = pos == 1 || inner.as_bytes().get(pos - 1) == Some(&b',');
    if !prefix_ok {
        return None;
    }
    let rest = inner[pos + "\"usage\":".len()..].as_bytes();
    let mut depth = 0_usize;
    let mut in_string = false;
    let mut escaped = false;
    for (idx, &b) in rest.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return (idx + 1 == rest.len()).then_some(true);
                }
            }
            _ => {}
        }
    }
    None
}

struct Response<'a> {
    tools: &'a [String],
    envelope: Fields<'a>,
    content: &'a [Block],
}

impl Serialize for Response<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry(
            CONTENT,
            &Rendered {
                tools: self.tools,
                content: self.content,
            },
        )?;
        let mut usage = false;
        for (field, value) in &self.envelope.0 {
            if field == CONTENT {
                continue;
            }
            usage |= field == USAGE;
            map.serialize_entry(field, value)?;
        }
        if !usage {
            map.serialize_entry(USAGE, &Untokened)?;
        }
        map.end()
    }
}

struct Untokened;

impl Serialize for Untokened {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry(INPUT_TOKENS, &0_u64)?;
        map.serialize_entry(OUTPUT_TOKENS, &0_u64)?;
        map.end()
    }
}

impl Messages {
    fn fast_response(
        &self,
        envelope: &[u8],
        content: &[Block],
    ) -> Result<Option<Box<RawValue>>, String> {
        let approx_content: usize = content
            .iter()
            .map(|b| match b {
                Block::Text(t) => t.len(),
                Block::ToolUse { input, .. } => input.len(),
                Block::Thinking { text, signature } => text.len() + signature.len(),
                Block::Redacted(d) | Block::Native(d) | Block::Retrieve(d) => d.len(),
            })
            .sum();
        if approx_content > 4096
            || envelope.len() < 2
            || envelope[0] != b'{'
            || envelope[envelope.len() - 1] != b'}'
        {
            return Ok(None);
        }
        let Ok(env_str) = std::str::from_utf8(envelope) else {
            return Ok(None);
        };
        if env_str.contains("\"content\"") {
            return Ok(None);
        }
        let Some(has_usage) = trailing_usage_object(&env_str[..env_str.len() - 1]) else {
            return Ok(None);
        };
        let rendered = serde_json::to_string(&Rendered {
            tools: &self.tools,
            content,
        })
        .map_err(|error| error.to_string())?;
        let inner = &env_str[1..env_str.len() - 1];
        let mut out = String::with_capacity(
            12 + rendered.len() + inner.len() + if has_usage { 2 } else { 46 },
        );
        out.push_str("{\"content\":");
        out.push_str(&rendered);
        if !inner.is_empty() {
            out.push(',');
            out.push_str(inner);
        }
        if !has_usage {
            out.push_str(",\"usage\":{\"input_tokens\":0,\"output_tokens\":0}");
        }
        out.push('}');
        RawValue::from_string(out)
            .map(Some)
            .map_err(|error| error.to_string())
    }
}

struct Rendered<'a> {
    tools: &'a [String],
    content: &'a [Block],
}

impl Serialize for Rendered<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.content.len()))?;
        for block in self.content {
            seq.serialize_element(&RenderedBlock {
                tools: self.tools,
                block,
            })?;
        }
        seq.end()
    }
}

struct RenderedBlock<'a> {
    tools: &'a [String],
    block: &'a Block,
}

fn raw<E: serde::ser::Error>(bytes: &[u8]) -> Result<&RawValue, E> {
    serde_json::from_slice(bytes).map_err(E::custom)
}

impl Serialize for RenderedBlock<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.block {
            Block::Text(text) => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry(KIND, "text")?;
                map.serialize_entry("text", text)?;
                map.end()
            }
            Block::ToolUse { id, tool, input } => {
                let name = usize::try_from(*tool)
                    .ok()
                    .and_then(|tool| self.tools.get(tool))
                    .ok_or_else(|| {
                        serde::ser::Error::custom("a tool_use block names a tool outside the table")
                    })?;
                let input = raw::<S::Error>(input)?;
                let mut map = serializer.serialize_map(Some(4))?;
                map.serialize_entry(KIND, "tool_use")?;
                map.serialize_entry("id", id)?;
                map.serialize_entry("name", name)?;
                map.serialize_entry("input", input)?;
                map.end()
            }
            Block::Thinking { text, signature } => {
                let mut map = serializer.serialize_map(Some(3))?;
                map.serialize_entry(KIND, "thinking")?;
                map.serialize_entry("thinking", text)?;
                map.serialize_entry("signature", &String::from_utf8_lossy(signature))?;
                map.end()
            }
            Block::Redacted(data) => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry(KIND, "redacted_thinking")?;
                map.serialize_entry("data", &String::from_utf8_lossy(data))?;
                map.end()
            }
            Block::Native(native) | Block::Retrieve(native) => {
                raw::<S::Error>(native)?.serialize(serializer)
            }
        }
    }
}

impl Extract for Messages {
    fn blocks(&self, response: &RawValue) -> Result<Extracted, String> {
        let envelope: Fields<'_> =
            serde_json::from_str(response.get()).map_err(|error| error.to_string())?;
        let mut content_raw: Option<&RawValue> = None;
        let mut usage_raw: Option<&RawValue> = None;
        let mut rest: Vec<(String, &RawValue)> = Vec::new();
        for (name, value) in envelope.0 {
            match name.as_ref() {
                CONTENT => content_raw = Some(value),
                USAGE => usage_raw = Some(value),
                _ => rest.push((name.into_owned(), value)),
            }
        }
        let content_raw =
            content_raw.ok_or_else(|| "a model response has no content array".to_owned())?;
        let cost = usage_cost(usage_raw);
        let usage = usage_raw.and_then(counted);
        let content_blocks: Vec<&RawValue> =
            serde_json::from_str(content_raw.get()).map_err(|error| error.to_string())?;
        let mut blocks = Vec::with_capacity(content_blocks.len() + 1);
        blocks.push(Block::Native(
            serde_json::to_vec(&Envelope {
                fields: &rest,
                usage: usage.as_ref(),
            })
            .map_err(|error| error.to_string())?,
        ));
        for raw_block in content_blocks {
            blocks.push(self.raw_block(raw_block)?);
        }
        Ok(Extracted {
            blocks,
            cost,
            retrievable: false,
        })
    }

    fn response(&self, blocks: &[Block]) -> Result<Box<RawValue>, String> {
        let Some((Block::Native(envelope), content)) = blocks.split_first() else {
            return Err("a model output starts with no response envelope".to_owned());
        };
        if let Some(raw) = self.fast_response(envelope, content)? {
            return Ok(raw);
        }
        let envelope: Fields<'_> =
            serde_json::from_slice(envelope).map_err(|error| error.to_string())?;
        serde_json::value::to_raw_value(&Response {
            tools: &self.tools,
            envelope,
            content,
        })
        .map_err(|error| error.to_string())
    }

    fn intended(&self, blocks: &[Block], block: usize) -> Option<Intended> {
        let Block::ToolUse { tool, .. } = blocks.get(block)? else {
            return None;
        };
        let tool = self.tools.get(usize::try_from(*tool).ok()?)?.clone();
        let block = u32::try_from(block.checked_sub(1)?).ok()?;
        Some(Intended { tool, block })
    }

    fn tools(&self) -> Option<&[String]> {
        Some(&self.tools)
    }

    fn unlisted_arguments(&self, native: &[u8]) -> Result<Vec<u8>, String> {
        let used: UnlistedUse<'_> = serde_json::from_slice(native)
            .map_err(|error| format!("an unlisted tool use holds no input: {error}"))?;
        Ok(used.input.get().as_bytes().to_vec())
    }

    fn unlisted(&self, id: &str, tool: &str, input: &[u8]) -> Result<Block, String> {
        let named = [tool.to_owned()];
        serde_json::to_vec(&RenderedBlock {
            tools: &named,
            block: &Block::ToolUse {
                id: id.to_owned(),
                tool: 0,
                input: input.to_vec(),
            },
        })
        .map(Block::Native)
        .map_err(|error| error.to_string())
    }

    fn native(&self, blocks: &[Block], block: usize) -> Option<Used> {
        let Block::Native(bytes) = blocks.get(block)? else {
            return None;
        };
        let block = u32::try_from(block.checked_sub(1)?).ok()?;
        let native: NativeUse<'_> = serde_json::from_slice(bytes).ok()?;
        if native.kind != "tool_use" {
            return None;
        }
        Some(Used {
            id: native.id?.into_owned(),
            tool: native.name?.into_owned(),
            block,
        })
    }

    fn decided(&self, decision: &RawValue) -> Decided {
        match serde_json::from_str::<Value>(decision.get()) {
            Ok(Value::String(tag)) => {
                if TURN_DECISIONS.contains(&tag.as_str()) {
                    Decided::Turn
                } else {
                    Decided::Template
                }
            }
            Ok(Value::Object(tagged)) if tagged.len() == 1 => {
                let Some((tag, body)) = tagged.into_iter().next() else {
                    return Decided::Template;
                };
                if tag == COMPACTING {
                    if body.get("retained").and_then(Value::as_u64) == Some(0) {
                        Decided::Compaction
                    } else {
                        Decided::Turn
                    }
                } else if TURN_DECISIONS.contains(&tag.as_str()) {
                    Decided::Turn
                } else {
                    Decided::Template
                }
            }
            _ => Decided::Template,
        }
    }

    fn settled_call(&self, decision: &RawValue) -> Option<String> {
        let value: Value = serde_json::from_str(decision.get()).ok()?;
        let block = value.get("rendered")?;
        if block.get("type").and_then(Value::as_str) != Some("tool_result") {
            return None;
        }
        block
            .get("tool_use_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    fn clears_round(&self, decision: &RawValue) -> bool {
        let Ok(value) = serde_json::from_str::<Value>(decision.get()) else {
            return false;
        };
        value.get("splice").is_some()
    }

    fn content(&self, output: &RawValue) -> Option<(Status, Vec<u8>)> {
        let Ok(Value::Object(fields)) = serde_json::from_str::<Value>(output.get()) else {
            return None;
        };
        if fields.len() != RESULT_FIELDS {
            return None;
        }
        match (fields.get(RESULT_CONTENT), fields.get(RESULT_ERROR)) {
            (Some(Value::String(content)), Some(Value::Bool(error))) => Some((
                if *error { Status::Error } else { Status::Ok },
                content.clone().into_bytes(),
            )),
            _ => None,
        }
    }

    fn contained(&self, status: Status, bytes: &[u8]) -> Result<Box<RawValue>, String> {
        let content = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
        serde_json::value::to_raw_value(
            &json!({RESULT_CONTENT: content, RESULT_ERROR: status == Status::Error}),
        )
        .map_err(|error| error.to_string())
    }

    fn compaction(&self, decision: &RawValue, response: &RawValue) -> Result<Vec<u8>, String> {
        serde_json::to_vec(&(decision, response)).map_err(|error| error.to_string())
    }

    fn summary(&self, bytes: &[u8]) -> Result<Summarized, String> {
        let (decision, response): (Box<RawValue>, Box<RawValue>) =
            serde_json::from_slice(bytes).map_err(|error| error.to_string())?;
        Ok(Summarized { decision, response })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_preserves_full_usage_across_extract_and_response() {
        let extract = Messages::new(vec!["Bash".to_owned()]);
        let raw = serde_json::value::to_raw_value(&json!({
            "id": "msg_1",
            "role": "assistant",
            "model": "claude-sonnet-4-6",
            "stop_reason": "end_turn",
            "usage": {
                "input_tokens": 8,
                "output_tokens": 4,
                "cache_read_input_tokens": 120,
                "cache_creation_input_tokens": 30,
                "cache_creation": {
                    "ephemeral_5m_input_tokens": 30
                }
            },
            "content": [{"type": "text", "text": "ok"}]
        }))
        .unwrap();

        let extracted = extract.blocks(&raw).unwrap();
        assert_eq!(extracted.cost, 4);

        let rebuilt = extract.response(&extracted.blocks).unwrap();
        let parsed: Value = serde_json::from_str(rebuilt.get()).unwrap();
        assert_eq!(parsed["usage"]["input_tokens"], 8);
        assert_eq!(parsed["usage"]["output_tokens"], 4);
        assert_eq!(parsed["usage"]["cache_read_input_tokens"], 120);
        assert_eq!(parsed["usage"]["cache_creation_input_tokens"], 30);
        assert_eq!(
            parsed["usage"]["cache_creation"]["ephemeral_5m_input_tokens"],
            30
        );
    }

    #[test]
    fn messages_synthesizes_zero_usage_when_absent_and_accepts_legacy_envelope() {
        let extract = Messages::new(vec![]);
        let raw = serde_json::value::to_raw_value(&json!({
            "id": "msg_2",
            "role": "assistant",
            "content": [{"type": "text", "text": "hi"}]
        }))
        .unwrap();
        let extracted = extract.blocks(&raw).unwrap();
        assert_eq!(extracted.cost, 0);
        let rebuilt = extract.response(&extracted.blocks).unwrap();
        let parsed: Value = serde_json::from_str(rebuilt.get()).unwrap();
        assert_eq!(parsed["usage"]["input_tokens"], 0);
        assert_eq!(parsed["usage"]["output_tokens"], 0);

        let legacy_blocks = vec![
            Block::Native(br#"{"id":"msg_old","usage":{"input_tokens":12}}"#.to_vec()),
            Block::Text("legacy".to_owned()),
        ];
        let legacy = extract.response(&legacy_blocks).unwrap();
        let legacy_parsed: Value = serde_json::from_str(legacy.get()).unwrap();
        assert_eq!(legacy_parsed["usage"]["input_tokens"], 12);
    }

    #[test]
    fn messages_decided_only_compacts_when_retained_is_zero_and_splice_clears_round() {
        let extract = Messages::new(vec![]);
        let keep_some =
            serde_json::value::to_raw_value(&json!({"compacting": {"retained": 2}})).unwrap();
        let keep_none =
            serde_json::value::to_raw_value(&json!({"compacting": {"retained": 0}})).unwrap();
        let splice = serde_json::value::to_raw_value(
            &json!({"splice": {"from": 0, "to": 1, "messages": []}}),
        )
        .unwrap();
        let rendered = serde_json::value::to_raw_value(
            &json!({"rendered": {"type": "tool_result", "tool_use_id": "call_1"}}),
        )
        .unwrap();

        assert_eq!(extract.decided(&keep_some), Decided::Turn);
        assert_eq!(extract.decided(&keep_none), Decided::Compaction);
        assert!(extract.clears_round(&splice));
        assert!(!extract.clears_round(&rendered));
        assert_eq!(extract.settled_call(&rendered).as_deref(), Some("call_1"));
    }
}

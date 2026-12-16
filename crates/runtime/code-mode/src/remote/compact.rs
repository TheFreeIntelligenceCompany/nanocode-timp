use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::Arc,
};

use nanocode_sync::Atom;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json, value::RawValue};

use crate::{
    ToolOutput, ToolOutputBody,
    contract::{ToolOutputWire, ToolProcessTraceWire},
    embedded::{
        CodeModeExecution, CodeModeHostError, CodeModeNotification, CodeModeObserver,
        CodeModeUpdate, NestedToolCall,
    },
};

fn error(value: impl std::fmt::Display) -> CodeModeHostError {
    CodeModeHostError::new(value.to_string())
}

fn has_float(value: &Value) -> bool {
    match value {
        Value::Number(number) => number.is_f64(),
        Value::Array(items) => items.iter().any(has_float),
        Value::Object(fields) => fields.values().any(has_float),
        _ => false,
    }
}

fn encodes(text: &str, value: &Value) -> bool {
    let first = text.as_bytes().first().copied();
    let plausible = match value {
        Value::Null => return text == "null",
        Value::Bool(true) => return text == "true",
        Value::Bool(false) => return text == "false",
        Value::Number(_) => matches!(first, Some(b'-' | b'0'..=b'9')),
        Value::String(_) => first == Some(b'"') && text.ends_with('"'),
        Value::Array(_) => first == Some(b'[') && text.ends_with(']'),
        Value::Object(_) => first == Some(b'{') && text.ends_with('}'),
    };
    if !plausible {
        return false;
    }
    serde_json::to_string(value).is_ok_and(|encoded| encoded == text)
        && (!has_float(value)
            || serde_json::from_str::<Value>(text)
                .and_then(|parsed| serde_json::to_string(&parsed))
                .is_ok_and(|encoded| encoded == text))
}

#[derive(Deserialize)]
struct OutputField<'a> {
    #[serde(borrow, default)]
    output: Option<Cow<'a, str>>,
}

fn extract_raw_output(raw: &str) -> Option<Cow<'_, str>> {
    if !raw.starts_with('{') {
        return None;
    }
    serde_json::from_str::<OutputField<'_>>(raw)
        .ok()
        .and_then(|field| field.output)
        .filter(|output| !output.is_empty())
}

#[derive(Serialize)]
struct DirectReplyFrame<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    id: u64,
    result: DirectReplyResult<'a>,
}

#[derive(Serialize)]
enum DirectReplyResult<'a> {
    Ok(DirectOutputPayload<'a>),
}

#[derive(Serialize)]
struct DirectOutputPayload<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    output: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_prefix: Option<&'a str>,
    success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    structured_result: Option<DirectRawOrNull<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<&'a RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    process_trace: Option<&'a ToolProcessTraceWire>,
}

enum DirectRawOrNull<'a> {
    Raw(&'a RawValue),
    Null,
}

impl Serialize for DirectRawOrNull<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Raw(raw) => raw.serialize(serializer),
            Self::Null => serializer.serialize_unit(),
        }
    }
}

pub(crate) enum FastCallEncode {
    Direct(String),
    Fallback(Box<ToolOutput>),
}

fn encode_wire_reply_direct(
    id: u64,
    wire: &ToolOutputWire,
    max_frame_bytes: usize,
) -> Result<Option<String>, CodeModeHostError> {
    let ToolOutputBody::Text(ref text) = wire.output else {
        return Ok(None);
    };
    let raw_opt = wire.structured_result.as_deref();
    let null_result = raw_opt
        .is_some_and(|raw| raw.get() == "null" || serde_json::from_str::<()>(raw.get()).is_ok());
    let mut out_text: Option<&str> = Some(text.as_str());
    let mut out_prefix: Option<&str> = None;
    let mut structured = raw_opt.map(DirectRawOrNull::Raw);
    if null_result && text == "null" {
        out_text = None;
        structured = Some(DirectRawOrNull::Null);
    } else if raw_opt.is_some_and(|raw| {
        let s = raw.get();
        s.starts_with('"')
            && serde_json::from_str::<Cow<'_, str>>(s).is_ok_and(|decoded| decoded == text.as_str())
    }) {
        structured = Some(DirectRawOrNull::Null);
    } else if let Some(raw) = raw_opt
        && !null_result
    {
        let raw_str = raw.get();
        if text.as_str() == raw_str
            && (!raw_str
                .as_bytes()
                .iter()
                .any(|&b| b == b'.' || b == b'e' || b == b'E')
                || serde_json::from_str::<Value>(raw_str)
                    .is_ok_and(|parsed| encodes(text.as_str(), &parsed)))
        {
            out_text = None;
        } else if let Some(inner) = extract_raw_output(raw_str)
            && let Some(head) = text.strip_suffix(inner.as_ref())
        {
            out_text = None;
            out_prefix = Some(head);
        } else {
            let first = text.as_bytes().first().copied();
            let raw_first = raw_str.as_bytes().first().copied();
            if first == raw_first
                && let Ok(parsed) = serde_json::from_str::<Value>(raw_str)
                && encodes(text.as_str(), &parsed)
            {
                out_text = None;
            }
        }
    }
    let frame = DirectReplyFrame {
        kind: "reply",
        id,
        result: DirectReplyResult::Ok(DirectOutputPayload {
            output: out_text,
            output_prefix: out_prefix,
            success: wire.success,
            structured_result: structured,
            metadata: wire.metadata.as_deref(),
            process_trace: wire.process_trace.as_ref(),
        }),
    };
    let encoded = serde_json::to_string(&frame).map_err(error)?;
    if encoded.len() > max_frame_bytes {
        return Ok(None);
    }
    Ok(Some(encoded))
}

pub(crate) fn encode_call_reply_fast(
    id: u64,
    output: ToolOutput,
    max_frame_bytes: usize,
) -> Result<FastCallEncode, CodeModeHostError> {
    if !matches!(output.output, ToolOutputBody::Text(_)) {
        return Ok(FastCallEncode::Fallback(Box::new(output)));
    }
    let wire = output.into_wire().map_err(error)?;
    if let Some(text) = encode_wire_reply_direct(id, &wire, max_frame_bytes)? {
        return Ok(FastCallEncode::Direct(text));
    }
    let output = ToolOutput::from_wire(wire).map_err(error)?;
    Ok(FastCallEncode::Fallback(Box::new(output)))
}

#[derive(Deserialize)]
struct RawOutputWire {
    #[serde(default)]
    output: Option<ToolOutputBody>,
    #[serde(default)]
    output_prefix: Option<String>,
    #[serde(default)]
    output_images: Option<Box<RawValue>>,
    #[serde(default = "default_true")]
    success: bool,
    #[serde(default)]
    structured_result: Option<Box<RawValue>>,
    #[serde(default)]
    metadata: Option<Box<RawValue>>,
    #[serde(default)]
    process_trace: Option<ToolProcessTraceWire>,
}

const fn default_true() -> bool {
    true
}

pub fn output_from_raw(raw: &str) -> Result<ToolOutput, CodeModeHostError> {
    let parsed: RawOutputWire = serde_json::from_str(raw).map_err(error)?;
    if parsed.output_images.is_some() {
        let value: Value = serde_json::from_str(raw).map_err(error)?;
        return output_from_wire(value);
    }
    let null_result = parsed.output.is_none()
        && parsed.output_prefix.is_none()
        && parsed
            .structured_result
            .as_deref()
            .is_some_and(|r| r.get() == "null");
    let output = match parsed.output {
        Some(body) => body,
        None => {
            if let Some(mut head) = parsed.output_prefix {
                let inner = parsed
                    .structured_result
                    .as_deref()
                    .and_then(|r| extract_raw_output(r.get()))
                    .ok_or_else(|| {
                        error("output_prefix needs a string prefix and a structured result with a string output")
                    })?;
                head.push_str(inner.as_ref());
                ToolOutputBody::Text(head)
            } else if let Some(ref structured) = parsed.structured_result {
                ToolOutputBody::Text(structured.get().to_owned())
            } else {
                return Err(error("missing field output"));
            }
        }
    };
    let wire = ToolOutputWire {
        output,
        success: parsed.success,
        structured_result: parsed.structured_result,
        metadata: parsed.metadata,
        process_trace: parsed.process_trace,
    };
    let out = ToolOutput::from_wire(wire).map_err(error)?;
    Ok(if null_result {
        out.with_structured_result(Value::Null)
    } else {
        out
    })
}

fn prefix<'a>(text: &'a str, structured: &Value) -> Option<&'a str> {
    let output = structured
        .get("output")?
        .as_str()
        .filter(|output| !output.is_empty())?;
    text.strip_suffix(output)
}

fn joined(prefix: Value, structured: Option<&Value>) -> Result<String, CodeModeHostError> {
    match (
        prefix,
        structured
            .and_then(|structured| structured.get("output"))
            .and_then(Value::as_str),
    ) {
        (Value::String(mut text), Some(output)) => {
            text.push_str(output);
            Ok(text)
        }
        _ => Err(error(
            "output_prefix needs a string prefix and a structured result with a string output",
        )),
    }
}

pub fn encode_output(output: ToolOutput) -> Result<Value, CodeModeHostError> {
    let wire = output.into_wire().map_err(error)?;
    let null_result = wire
        .structured_result
        .as_deref()
        .is_some_and(|raw| serde_json::from_str::<()>(raw.get()).is_ok());
    let mut value = serde_json::to_value(wire).map_err(error)?;
    if let Some(fields) = value.as_object_mut() {
        if null_result
            && fields
                .get("output")
                .and_then(Value::as_str)
                .is_some_and(|text| encodes(text, &Value::Null))
        {
            fields.remove("output");
        } else if fields.get("structured_result") == fields.get("output") {
            fields.insert("structured_result".into(), Value::Null);
        } else if fields.get("output").is_some_and(Value::is_array) {
            share_images(fields);
        } else if let (Some(Value::String(text)), Some(structured)) =
            (fields.get("output"), fields.get("structured_result"))
            && !structured.is_null()
        {
            if encodes(text, structured) {
                fields.remove("output");
            } else if let Some(head) = prefix(text, structured).map(str::to_owned) {
                fields.remove("output");
                fields.insert("output_prefix".into(), Value::String(head));
            }
        }
    }
    Ok(value)
}

fn image_urls(output: Option<&Value>) -> Vec<&str> {
    output
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|item| {
            item.get("image_url")
                .and_then(Value::as_str)
                .unwrap_or_default()
        })
        .collect()
}

fn pointer_token(key: &str) -> String {
    key.replace('~', "~0").replace('/', "~1")
}

fn shared_paths(value: &mut Value, urls: &[&str], path: &str, shared: &mut Map<String, Value>) {
    match value {
        Value::String(text) => {
            if let Some(index) = urls.iter().position(|url| !url.is_empty() && url == text) {
                shared.insert(path.to_owned(), json!(index));
                *value = Value::Null;
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter_mut().enumerate() {
                shared_paths(item, urls, &format!("{path}/{index}"), shared);
            }
        }
        Value::Object(fields) => {
            for (key, item) in fields.iter_mut() {
                shared_paths(
                    item,
                    urls,
                    &format!("{path}/{}", pointer_token(key)),
                    shared,
                );
            }
        }
        _ => {}
    }
}

fn share_images(fields: &mut Map<String, Value>) {
    let Some(mut structured) = fields.remove("structured_result") else {
        return;
    };
    let mut shared = Map::new();
    shared_paths(
        &mut structured,
        &image_urls(fields.get("output")),
        "",
        &mut shared,
    );
    fields.insert("structured_result".into(), structured);
    if !shared.is_empty() {
        fields.insert("output_images".into(), Value::Object(shared));
    }
}

fn restore_images(fields: &mut Map<String, Value>) -> Result<(), CodeModeHostError> {
    let Some(shared) = fields.remove("output_images") else {
        return Ok(());
    };
    let Value::Object(shared) = shared else {
        return Err(error(
            "output_images must map JSON pointers to output indexes",
        ));
    };
    let urls = image_urls(fields.get("output"))
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let structured = fields
        .get_mut("structured_result")
        .ok_or_else(|| error("output_images needs a structured result"))?;
    for (pointer, index) in shared {
        let url = index
            .as_u64()
            .and_then(|index| urls.get(usize::try_from(index).ok()?))
            .filter(|url| !url.is_empty())
            .ok_or_else(|| error(format!("output_images names no output image for {pointer}")))?;
        let slot = if pointer.is_empty() {
            Some(&mut *structured)
        } else {
            structured.pointer_mut(&pointer)
        };
        *slot.ok_or_else(|| error(format!("output_images names a missing path {pointer}")))? =
            Value::String(url.clone());
    }
    Ok(())
}

pub fn output_from_wire(mut value: Value) -> Result<ToolOutput, CodeModeHostError> {
    let Some(fields) = value.as_object_mut() else {
        return ToolOutput::from_wire(
            serde_json::from_value::<ToolOutputWire>(value).map_err(error)?,
        )
        .map_err(error);
    };
    let null_result = !fields.contains_key("output")
        && !fields.contains_key("output_prefix")
        && fields.get("structured_result").is_some_and(Value::is_null);
    restore_images(fields)?;
    let structured_val = fields.remove("structured_result");
    let (output, structured_raw) = if let Some(out_val) = fields.remove("output") {
        let body = match out_val {
            Value::String(text) => ToolOutputBody::Text(text),
            other => serde_json::from_value(other).map_err(error)?,
        };
        let raw = match structured_val {
            Some(val) => Some(serde_json::value::to_raw_value(&val).map_err(error)?),
            None => None,
        };
        (body, raw)
    } else if let Some(head) = fields.remove("output_prefix") {
        let text = joined(head, structured_val.as_ref())?;
        let raw = match structured_val {
            Some(val) => Some(serde_json::value::to_raw_value(&val).map_err(error)?),
            None => None,
        };
        (ToolOutputBody::Text(text), raw)
    } else if let Some(val) = structured_val {
        let text = serde_json::to_string(&val).map_err(error)?;
        let raw = RawValue::from_string(text.clone()).map_err(error)?;
        (ToolOutputBody::Text(text), Some(raw))
    } else {
        return Err(error("missing field output"));
    };
    let success = match fields.remove("success") {
        Some(Value::Bool(flag)) => flag,
        Some(other) => serde_json::from_value(other).map_err(error)?,
        None => true,
    };
    let metadata = match fields.remove("metadata") {
        Some(val) => Some(serde_json::value::to_raw_value(&val).map_err(error)?),
        None => None,
    };
    let process_trace = match fields.remove("process_trace") {
        Some(Value::Null) | None => None,
        Some(val) => Some(serde_json::from_value(val).map_err(error)?),
    };
    let wire = ToolOutputWire {
        output,
        success,
        structured_result: structured_raw,
        metadata,
        process_trace,
    };
    let out = ToolOutput::from_wire(wire).map_err(error)?;
    Ok(if null_result {
        out.with_structured_result(Value::Null)
    } else {
        out
    })
}

#[must_use]
pub fn answer_key(session_id: &str, call_id: &str) -> String {
    format!("{session_id}\u{0}{call_id}")
}

#[must_use]
pub fn asked_key(call_id: &str) -> String {
    format!("{call_id}\u{0}input")
}

#[derive(Default)]
pub struct Answers(Atom<nanocode_sync::Map<String, Arc<Value>>>);

impl Answers {
    pub fn record(&self, key: String, output: &ToolOutput) {
        let answer = Arc::new(json!({
            "output": output.output,
            "structured_result": output.structured_result(),
            "metadata": output.metadata,
        }));
        self.0.update(|answers| {
            answers.insert(key.clone(), Arc::clone(&answer));
        });
    }

    pub fn keep(&self, key: String, value: Value) {
        let value = Arc::new(value);
        self.0.update(|answers| {
            answers.insert(key.clone(), Arc::clone(&value));
        });
    }

    fn take(&self, key: &str) -> Option<Arc<Value>> {
        self.0.try_update(|answers| answers.remove(key))
    }

    pub fn forget(&self, prefix: &str) {
        self.0.try_update(|answers| {
            let before = answers.len();
            answers.retain(|key, _| !key.starts_with(prefix));
            (answers.len() != before).then_some(())
        });
    }
}

#[derive(Default)]
pub struct SentCalls {
    answers: Option<Arc<Answers>>,
    asks: Option<Arc<Answers>>,
    started: HashSet<String>,
    completed: HashSet<String>,
    epoch: u64,
}

impl SentCalls {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn answers(mut self, answers: Option<Arc<Answers>>) -> Self {
        self.answers = answers;
        self
    }

    #[must_use]
    pub fn asks(mut self, asks: Option<Arc<Answers>>) -> Self {
        self.asks = asks;
        self
    }

    #[must_use]
    pub fn update(&self, update: &CodeModeUpdate<'_>) -> Value {
        match update {
            CodeModeUpdate::NestedCallStarted {
                call_id,
                name,
                input,
            } => {
                if self
                    .asks
                    .as_ref()
                    .and_then(|asks| asks.take(&asked_key(call_id)))
                    .is_some_and(|asked| *asked == **input)
                {
                    json!({"call_id":call_id,"name":name,"asked":true})
                } else {
                    json!({"call_id":call_id,"name":name,"input":input})
                }
            }
            CodeModeUpdate::NestedCallCompleted(call) => json!({"completed":self.call(call)}),
            CodeModeUpdate::Notification(notification) => {
                json!({"notification":{"call_id":notification.call_id,"text":notification.text}})
            }
        }
    }

    pub fn rebase(&mut self, epoch: u64) {
        if self.epoch != epoch {
            self.epoch = epoch;
            self.started.clear();
            self.completed.clear();
        }
    }

    pub fn sent(&mut self, update: &CodeModeUpdate<'_>) {
        match update {
            CodeModeUpdate::NestedCallStarted { call_id, .. } => {
                self.started.insert((*call_id).to_owned());
            }
            CodeModeUpdate::NestedCallCompleted(call) => {
                self.completed.insert(call.call_id.clone());
            }
            CodeModeUpdate::Notification(_) => {}
        }
    }

    #[must_use]
    pub fn execution(&self, execution: CodeModeExecution) -> Value {
        self.encode(&execution)
    }

    #[must_use]
    pub fn encode(&self, execution: &CodeModeExecution) -> Value {
        let calls = execution
            .nested_calls
            .iter()
            .map(|call| {
                if self.completed.contains(&call.call_id) {
                    json!({"call_id":call.call_id,"delivered":true})
                } else {
                    self.call(call)
                }
            })
            .collect::<Vec<_>>();
        json!({"cell":execution.cell,"output":execution.output,"success":execution.success,"nested_calls":calls,"notifications":execution.notifications.iter().map(|n| json!({"call_id":n.call_id,"text":n.text})).collect::<Vec<_>>()})
    }

    fn call(&self, call: &NestedToolCall) -> Value {
        if let Some(asks) = &self.asks {
            asks.take(&asked_key(&call.call_id));
        }
        let mut fields = Map::new();
        fields.insert("call_id".into(), Value::String(call.call_id.clone()));
        fields.insert("name".into(), Value::String(call.name.clone()));
        if !self.started.contains(&call.call_id) {
            fields.insert("input".into(), call.input.clone());
        }
        let metadata = match &call.metadata {
            None => Value::Null,
            Some(_) => serde_json::to_value(&call.metadata).unwrap_or(Value::Null),
        };
        if let Some(answer) = self
            .answers
            .as_ref()
            .and_then(|answers| answers.take(&call.call_id))
        {
            let output_matches = match (&call.output, answer.get("output")) {
                (ToolOutputBody::Text(text), Some(Value::String(other))) => text == other,
                _ => {
                    answer.get("output")
                        == Some(&serde_json::to_value(&call.output).unwrap_or(Value::Null))
                }
            };
            if output_matches
                && answer.get("structured_result") == Some(&call.structured_result)
                && answer.get("metadata") == Some(&metadata)
            {
                fields.insert("answered".into(), Value::Bool(true));
                fields.insert("success".into(), Value::Bool(call.success));
                fields.insert("started_after_ns".into(), json!(call.started_after_ns));
                fields.insert("duration_ns".into(), json!(call.duration_ns));
                return Value::Object(fields);
            }
        }
        let same_as_structured = match (&call.output, &call.structured_result) {
            (ToolOutputBody::Text(text), Value::String(other)) => text == other,
            (ToolOutputBody::Text(_), _) => false,
            _ => {
                serde_json::to_value(&call.output).unwrap_or(Value::Null) == call.structured_result
            }
        };
        if !same_as_structured {
            if matches!(&call.output, ToolOutputBody::Text(text) if encodes(text, &call.structured_result))
            {
                fields.insert("structured_result".into(), call.structured_result.clone());
            } else if let ToolOutputBody::Text(text) = &call.output
                && let Some(head) = prefix(text, &call.structured_result)
            {
                fields.insert("output_prefix".into(), Value::String(head.to_owned()));
                fields.insert("structured_result".into(), call.structured_result.clone());
            } else {
                let output = match &call.output {
                    ToolOutputBody::Text(text) => Value::String(text.clone()),
                    _ => serde_json::to_value(&call.output).unwrap_or(Value::Null),
                };
                fields.insert("output".into(), output);
                fields.insert("structured_result".into(), call.structured_result.clone());
                share_images(&mut fields);
            }
        } else {
            let output = match &call.output {
                ToolOutputBody::Text(text) => Value::String(text.clone()),
                _ => serde_json::to_value(&call.output).unwrap_or(Value::Null),
            };
            fields.insert("output".into(), output);
        }
        fields.insert("success".into(), Value::Bool(call.success));
        fields.insert("started_after_ns".into(), json!(call.started_after_ns));
        fields.insert("duration_ns".into(), json!(call.duration_ns));
        fields.insert("metadata".into(), metadata);
        Value::Object(fields)
    }
}

#[derive(Default)]
pub struct ReceivedCalls {
    started: HashMap<String, Value>,
    completed: HashMap<String, Value>,
    answers: Option<(Arc<Answers>, String)>,
}

fn call_id(fields: &Map<String, Value>) -> String {
    fields
        .get("call_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn expand_result(fields: &mut Map<String, Value>) -> Result<(), CodeModeHostError> {
    restore_images(fields)?;
    if let Some(head) = fields.remove("output_prefix") {
        let text = joined(head, fields.get("structured_result"))?;
        fields.insert("output".into(), Value::String(text));
        return Ok(());
    }
    match (fields.get("output"), fields.get("structured_result")) {
        (Some(_), Some(_)) => {}
        (Some(output), None) => {
            let output = output.clone();
            fields.insert("structured_result".into(), output);
        }
        (None, Some(structured)) => {
            let text = serde_json::to_string(structured).map_err(error)?;
            fields.insert("output".into(), Value::String(text));
        }
        (None, None) => {
            return Err(error(
                "nested call omits both its output and its structured result",
            ));
        }
    }
    Ok(())
}

impl ReceivedCalls {
    #[must_use]
    pub fn answered(mut self, answers: Arc<Answers>, session_id: impl Into<String>) -> Self {
        self.answers = Some((answers, session_id.into()));
        self
    }

    fn asked(&self, call_id: &str) -> Option<Arc<Value>> {
        self.answers.as_ref().and_then(|(answers, session_id)| {
            answers.take(&answer_key(session_id, &asked_key(call_id)))
        })
    }

    fn expand(&mut self, call: &mut Value) -> Result<(), CodeModeHostError> {
        let Some(fields) = call.as_object_mut() else {
            return Ok(());
        };
        self.asked(&call_id(fields));
        if fields.remove("answered").is_some() {
            let id = call_id(fields);
            let answer = self
                .answers
                .as_ref()
                .and_then(|(answers, session_id)| answers.take(&answer_key(session_id, &id)))
                .ok_or_else(|| {
                    error(format!(
                        "nested call {id} omits a callback result that this brain did not record"
                    ))
                })?;
            if let Value::Object(answer) = Arc::unwrap_or_clone(answer) {
                fields.extend(answer);
            }
        }
        if !fields.contains_key("input") {
            let id = call_id(fields);
            let input = self.started.remove(&id).ok_or_else(|| {
                error(format!(
                    "nested call {id} omits an input that no start update carried"
                ))
            })?;
            fields.insert("input".into(), input);
        }
        expand_result(fields)
    }

    pub fn deliver<'o>(
        &mut self,
        observer: Option<&mut (dyn CodeModeObserver + 'o)>,
        mut update: Value,
    ) -> Result<(), CodeModeHostError> {
        if update.get("await_ms").is_some() {
            return Ok(());
        }
        if let Some(call) = update.get_mut("completed") {
            self.expand(call)?;
            if let Some(observer) = observer {
                let call = serde_json::from_value::<NestedToolCall>(update["completed"].clone())
                    .map_err(error)?;
                observer.update(CodeModeUpdate::NestedCallCompleted(&call));
            }
            if let Some(Value::Object(fields)) = update
                .as_object_mut()
                .and_then(|update| update.remove("completed"))
            {
                self.completed
                    .insert(call_id(&fields), Value::Object(fields));
            }
            return Ok(());
        }
        if let Some(notification) = update.get("notification") {
            if let Some(observer) = observer {
                let notification =
                    serde_json::from_value::<CodeModeNotification>(notification.clone())
                        .map_err(error)?;
                observer.update(CodeModeUpdate::Notification(&notification));
            }
            return Ok(());
        }
        let call_id = update["call_id"]
            .as_str()
            .ok_or_else(|| error("missing update call_id"))?
            .to_owned();
        let asked = self.asked(&call_id);
        if let Some(fields) = update.as_object_mut()
            && fields.remove("asked").is_some()
        {
            let input = asked.ok_or_else(|| {
                error(format!(
                    "nested call {call_id} omits an input that no callback carried"
                ))
            })?;
            fields.insert("input".into(), Arc::unwrap_or_clone(input));
        }
        let name = update["name"]
            .as_str()
            .ok_or_else(|| error("missing update name"))?;
        if let Some(observer) = observer {
            observer.update(CodeModeUpdate::NestedCallStarted {
                call_id: &call_id,
                name,
                input: &update["input"],
            });
        }
        if let Some(input) = update.get_mut("input") {
            self.started.insert(call_id, input.take());
        }
        Ok(())
    }

    pub fn execution(&mut self, execution: &mut Value) -> Result<(), CodeModeHostError> {
        let Some(Value::Array(calls)) = execution.get_mut("nested_calls") else {
            return Ok(());
        };
        for call in calls {
            if call.get("delivered").and_then(Value::as_bool) == Some(true) {
                let id = call.as_object().map(call_id).unwrap_or_default();
                *call = self.completed.remove(&id).ok_or_else(|| {
                    error(format!(
                        "remote reply references nested call {id}, which no update carried"
                    ))
                })?;
            } else {
                self.expand(call)?;
            }
        }
        Ok(())
    }
}

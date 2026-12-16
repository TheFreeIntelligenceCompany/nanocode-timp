use std::collections::BTreeMap;

use nanocode_gatelog::{Block, Status};
use nanocode_gates::{Decided, Extract, Extracted, Intended, Messages, Summarized, Used};
use nanocode_tool_host::{ToolOutput, contract::ToolOutputWire};
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::value::RawValue;

use crate::ToolResultContent;

const SESSION: [&str; 2] = ["template", "rendering"];
const COMPACTION: [&str; 2] = ["compacting", "compacted"];
const NUMBERED: char = '\t';
const LINE: char = '\n';

pub struct ClaudeExtract {
    messages: Messages,
}

impl ClaudeExtract {
    #[must_use]
    pub const fn new(tools: Vec<String>) -> Self {
        Self {
            messages: Messages::new(tools),
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Tagged {
    Unit(String),
    Variant(BTreeMap<String, IgnoredAny>),
}

#[derive(Deserialize)]
struct StatusOnly {
    success: bool,
}

#[derive(Deserialize)]
struct CompactingBody {
    retained: u32,
}

#[derive(Deserialize)]
struct CompactingDecision {
    compacting: CompactingBody,
}

fn compacting_retains_none(raw: &str) -> bool {
    serde_json::from_str::<CompactingDecision>(raw)
        .is_ok_and(|decision| decision.compacting.retained == 0)
}

fn decided_tag(tag: &str, raw: &str) -> Decided {
    if SESSION.contains(&tag) {
        Decided::Template
    } else if tag == "compacted" || (tag == "compacting" && compacting_retains_none(raw)) {
        Decided::Compaction
    } else {
        Decided::Turn
    }
}

fn result_status(raw: &str) -> Result<Status, String> {
    if raw.ends_with(r#","success":true}"#) || raw == r#"{"success":true}"# {
        return Ok(Status::Ok);
    }
    if raw.ends_with(r#","success":false}"#) || raw == r#"{"success":false}"# {
        return Ok(Status::Error);
    }
    let wire: StatusOnly = serde_json::from_str(raw).map_err(|error| error.to_string())?;
    Ok(if wire.success {
        Status::Ok
    } else {
        Status::Error
    })
}

fn written(output: ToolOutput) -> Result<Box<RawValue>, String> {
    let reply = crate::claude_tools::tool_reply(output)?;
    let wire = super::tool_output(&reply.content, reply.is_error, reply.metadata.as_ref())
        .map_err(|error| error.to_string())?;
    serde_json::value::to_raw_value(&wire).map_err(|error| error.to_string())
}

fn numbered(file: &str) -> String {
    file.split(LINE)
        .enumerate()
        .map(|(index, line)| format!("{}{NUMBERED}{line}", index + 1))
        .collect::<Vec<_>>()
        .join("\n")
}

fn unnumbered(text: &str) -> Option<String> {
    let lines = text
        .split(LINE)
        .enumerate()
        .map(|(index, line)| {
            let (number, line) = line.split_once(NUMBERED)?;
            (number.parse::<usize>().ok()? == index + 1).then_some(line)
        })
        .collect::<Option<Vec<_>>>()?;
    Some(lines.join("\n"))
}

fn viewed(status: Status, file: &str) -> Result<Box<RawValue>, String> {
    let wire = super::tool_output(
        &ToolResultContent::Text(numbered(file)),
        status == Status::Error,
        None,
    )
    .map_err(|error| error.to_string())?;
    serde_json::value::to_raw_value(&wire).map_err(|error| error.to_string())
}

impl Extract for ClaudeExtract {
    fn blocks(&self, response: &RawValue) -> Result<Extracted, String> {
        self.messages.blocks(response)
    }

    fn response(&self, blocks: &[Block]) -> Result<Box<RawValue>, String> {
        self.messages.response(blocks)
    }

    fn intended(&self, blocks: &[Block], block: usize) -> Option<Intended> {
        self.messages.intended(blocks, block)
    }

    fn native(&self, blocks: &[Block], block: usize) -> Option<Used> {
        self.messages.native(blocks, block)
    }

    fn tools(&self) -> Option<&[String]> {
        self.messages.tools()
    }

    fn unlisted(&self, id: &str, tool: &str, input: &[u8]) -> Result<Block, String> {
        self.messages.unlisted(id, tool, input)
    }

    fn unlisted_arguments(&self, native: &[u8]) -> Result<Vec<u8>, String> {
        self.messages.unlisted_arguments(native)
    }

    fn result(&self, output: &RawValue) -> Result<(Status, Vec<u8>), String> {
        let status = result_status(output.get())?;
        Ok((status, output.get().as_bytes().to_vec()))
    }

    fn result_bytes<'a>(
        &self,
        output: &'a RawValue,
    ) -> Result<(Status, std::borrow::Cow<'a, [u8]>), String> {
        let status = result_status(output.get())?;
        Ok((status, std::borrow::Cow::Borrowed(output.get().as_bytes())))
    }

    fn content(&self, output: &RawValue) -> Option<(Status, Vec<u8>)> {
        let raw = output.get();
        if raw.starts_with(r#"{"output":""#) {
            if !raw.starts_with(r#"{"output":"1\t"#) {
                return None;
            }
        } else if !raw.contains(r#""output":"1\t"#) {
            return None;
        }
        let wire: ToolOutputWire = serde_json::from_str(output.get()).ok()?;
        let status = if wire.success {
            Status::Ok
        } else {
            Status::Error
        };
        let reply = crate::claude_tools::tool_reply(ToolOutput::from_wire(wire).ok()?).ok()?;
        let ToolResultContent::Text(text) = &reply.content else {
            return None;
        };
        let file = unnumbered(text)?;
        let rebuilt = viewed(status, &file).ok()?;
        (rebuilt.get() == output.get()).then(|| (status, file.into_bytes()))
    }

    fn contained(&self, status: Status, bytes: &[u8]) -> Result<Box<RawValue>, String> {
        let file = std::str::from_utf8(bytes).map_err(|error| error.to_string())?;
        viewed(status, file)
    }

    fn recovered(&self, output: &ToolOutput) -> Option<Box<RawValue>> {
        let structured = serde_json::value::to_raw_value(&output.structured_result()).ok()?;
        let owned = ToolOutput::from_wire(ToolOutputWire {
            output: output.output.clone(),
            success: output.success,
            structured_result: Some(structured),
            metadata: output.metadata.clone(),
            process_trace: output.process_trace().copied().map(Into::into),
        })
        .ok()?;
        written(owned).ok()
    }

    fn failed(&self, text: &str) -> Result<Box<RawValue>, String> {
        written(ToolOutput::error(text))
    }

    fn decided(&self, decision: &RawValue) -> Decided {
        let raw = decision.get().trim_start();
        if let Some(rest) = raw.strip_prefix('"')
            && let Some(end) = rest.find('"')
            && !rest.as_bytes()[..end].contains(&b'\\')
            && rest[end + 1..].trim().is_empty()
        {
            return decided_tag(&rest[..end], raw);
        }
        if let Some(rest) = raw.strip_prefix('{') {
            let rest = rest.trim_start();
            if let Some(key_rest) = rest.strip_prefix('"')
                && let Some(end) = key_rest.find('"')
                && !key_rest.as_bytes()[..end].contains(&b'\\')
                && key_rest[end + 1..].trim_start().starts_with(':')
            {
                let tag = &key_rest[..end];
                if SESSION.contains(&tag) || COMPACTION.contains(&tag) {
                    if let Ok(Tagged::Variant(variant)) = serde_json::from_str::<Tagged>(raw) {
                        if variant.len() != 1 {
                            return Decided::Template;
                        }
                    } else {
                        return Decided::Template;
                    }
                    return decided_tag(tag, raw);
                }
            }
        }
        let tag = match serde_json::from_str::<Tagged>(raw) {
            Ok(Tagged::Unit(tag)) => tag,
            Ok(Tagged::Variant(variant)) if variant.len() == 1 => {
                variant.into_keys().next().unwrap_or_default()
            }
            Ok(Tagged::Variant(_)) | Err(_) => return Decided::Template,
        };
        decided_tag(&tag, raw)
    }

    fn settled_call(&self, decision: &RawValue) -> Option<String> {
        self.messages.settled_call(decision)
    }

    fn clears_round(&self, decision: &RawValue) -> bool {
        self.messages.clears_round(decision)
    }

    fn compaction(&self, decision: &RawValue, response: &RawValue) -> Result<Vec<u8>, String> {
        self.messages.compaction(decision, response)
    }

    fn summary(&self, bytes: &[u8]) -> Result<Summarized, String> {
        self.messages.summary(bytes)
    }

    fn spliced(&self, decision: &serde_json::value::RawValue) -> Vec<serde_json::Value> {
        #[derive(Deserialize)]
        struct Splice {
            from: u32,
            to: u32,
            messages: Vec<serde_json::Value>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum Decision {
            Splice(Splice),
            #[serde(other)]
            Other,
        }
        let Ok(Decision::Splice(splice)) = serde_json::from_str::<Decision>(decision.get()) else {
            return Vec::new();
        };
        if splice.from != 0 || splice.to != 0 {
            return Vec::new();
        }
        let mut items = Vec::new();
        for message in &splice.messages {
            let Some(role) = message.get("role").and_then(|r| r.as_str()) else {
                continue;
            };
            let kind = match role {
                "user" => "user",
                "assistant" => "assistant",
                _ => continue,
            };
            let Some(content) = message.get("content") else {
                continue;
            };
            match content {
                serde_json::Value::String(s) => {
                    items.push(serde_json::json!({"kind": kind, "text": s}));
                }
                serde_json::Value::Array(blocks) => {
                    for block in blocks {
                        let block_type = block.get("type").and_then(|t| t.as_str());
                        match block_type {
                            Some("text") => {
                                if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                                    items.push(serde_json::json!({"kind": kind, "text": text}));
                                }
                            }
                            Some("thinking") => {
                                if let Some(text) = block.get("thinking").and_then(|t| t.as_str()) {
                                    if !text.is_empty() {
                                        items.push(
                                            serde_json::json!({"kind": "reasoning", "text": text}),
                                        );
                                    }
                                }
                            }
                            Some("tool_use") => {
                                let id = block.get("id").and_then(|v| v.as_str()).unwrap_or("");
                                let name = block.get("name").and_then(|v| v.as_str()).unwrap_or("");
                                let input = block
                                    .get("input")
                                    .map(|v| v.to_string())
                                    .unwrap_or_default();
                                items.push(serde_json::json!({
                                    "kind": "tool",
                                    "call_id": id,
                                    "name": name,
                                    "arguments": input,
                                }));
                            }
                            Some("tool_result") => {
                                let call_id = block
                                    .get("tool_use_id")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                let output = match block.get("content") {
                                    Some(serde_json::Value::String(s)) => s.clone(),
                                    Some(other) => other.to_string(),
                                    None => String::new(),
                                };
                                let is_error = block
                                    .get("is_error")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false);
                                items.push(serde_json::json!({
                                    "kind": "tool_result",
                                    "call_id": call_id,
                                    "output": output,
                                    "outcome": if is_error { "failed" } else { "completed" },
                                }));
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        items
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn claude_extract_decided_preserves_compacting_with_retained_messages() {
        let extract = ClaudeExtract::new(vec!["Bash".to_owned()]);
        let keep_some =
            serde_json::value::to_raw_value(&json!({"compacting": {"retained": 3}})).unwrap();
        let keep_none =
            serde_json::value::to_raw_value(&json!({"compacting": {"retained": 0}})).unwrap();
        let compacted =
            serde_json::value::to_raw_value(&json!({"compacted": {"messages": []}})).unwrap();
        let splice = serde_json::value::to_raw_value(
            &json!({"splice": {"from": 0, "to": 2, "messages": []}}),
        )
        .unwrap();

        assert_eq!(extract.decided(&keep_some), Decided::Turn);
        assert_eq!(extract.decided(&keep_none), Decided::Compaction);
        assert_eq!(extract.decided(&compacted), Decided::Compaction);
        assert!(extract.clears_round(&splice));
        assert!(!extract.clears_round(&keep_some));
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn claude_fold_replays_compacting_retained_and_settled_or_spliced_tool_rounds() {
        use std::sync::Arc;

        use nanocode_durability_core::{
            Decision, EffectResult, Fact, FactLog, Input, InputKind, Marker, ModelOut, Outcome,
            StoredFact, TurnStatus, Value as FactValue, fold_facts,
        };
        use nanocode_gatelog::{AtRisk, Codec, MemoryGates, ThinkingRetention};
        use nanocode_gates::{GateConfig, GateFacts, Policy, Tools, Window};
        use nanocode_tool_host::effects::EffectClass;

        use crate::durability::ClaudeFold;

        struct TestTools;
        impl Tools for TestTools {
            fn effect(&self, _tool: &str) -> EffectClass {
                EffectClass::None
            }
        }

        fn raw(value: serde_json::Value) -> Box<RawValue> {
            serde_json::value::to_raw_value(&value).unwrap()
        }

        fn inline(value: serde_json::Value) -> FactValue {
            FactValue::Inline(raw(value))
        }

        fn template_decision() -> StoredFact {
            Fact::Decision(Decision::Backend(raw(json!({
                "template": {
                    "request": {
                        "model": "claude-sonnet-4-6",
                        "max_tokens": 1024,
                        "messages": []
                    },
                    "tool_result_tokens": 4000
                }
            }))))
        }

        fn prompt_input(turn: &str, text: &str) -> StoredFact {
            Fact::Input(Input {
                turn: turn.to_owned(),
                kind: InputKind::Prompt,
                value: inline(json!({"instruction": text})),
                metadata: inline(json!({})),
                hand: None,
                first: None,
                session_id: None,
                item_id: None,
            })
        }

        fn harness_input(turn: &str, decision: serde_json::Value) -> StoredFact {
            Fact::Input(Input {
                turn: turn.to_owned(),
                kind: InputKind::Harness,
                value: inline(decision),
                metadata: inline(json!({})),
                hand: None,
                first: None,
                session_id: None,
                item_id: None,
            })
        }

        fn model_out(turn: &str, response: serde_json::Value) -> StoredFact {
            Fact::ModelOut(ModelOut {
                turn: turn.to_owned(),
                response: inline(response),
                content: None,
                duration_ns: None,
                attempt: None,
                time_to_first_event_ns: None,
                time_to_first_output_ns: None,
                replayed: false,
            })
        }

        fn finished(turn: &str) -> StoredFact {
            Fact::Marker(Marker::Status {
                turn: turn.to_owned(),
                status: TurnStatus::Finished {
                    outcome: Outcome::Completed,
                    result: raw(json!({})),
                    last: 0,
                    cost_usd: None,
                },
            })
        }

        nanocode_platform::block_on(async {
            let store = Arc::new(MemoryGates::new());
            let config = || GateConfig {
                store: Arc::clone(&store) as nanocode_gates::SharedGates,
                policy: Policy {
                    codec: Codec::Plain,
                    at_risk: AtRisk::default(),
                    seen: Window::Turns(100),
                    thinking: ThinkingRetention::Session,
                },
                extract: Arc::new(ClaudeExtract::new(vec!["Read".to_owned()])),
                tools: Arc::new(TestTools),
                workspace: None,
            };

            // 1. Compacting with retained > 0 must preserve earlier messages across reopen.
            let s1 = "claude-compacting-retained";
            let facts1 = vec![
                template_decision(),
                prompt_input("t1", "hello"),
                Fact::Decision(Decision::Backend(raw(json!({"admitted": {"input": 0}})))),
                model_out(
                    "t1",
                    json!({
                        "id": "msg_1",
                        "type": "message",
                        "role": "assistant",
                        "model": "claude-sonnet-4-6",
                        "stop_reason": "end_turn",
                        "usage": {"input_tokens": 10, "output_tokens": 5},
                        "content": [{"type": "text", "text": "world"}]
                    }),
                ),
                finished("t1"),
                prompt_input("t2", "compact now"),
                Fact::Decision(Decision::Backend(raw(json!({"admitted": {"input": 0}})))),
                Fact::Decision(Decision::Backend(raw(json!({"compacting": {"retained": 1}})))),
                model_out(
                    "t2",
                    json!({
                        "id": "msg_2",
                        "type": "message",
                        "role": "assistant",
                        "model": "claude-sonnet-4-6",
                        "stop_reason": "end_turn",
                        "usage": {"input_tokens": 20, "output_tokens": 10},
                        "content": [{"type": "text", "text": "summary"}]
                    }),
                ),
                finished("t2"),
            ];
            let pool = GateFacts::new(config());
            let log = pool.log(s1);
            log.claim().await.unwrap();
            log.append(
                0,
                Box::new(move |_, sink| {
                    let mut last = 0;
                    for fact in facts1 {
                        last = sink.append(fact)?;
                    }
                    Ok(last)
                }),
            )
            .await
            .unwrap();

            let reopened = GateFacts::new(config()).log(s1);
            let folded = fold_facts::<ClaudeFold>(reopened.as_ref()).await;
            if let Err(err) = folded {
                panic!("Compacting {{ retained: 1 }} should fold after reopen: {err}");
            }

            // 2. Rendered via InputKind::Harness + stale EffectResult must not fail replay.
            let s2 = "claude-harness-rendered";
            let facts2 = vec![
                template_decision(),
                prompt_input("t1", "read file"),
                Fact::Decision(Decision::Backend(raw(json!({"admitted": {"input": 0}})))),
                model_out(
                    "t1",
                    json!({
                        "id": "msg_1",
                        "type": "message",
                        "role": "assistant",
                        "model": "claude-sonnet-4-6",
                        "stop_reason": "tool_use",
                        "usage": {"input_tokens": 10, "output_tokens": 5},
                        "content": [{"type": "tool_use", "id": "call_1", "name": "Read", "input": {"file_path": "/a"}}]
                    }),
                ),
                harness_input(
                    "t1",
                    json!({"rendered": {"type": "tool_result", "tool_use_id": "call_1", "content": "ok"}}),
                ),
                Fact::EffectResult(EffectResult {
                    call_id: "call_1".to_owned(),
                    output: inline(json!({"output": "stale", "success": true})),
                    duration_ns: None,
                    status: None,
                    tool: None,
                    structured_result: None,
                }),
                finished("t1"),
            ];
            let pool2 = GateFacts::new(config());
            let log2 = pool2.log(s2);
            log2.claim().await.unwrap();
            log2.append(
                0,
                Box::new(move |_, sink| {
                    let mut last = 0;
                    for fact in facts2 {
                        last = sink.append(fact)?;
                    }
                    Ok(last)
                }),
            )
            .await
            .unwrap();

            let reopened2 = GateFacts::new(config()).log(s2);
            let folded2 = fold_facts::<ClaudeFold>(reopened2.as_ref()).await;
            if let Err(err) = folded2 {
                panic!("Harness rendered + stale EffectResult should fold after reopen: {err}");
            }

            // 3. Splice closing a tool round + stale EffectResult must not fail replay.
            let s3 = "claude-splice-clears-round";
            let facts3 = vec![
                template_decision(),
                prompt_input("t1", "read file"),
                Fact::Decision(Decision::Backend(raw(json!({"admitted": {"input": 0}})))),
                model_out(
                    "t1",
                    json!({
                        "id": "msg_1",
                        "type": "message",
                        "role": "assistant",
                        "model": "claude-sonnet-4-6",
                        "stop_reason": "tool_use",
                        "usage": {"input_tokens": 10, "output_tokens": 5},
                        "content": [{"type": "tool_use", "id": "call_2", "name": "Read", "input": {"file_path": "/b"}}]
                    }),
                ),
                Fact::Decision(Decision::Backend(raw(json!({
                    "splice": {
                        "from": 0,
                        "to": 2,
                        "messages": [{"role": "user", "content": [{"type": "text", "text": "replaced"}]}]
                    }
                })))),
                Fact::EffectResult(EffectResult {
                    call_id: "call_2".to_owned(),
                    output: inline(json!({"output": "stale", "success": true})),
                    duration_ns: None,
                    status: None,
                    tool: None,
                    structured_result: None,
                }),
                finished("t1"),
            ];
            let pool3 = GateFacts::new(config());
            let log3 = pool3.log(s3);
            log3.claim().await.unwrap();
            log3.append(
                0,
                Box::new(move |_, sink| {
                    let mut last = 0;
                    for fact in facts3 {
                        last = sink.append(fact)?;
                    }
                    Ok(last)
                }),
            )
            .await
            .unwrap();

            let reopened3 = GateFacts::new(config()).log(s3);
            let folded3 = fold_facts::<ClaudeFold>(reopened3.as_ref()).await;
            if let Err(err) = folded3 {
                panic!("Splice + stale EffectResult should fold after reopen: {err}");
            }
        });
    }
}

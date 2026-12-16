use crate::driver::payload_model;
use crate::fold::AntigravityDecision;
use crate::harness::FAMILY;
use nanocode_agent_core::{
    HarnessFamily, SessionCheckpoint, Thinking,
    backend::TranscriptBuilder,
    input::PromptMessage,
    session::{ToolOutcome, TranscriptItem},
};
use nanocode_backend_antigravity_client::Content;
use nanocode_durability::facts::{Fact, ModelOut};
use nanocode_durability::{
    AdmittedTurn, CheckpointFormat, EncodedPayload, Error, FormatFuture, PayloadReader, Result,
    SeedFact, SessionRecord,
};
use serde_json::Value;
use std::collections::HashSet;

pub const FORMAT: &str = "antigravity.v1";

const MODEL_CALL: &str = "model_call";

const REQUEST_OPEN: &str = "<USER_REQUEST>\n";
const REQUEST_CLOSE: &str = "\n</USER_REQUEST>";
const SYSTEM: &str = "<SYSTEM_MESSAGE>";
const SUMMARY: &str = "<CONTEXT_SUMMARY>";
const UNKNOWN: &str = "outcome is unknown";
const INTERRUPTED: &str = "outcome unknown";

pub struct AntigravityCheckpointFormat;

pub(crate) fn user_text(text: &str) -> Option<String> {
    if text.contains(SYSTEM) || text.starts_with(SUMMARY) {
        return None;
    }
    let Some(request) = text.strip_prefix(REQUEST_OPEN) else {
        return Some(text.to_owned());
    };
    Some(
        request
            .split_once(REQUEST_CLOSE)
            .map_or(request, |(request, _)| request)
            .to_owned(),
    )
}

pub(crate) fn requested_text(text: &str) -> Option<String> {
    let request = text.strip_prefix(REQUEST_OPEN)?;
    Some(
        request
            .split_once(REQUEST_CLOSE)
            .map_or(request, |(request, _)| request)
            .to_owned(),
    )
}

fn result(response: &Value) -> (String, ToolOutcome) {
    let (key, body) = response
        .as_object()
        .and_then(|map| map.iter().next())
        .map_or(("output", String::new()), |(key, value)| {
            (
                key.as_str(),
                value
                    .as_str()
                    .map_or_else(|| value.to_string(), str::to_owned),
            )
        });
    let outcome = match key {
        "error" if body.contains(UNKNOWN) || body.contains(INTERRUPTED) => ToolOutcome::Unknown,
        "error" => ToolOutcome::Failed,
        _ => ToolOutcome::Completed,
    };
    (body, outcome)
}

fn contents(checkpoint: &Value) -> Vec<Content> {
    checkpoint
        .get("contents")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter_map(|content| serde_json::from_value::<Content>(content.clone()).ok())
        .collect()
}

pub(crate) fn transcript_items(contents: &[Content]) -> Vec<TranscriptItem> {
    let mut items = Vec::new();
    let mut open: Vec<String> = Vec::new();
    for (index, content) in contents.iter().enumerate() {
        let mut answered = 0;
        for (position, part) in content.parts.iter().enumerate() {
            if let Some(call) = &part.function_call {
                let call_id = call
                    .id
                    .clone()
                    .unwrap_or_else(|| format!("call-{index}-{position}"));
                open.push(call_id.clone());
                items.push(TranscriptItem::Tool {
                    call_id,
                    arguments: call.args.to_string(),
                    name: call.name.clone(),
                    parent_call_id: None,
                });
            } else if let Some(response) = &part.function_response {
                let call_id = response.id.clone().unwrap_or_else(|| {
                    open.get(answered)
                        .cloned()
                        .unwrap_or_else(|| format!("result-{index}-{position}"))
                });
                answered += 1;
                let (body, outcome) = result(&response.response);
                items.push(TranscriptItem::tool_result(call_id, &body, outcome));
            } else if let Some(text) = part.text.as_deref().filter(|text| !text.is_empty()) {
                match (content.role.as_str(), part.is_thought()) {
                    ("model", true) => items.push(TranscriptItem::Reasoning(text.to_owned())),
                    ("model", false) => items.push(TranscriptItem::Assistant(text.to_owned())),
                    _ => items.extend(user_text(text).map(TranscriptItem::User)),
                }
            }
        }
        if content.role == "user" && answered > 0 {
            open.clear();
        }
        if content.role == "model" && content.calls().next().is_none() {
            open.clear();
        }
    }
    items
}

pub(crate) fn prompt_messages(contents: &[Content]) -> Vec<PromptMessage> {
    let mut builder = TranscriptBuilder::default();
    for content in contents {
        for part in content.parts.iter() {
            if part.is_thought() {
                continue;
            }
            if let Some(call) = &part.function_call {
                builder.tool_call(&call.name, &call.args.to_string());
            } else if let Some(response) = &part.function_response {
                builder.tool_result(&response.name, &result(&response.response).0);
            } else if let Some(text) = &part.text {
                match content.role.as_str() {
                    "model" => builder.assistant(text),
                    _ => {
                        if let Some(text) = user_text(text) {
                            builder.user(&text);
                        }
                    }
                }
            }
        }
    }
    builder.finish()
}

impl CheckpointFormat for AntigravityCheckpointFormat {
    fn family(&self) -> HarnessFamily {
        HarnessFamily::new(FAMILY)
    }

    fn owns(&self, checkpoint: &Value) -> bool {
        checkpoint.get("format").and_then(Value::as_str) == Some(FORMAT)
            || crate::pages::paged(checkpoint)
    }

    fn hydrate<'a>(
        &'a self,
        reader: PayloadReader<'a>,
        stored: Value,
    ) -> FormatFuture<'a, Result<Value>> {
        Box::pin(async move {
            let mut read = HashSet::new();
            Ok(crate::pages::hydrate(reader, stored, &mut read).await?.0)
        })
    }

    fn hydrate_noting<'a>(
        &'a self,
        reader: PayloadReader<'a>,
        stored: Value,
        read: &'a mut HashSet<String>,
    ) -> FormatFuture<'a, Result<Value>> {
        Box::pin(async move { Ok(crate::pages::hydrate(reader, stored, read).await?.0) })
    }

    fn hydrate_continuation<'a>(
        &'a self,
        reader: PayloadReader<'a>,
        continuation: Value,
    ) -> FormatFuture<'a, Result<Option<Value>>> {
        self.hydrate_owned(reader, continuation)
    }

    fn hydrate_cursor<'a>(
        &'a self,
        reader: PayloadReader<'a>,
        continuation: Value,
    ) -> FormatFuture<'a, Result<Option<Value>>> {
        self.hydrate_owned(reader, continuation)
    }

    fn encode(&self, checkpoint: Value) -> Result<EncodedPayload> {
        match checkpoint {
            Value::Object(object)
                if object.get("format").and_then(Value::as_str) == Some(FORMAT) =>
            {
                crate::pages::encode_whole(object)
            }
            checkpoint => EncodedPayload::encode(&checkpoint),
        }
    }

    fn session_checkpoint(
        &self,
        record: &SessionRecord,
        mut checkpoint: Value,
    ) -> Result<SessionCheckpoint> {
        let model = payload_model(&checkpoint).unwrap_or_else(|| record.model.clone());
        let thinking = checkpoint_thinking(record, &checkpoint)?;
        if let Some(map) = checkpoint.as_object_mut() {
            map.insert("operation".to_owned(), Value::Null);
            map.insert("progress".to_owned(), Value::Null);
        }
        Ok(SessionCheckpoint::native(
            record.session_id.clone(),
            model,
            thinking,
            record.lineage.clone(),
            record.session_id.clone(),
            None,
            true,
            checkpoint,
        ))
    }

    fn thinking(&self, record: &SessionRecord, checkpoint: &Value) -> Result<Thinking> {
        checkpoint_thinking(record, checkpoint)
    }

    fn transcript(&self, checkpoint: &Value, _turns: &[AdmittedTurn<'_>]) -> Vec<TranscriptItem> {
        transcript_items(&contents(checkpoint))
    }

    fn unfinished_facts<'a>(
        &'a self,
        reader: PayloadReader<'a>,
        checkpoint: Option<&'a Value>,
        unfinished: &'a nanocode_durability::UnfinishedTurn,
    ) -> FormatFuture<'a, Result<Option<nanocode_durability::UnfinishedFacts>>> {
        Box::pin(async move {
            let Some(continuation) = unfinished.continuation.clone() else {
                let mut turn = Vec::new();
                for steer in &unfinished.steers {
                    turn.push(steered(&unfinished.turn, steer)?);
                }
                return Ok(Some(nanocode_durability::UnfinishedFacts {
                    settled: Vec::new(),
                    turn,
                }));
            };
            let snapshot = self
                .hydrate_continuation(reader, continuation)
                .await?
                .ok_or_else(|| {
                    Error::InvalidState(
                        "an antigravity unfinished turn holds another format's continuation"
                            .to_owned(),
                    )
                })?;
            unfinished_facts(checkpoint, &snapshot, unfinished).map(Some)
        })
    }

    fn seed_facts(
        &self,
        turn: &str,
        checkpoint: &Value,
        _prompted: &[SeedFact],
    ) -> Result<Option<Vec<SeedFact>>> {
        let checkpoint =
            serde_json::value::to_raw_value(checkpoint).map_err(Error::InvalidPayload)?;
        let seed = crate::fold::AntigravityFold::seeded(&checkpoint).map_err(|error| {
            Error::InvalidState(format!("an antigravity checkpoint seeds no facts: {error}"))
        })?;
        let decided = |decision| decided(turn, decision);
        let mut facts = Vec::new();
        if let Some((model, thinking)) = seed.settings {
            facts.push(decided(AntigravityDecision::Settings { model, thinking })?);
        }
        let counted = seed.counters.and_then(counted);
        if let Some(counters) = counted {
            let reply = crate::fold::Reply {
                call: 0,
                parts: Vec::new(),
                ids: Vec::new(),
                counters: Some(counters),
            };
            facts.push(Fact::ModelOut(ModelOut {
                turn: turn.to_owned(),
                response: serde_json::value::to_raw_value(&reply).map_err(Error::InvalidPayload)?,
                content: None,
                duration_ns: None,
                attempt: None,
                time_to_first_event_ns: None,
                time_to_first_output_ns: None,
                replayed: false,
            }));
        }
        if !seed.requests.is_empty() {
            facts.push(decided(AntigravityDecision::Requests(seed.requests))?);
        }
        if !seed.contents.is_empty() || counted.is_some() {
            facts.push(decided(AntigravityDecision::Splice {
                from: 0,
                to: u32::from(counted.is_some()),
                contents: seed.contents,
            })?);
        }
        assert!(
            facts.len() <= 4,
            "an antigravity seed holds settings, counters, requests and contents"
        );
        Ok(Some(facts))
    }
}

fn decided(turn: &str, decision: AntigravityDecision) -> Result<SeedFact> {
    let fact = crate::record::decided_by(true, turn, decision)
        .map_err(|error| Error::InvalidState(format!("an antigravity seed fact: {error}")))?;
    fact.try_map(
        |value| Ok(value.clone()),
        |decision| serde_json::value::to_raw_value(decision).map_err(Error::InvalidPayload),
    )
}

fn based(checkpoint: &Value) -> Result<crate::fold::Seed> {
    let checkpoint = serde_json::value::to_raw_value(checkpoint).map_err(Error::InvalidPayload)?;
    crate::fold::AntigravityFold::seeded(&checkpoint).map_err(|error| {
        Error::InvalidState(format!(
            "an antigravity checkpoint holds no contents: {error}"
        ))
    })
}

fn steered(turn: &str, steer: &nanocode_durability::UnfinishedSteer) -> Result<SeedFact> {
    use nanocode_durability::facts::{Input, InputKind};
    let raw = |value: &Value| serde_json::value::to_raw_value(value).map_err(Error::InvalidPayload);
    Ok(Fact::Input(Input {
        turn: turn.to_owned(),
        kind: InputKind::Steer {
            message_id: steer.message_id.clone(),
        },
        value: raw(&steer.input)?,
        metadata: raw(&Value::Null)?,
        hand: None,
        first: None,
        session_id: None,
        item_id: None,
    }))
}

fn unfinished_facts(
    checkpoint: Option<&Value>,
    snapshot: &Value,
    unfinished: &nanocode_durability::UnfinishedTurn,
) -> Result<nanocode_durability::UnfinishedFacts> {
    use nanocode_durability::facts::EffectResult;
    let invalid =
        |what: &str| Error::InvalidState(format!("an antigravity unfinished turn: {what}"));
    let turn = &unfinished.turn;
    if unfinished
        .steps
        .iter()
        .any(|step| step.kind != MODEL_CALL || step.output.is_some())
    {
        return Err(invalid(
            "it holds a step other than its model call in flight",
        ));
    }
    let progress: crate::driver::Progress =
        serde_json::from_value(snapshot["progress"].clone()).map_err(Error::InvalidPayload)?;
    let steers = unfinished.steers.iter().filter(|steer| {
        !progress
            .steers
            .iter()
            .any(|(index, _)| *index == steer.index)
    });
    let settled = checkpoint
        .map(based)
        .transpose()?
        .map(|seed| seed.contents)
        .unwrap_or_default();
    let inflight = based(snapshot)?;
    let contents = &inflight.contents;
    if contents.len() <= settled.len() || !contents.starts_with(&settled) {
        return Err(invalid("its continuation does not extend its checkpoint"));
    }
    let (sent, reply) = match contents.split_last() {
        Some((last, sent)) if last.role == "model" && sent.len() > settled.len() => {
            (sent, Some(last))
        }
        _ => (contents.as_slice(), None),
    };
    let prompt: nanocode_agent_core::input::Prompt =
        serde_json::from_value(unfinished.prompt.clone()).map_err(Error::InvalidPayload)?;
    let text = crate::driver::prompt_text(&prompt.instruction);
    let prompted = crate::record::decision((&settled, Some(&text)), sent, true)
        .map_err(|error| invalid(&error.to_string()))?
        .ok_or_else(|| invalid("its continuation does not open with its prompt"))?;
    let mut facts = vec![decided(turn, prompted)?];
    let Some(reply) = reply else {
        let settled = match inflight.counters {
            Some(counters) => resumed(turn, counters, settled.len())?,
            None => Vec::new(),
        };
        for steer in steers {
            facts.push(steered(turn, steer)?);
        }
        return Ok(nanocode_durability::UnfinishedFacts {
            settled,
            turn: facts,
        });
    };
    let counters = inflight
        .counters
        .map(|counters| crate::fold::Counters {
            usage: progress.usage,
            instruction_revision: progress.instruction_revision,
            ..counters
        })
        .ok_or_else(|| invalid("it holds no counters"))?;
    let ids = crate::record::call_ids(turn, counters.calls.saturating_sub(1), &reply.parts);
    let mut response = serde_json::to_value(crate::fold::Reply {
        call: progress.calls,
        parts: reply.parts.to_vec(),
        ids: ids.clone(),
        counters: Some(counters),
    })
    .map_err(Error::InvalidPayload)?;
    response["output_tokens"] = progress.usage.output.into();
    let model_out = unfinished.first + facts.len() as u64;
    facts.push(Fact::ModelOut(ModelOut {
        turn: turn.clone(),
        response: serde_json::value::to_raw_value(&response).map_err(Error::InvalidPayload)?,
        content: None,
        duration_ns: None,
        attempt: None,
        time_to_first_event_ns: None,
        time_to_first_output_ns: None,
        replayed: false,
    }));
    let moved = serde_json::value::to_raw_value(&nanocode_tool_host::contract::ToolOutputWire {
        output: nanocode_tool_host::contract::ToolOutputBody::Text(crate::turn::MOVED.to_owned()),
        success: false,
        structured_result: None,
        metadata: Some(
            serde_json::value::RawValue::from_string(crate::fold::FORMATTED.to_owned())
                .map_err(Error::InvalidPayload)?,
        ),
        process_trace: None,
    })
    .map_err(Error::InvalidPayload)?;
    let calls = reply
        .parts
        .iter()
        .enumerate()
        .filter_map(|(block, part)| Some((block, part.function_call.as_ref()?.name.clone())));
    for (id, (block, tool)) in ids.into_iter().zip(calls) {
        if nanocode_gates::cells::replayed(&tool) {
            facts.push(Fact::Intent(nanocode_durability::facts::Intent {
                turn: Some(turn.clone()),
                call_id: id,
                tool,
                target: nanocode_durability::facts::IntentTarget::ToolUse(
                    nanocode_durability::facts::BlockRef {
                        model_out,
                        block: u32::try_from(block)
                            .map_err(|_| invalid("its reply holds more parts than u32 counts"))?,
                    },
                ),
                cell: false,
            }));
            continue;
        }
        facts.push(Fact::EffectResult(EffectResult {
            call_id: id,
            output: moved.clone(),
            duration_ns: None,
            status: None,
            tool: None,
            structured_result: None,
        }));
    }
    for steer in steers {
        facts.push(steered(turn, steer)?);
    }
    Ok(nanocode_durability::UnfinishedFacts {
        settled: Vec::new(),
        turn: facts,
    })
}

fn counted(mut counters: crate::fold::Counters) -> Option<crate::fold::Counters> {
    if counters.executions == 0 {
        return None;
    }
    counters.executions -= 1;
    Some(counters)
}

fn resumed(turn: &str, counters: crate::fold::Counters, held: usize) -> Result<Vec<SeedFact>> {
    let reply = crate::fold::Reply {
        call: 0,
        parts: Vec::new(),
        ids: Vec::new(),
        counters: Some(counters),
    };
    let at = u32::try_from(held).map_err(|error| Error::InvalidState(error.to_string()))?;
    Ok(vec![
        Fact::ModelOut(ModelOut {
            turn: turn.to_owned(),
            response: serde_json::value::to_raw_value(&reply).map_err(Error::InvalidPayload)?,
            content: None,
            duration_ns: None,
            attempt: None,
            time_to_first_event_ns: None,
            time_to_first_output_ns: None,
            replayed: false,
        }),
        decided(
            turn,
            AntigravityDecision::Splice {
                from: at,
                to: at + 1,
                contents: Vec::new(),
            },
        )?,
    ])
}

impl AntigravityCheckpointFormat {
    fn hydrate_owned<'a>(
        &'a self,
        reader: PayloadReader<'a>,
        continuation: Value,
    ) -> FormatFuture<'a, Result<Option<Value>>> {
        let owned = self.owns(&continuation);
        Box::pin(async move {
            if !owned {
                return Ok(None);
            }
            let mut read = HashSet::new();
            Ok(Some(
                crate::pages::hydrate(reader, continuation, &mut read)
                    .await?
                    .0,
            ))
        })
    }
}

fn checkpoint_thinking(record: &SessionRecord, checkpoint: &Value) -> Result<Thinking> {
    match checkpoint.get("thinking") {
        None | Some(Value::Null) => Ok(record.model.default_thinking()),
        Some(thinking) => serde_json::from_value(thinking.clone()).map_err(|error| {
            Error::InvalidState(format!("antigravity checkpoint thinking: {error}"))
        }),
    }
}

use std::{borrow::Cow, collections::HashSet};

use nanocode_agent_core::{
    HarnessFamily, ServiceTier, SessionCheckpoint, Thinking,
    session::{ToolOutcome, TranscriptItem},
};
use nanocode_durability::facts::DurableFold as _;
use nanocode_durability::{
    AdmittedTurn, Advanced, Checkpoint, CheckpointFormat, EncodedPayload, Error, FormatFuture,
    Hydrated, PayloadReader, Previous, RenderCheckpoint, Result, SeedFact, SessionRecord,
    UnfinishedFacts, UnfinishedTurn,
};
use serde::Deserialize as _;
use serde_json::Value;

use crate::{
    CodexCheckpointExt as _,
    client::{
        ContentItem, FunctionOutputBody, MessageRole, ResponseItem, responses::ReasoningSummary,
    },
    durability::context,
    session::SessionSnapshot,
};

pub struct CodexCheckpointFormat;

fn seed(turn: &str, decision: crate::durability::CodexDecision) -> Result<SeedFact> {
    let fact = crate::model::run::facts::decided_by(true, turn, decision)
        .map_err(|error| Error::InvalidState(format!("a Codex seed fact: {error}")))?;
    fact.try_map(
        |value| Ok(value.clone()),
        |decision| serde_json::value::to_raw_value(decision).map_err(Error::InvalidPayload),
    )
}

impl CheckpointFormat for CodexCheckpointFormat {
    fn family(&self) -> HarnessFamily {
        HarnessFamily::Codex
    }

    fn owns(&self, checkpoint: &Value) -> bool {
        checkpoint.get("provider").is_none() && checkpoint.get("format").is_none()
    }

    fn hydrate<'a>(
        &'a self,
        reader: PayloadReader<'a>,
        stored: Value,
    ) -> FormatFuture<'a, Result<Value>> {
        Box::pin(async move { hydrate(reader, stored, &mut HashSet::new()).await })
    }

    fn hydrate_noting<'a>(
        &'a self,
        reader: PayloadReader<'a>,
        stored: Value,
        read: &'a mut HashSet<String>,
    ) -> FormatFuture<'a, Result<Value>> {
        Box::pin(hydrate(reader, stored, read))
    }

    fn hydrate_typed<'a>(
        &'a self,
        reader: PayloadReader<'a>,
        stored: Value,
        read: &'a mut HashSet<String>,
    ) -> FormatFuture<'a, Result<(Checkpoint, Option<Hydrated>)>> {
        Box::pin(async move {
            let saved: context::Snapshot =
                serde_json::from_value(stored).map_err(Error::InvalidPayload)?;
            let (hydrated, keys) = context::load_hydrated_with_keys(reader, saved).await?;
            read.extend(keys);
            let (checkpoint, hydrated) = typed(hydrated)?;
            Ok((checkpoint, Some(hydrated)))
        })
    }

    fn advance_typed<'a>(
        &'a self,
        reader: PayloadReader<'a>,
        stored: Value,
        read: &'a mut HashSet<String>,
        previous: Previous,
    ) -> FormatFuture<'a, Result<Advanced>> {
        Box::pin(advance(reader, stored, read, previous))
    }

    fn hydrate_continuation<'a>(
        &'a self,
        reader: PayloadReader<'a>,
        continuation: Value,
    ) -> FormatFuture<'a, Result<Option<Value>>> {
        Box::pin(async move {
            let history = context::continuation_history(reader, continuation).await?;
            Ok(Some(serde_json::json!({ "history": history })))
        })
    }

    fn encode(&self, checkpoint: Value) -> Result<EncodedPayload> {
        let snapshot: SessionSnapshot =
            serde_json::from_value(checkpoint).map_err(Error::InvalidPayload)?;
        Ok(context::prepare_snapshot(snapshot, &HashSet::new())?.payload)
    }

    fn session_checkpoint(
        &self,
        record: &SessionRecord,
        checkpoint: Value,
    ) -> Result<SessionCheckpoint> {
        let snapshot: SessionSnapshot =
            serde_json::from_value(checkpoint).map_err(Error::InvalidPayload)?;
        SessionCheckpoint::codex(
            record.session_id.clone(),
            record.lineage.clone(),
            record.model.default_thinking(),
            snapshot,
        )
        .map_err(|error| Error::InvalidState(error.to_string()))
    }

    fn thinking(&self, record: &SessionRecord, checkpoint: &Value) -> Result<Thinking> {
        match checkpoint
            .get("thinking")
            .filter(|thinking| !thinking.is_null())
        {
            Some(thinking) => Thinking::deserialize(thinking).map_err(Error::InvalidPayload),
            None => Ok(record.model.default_thinking()),
        }
    }

    fn service_tier(&self, checkpoint: &Value) -> Result<Option<ServiceTier>> {
        match checkpoint
            .get("service_tier")
            .filter(|tier| !tier.is_null())
        {
            Some(tier) => ServiceTier::deserialize(tier)
                .map(Some)
                .map_err(Error::InvalidPayload),
            None => Ok(Some(ServiceTier::Standard)),
        }
    }

    fn seed_facts(
        &self,
        turn: &str,
        checkpoint: &Value,
        prompted: &[SeedFact],
    ) -> Result<Option<Vec<SeedFact>>> {
        let snapshot: SessionSnapshot =
            serde_json::from_value(checkpoint.clone()).map_err(Error::InvalidPayload)?;
        let mut fold = crate::durability::CodexFold::default();
        for (seq, fact) in (1..).zip(prompted) {
            let fact = fact.try_map(
                |value| Ok(value.clone()),
                |decision| serde_json::from_str(decision.get()).map_err(Error::InvalidPayload),
            )?;
            fold.apply(seq, fact.seen()).map_err(|error| {
                Error::InvalidState(format!("a Codex session's carried turn: {error}"))
            })?;
        }
        let prompts = u32::try_from(fold.history().len())
            .map_err(|error| Error::InvalidState(format!("a Codex history index: {error}")))?;
        let cleared = (prompts > 0).then_some(crate::durability::CodexDecision::Splice {
            from: 0,
            to: prompts,
            items: Vec::new(),
        });
        cleared
            .into_iter()
            .chain(snapshot.seeded())
            .map(|decision| seed(turn, decision))
            .collect::<Result<Vec<_>>>()
            .map(Some)
    }

    fn unfinished_facts<'a>(
        &'a self,
        reader: PayloadReader<'a>,
        checkpoint: Option<&'a Value>,
        unfinished: &'a UnfinishedTurn,
    ) -> FormatFuture<'a, Result<Option<UnfinishedFacts>>> {
        Box::pin(async move {
            let compacted = checkpoint
                .and_then(|checkpoint| checkpoint["history"].as_array())
                .and_then(|history| history.last())
                .is_some_and(|item| item["type"] == COMPACTION);
            let mut turn = Vec::new();
            if unfinished.continuation.is_none() && compacted {
                let from = checkpoint
                    .and_then(|checkpoint| checkpoint["history"].as_array())
                    .map_or(0, Vec::len);
                let from = u32::try_from(from).map_err(|error| {
                    Error::InvalidState(format!("a Codex unfinished turn: {error}"))
                })?;
                turn.push(seed(
                    &unfinished.turn,
                    crate::durability::CodexDecision::Splice {
                        from,
                        to: from + 1,
                        items: Vec::new(),
                    },
                )?);
            }
            turn.extend(unfinished_facts(reader, checkpoint, unfinished).await?);
            Ok(Some(UnfinishedFacts {
                settled: Vec::new(),
                turn,
            }))
        })
    }

    fn transcript(&self, checkpoint: &Value, _turns: &[AdmittedTurn<'_>]) -> Vec<TranscriptItem> {
        let mut items = Vec::new();
        for item in checkpoint["history"].as_array().into_iter().flatten() {
            transcript_item(item, &mut items);
        }
        items
    }

    fn thinking_typed(
        &self,
        record: &SessionRecord,
        head: &Value,
        _hydrated: &Hydrated,
    ) -> Option<Result<Thinking>> {
        Some(self.thinking(record, head))
    }

    fn service_tier_typed(
        &self,
        head: &Value,
        _hydrated: &Hydrated,
    ) -> Option<Result<Option<ServiceTier>>> {
        Some(self.service_tier(head))
    }

    fn transcript_typed(
        &self,
        hydrated: &Hydrated,
        _turns: &[AdmittedTurn<'_>],
    ) -> Option<Vec<TranscriptItem>> {
        let hydrated = hydrated.get::<context::HydratedSnapshot>()?;
        let history = hydrated.snapshot.history_from(0);
        let mut items = Vec::with_capacity(history.size_hint().0);
        for item in history {
            transcript_response_item(item, &mut items);
        }
        Some(items)
    }
}

fn transcript_response_item(item: &ResponseItem, items: &mut Vec<TranscriptItem>) {
    match item {
        ResponseItem::Message { role, content, .. } => {
            for part in content {
                match (role, part) {
                    (MessageRole::User, ContentItem::InputText { text })
                        if !text.is_empty() && !is_injected_context(text) =>
                    {
                        items.push(TranscriptItem::User(text.as_ref().into()));
                    }
                    (
                        MessageRole::Assistant,
                        ContentItem::OutputText { text, .. } | ContentItem::InputText { text },
                    ) if !text.is_empty() => {
                        items.push(TranscriptItem::Assistant(text.as_ref().into()));
                    }
                    _ => {}
                }
            }
        }
        ResponseItem::Reasoning { summary, .. } => {
            for ReasoningSummary::SummaryText { text } in summary {
                if !text.is_empty() {
                    items.push(TranscriptItem::Reasoning(text.as_ref().into()));
                }
            }
        }
        ResponseItem::FunctionCall {
            call_id,
            name,
            arguments,
            ..
        } => items.push(TranscriptItem::Tool {
            call_id: call_id.as_ref().into(),
            name: name.as_ref().into(),
            arguments: arguments.as_ref().into(),
            parent_call_id: None,
        }),
        ResponseItem::CustomToolCall {
            call_id,
            name,
            input,
            ..
        } => items.push(TranscriptItem::Tool {
            call_id: call_id.as_ref().into(),
            name: name.as_ref().into(),
            arguments: input.as_ref().into(),
            parent_call_id: None,
        }),
        ResponseItem::FunctionCallOutput {
            call_id, output, ..
        }
        | ResponseItem::CustomToolCallOutput {
            call_id, output, ..
        } => {
            let output_text = match output {
                FunctionOutputBody::Text(text) => Cow::Borrowed(text.as_ref()),
                FunctionOutputBody::Content(parts) => {
                    Cow::Owned(serde_json::to_string(parts).unwrap_or_default())
                }
            };
            let outcome = if output_text.contains("outcome unknown") {
                ToolOutcome::Unknown
            } else {
                ToolOutcome::Completed
            };
            items.push(TranscriptItem::tool_result(
                call_id.as_ref(),
                &output_text,
                outcome,
            ));
        }
        _ => {}
    }
}

fn transcript_item(item: &Value, items: &mut Vec<TranscriptItem>) {
    match item["type"].as_str() {
        Some("message") => {
            let role = item["role"].as_str();
            for content in item["content"].as_array().into_iter().flatten() {
                let Some(text) = content["text"].as_str().filter(|text| !text.is_empty()) else {
                    continue;
                };
                match (role, content["type"].as_str()) {
                    (Some("user"), Some("input_text")) if !is_injected_context(text) => {
                        items.push(TranscriptItem::User(text.into()));
                    }
                    (Some("assistant"), _) => {
                        items.push(TranscriptItem::Assistant(text.into()));
                    }
                    _ => {}
                }
            }
        }
        Some("reasoning") => {
            for summary in item["summary"].as_array().into_iter().flatten() {
                if let Some(text) = summary["text"].as_str().filter(|text| !text.is_empty()) {
                    items.push(TranscriptItem::Reasoning(text.into()));
                }
            }
        }
        Some("function_call") => items.push(TranscriptItem::Tool {
            call_id: item["call_id"].as_str().unwrap_or_default().into(),
            name: item["name"].as_str().unwrap_or_default().into(),
            arguments: item["arguments"].as_str().unwrap_or_default().into(),
            parent_call_id: None,
        }),
        Some("custom_tool_call") => items.push(TranscriptItem::Tool {
            call_id: item["call_id"].as_str().unwrap_or_default().into(),
            name: item["name"].as_str().unwrap_or_default().into(),
            arguments: item["input"].as_str().unwrap_or_default().into(),
            parent_call_id: None,
        }),
        Some("function_call_output" | "custom_tool_call_output") => {
            let output = item["output"]
                .as_str()
                .map_or_else(|| item["output"].to_string(), str::to_owned);
            let outcome = if output.contains("outcome unknown") {
                ToolOutcome::Unknown
            } else {
                ToolOutcome::Completed
            };
            items.push(TranscriptItem::tool_result(
                item["call_id"].as_str().unwrap_or_default(),
                &output,
                outcome,
            ));
        }
        _ => {}
    }
}

const MODEL_CALL: &str = "model_call";
const COMPACTION: &str = "compaction";
const TOOL_CALL: &str = "tool_call";

fn step_index(key: &str) -> Option<u32> {
    key.strip_prefix("model-")?.parse().ok()
}

fn items<T: serde::de::DeserializeOwned>(values: &[Value]) -> Result<Vec<T>> {
    values
        .iter()
        .cloned()
        .map(serde_json::from_value)
        .collect::<std::result::Result<_, _>>()
        .map_err(Error::InvalidPayload)
}

fn steer_input(turn: &str, steer: &nanocode_durability::UnfinishedSteer) -> Result<SeedFact> {
    use nanocode_durability::facts::{Fact, Input, InputKind};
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

fn steer_items(
    turn: &str,
    steer: &nanocode_durability::UnfinishedSteer,
) -> Result<Vec<crate::client::ResponseItem>> {
    let prompt: nanocode_agent_core::input::Prompt =
        serde_json::from_value(steer.input.clone()).map_err(Error::InvalidPayload)?;
    let content = crate::durability::fold::text_content(&prompt.instruction).ok_or_else(|| {
        Error::InvalidState("a Codex unfinished turn holds a steer with media".to_owned())
    })?;
    Ok(crate::model::prompt_messages(&prompt, content)
        .into_iter()
        .enumerate()
        .map(|(at, mut item)| {
            if let Some(prefix) = item.id_prefix() {
                let name = format!("{turn}/{}/{at}", steer.index);
                let mut bytes = *nanocode_platform::Uuid::new_v5(
                    &nanocode_platform::Uuid::from_u128(0),
                    name.as_bytes(),
                )
                .as_bytes();
                bytes[6] = (bytes[6] & 0x0f) | 0x70;
                item.set_id(Some(crate::client::ResponseItemId::with_suffix(
                    prefix,
                    nanocode_platform::Uuid::from_bytes(bytes),
                )));
            }
            item
        })
        .collect())
}

fn steered(turn: &str, steer: &nanocode_durability::UnfinishedSteer) -> Result<[SeedFact; 2]> {
    Ok([
        steer_input(turn, steer)?,
        seed(
            turn,
            crate::durability::CodexDecision::Items(steer_items(turn, steer)?),
        )?,
    ])
}

fn pending(
    turn: &str,
    steer: &nanocode_durability::UnfinishedSteer,
    after: u32,
) -> Result<SeedFact> {
    use nanocode_durability::facts::{Fact, Input, InputKind};
    let raw = |value: &Value| serde_json::value::to_raw_value(value).map_err(Error::InvalidPayload);
    Ok(Fact::Input(Input {
        turn: turn.to_owned(),
        kind: InputKind::Steer {
            message_id: steer.message_id.clone(),
        },
        value: raw(&steer.input)?,
        metadata: raw(&serde_json::json!({ nanocode_durability::facts::PENDING_AFTER: after }))?,
        hand: None,
        first: None,
        session_id: None,
        item_id: None,
    }))
}

async fn unfinished_facts(
    reader: PayloadReader<'_>,
    checkpoint: Option<&Value>,
    unfinished: &UnfinishedTurn,
) -> Result<Vec<SeedFact>> {
    use nanocode_durability::facts::{
        BlockRef, EffectResult, Fact, Intent, IntentTarget, ModelOut,
    };
    let invalid = |what: &str| Error::InvalidState(format!("a Codex unfinished turn: {what}"));
    let raw = |value: &Value| serde_json::value::to_raw_value(value).map_err(Error::InvalidPayload);
    let turn = &unfinished.turn;
    let held = checkpoint
        .and_then(|checkpoint| checkpoint["history"].as_array())
        .map_or(&[][..], Vec::as_slice);
    let from = u32::try_from(held.len()).map_err(|error| invalid(&error.to_string()))?;
    let mut models = Vec::new();
    let mut calls = Vec::new();
    for step in &unfinished.steps {
        match step.kind.as_str() {
            MODEL_CALL => models.push((
                step_index(&step.key).ok_or_else(|| invalid("a model step has no index"))?,
                step,
            )),
            TOOL_CALL => calls.push(step),
            other => return Err(invalid(&format!("a step of kind {other}"))),
        }
    }
    models.sort_by_key(|(index, _)| *index);
    let mut pre = Vec::new();
    let mut facts = Vec::new();
    let mut sent: Vec<Vec<String>> = Vec::new();
    let mut history = Vec::new();
    let mut splicing = unfinished.continuation.is_some();
    if let Some(continuation) = unfinished.continuation.clone() {
        history = context::continuation_history(reader, continuation).await?;
        sent = history
            .iter()
            .skip(held.len() + 1)
            .filter(|item| item["type"] == "message" && item["role"] == "user")
            .map(|item| {
                item["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|part| part["type"] == "input_text")
                    .filter_map(|part| part["text"].as_str().map(str::to_owned))
                    .collect()
            })
            .collect();
    }
    let mut steers = Vec::new();
    for steer in &unfinished.steers {
        let prompt: nanocode_agent_core::input::Prompt =
            serde_json::from_value(steer.input.clone()).map_err(Error::InvalidPayload)?;
        let text = crate::durability::fold::instruction_text(&prompt.instruction);
        match sent.iter().position(|held| *held == text) {
            Some(at) => drop(sent.remove(at)),
            None => steers.push(steer),
        }
    }
    let mut open = false;
    let mut unresolved = Vec::new();
    let mut inflight = unfinished.retired_model_calls + 1;
    for (index, model) in &models {
        let (bound, rest): (Vec<_>, Vec<_>) = steers
            .into_iter()
            .partition(|steer| steer.model_call.is_some_and(|call| call <= *index));
        steers = rest;
        for steer in bound {
            if splicing {
                pre.push(steer_input(turn, steer)?);
                for item in steer_items(turn, steer)? {
                    history.push(serde_json::to_value(item).map_err(Error::InvalidPayload)?);
                }
            } else {
                facts.extend(steered(turn, steer)?);
            }
        }
        let Some(output) = &model.output else {
            open = true;
            splicing = false;
            inflight = *index;
            continue;
        };
        if open {
            return Err(invalid("a model call follows an unsettled tool round"));
        }
        inflight = index + 1;
        let receipt: Value = serde_json::from_str(
            &context::restore_receipt(
                reader,
                serde_json::to_string(output).map_err(Error::InvalidPayload)?,
            )
            .await?,
        )
        .map_err(Error::InvalidPayload)?;
        let response = &receipt["response"];
        let output = response["output_items"]
            .as_array()
            .ok_or_else(|| invalid("its model call holds no output"))?;
        let settled: Option<Vec<&Value>> = output
            .iter()
            .filter_map(|item| item["call_id"].as_str())
            .map(|call_id| {
                calls
                    .iter()
                    .find(|call| call.input["call_id"].as_str() == Some(call_id))
                    .and_then(|call| call.output.as_ref())
            })
            .collect();
        if splicing && let Some(settled) = settled {
            history.extend(output.iter().cloned());
            for (receipt, item) in settled
                .into_iter()
                .zip(output.iter().filter_map(|item| item["call_id"].as_str()))
            {
                let outputs = receipt["response_items"]
                    .as_array()
                    .ok_or_else(|| invalid("a settled call holds no response items"))?;
                for (at, output) in outputs.iter().enumerate() {
                    let output: crate::client::ResponseItem =
                        serde_json::from_value(output.clone()).map_err(Error::InvalidPayload)?;
                    if let Some(output) = crate::client::session::folded_item(
                        output,
                        crate::client::session::TOOL_OUTPUT_TOKEN_LIMIT,
                        &format!("{item}:{at}"),
                    ) {
                        history.push(serde_json::to_value(output).map_err(Error::InvalidPayload)?);
                    }
                }
            }
            continue;
        }
        splicing = false;
        let model_out = unfinished.first
            + (pre.len() + usize::from(unfinished.continuation.is_some()) + facts.len()) as u64;
        facts.push(Fact::ModelOut(ModelOut {
            turn: turn.clone(),
            response: raw(&serde_json::json!({"id": response["id"], "output": output}))?,
            content: None,
            duration_ns: None,
            attempt: None,
            time_to_first_event_ns: None,
            time_to_first_output_ns: None,
            replayed: false,
        }));
        let mut results = Vec::new();
        for (block, item) in output.iter().enumerate() {
            let Some(call_id) = item["call_id"].as_str() else {
                continue;
            };
            let Some(step) = calls
                .iter()
                .find(|call| call.input["call_id"].as_str() == Some(call_id))
            else {
                continue;
            };
            let name = step.input["name"]
                .as_str()
                .ok_or_else(|| invalid("a call has no name"))?;
            facts.push(Fact::Intent(Intent {
                turn: Some(turn.clone()),
                call_id: call_id.to_owned(),
                tool: crate::client::tower::qualified_tool_name(
                    name,
                    step.input["namespace"].as_str(),
                ),
                target: IntentTarget::ToolUse(BlockRef {
                    model_out,
                    block: u32::try_from(block).map_err(|error| invalid(&error.to_string()))?,
                }),
                cell: false,
            }));
            let Some(receipt) = &step.output else {
                open = true;
                unresolved.push(call_id.to_owned());
                continue;
            };
            let body = receipt["response_items"]
                .as_array()
                .and_then(|items| items.first())
                .map(|item| item["output"].clone())
                .ok_or_else(|| invalid("a settled call holds no output"))?;
            let wire = nanocode_code_mode::contract::ToolOutputWire {
                output: serde_json::from_value(body).map_err(Error::InvalidPayload)?,
                success: receipt["success"]
                    .as_bool()
                    .ok_or_else(|| invalid("a settled call holds no success"))?,
                structured_result: None,
                metadata: serde_json::from_value(receipt["metadata"].clone())
                    .map_err(Error::InvalidPayload)?,
                process_trace: None,
            };
            results.push(Fact::EffectResult(EffectResult {
                call_id: call_id.to_owned(),
                output: serde_json::value::to_raw_value(&wire).map_err(Error::InvalidPayload)?,
                duration_ns: None,
                status: None,
                tool: None,
                structured_result: None,
            }));
        }
        facts.extend(results);
    }
    let reissued = models
        .last()
        .is_none_or(|(_, model)| model.output.is_none());
    let (later, placed): (Vec<_>, Vec<_>) = steers
        .into_iter()
        .partition(|steer| reissued && steer.accepted_after >= inflight);
    if !placed.is_empty() {
        let unknown =
            serde_json::value::to_raw_value(&nanocode_code_mode::contract::ToolOutputWire {
                output: nanocode_code_mode::contract::ToolOutputBody::Text(
                    crate::model::UNKNOWN_OUTCOME.into(),
                ),
                success: false,
                structured_result: None,
                metadata: None,
                process_trace: None,
            })
            .map_err(Error::InvalidPayload)?;
        for call_id in unresolved {
            facts.push(Fact::EffectResult(EffectResult {
                call_id,
                output: unknown.clone(),
                duration_ns: None,
                status: None,
                tool: None,
                structured_result: None,
            }));
        }
    }
    for steer in placed {
        facts.extend(steered(turn, steer)?);
    }
    for steer in later {
        facts.push(pending(turn, steer, 1)?);
    }
    if unfinished.continuation.is_some() {
        pre.push(seed(
            turn,
            crate::durability::CodexDecision::Splice {
                from: 0,
                to: from + 1,
                items: items(&history)?,
            },
        )?);
    }
    pre.extend(facts);
    Ok(pre)
}

async fn hydrate(
    reader: PayloadReader<'_>,
    stored: Value,
    read: &mut HashSet<String>,
) -> Result<Value> {
    serde_json::to_value(load(reader, stored, read).await?).map_err(Error::InvalidPayload)
}

async fn load(
    reader: PayloadReader<'_>,
    stored: Value,
    read: &mut HashSet<String>,
) -> Result<SessionSnapshot> {
    let saved: context::Snapshot = serde_json::from_value(stored).map_err(Error::InvalidPayload)?;
    let (snapshot, keys) = context::load_snapshot_with_keys(reader, saved).await?;
    read.extend(keys);
    Ok(snapshot)
}

async fn advance(
    reader: PayloadReader<'_>,
    stored: Value,
    read: &mut HashSet<String>,
    previous: Previous,
) -> Result<Advanced> {
    let Previous {
        checkpoint,
        hydrated,
    } = previous;
    let hydrated = hydrated.or_else(|| checkpoint.hydrated().cloned());
    drop(checkpoint);
    let earlier = hydrated.and_then(Hydrated::take::<context::HydratedSnapshot>);
    let saved: context::Snapshot = serde_json::from_value(stored).map_err(Error::InvalidPayload)?;
    let Some(earlier) = earlier else {
        let (hydrated, keys) = context::load_hydrated_with_keys(reader, saved).await?;
        read.extend(keys);
        let (checkpoint, hydrated) = typed(hydrated)?;
        return Ok(Advanced::whole(checkpoint, Some(hydrated)));
    };
    let advanced = context::advance_snapshot(reader, saved, earlier).await?;
    read.extend(advanced.keys);
    let (checkpoint, hydrated) = typed(advanced.hydrated)?;
    Ok(Advanced {
        checkpoint,
        hydrated: Some(hydrated),
        whole: false,
        reused: advanced.reused,
        decoded: advanced.decoded,
    })
}

/// The typed checkpoint of a hydrated snapshot: its JSON head and the
/// snapshot itself, whose whole JSON form is rendered only on demand.
fn typed(hydrated: context::HydratedSnapshot) -> Result<(Checkpoint, Hydrated)> {
    let head =
        serde_json::to_value(hydrated.snapshot.without_context()).map_err(Error::InvalidPayload)?;
    let hydrated = Hydrated::rendering(hydrated);
    Ok((Checkpoint::typed(head, hydrated.clone()), hydrated))
}

impl RenderCheckpoint for context::HydratedSnapshot {
    fn render(&self) -> Result<Value> {
        serde_json::to_value(&self.snapshot).map_err(Error::InvalidPayload)
    }
}

fn is_injected_context(text: &str) -> bool {
    let text = text.trim_start();
    text.starts_with("<environment_context")
        || text.starts_with("<user_instructions")
        || text.starts_with("# AGENTS.md")
}

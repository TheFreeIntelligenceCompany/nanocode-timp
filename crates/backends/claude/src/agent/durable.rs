use super::*;
use crate::durability_rt::EncodedPayload;
#[cfg(not(nanocode_gates_only))]
use crate::durability_rt::{Sequence, SequenceLog};
use crate::{
    MessageResponse,
    execution::{BeginRequest, ClaudeContinuation, EncodedState, JournalWrite, Settlement},
};
use serde_json::value::RawValue;
#[cfg(not(nanocode_gates_only))]
use std::collections::BTreeSet;

const HOST_CRASHED: &str = "Tool execution interrupted by a host crash; outcome unknown. Do not assume it did not run or automatically repeat it.";

impl ClaudeBuilder {
    pub(crate) fn folded_execution_policy(
        self,
        policy: Arc<dyn ClaudeExecutionPolicy>,
        restored: crate::durability::Restored,
    ) -> Result<(Self, Vec<u64>, Option<crate::WireStamp>)> {
        let (mut this, synced, synced_stamp) = self.apply_folded_restored(restored)?;
        this.policy = Some(policy);
        Ok((this, synced, synced_stamp))
    }

    pub(super) fn apply_folded_restored(
        self,
        restored: crate::durability::Restored,
    ) -> Result<(Self, Vec<u64>, Option<crate::WireStamp>)> {
        let crate::durability::Restored {
            mut messages,
            mut words,
            mut records,
            round,
            previous_message_id,
            container,
            model,
            effort,
            summary,
            tokens,
            open_usage,
            answer_usage,
            settled,
            answer,
            wire_seed,
            wire_body,
            system,
            cache_one_hour,
            automatic_cache,
            requested_at,
            prefix,
            ..
        } = restored;
        let mut this = self;
        this.folded_route = model.clone().map(|model| (model, effort));
        this.folded_wire_seed = wire_seed;
        this.folded_wire_body = wire_body;
        this.folded_system = system;
        this.automatic_cache |= automatic_cache;
        if !this.cache_one_hour_explicit && cache_one_hour {
            this.cache_one_hour = true;
        }
        let restore_effort = if !this.thinking_explicit
            && this.effort.is_none()
            && !crate::sim::mutated(crate::sim::Mutation::FoldedEffortDropped)
        {
            effort
        } else {
            None
        };
        let summary = match summary {
            Some(summary) => {
                messages.remove(0);
                words.remove(0);
                records.remove(0);
                summary
            }
            None => String::new(),
        };
        if crate::sim::mutated(crate::sim::Mutation::SnapshotRecordStale) {
            records.rotate_left(1);
        }
        if crate::sim::mutated(crate::sim::Mutation::SnapshotIndexStale) {
            stale_indexes(&mut messages);
        }
        let folded = match summary.is_empty() {
            true => messages.len(),
            false => 0,
        };
        let settled = settled && !crate::sim::mutated(crate::sim::Mutation::SettledRoundUnreplayed);
        let replayed = match (round.iter().any(|(_, result)| result.is_none()), settled) {
            (true, _) => messages.last(),
            (false, true) => messages
                .len()
                .checked_sub(2)
                .and_then(|at| messages.get(at)),
            (false, false) => answer.as_ref().and_then(|_| messages.last()),
        };
        let (stop_reason, stop_details) = match answer {
            Some((stop, details)) => (stop, details),
            None => (StopReason::ToolUse, None),
        };
        let unresolved = match replayed {
            Some(assistant) => Some(Box::new(MessageResponse {
                id: previous_message_id.clone().unwrap_or_default(),
                role: Role::Assistant,
                model: model.clone().unwrap_or_default(),
                content: assistant.message().content,
                stop_reason: Some(stop_reason),
                stop_details,
                usage: match crate::sim::mutated(crate::sim::Mutation::ResumeForgetsUsage) {
                    true => Usage::default(),
                    false => answer_usage.unwrap_or_else(|| Usage {
                        input_tokens: tokens,
                        ..Usage::default()
                    }),
                },
                container: container.as_ref().map(|id| serde_json::json!({ "id": id })),
            })),
            None => None,
        };
        if !round.is_empty() {
            let hosted = match this.async_tool_yield {
                Some(_) => messages
                    .iter()
                    .rev()
                    .take(1)
                    .flat_map(|assistant| assistant.message().content)
                    .filter_map(|block| match block {
                        ContentBlock::ToolUse { id, name, .. }
                            if super::async_tools::hosted(&name) =>
                        {
                            Some(id)
                        }
                        _ => None,
                    })
                    .collect(),
                None => Vec::new(),
            };
            messages.push(crate::durability::RestoredMessage::Typed(
                Message::tool_results(
                    round
                        .into_iter()
                        .map(|(id, result)| match result {
                            Some(ContentBlock::ToolResult {
                                content: ToolResultContent::Text(text),
                                is_error: Some(true),
                                ..
                            }) if text == HOST_CRASHED && hosted.contains(&id) => {
                                super::async_tools::unanswered(id)
                            }
                            Some(result) => result,
                            None if this.async_tool_yield.is_some() => {
                                super::async_tools::unanswered(id)
                            }
                            None => ContentBlock::tool_result_content(
                                id,
                                ToolResultContent::Text(HOST_CRASHED.into()),
                                true,
                            ),
                        })
                        .collect(),
                ),
            ));
        }
        if messages.is_empty()
            && summary.is_empty()
            && previous_message_id.is_none()
            && container.is_none()
        {
            if let Some(effort) = restore_effort {
                this.effort = Some(effort);
                this.thinking_mode = ThinkingMode::of(true, false);
            }
            return this
                .apply_restored(None)
                .map(|this| (this, Vec::new(), None));
        }
        let messages = restored_history(messages, words, records)?;
        let history = history::History::from(messages);
        let synced_stamp =
            (summary.is_empty() && history.len() == folded).then_some(history.wire_stamp());
        let strict_ttl_drop = crate::sim::mutated(crate::sim::Mutation::FoldedDateStrictTtlMatch)
            && (cache_one_hour
                || this
                    .folded_system
                    .as_deref()
                    .is_some_and(super::value_has_cache_control));
        let context = (!crate::sim::mutated(crate::sim::Mutation::FoldedDateRefreshed)
            && !strict_ttl_drop
            && (prefix.is_some() || requested_at > 0))
            .then(|| {
                let (folded_date, folded_instructions) = this
                    .folded_system
                    .as_deref()
                    .map(super::extract_folded_system_context)
                    .unwrap_or((None, None));
                let date = folded_date
                    .or_else(|| {
                        this.upstream_context
                            .then(|| super::extract_upstream_date(&history))
                            .flatten()
                    })
                    .unwrap_or_else(crate::environment::current_date);
                SystemContext {
                    date,
                    instructions: instructions_key(folded_instructions.as_deref()),
                    text: folded_instructions.map(Arc::from),
                    requested: requested_at,
                    build: crate::environment::build(),
                    prefix,
                    template: None,
                }
            });
        let snapshot = Snapshot {
            model,
            effort: restore_effort,
            context,
            conversation: Conversation {
                messages: history,
                auto_compaction_suppressed: !summary.is_empty(),
                summary,
                previous_message_id,
                container,
                unresolved,
                resumed_usage: open_usage.map(Box::new),
                ..Conversation::default()
            },
            ..Snapshot::default()
        };
        let synced = snapshot.conversation.messages[..folded]
            .iter()
            .map(HistoryMessage::wire)
            .collect();
        this.apply_restored(Some(snapshot))
            .map(|this| (this, synced, synced_stamp))
    }
}

fn stale_indexes(messages: &mut [crate::durability::RestoredMessage]) {
    let mut indexes = messages
        .iter()
        .filter_map(|message| match message {
            crate::durability::RestoredMessage::Packed { index, .. } => Some(Arc::clone(index)),
            crate::durability::RestoredMessage::Cold {
                block, slot, index, ..
            } => index.clone().or_else(|| block.index(*slot).map(Arc::from)),
            crate::durability::RestoredMessage::Typed(_)
            | crate::durability::RestoredMessage::Recorded(_) => None,
        })
        .collect::<Vec<_>>();
    indexes.rotate_left(1);
    let mut indexes = indexes.into_iter();
    for message in messages.iter_mut() {
        match message {
            crate::durability::RestoredMessage::Packed { index, .. } => {
                if let Some(stale) = indexes.next() {
                    *index = stale;
                }
            }
            crate::durability::RestoredMessage::Cold { index, .. } => {
                if let Some(stale) = indexes.next() {
                    *index = Some(stale);
                }
            }
            crate::durability::RestoredMessage::Typed(_)
            | crate::durability::RestoredMessage::Recorded(_) => {}
        }
    }
}

fn restored_history(
    messages: Vec<crate::durability::RestoredMessage>,
    words: Vec<Option<u32>>,
    records: Vec<Option<Arc<str>>>,
) -> Result<Vec<HistoryMessage>> {
    let records = words
        .into_iter()
        .zip(records)
        .chain(std::iter::repeat((None, None)));
    let history = messages
        .into_iter()
        .zip(records)
        .map(|(message, (words, record))| match message {
            crate::durability::RestoredMessage::Typed(message) => {
                Ok(HistoryMessage::folded(message, record).with_words(words))
            }
            crate::durability::RestoredMessage::Recorded(json) => {
                HistoryMessage::restored(EncodedPayload::from_json(record.unwrap_or(json)))
                    .map(|message| message.with_words(words))
                    .map_err(|error| NanocodeError::InvalidRequest(error.to_string()))
            }
            crate::durability::RestoredMessage::Packed { json, index } => words
                .and_then(|words| HistoryMessage::unpacked(record.unwrap_or(json), words, &index))
                .ok_or_else(|| {
                    NanocodeError::InvalidRequest(
                        "a packed Claude history index does not decode".into(),
                    )
                }),
            crate::durability::RestoredMessage::Cold { block, slot, index } => {
                let result = if let Some(index) = index.as_deref().or_else(|| block.index(slot)) {
                    HistoryMessage::unpacked_cold(
                        history::ColdSlot::new(Arc::clone(&block), slot),
                        words,
                        index,
                    )
                } else {
                    words.and_then(|words| {
                        let json = block.json_at(slot);
                        let parsed: Message = serde_json::from_str(&json).ok()?;
                        match crate::agent::packed_index(&json, &parsed, crate::agent::scan(&json))
                        {
                            Some(index) => HistoryMessage::unpacked(json, words, &index),
                            None => Some(
                                HistoryMessage::folded(parsed, Some(json)).with_words(Some(words)),
                            ),
                        }
                    })
                };
                result.ok_or_else(|| {
                    NanocodeError::InvalidRequest(
                        "a cold Claude history index does not decode".into(),
                    )
                })
            }
        })
        .collect::<Result<Vec<_>>>()?;
    let mut history = history;
    history.shrink_to_fit();
    Ok(history)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Deferred {
    messages: bool,
    strip: bool,
}

impl Deferred {
    #[cfg(not(nanocode_gates_only))]
    pub(super) const fn new(messages: bool) -> Self {
        Self {
            messages,
            strip: false,
        }
    }

    pub(super) const fn holds_messages(self) -> bool {
        self.messages
    }

    pub(super) const fn strip_on_restore(&mut self) {
        self.strip = true;
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Snapshot {
    provider: std::borrow::Cow<'static, str>,
    version: u32,
    pub(super) conversation: Conversation,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) developer_notices: Vec<(String, String)>,
    pub(super) discovered: HashSet<String>,
    pub(super) tasks: Option<Value>,
    #[serde(default)]
    pub(super) model: Option<String>,
    #[serde(default)]
    pub(super) workspace: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) lineage: Option<Lineage>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) conversation_id: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) effort: Option<crate::Effort>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) thinking_disabled: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) fast_mode: bool,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) context: Option<SystemContext>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct SystemContext {
    pub(super) date: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) instructions: Option<String>,
    #[serde(default, skip_serializing)]
    pub(super) text: Option<Arc<str>>,
    pub(super) requested: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) build: Option<String>,
    #[serde(default, skip_serializing)]
    pub(super) template: Option<String>,
    #[serde(skip)]
    pub(super) prefix: Option<Arc<crate::durability::Prefix>>,
}

pub(super) fn instructions_key(instructions: Option<&str>) -> Option<String> {
    instructions.map(|text| EncodedPayload::from_json(text.into()).key().to_owned())
}

impl Default for Snapshot {
    fn default() -> Self {
        Self {
            provider: std::borrow::Cow::Borrowed("claude"),
            version: 1,
            conversation: Conversation::default(),
            developer_notices: Vec::new(),
            discovered: HashSet::new(),
            tasks: None,
            model: None,
            workspace: None,
            lineage: None,
            conversation_id: None,
            effort: None,
            thinking_disabled: false,
            context: None,
            fast_mode: false,
        }
    }
}
impl Snapshot {
    pub(super) fn same_persisted(&self, other: &Self) -> bool {
        let mut configured = self.clone();
        let mut stored = other.clone();
        for snapshot in [&mut configured, &mut stored] {
            snapshot.conversation.deferred = None;
            if let Some(context) = &mut snapshot.context {
                context.text = None;
                context.template = None;
                context.prefix = None;
            }
        }
        configured == stored
    }

    #[cfg(not(nanocode_gates_only))]
    pub(super) fn decode_paged(head: Value, pages: ContinuationPages) -> Result<Self> {
        let mut snapshot = serde_json::from_value::<Self>(head).map_err(provider_error)?;
        apply_pages(&mut snapshot.conversation, pages)?;
        snapshot.validated()
    }

    pub(super) fn decode(value: Value) -> Result<Self> {
        serde_json::from_value::<Self>(value)
            .map_err(provider_error)?
            .validated()
    }
    pub(super) fn validated(self) -> Result<Self> {
        if self.provider != "claude" || self.version != 1 {
            return Err(NanocodeError::InvalidCheckpoint(
                "unsupported Claude checkpoint version/provider".into(),
            ));
        }
        Ok(self)
    }

    pub(super) fn session_context(&self, workspace: String) -> AgentSessionContext {
        use nanocode_types::responses::{ContentItem, MessageRole, ResponseItem};
        let mut history =
            self.conversation
                .packed_messages()
                .into_iter()
                .filter(|message| !message.is_effort_update())
                .map(|message| {
                    ResponseItem::message(
                        match message.role() {
                            Role::User => MessageRole::User,
                            Role::Assistant => MessageRole::Assistant,
                            Role::System => MessageRole::Developer,
                        },
                        message.into_message().content.into_iter().filter_map(
                            |block| match block {
                                ContentBlock::Text { text, .. } => Some(ContentItem::InputText {
                                    text: text.into_boxed_str(),
                                }),
                                _ => None,
                            },
                        ),
                    )
                })
                .collect::<Vec<_>>();
        history.extend(self.developer_notices.iter().map(|(_, text)| {
            ResponseItem::message(
                MessageRole::Developer,
                [ContentItem::InputText {
                    text: text.clone().into_boxed_str(),
                }],
            )
        }));
        AgentSessionContext::from_backend(workspace, history)
    }

    pub(super) fn has_conversation(&self) -> bool {
        !self.conversation.messages.is_empty() || !self.conversation.summary.is_empty()
    }
}
struct Loaded {
    conversation: Option<Conversation>,
    cursor: Result<Option<Cursor>>,
    selected: HashSet<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Cursor {
    #[serde(skip)]
    pub(super) recovered_code_index: Option<u32>,
    #[serde(skip)]
    pub(super) unresolved: Option<(u32, crate::MessageResponse)>,
    pub(super) snapshot: Snapshot,
    pub(super) template: MessagesRequest,
    #[serde(default)]
    pub(super) lifecycle_turn_id: String,
    #[serde(default)]
    pub(super) stop_hook_active: bool,
    #[serde(default)]
    pub(super) finish_checked: bool,
    #[serde(default)]
    pub(super) fresh_attempts: u32,
    #[serde(default)]
    pub(super) persistence_nudged: bool,
    #[serde(default)]
    pub(super) instruction_revision: Option<u64>,

    #[serde(default)]
    pub(super) dynamic_tool_names: HashSet<String>,
    #[serde(default)]
    pub(super) wire_profile: Option<crate::FrozenWireProfile>,
    pub(super) threshold: u64,
    pub(super) parallel: bool,
    pub(super) tool_search: bool,
    pub(super) operation: Option<String>,
    pub(super) prepared: bool,
    #[serde(default)]
    pub(super) developer_notice_ids: HashSet<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) frozen_prompt: Option<Prompt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) pending_base: Option<u32>,
    pub(super) pending: history::History,
    pub(super) usage: Usage,
    pub(super) index: u32,
    #[serde(default)]
    pub(super) steers: u32,

    #[serde(default)]
    pub(super) model_step_offset: u32,
    #[serde(default)]
    pub(super) model_receipt_start: Option<u32>,

    #[serde(default)]
    pub(super) context_recovery_attempted: bool,
    #[serde(default)]
    pub(super) output_continuations: u32,
    #[serde(default)]
    pub(super) thinking_only_nudged: bool,
    #[serde(default)]
    pub(super) refusal_recovered: bool,
    #[serde(default)]
    pub(super) refusal_continuations: u32,
}
impl Cursor {
    pub(super) fn host_context(&self, state: &State) -> Option<Arc<str>> {
        state
            .host_context
            .clone()
            .or_else(|| self.operation.as_deref().map(Arc::from))
    }
    pub(super) fn effect<'a>(&'a self, state: &'a State, step: &str) -> Option<Effect<'a>> {
        Some(Effect {
            policy: state.policy.as_deref()?,
            operation: self.operation.as_deref()?,
            step: step.to_owned(),
            held: (!state.journals_continuation()).then_some(&state.held_response),
            model_call: step
                .strip_prefix("model-")
                .and_then(|index| index.parse::<u32>().ok())
                .zip(self.model_receipt_start)
                .is_some_and(|(index, start)| index >= start),
        })
    }
}
pub(super) struct Effect<'a> {
    policy: &'a dyn ClaudeExecutionPolicy,
    operation: &'a str,
    step: String,
    held: Option<&'a Slot<HeldResponse>>,
    model_call: bool,
}
pub(super) struct HeldResponse {
    operation: String,
    step: String,
    response: MessageResponse,
}
impl Effect<'_> {
    pub(super) fn key(&self) -> (&str, &str) {
        (self.operation, &self.step)
    }

    pub(super) fn scoped(&self, scope: &str) -> Self {
        Effect {
            policy: self.policy,
            operation: self.operation,
            step: format!("{scope}-{}", self.step),
            held: self.held,
            model_call: self.model_call,
        }
    }

    pub(super) async fn begin_model(
        &self,
        wire: &crate::PreparedWire,
        writes: Vec<JournalWrite>,
    ) -> Result<Step> {
        if let Some(response) = self.held.and_then(|held| self.held_response(held)) {
            if !writes.is_empty() {
                self.policy
                    .commit_writes(self.operation.to_owned(), writes, None)
                    .await?;
            }
            return serde_json::to_value(&response)
                .map(Step::Replay)
                .map_err(provider_error);
        }
        let request = BeginRequest {
            step_id: self.step.clone(),
            kind: if self.model_call {
                "model_call"
            } else {
                "model"
            }
            .to_owned(),
            input: match self.held {
                Some(_) => serde_json::value::to_raw_value(&Value::Null).map_err(provider_error)?,
                None => wire.durable_input().map_err(provider_error)?,
            },
            wire: self.held.is_none().then_some(wire),
            recovery: crate::durability_rt::StepRecovery::Rerun,
        };
        self.admit(writes, request).await
    }
    fn held_response(&self, held: &Slot<HeldResponse>) -> Option<MessageResponse> {
        let kept = held.take()?;
        let response = (kept.operation == self.operation && kept.step == self.step)
            .then(|| kept.response.clone());
        held.put(kept);
        response
    }
    pub(super) fn hold(&self, response: &MessageResponse) -> bool {
        let Some(held) = self.held else {
            return false;
        };
        drop(held.put(HeldResponse {
            operation: self.operation.to_owned(),
            step: self.step.clone(),
            response: response.clone(),
        }));
        true
    }
    pub(super) async fn begin_tool(
        &self,
        input: Box<RawValue>,
        writes: Vec<JournalWrite>,
    ) -> Result<Step> {
        let request = BeginRequest {
            step_id: self.step.clone(),
            kind: "tool".to_owned(),
            input,
            wire: None,
            recovery: crate::durability_rt::StepRecovery::AtMostOnce,
        };
        self.admit(writes, request).await
    }
    async fn admit(&self, writes: Vec<JournalWrite>, request: BeginRequest<'_>) -> Result<Step> {
        self.policy
            .commit_writes(self.operation.to_owned(), writes, Some(request))
            .await?
            .ok_or_else(|| recovery_error("the Claude step admission returned no outcome"))
    }
    pub(super) async fn complete(&self, output: Value) -> Result<()> {
        self.policy
            .complete_step(self.operation.to_owned(), self.step.clone(), output)
            .await
    }
    pub(super) async fn refuse(&self, error: &NanocodeError) -> Result<()> {
        self.complete(json!({"refused": error.to_string()})).await
    }
    pub(super) fn completion(&self, output: &impl Serialize) -> Result<JournalWrite> {
        Ok(JournalWrite::Complete {
            step_id: self.step.clone(),
            output: serde_json::value::to_raw_value(output).map_err(provider_error)?,
            records: Vec::new(),
        })
    }

    pub(super) fn model_completion(
        &self,
        response: &mut MessageResponse,
        paged: bool,
    ) -> Result<(JournalWrite, Option<EncodedPayload>)> {
        #[derive(Serialize)]
        struct Receipt<'a> {
            content_record: EncodedPayload,
            #[serde(flatten)]
            response: &'a MessageResponse,
        }
        if !paged {
            return Ok((self.completion(response)?, None));
        }
        let mut message = Message {
            role: Role::Assistant,
            content: std::mem::take(&mut response.content),
            output_config: None,
        };
        // Encoded at its exact length, so the record holds its response once beside the
        // parsed message rather than through a doubling buffer as well. A large message's tool
        // inputs go while the encoding moves into its owner and come back from the record, so a
        // large input is held at most twice while it is recorded.
        let record = nanocode_agent_core::events::exact_json(&message).and_then(|json| {
            let shed = super::history::shed_inputs(&json, &mut message);
            let record = EncodedPayload::from_json(Arc::from(json));
            if shed {
                super::history::restore_inputs(&record, &mut message)?;
            }
            Ok(record)
        });
        let output = record.as_ref().map_err(provider_error).and_then(|record| {
            serde_json::value::to_raw_value(&Receipt {
                content_record: record.reference(),
                response,
            })
            .map_err(provider_error)
        });
        response.content = message.content;
        let record = record.map_err(provider_error)?;
        let owner = record.clone();
        let write = JournalWrite::Complete {
            step_id: self.step.clone(),
            output: output?,
            records: vec![record],
        };
        Ok((write, Some(owner)))
    }
}

#[derive(Default)]
pub(super) struct Journal {
    operation: Option<String>,
    writes: Vec<JournalWrite>,
}
impl Journal {
    #[cfg(not(nanocode_gates_only))]
    fn advance(&mut self, state: EncodedState) {
        self.writes
            .retain(|write| !matches!(write, JournalWrite::Advance(_)));
        self.writes.push(JournalWrite::Advance(state));
    }
    pub(super) fn complete(&mut self, write: JournalWrite) {
        self.writes.push(write);
    }
    pub(super) fn take(&mut self) -> Vec<JournalWrite> {
        std::mem::take(&mut self.writes)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CodeOnlyUpgrade {
    pub(super) code_only_tools: Vec<ClaudeToolSpec>,
    pub(super) notice: String,
}
impl CodeOnlyUpgrade {
    pub(super) fn new(code_only_tools: Vec<ClaudeToolSpec>, tools_disabled: bool) -> Self {
        Self {
            code_only_tools,
            notice: if tools_disabled {
                "Harness recovery notice: the interrupted summary request was reissued with the current tool catalog. Produce the requested text-only summary."
            } else {
                "Harness recovery notice: this operation was upgraded to Code Mode. The preceding direct-tool model request was retired with outcome unknown; provider-side effects may already have occurred. Do not automatically repeat them. Reconcile effects before continuing through exec and wait."
            }.into(),
        }
    }
}
pub(super) fn is_code_only_catalog(tools: &[ClaudeToolSpec]) -> bool {
    tools.len() == 2
        && tools.iter().all(is_code_tool)
        && ["exec", "wait"].iter().all(|name| {
            tools.iter().any(|tool| match tool {
                ClaudeToolSpec::Client(tool) => tool.name == *name,
                ClaudeToolSpec::Server(tool) => tool.name == *name,
            })
        })
}

fn is_code_tool(tool: &ClaudeToolSpec) -> bool {
    match tool {
        ClaudeToolSpec::Client(tool) => tool.name == "exec" || tool.name == "wait",
        ClaudeToolSpec::Server(tool) => {
            tool.kind == nanocode_backend_claude_client::ASYNC_WAIT_TOOL_TYPE
        }
    }
}

#[cfg(not(nanocode_gates_only))]
struct RestoreBatch {
    count: usize,
    largest: u64,
}

#[cfg(not(nanocode_gates_only))]
impl RestoreBatch {
    fn read(&mut self, records: &[EncodedPayload], share: u64) {
        assert!(!records.is_empty(), "a restore batch reads a record");
        assert!(
            records.len() <= self.count,
            "a restore batch reads at most its count"
        );
        let largest = records
            .iter()
            .filter_map(|record| record.json().ok())
            .map(|json| json.len() as u64)
            .max()
            .unwrap_or(0);
        self.largest = self.largest.max(largest).max(1);
        let fits = usize::try_from(share / self.largest).unwrap_or(usize::MAX);
        self.count = (self.count * RESTORE_BATCH_GROWTH).min(fits).max(1);
    }
}

#[cfg(not(nanocode_gates_only))]
struct Indexed {
    messages: Vec<HistoryMessage>,
    tool_uses: Vec<String>,
    texts: Vec<String>,
}

#[cfg(not(nanocode_gates_only))]
impl Indexed {
    fn scan(&mut self, session_id: &str, message: &HistoryMessage) {
        self.texts
            .extend(background_texts(session_id, std::slice::from_ref(message)));
        self.tool_uses.extend(history::tool_use_ids(message));
    }
}

impl State {
    pub(super) async fn load_stored(
        &self,
        messages: &[HistoryMessage],
    ) -> Result<Vec<HistoryMessage>> {
        let unloaded = messages
            .iter()
            .filter_map(|message| message.unloaded().map(|key| (message, key)))
            .collect::<Vec<_>>();
        if unloaded.is_empty() {
            return Ok(Vec::new());
        }
        let policy = self
            .policy
            .as_deref()
            .ok_or_else(|| provider_error("stored Claude messages load through their policy"))?;
        let records = policy
            .load_records(
                unloaded
                    .iter()
                    .map(|(_, key)| EncodedPayload::from_key(key))
                    .collect(),
            )
            .await?;
        if records.len() != unloaded.len() {
            return Err(recovery_error(format!(
                "loading {} stored messages returned {}",
                unloaded.len(),
                records.len()
            )));
        }
        for ((message, _), record) in unloaded.iter().zip(&records) {
            message.load(Some(record.shared_json().map_err(provider_error)?));
        }
        Ok(unloaded
            .into_iter()
            .map(|(message, _)| message.clone())
            .collect())
    }

    #[inline(never)]
    pub(super) fn load_all<'a>(
        &'a self,
        lists: &'a [&'a [HistoryMessage]],
    ) -> AgentFuture<'a, Result<()>> {
        Box::pin(self.load_all_inner(lists))
    }

    async fn load_all_inner(&self, lists: &[&[HistoryMessage]]) -> Result<()> {
        for messages in lists {
            if messages.iter().any(HistoryMessage::is_unloaded) {
                drop(self.load_stored(messages).await?);
            }
        }
        Ok(())
    }

    pub(super) fn unload_stored(loaded: Vec<HistoryMessage>) {
        loaded.iter().for_each(|message| message.load(None));
    }

    pub(super) async fn lend_conversation(&self) -> Result<owner::Lent<Conversation>> {
        let mut conversation = self.conversation.lend().await?;
        self.restore_deferred(&mut conversation).await?;
        Ok(conversation)
    }

    #[cfg(nanocode_gates_only)]
    pub(super) async fn restore_deferred(&self, _conversation: &mut Conversation) -> Result<()> {
        Ok(())
    }

    #[cfg(not(nanocode_gates_only))]
    pub(super) async fn restore_deferred(&self, conversation: &mut Conversation) -> Result<()> {
        let Some(deferred) = conversation.deferred else {
            return Ok(());
        };
        let (restored, stopped) = self.restored_conversation(deferred).await?;
        assert!(
            restored.deferred.is_none(),
            "a restored conversation holds its messages"
        );
        self.developer_notices
            .update(|queued| queued.extend(stopped.iter().cloned()));
        *conversation = restored;
        Ok(())
    }

    #[cfg(not(nanocode_gates_only))]
    pub(super) async fn restored_conversation(
        &self,
        deferred: Deferred,
    ) -> Result<(Conversation, Vec<(String, String)>)> {
        let policy = self.policy.as_deref().ok_or_else(|| {
            NanocodeError::InvalidCheckpoint(
                "a deferred Claude conversation restores only under its policy".into(),
            )
        })?;
        let continuation = policy.restored_conversation().await?.ok_or_else(|| {
            NanocodeError::InvalidCheckpoint(
                "the policy holds no stored Claude conversation to restore".into(),
            )
        })?;
        let mut pages = continuation.pages.ok_or_else(|| {
            NanocodeError::InvalidCheckpoint("a stored Claude conversation has no pages".into())
        })?;
        let admits = pages.admits.take();
        let referenced =
            admits.is_some() || pages.messages.iter().any(|message| message.json().is_err());
        let payloads = match referenced {
            true => std::mem::take(&mut pages.messages),
            false => Vec::new(),
        };
        let mut restored = Snapshot::decode_paged(continuation.head, pages)?.conversation;
        let texts = match referenced {
            true => {
                let indexed = self.indexed_messages(policy, payloads).await?;
                restored.messages = indexed.messages.into();
                if let Some(unadmitted) = admits {
                    restored.admitted_tool_ids.extend(
                        indexed
                            .tool_uses
                            .into_iter()
                            .filter(|id| !unadmitted.contains(id)),
                    );
                }
                Some(indexed.texts)
            }
            false => None,
        };
        if deferred.strip {
            strip_tool_changes(&mut restored.messages);
        }
        let queued = self.developer_notices.get();
        let stopped = match texts {
            Some(texts) => stopped_in_texts(&self.session_id, &texts, &queued),
            None => stopped_background_notices(&self.session_id, &restored.messages, &queued),
        };
        Ok((restored, stopped))
    }

    #[cfg(not(nanocode_gates_only))]
    async fn indexed_messages(
        &self,
        policy: &dyn ClaudeExecutionPolicy,
        payloads: Vec<EncodedPayload>,
    ) -> Result<Indexed> {
        let budget = self.memory_budget.as_ref().ok_or_else(|| {
            recovery_error("stored Claude messages restore as an index only under a bounded budget")
        })?;
        let bytes_max = budget
            .bytes_max()
            .expect("a restore indexes under a bounded budget");
        let wanted = payloads.len();
        let mut indexed = Indexed {
            messages: Vec::with_capacity(wanted),
            tool_uses: Vec::new(),
            texts: Vec::new(),
        };
        let share = bytes_max / BODY_READS_IN_BUDGET / RECORD_READ_BYTES_PER_VALUE_BYTE;
        let mut batch = RestoreBatch {
            count: 1,
            largest: 0,
        };
        let mut resident = 0;
        let mut payloads = payloads.into_iter().peekable();
        while let Some(payload) = payloads.next() {
            if payload.json().is_ok() {
                let message = decode_stored(vec![payload])?
                    .pop()
                    .expect("a decoded record is one message");
                indexed.scan(&self.session_id, &message);
                indexed.messages.push(message);
                continue;
            }
            let mut keys = vec![payload];
            while keys.len() < batch.count
                && payloads.peek().is_some_and(|next| next.json().is_err())
            {
                keys.extend(payloads.next());
            }
            let wanted = keys.len();
            let records = policy.load_records(keys).await?;
            if records.len() != wanted {
                return Err(recovery_error(format!(
                    "loading {wanted} stored Claude messages returned {}",
                    records.len()
                )));
            }
            let bytes = records
                .iter()
                .map(|record| record.json().map(|json| json.len() as u64))
                .sum::<std::result::Result<u64, _>>()
                .map_err(provider_error)?;
            batch.read(&records, share);
            crate::sim::loaded(0, bytes);
            let hold = budget
                .reserve(read_cost(bytes, bytes_max))
                .await
                .map_err(provider_error)?;
            for record in records {
                let length = record.json().map_err(provider_error)?.len() as u64;
                let message = HistoryMessage::restored(record).map_err(provider_error)?;
                indexed.scan(&self.session_id, &message);
                match resident + length <= share {
                    true => resident += length,
                    false => message.index_only(),
                }
                message.committed();
                indexed.messages.push(message);
            }
            assert!(
                resident <= share,
                "restored owners stay within one read share"
            );
            drop(hold);
        }
        assert_eq!(
            indexed.messages.len(),
            wanted,
            "a restore keeps one entry per stored message"
        );
        Ok(indexed)
    }

    pub(super) fn code_only_tools(&self) -> Vec<ClaudeToolSpec> {
        self.available_tools()
            .into_iter()
            .filter(is_code_tool)
            .collect()
    }
    pub(super) fn classify_code_only_tools(&self, cursor: &mut Cursor) {
        cursor.dynamic_tool_names = self
            .dynamic_catalog()
            .into_iter()
            .filter_map(|(definition, _)| {
                cursor.template.tools.iter().any(|tool| {
                    matches!(tool, ClaudeToolSpec::Client(admitted) if admitted == &definition)
                }).then_some(definition.name)
            })
            .collect();
    }
    fn rebind_code_only_tools(&self, cursor: &mut Cursor, messages: &mut history::History) {
        if !self.code_only
            || !cursor.dynamic_tool_names.is_empty()
            || !is_code_only_catalog(&cursor.template.tools)
            || crate::sim::mutated(crate::sim::Mutation::CodeOnlyToolsStayStatic)
        {
            return;
        }
        let mutate_in_place =
            crate::sim::mutated(crate::sim::Mutation::CodeOnlyRebindMutatesTemplate)
                || crate::openai_responses::is_openai_model(&cursor.template.model);
        let mut additions = Vec::new();
        for (definition, _) in self.dynamic_catalog() {
            let admitted = cursor
                .template
                .tools
                .iter_mut()
                .find_map(|tool| match tool {
                    ClaudeToolSpec::Client(tool) if tool.name == definition.name => Some(tool),
                    _ => None,
                });
            if let Some(admitted) = admitted {
                cursor.dynamic_tool_names.insert(definition.name.clone());
                if mutate_in_place {
                    *admitted = definition;
                } else if *admitted != definition {
                    additions.push(definition);
                }
            }
        }
        if !additions.is_empty() {
            let offered = super::effective_offered_tools(&cursor.template.tools, messages);
            let mut content = Vec::new();
            for definition in additions {
                let value = super::offered_tool_value(&definition);
                if offered.get(&definition.name) != Some(&value) {
                    content.push(ContentBlock::ToolAddition {
                        tool: json!({
                            "type": "tool_definition",
                            "definition": value,
                        }),
                        extra: std::collections::BTreeMap::new(),
                    });
                }
            }
            if !content.is_empty() {
                messages.push(
                    Message {
                        role: Role::System,
                        content,
                        output_config: None,
                    }
                    .into(),
                );
            }
        }
    }
    #[cfg_attr(not(not(target_family = "wasm")), allow(clippy::missing_const_for_fn))]
    fn task_snapshot(&self) -> Result<Option<Value>> {
        #[cfg(not(target_family = "wasm"))]
        {
            self.task_board
                .as_ref()
                .map(|tasks| tasks.snapshot().map_err(provider_error))
                .transpose()
        }
        #[cfg(not(not(target_family = "wasm")))]
        {
            Ok(None)
        }
    }
    fn restore_tasks(&self, tasks: Option<Value>) -> Result<()> {
        if let Some(tasks) = tasks {
            #[cfg(not(target_family = "wasm"))]
            self.task_board
                .as_ref()
                .ok_or_else(|| unsupported("Claude task checkpoint requires a task board"))?
                .restore(tasks)
                .map_err(provider_error)?;
            #[cfg(not(not(target_family = "wasm")))]
            {
                let _ = tasks;
                return Err(unsupported(
                    "Claude task checkpoint restoration requires a native target with tools and a task board",
                ));
            }
        }
        Ok(())
    }
    pub(super) fn snapshot(
        &self,
        conversation: &Conversation,
    ) -> std::future::Ready<Result<Snapshot>> {
        std::future::ready(self.snapshot_sync(conversation))
    }

    #[inline(never)]
    fn snapshot_sync(&self, conversation: &Conversation) -> Result<Snapshot> {
        Ok(Snapshot {
            conversation: conversation.clone(),
            developer_notices: Vec::clone(&self.developer_notices.get()),
            discovered: HashSet::clone(&self.discovered.get()),
            tasks: self.task_snapshot()?,
            model: Some(self.model()),
            workspace: Some(self.workspace()),
            lineage: Some(self.lineage.clone()),
            conversation_id: Some(self.conversation_id.clone()),
            effort: self.effort(),
            thinking_disabled: self.thinking_mode.get().disabled(),
            fast_mode: self.fast_mode.load(Ordering::SeqCst),
            context: self.kept_context().filter(|_| !self.holds_back_formats()),
            ..Snapshot::default()
        })
    }
    async fn restore_snapshot(
        &self,
        conversation: &mut Conversation,
        snapshot: Snapshot,
    ) -> Result<()> {
        self.restore_tasks(snapshot.tasks)?;
        self.discovered.set(snapshot.discovered);
        self.developer_notices.set(snapshot.developer_notices);
        *conversation = snapshot.conversation;
        Ok(())
    }
    async fn merge_developer_notices(
        &self,
        policy: &dyn ClaudeExecutionPolicy,
        operation: &str,
        selected: &mut HashSet<String>,
    ) -> Result<()> {
        let notices = policy.developer_notices(operation.to_owned()).await?;
        for notice in &notices {
            selected.remove(&notice.0);
        }
        self.developer_notices.update(|queued| {
            for notice in &notices {
                if !queued.iter().any(|(id, _)| id == &notice.0) {
                    queued.push(notice.clone());
                }
            }
        });
        Ok(())
    }

    async fn load(&self, operation: String, mut selected: HashSet<String>) -> Loaded {
        let policy = self
            .policy
            .as_deref()
            .expect("a Claude continuation loads only under a policy");
        let mut conversation = None;
        let held = self.held_cursor(&operation);
        let continuation = match held {
            Some(held) => Ok(Some(Err(held))),
            None => policy
                .continuation_paged(operation.clone())
                .await
                .map(|continuation| continuation.map(Ok)),
        };
        let cursor = match continuation {
            Ok(Some(Ok(continuation))) => self
                .continued(policy, &operation, continuation, &mut conversation)
                .await
                .map(Some),
            Ok(Some(Err(held))) => self
                .resume_cursor(policy, &operation, held, &mut conversation)
                .await
                .map(Some),
            Ok(None) => self
                .merge_developer_notices(policy, &operation, &mut selected)
                .await
                .map(|()| None),
            Err(error) => Err(error),
        };
        Loaded {
            conversation,
            cursor,
            selected,
        }
    }

    async fn continued(
        &self,
        policy: &dyn ClaudeExecutionPolicy,
        operation: &str,
        continuation: ClaudeContinuation,
        restored: &mut Option<Conversation>,
    ) -> Result<Cursor> {
        let mut cursor: Cursor =
            serde_json::from_value(continuation.head).map_err(recovery_error)?;
        #[cfg(not(nanocode_gates_only))]
        if let Some(pages) = continuation.pages {
            apply_pages(&mut cursor.snapshot.conversation, pages)?;
        }
        if let Some(base) = cursor.pending_base.take() {
            let prefix = usize::try_from(base)
                .ok()
                .and_then(|base| cursor.snapshot.conversation.messages.get(..base))
                .ok_or_else(|| {
                    recovery_error("Claude continuation pending prefix exceeds its conversation")
                })?;
            cursor.pending = prefix
                .iter()
                .cloned()
                .chain(std::mem::take(&mut cursor.pending))
                .collect::<history::History>();
        }
        self.resume_cursor(policy, operation, cursor, restored)
            .await
    }

    fn held_cursor(&self, operation: &str) -> Option<Cursor> {
        let held = self.held.take()?;
        let resumed = (held.operation.as_deref() == Some(operation)).then(|| held.clone());
        self.held.put(held);
        resumed
    }

    async fn resume_cursor(
        &self,
        policy: &dyn ClaudeExecutionPolicy,
        operation: &str,
        mut cursor: Cursor,
        restored: &mut Option<Conversation>,
    ) -> Result<Cursor> {
        cursor.recovered_code_index = Some(cursor.index);

        if cursor.model_receipt_start.is_none() {
            cursor.model_receipt_start = Some(cursor.index.saturating_add(1));
        }
        if cursor.operation.as_deref() != Some(operation)
            || cursor.snapshot.provider != "claude"
            || cursor.snapshot.version != 1
        {
            return Err(recovery_error("invalid Claude execution continuation"));
        }

        let mut conversation = Conversation::default();
        self.restore_snapshot(&mut conversation, std::mem::take(&mut cursor.snapshot))
            .await
            .map_err(recovery_error)?;
        self.merge_developer_notices(policy, operation, &mut cursor.developer_notice_ids)
            .await?;
        self.rebind_code_only_tools(&mut cursor, &mut conversation.messages);
        *restored = Some(conversation);
        Ok(cursor)
    }

    pub(super) async fn cursor(
        &self,
        conversation: &mut Conversation,
        operation: Option<&str>,
        speed: Option<crate::Speed>,
        prompt: Option<&Prompt>,
        mut developer_notice_ids: HashSet<String>,
        journal: &mut Journal,
    ) -> Result<Cursor> {
        if let (Some(_), Some(operation)) = (&self.policy, operation) {
            let state = self.shared();
            let operation = operation.to_owned();
            let loaded = self
                .session()
                .persist(move || {
                    Box::pin(async move { state.load(operation, developer_notice_ids).await })
                })
                .await?;
            developer_notice_ids = loaded.selected;
            if let Some(restored) = loaded.conversation {
                *conversation = restored;
            }
            if let Some(cursor) = loaded.cursor? {
                journal.operation.clone_from(&cursor.operation);
                return Ok(cursor);
            }
        }
        self.outlived_cache();
        let mut template = self.request_template(speed, conversation.effort_pin);
        if self.lineage.depth > 0 {
            conversation.fallback_latch = FallbackLatch::Main;
        }
        if conversation.escalated
            && let Some(escalation) = &self.escalation
        {
            self.retarget_template_model(&mut template, &escalation.model);
        }
        if let Some(model) = conversation.fallback_latch.model() {
            self.retarget_template_model(&mut template, model);
        }
        let kept = self.kept_prefix.get();
        let dynamic = match self.dynamic_tools.is_empty() {
            true => HashSet::new(),
            false => self
                .dynamic_catalog()
                .into_iter()
                .map(|(definition, _)| definition.name)
                .collect(),
        };
        let static_names = self
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .chain(kept.iter().flat_map(|kept| {
                kept.tools.iter().filter_map(|tool| match tool {
                    ClaudeToolSpec::Client(tool)
                        if !dynamic.contains(&tool.name)
                            || crate::sim::mutated(crate::sim::Mutation::KeptToolsStayStatic) =>
                    {
                        Some(tool.name.as_str())
                    }
                    ClaudeToolSpec::Client(_) | ClaudeToolSpec::Server(_) => None,
                })
            }))
            .collect::<HashSet<_>>();
        let dynamic_tool_names = template
            .tools
            .iter()
            .filter_map(|tool| match tool {
                ClaudeToolSpec::Client(tool) if !static_names.contains(tool.name.as_str()) => {
                    Some(tool.name.clone())
                }
                _ => None,
            })
            .collect();
        let wire_profile = self
            .client
            .freeze_wire_profile(template.cache_control.is_some());
        #[cfg_attr(target_family = "wasm", allow(unused_mut))]
        let mut cursor = Cursor {
            recovered_code_index: None,
            unresolved: None,
            lifecycle_turn_id: candidate_id("lifecycle"),
            stop_hook_active: false,
            finish_checked: false,
            fresh_attempts: 0,
            persistence_nudged: false,
            instruction_revision: None,
            snapshot: Snapshot::default(),
            template,
            dynamic_tool_names,
            wire_profile: Some(wire_profile),
            threshold: self.compaction_threshold(),
            parallel: self.parallel_tools,
            tool_search: self.client_tool_search,
            operation: operation.map(str::to_owned),
            prepared: false,
            developer_notice_ids,
            frozen_prompt: prompt
                .filter(|prompt| {
                    matches!(
                        prompt.instruction,
                        nanocode_agent_core::input::PromptInput::Content(_)
                    )
                })
                .cloned(),
            pending_base: None,
            pending: history::History::default(),
            usage: Usage::default(),
            index: 0,
            steers: 0,
            model_step_offset: 1,
            model_receipt_start: Some(0),
            context_recovery_attempted: false,
            output_continuations: 0,
            thinking_only_nudged: false,
            refusal_recovered: false,
            refusal_continuations: 0,
        };

        #[cfg(not(target_family = "wasm"))]
        if self.policy.is_some() && self.task_board.is_some() {
            cursor.parallel = false;
        }
        let resumed_usage = conversation
            .resumed_usage
            .take()
            .filter(|resumed| operation == Some(resumed.0.as_str()));
        if let (Some(policy), Some(operation)) = (&self.policy, operation)
            && let Some(calls) = policy.resumed(operation)
            && !crate::sim::mutated(crate::sim::Mutation::FoldResumeReadmits)
        {
            cursor.prepared = true;
            if !crate::sim::mutated(crate::sim::Mutation::ResumeDropsRevision) {
                cursor.instruction_revision = prompt.and_then(Prompt::instruction_revision);
            }
            cursor.index = calls;
            let mut usage = resumed_usage.as_deref().map(|(_, total, _)| total.clone());
            if let Some(round) = conversation.unresolved.take()
                && let Some(index) = calls.checked_sub(1)
                && !crate::sim::mutated(crate::sim::Mutation::UnresolvedReadReportedUnknown)
            {
                let answered = conversation
                    .messages
                    .last()
                    .is_some_and(|last| last.role() == Role::Assistant);
                let results = if answered {
                    None
                } else {
                    conversation.messages.pop()
                };
                let assistant = conversation.messages.pop();
                assert!(
                    (answered || results.is_some()) && assistant.is_some(),
                    "an unresolved round or a final answer ends the restored conversation"
                );
                cursor.index = index;
                cursor.unresolved = Some((index, *round));
                usage = resumed_usage.as_deref().map(|(_, _, prior)| prior.clone());
            }
            if let Some(usage) = usage
                && !crate::sim::mutated(crate::sim::Mutation::ResumeDropsUsage)
            {
                cursor.usage = usage;
            }
            cursor.pending = conversation.packed_messages();
            journal.operation.clone_from(&cursor.operation);
        } else if let Some((_, total, _)) = resumed_usage.as_deref()
            && !crate::sim::mutated(crate::sim::Mutation::ResumeDropsUsage)
        {
            cursor.usage = total.clone();
        }
        Ok(cursor)
    }

    pub(super) async fn stage_cursor(
        &self,
        cursor: &mut Cursor,
        conversation: &mut Conversation,
        journal: &mut Journal,
    ) -> Result<()> {
        if journal.operation.is_none() {
            self.defer_cursor(cursor, conversation, journal).await?;
        }
        Ok(())
    }

    pub(super) fn persists(&self, cursor: &Cursor) -> bool {
        self.policy.is_some() && cursor.operation.is_some()
    }

    pub(super) fn holds_back_formats(&self) -> bool {
        self.policy
            .as_ref()
            .is_some_and(|policy| policy.holds_back_formats())
    }

    pub(super) fn pages_messages(&self) -> bool {
        #[cfg(nanocode_gates_only)]
        {
            false
        }
        #[cfg(not(nanocode_gates_only))]
        {
            self.policy
                .as_ref()
                .is_some_and(|policy| policy.pages_messages())
        }
    }

    fn journals_continuation(&self) -> bool {
        #[cfg(nanocode_gates_only)]
        {
            self.policy.is_none()
        }
        #[cfg(not(nanocode_gates_only))]
        {
            self.policy
                .as_ref()
                .is_none_or(|policy| policy.journals_continuation())
        }
    }

    pub(super) fn retain_pending(&self, cursor: &mut Cursor, pending: &history::History) {
        if self.persists(cursor) {
            if cursor.pending.is_empty()
                && let Some(spare) = self.cursor_lists.take()
            {
                cursor.pending = spare;
            }
            cursor.pending.refill(pending);
        }
    }
    #[cfg(nanocode_gates_only)]
    pub(super) fn defer_cursor(
        &self,
        cursor: &mut Cursor,
        conversation: &mut Conversation,
        journal: &mut Journal,
    ) -> std::future::Ready<Result<()>> {
        std::future::ready(self.defer_cursor_sync(cursor, conversation, journal))
    }

    #[cfg(not(nanocode_gates_only))]
    #[inline(never)]
    pub(super) fn defer_cursor<'a>(
        &'a self,
        cursor: &'a mut Cursor,
        conversation: &'a mut Conversation,
        journal: &'a mut Journal,
    ) -> AgentFuture<'a, Result<()>> {
        Box::pin(self.defer_cursor_inner(cursor, conversation, journal))
    }

    #[cfg(nanocode_gates_only)]
    #[inline(never)]
    fn defer_cursor_sync(
        &self,
        cursor: &mut Cursor,
        conversation: &mut Conversation,
        journal: &mut Journal,
    ) -> Result<()> {
        if self.code_only && !is_code_only_catalog(&cursor.template.tools) {
            cursor.template.tools = self.code_only_tools();
            self.classify_code_only_tools(cursor);
            cursor.tool_search = false;
        }
        if self.persists(cursor) && !self.journals_continuation() {
            let committed = std::mem::take(&mut conversation.messages);
            let snapshot = self.snapshot_sync(conversation);
            conversation.messages = committed;
            let mut snapshot = snapshot?;
            snapshot.context = None;
            if !crate::sim::mutated(crate::sim::Mutation::RetryReadmits) {
                let (mut messages, mut pending) = self.held.take().map_or_else(
                    || self.held_lists.take().unwrap_or_default(),
                    |held| (held.snapshot.conversation.messages, held.pending),
                );
                messages.refill(&conversation.messages);
                snapshot.conversation.messages = messages;
                let kept_snapshot = std::mem::take(&mut cursor.snapshot);
                let kept_pending = std::mem::take(&mut cursor.pending);
                let mut held = cursor.clone();
                cursor.snapshot = kept_snapshot;
                cursor.pending = kept_pending;
                pending.refill(&cursor.pending);
                held.pending = pending;
                held.snapshot = snapshot;
                assert_eq!(
                    held.pending.len(),
                    cursor.pending.len(),
                    "a held cursor holds the pending history"
                );
                let round = held.index;
                drop(self.held.put(held));
                if let (Some(policy), Some(operation)) =
                    (self.policy.as_deref(), cursor.operation.as_deref())
                {
                    policy.passed(operation, round);
                }
            }
            journal.operation.clone_from(&cursor.operation);
            self.persistence_ready.notify_waiters();
        }
        Ok(())
    }

    #[cfg(not(nanocode_gates_only))]
    async fn defer_cursor_inner(
        &self,
        cursor: &mut Cursor,
        conversation: &mut Conversation,
        journal: &mut Journal,
    ) -> Result<()> {
        if self.code_only && !is_code_only_catalog(&cursor.template.tools) {
            cursor.template.tools = self.code_only_tools();
            self.classify_code_only_tools(cursor);
            cursor.tool_search = false;
        }

        if self.persists(cursor) && !self.journals_continuation() {
            let committed = std::mem::take(&mut conversation.messages);
            let snapshot = self.snapshot_sync(conversation);
            conversation.messages = committed;
            let mut snapshot = snapshot?;
            snapshot.context = None;
            if !crate::sim::mutated(crate::sim::Mutation::RetryReadmits) {
                let (mut messages, mut pending) = self.held.take().map_or_else(
                    || self.held_lists.take().unwrap_or_default(),
                    |held| (held.snapshot.conversation.messages, held.pending),
                );
                messages.refill(&conversation.messages);
                snapshot.conversation.messages = messages;
                let kept_snapshot = std::mem::take(&mut cursor.snapshot);
                let kept_pending = std::mem::take(&mut cursor.pending);
                let mut held = cursor.clone();
                cursor.snapshot = kept_snapshot;
                cursor.pending = kept_pending;
                pending.refill(&cursor.pending);
                held.pending = pending;
                held.snapshot = snapshot;
                assert_eq!(
                    held.pending.len(),
                    cursor.pending.len(),
                    "a held cursor holds the pending history"
                );
                let round = held.index;
                drop(self.held.put(held));
                if let (Some(policy), Some(operation)) =
                    (self.policy.as_deref(), cursor.operation.as_deref())
                {
                    policy.passed(operation, round);
                }
            }
            journal.operation.clone_from(&cursor.operation);
            self.persistence_ready.notify_waiters();
        } else if self.persists(cursor) {
            #[cfg(not(nanocode_gates_only))]
            {
                cursor.snapshot = self.snapshot(&Conversation::default()).await?;
                cursor.snapshot.context = None;
                cursor.snapshot.conversation = std::mem::take(conversation);
                let mut paging = self.paging.take().unwrap_or_default();
                paging.stored(self.policy.as_deref());
                let pooled = self.pool_template(cursor, &mut paging).await;
                let encoded =
                    pooled.and_then(|()| encode_cursor(cursor, self.pages_messages(), &mut paging));
                self.paging.put(paging);
                *conversation = std::mem::take(&mut cursor.snapshot).conversation;
                journal.operation.clone_from(&cursor.operation);
                journal.advance(encoded?);
            }
            #[cfg(nanocode_gates_only)]
            {
                let _ = (conversation, journal);
            }
        }
        Ok(())
    }
    #[cfg(not(nanocode_gates_only))]
    async fn pool_template(&self, cursor: &Cursor, paging: &mut Paging) -> Result<()> {
        let Some(policy) = self
            .policy
            .as_ref()
            .filter(|policy| policy.pages_messages())
        else {
            return Ok(());
        };
        let prompt = TemplatePrompt {
            system: cursor.template.system.as_ref(),
            tools: &cursor.template.tools,
        };
        let record = template_record(&prompt, paging)?;
        if paging.pooled.as_deref() != Some(record.key()) && policy.pool(record.clone()).await? {
            paging.pooled = Some(record.key().to_owned());
        }
        Ok(())
    }
    #[inline(never)]
    pub(super) fn flush_for_lifecycle<'a>(
        &'a self,
        event: &'a crate::ClaudeLifecycleEvent,
        cursor: &'a mut Cursor,
        conversation: &'a mut Conversation,
        journal: &'a mut Journal,
    ) -> AgentFuture<'a, Result<()>> {
        Box::pin(self.flush_for_lifecycle_inner(event, cursor, conversation, journal))
    }

    async fn flush_for_lifecycle_inner(
        &self,
        event: &crate::ClaudeLifecycleEvent,
        cursor: &mut Cursor,
        conversation: &mut Conversation,
        journal: &mut Journal,
    ) -> Result<()> {
        if self
            .tool_hooks
            .iter()
            .any(|hook| hook.handles_lifecycle(event))
        {
            self.stage_cursor(cursor, conversation, journal).await?;
            self.flush_journal(journal).await?;
        }
        Ok(())
    }
    pub(super) async fn defer_journal(&self, journal: &mut Journal) -> Result<()> {
        let (Some(policy), Some(operation)) = (&self.policy, journal.operation.clone()) else {
            return Ok(());
        };
        let writes = journal.take();
        if writes.is_empty() {
            return Ok(());
        }
        let advanced = writes
            .iter()
            .any(|write| matches!(write, JournalWrite::Advance(_)));
        policy.defer_writes(operation, writes).await?;
        if advanced {
            self.persistence_ready.notify_waiters();
        }
        Ok(())
    }
    #[inline(never)]
    pub(super) fn flush_journal<'a>(
        &'a self,
        journal: &'a mut Journal,
    ) -> AgentFuture<'a, Result<()>> {
        Box::pin(self.flush_journal_inner(journal))
    }

    async fn flush_journal_inner(&self, journal: &mut Journal) -> Result<()> {
        let (Some(policy), Some(operation)) = (&self.policy, journal.operation.clone()) else {
            return Ok(());
        };
        let writes = journal.take();
        if writes.is_empty() {
            return Ok(());
        }
        let advanced = writes
            .iter()
            .any(|write| matches!(write, JournalWrite::Advance(_)));
        policy.commit_writes(operation, writes, None).await?;
        if advanced {
            self.committed();
            self.persistence_ready.notify_waiters();
        }
        Ok(())
    }
    fn committed(&self) {
        #[cfg(not(nanocode_gates_only))]
        if let Some(mut paging) = self.paging.take() {
            paging.committed(self.memory_budget.is_some());
            self.paging.put(paging);
        }
    }
    pub(super) async fn settle(
        &self,
        conversation: &mut Conversation,
        request: &BackendPrompt,
        result: &Result<TurnResult>,
    ) -> Result<()> {
        let (Some(policy), Some(operation)) = (&self.policy, &request.request_id) else {
            return Ok(());
        };

        if result
            .as_ref()
            .err()
            .is_some_and(|error| error.execution_policy_disposition().is_some())
        {
            self.life.stop();
            return Ok(());
        }
        let state = self.shared();
        let (policy, operation, key) = (Arc::clone(policy), operation.clone(), request.key);
        if matches!(result, Err(NanocodeError::TurnCancelled)) && self.life.closing() {
            return self
                .session()
                .persist(move || {
                    Box::pin(async move {
                        let released = policy.release(operation).await;
                        let cleared = state.clear_operation(key).await;
                        state.persistence_ready.notify_waiters();
                        released.and(cleared)
                    })
                })
                .await?;
        }
        loop {
            let seen = self
                .session
                .get()
                .map_or(0, crate::session::Session::revision);
            let (checkpoint, settlement) = self.settlement(conversation, &policy, result).await?;
            let (state, policy, operation) =
                (Arc::clone(&state), Arc::clone(&policy), operation.clone());
            let settled = self
                .session()
                .persist_at(seen, move || {
                    Box::pin(async move {
                        let settled = policy
                            .settle_encoded(operation, checkpoint, settlement)
                            .await;
                        if settled.is_err() {
                            state.life.stop();
                        } else {
                            state.committed();
                        }
                        let cleared = state.clear_operation(key).await;
                        state.persistence_ready.notify_waiters();
                        settled.and(cleared)
                    })
                })
                .await?;
            if let Some(settled) = settled {
                return settled;
            }
        }
    }

    async fn settlement(
        &self,
        conversation: &mut Conversation,
        policy: &Arc<dyn ClaudeExecutionPolicy>,
        result: &Result<TurnResult>,
    ) -> Result<(EncodedState, Settlement)> {
        if !policy.journals_continuation() {
            let settlement = settlement_of(result, None)?;
            if !matches!(settlement, Settlement::FailAttempt(_)) {
                if let Some(held) = self.held.take() {
                    self.held_lists
                        .put((held.snapshot.conversation.messages, held.pending));
                }
                drop(self.held_response.take());
            }
            let json = serde_json::value::to_raw_value(&Value::Null).map_err(provider_error)?;
            return Ok((
                EncodedState {
                    json,
                    records: Vec::new(),
                },
                settlement,
            ));
        }
        #[cfg(not(nanocode_gates_only))]
        {
            let mut snapshot = self.snapshot(&Conversation::default()).await?;
            snapshot.conversation = std::mem::take(conversation);
            let mut paging = self.paging.take().unwrap_or_default();
            paging.stored(Some(&**policy));
            let checkpoint = encode_snapshot(&mut snapshot, policy.pages_messages(), &mut paging);
            self.paging.put(paging);
            *conversation = snapshot.conversation;
            let checkpoint = checkpoint?;
            let settlement = settlement_of(
                result,
                conversation
                    .messages
                    .last()
                    .filter(|_| policy.pages_messages()),
            )?;
            Ok((checkpoint, settlement))
        }
        #[cfg(nanocode_gates_only)]
        {
            let _ = conversation;
            let json = serde_json::value::to_raw_value(&Value::Null).map_err(provider_error)?;
            let settlement = settlement_of(result, None)?;
            Ok((
                EncodedState {
                    json,
                    records: Vec::new(),
                },
                settlement,
            ))
        }
    }

    async fn clear_operation(&self, key: BackendTurnKey) -> Result<()> {
        self.steering()
            .call(move |turns| {
                if let Some(turn) = turns.get_mut(&key) {
                    turn.operation = None;
                }
            })
            .await
    }
    #[inline(never)]
    pub(super) fn durable_tool<'a>(
        &'a self,
        control: (&'a Cursor, &'a Cancellation),
        call: (&'a str, &'a str, super::history::ToolInput, bool),
        handler: Option<&'a Handler>,
        events: &'a AgentEventPublisher,
        journal: (Vec<JournalWrite>, crate::durability_rt::ResultTiming),
    ) -> AgentFuture<'a, Result<(ContentBlock, Option<JournalWrite>)>> {
        Box::pin(self.durable_tool_inner(control, call, handler, events, journal))
    }

    async fn durable_tool_inner(
        &self,
        control: (&Cursor, &Cancellation),
        call: (&str, &str, super::history::ToolInput, bool),
        handler: Option<&Handler>,
        events: &AgentEventPublisher,
        journal: (Vec<JournalWrite>, crate::durability_rt::ResultTiming),
    ) -> Result<(ContentBlock, Option<JournalWrite>)> {
        #[derive(Serialize)]
        struct Call<'a> {
            id: &'a str,
            input: &'a crate::RawInput,
            name: &'a str,
        }
        #[derive(Serialize)]
        struct Completed<'a> {
            result: &'a ContentBlock,
            tasks: Option<Value>,
            discovered: &'a HashSet<String>,
        }
        let (cursor, cancel) = control;
        let (
            id,
            name,
            super::history::ToolInput {
                value: input,
                recorded: shared,
            },
            cell,
        ) = call;
        let (writes, timing) = journal;
        let index = cursor.index;
        let step = format!("tool-{index}-{id}");
        let effect = cursor.effect(self, &step);
        let admitted = if let Some(effect) = &effect {
            let payload = if self.pages_messages() {
                serde_json::value::to_raw_value(&Call {
                    id,
                    input: &input,
                    name,
                })
                .map_err(provider_error)?
            } else {
                serde_json::value::to_raw_value(&Value::Null).map_err(provider_error)?
            };
            effect.begin_tool(payload, writes).await?
        } else {
            Step::Execute
        };
        let interrupted = match &admitted {
            Step::Interrupted => true,
            Step::Replay(_) => false,
            Step::Execute => self.unanswered_intent(id, name).await?,
        };
        if let Step::Replay(value) = admitted {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Receipt {
                result: ContentBlock,
                tasks: Option<Value>,
                discovered: HashSet<String>,
            }
            let mut receipt: Receipt = serde_json::from_value(value).map_err(recovery_error)?;
            let content = match &mut receipt.result {
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    ..
                } if tool_use_id == id => content,
                _ => {
                    return Err(recovery_error(
                        "tool receipt does not match the admitted call",
                    ));
                }
            };
            super::images::prepare_tool_images_tracking(
                content,
                crate::prompt::ImageResolution::of(&cursor.template.model),
                &self.images,
                Some(&self.blob_sizes),
            )
            .await?;
            self.restore_tasks(receipt.tasks).map_err(recovery_error)?;
            self.discovered
                .update(|discovered| discovered.extend(receipt.discovered.iter().cloned()));
            return Ok((receipt.result, None));
        }
        let unknown = || {
            ContentBlock::tool_result_content(id, ToolResultContent::Text("Tool execution interrupted; outcome unknown. Do not assume it did not run or automatically repeat it.".into()), true)
        };
        let recovered = match handler {
            Some(_) if interrupted => {
                self.recover_tool(id, name, events, (cursor, cancel))
                    .await?
            }
            _ => Recovered::Unknown,
        };
        let was_interrupted = interrupted;
        let undispatched = matches!(recovered, Recovered::NotDispatched);
        let recovered = match (recovered, handler) {
            (Recovered::Reply(reply), Some(handler)) => Some((reply, handler)),
            _ => None,
        };
        let interrupted = interrupted && recovered.is_none() && !undispatched;
        let input_value = input.to_value();
        drop(input);
        let checked = handler
            .filter(|_| crate::upstream::tool_definition(name).is_some())
            .and_then(|_| {
                cursor.template.tools.iter().find_map(|tool| match tool {
                    ClaudeToolSpec::Client(tool) if tool.name == name => {
                        Some(crate::tools::input::validate(
                            name,
                            tool.input_schema.as_value(),
                            &input_value,
                        ))
                    }
                    _ => None,
                })
            });
        let unparsed = input_value
            .as_object()
            .filter(|input| input.len() == 1)
            .and_then(|input| input.get("__unparsedToolInput"))
            .map(|unparsed| {
                (
                    unparsed
                        .get("raw")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    unparsed.get("len").and_then(Value::as_u64),
                )
            });
        // A coerced input no longer matches the recorded bytes, so only an uncoerced one shares them.
        let (called, invalid) = match checked {
            _ if recovered.is_some() => ((input_value, shared), None),
            Some(Ok(Some(coerced))) => ((coerced, None), None),
            Some(Err(error)) => ((input_value, shared), Some(error)),
            Some(Ok(None)) | None => ((input_value, shared), None),
        };
        let mut emit_unknown = interrupted;
        let result = if let Some((reply, handler)) = recovered {
            self.call_tool(
                id,
                name,
                called,
                handler,
                events,
                (cursor, cancel, Some(reply), cell),
            )
            .await?
        } else if let Some(settled) = self.settled_fact(id).await? {
            emit_unknown = emit_unknown || was_interrupted;
            settled
        } else if interrupted {
            let content = ToolResultContent::Text(HOST_CRASHED.into());
            if self.facts().is_some_and(|facts| facts.facts_only()) {
                self.fact_result(id, &content, true, None, None, None, None)
                    .await?;
            }
            ContentBlock::tool_result_content(id, content, true)
        } else if cancel.is_cancelled() {
            unknown()
        } else if handler.is_some()
            && let Some((Some(raw), Some(len))) = &unparsed
        {
            let mut units = 0;
            let shown: String = raw
                .chars()
                .take_while(|c| {
                    units += c.len_utf16();
                    units <= 200
                })
                .collect();
            ContentBlock::tool_result_content(
                id,
                ToolResultContent::Text(format!(
                    "<tool_use_error>InputValidationError: {name} was called with input that could not be parsed as JSON.\nYou sent (first {} of {len} bytes): {shown}\nCommon causes: unescaped backslashes in file paths (use / or \\\\), unescaped control characters, or truncated output. Retry with valid JSON.</tool_use_error>",
                    shown.encode_utf16().count()
                )),
                true,
            )
        } else if let Some(error) = &invalid {
            ContentBlock::tool_result_content(
                id,
                ToolResultContent::Text(format!(
                    "<tool_use_error>InputValidationError: {error}</tool_use_error>"
                )),
                true,
            )
        } else if !undispatched
            && self.code_only
            && cursor.recovered_code_index == Some(index)
            && name == "exec"
        {
            ContentBlock::tool_result_content(id, ToolResultContent::Text(
                "Code Mode admission was lost during recovery; prior effects may have outcome unknown. No code was executed in this attempt. Reconcile those effects before using a fresh cell from a new model request.".into()
            ), true)
        } else if let Some(handler) = handler
            && matches!(name, "exec" | "wait")
        {
            self.call_tool(
                id,
                name,
                called,
                handler,
                events,
                (cursor, cancel, None, cell),
            )
            .await?
        } else if let Some(handler) = handler {
            nanocode_sync::select! {
                result = self.call_tool(id, name, called, handler, events, (cursor, cancel, None, cell)) => result?,
                () = cancel.cancelled() => match self.abandoned(id).await? {
                    Some(settled) => settled,
                    None => unknown(),
                },
            }
        } else if self.code_only
            && name != "exec"
            && name != "wait"
            && cursor
                .template
                .tools
                .iter()
                .any(|tool| matches!(tool, ClaudeToolSpec::Client(tool) if tool.name == name))
        {
            ContentBlock::tool_result_content(
                id,
                ToolResultContent::Text(format!(
                    "Direct tool {name} was retired during Code Mode recovery. Its prior outcome is unknown; no handler was invoked in this attempt. Reconcile effects before repeating through exec."
                )),
                true,
            )
        } else if self.code_only
            && self
                .nested_tools
                .as_ref()
                .is_some_and(|nested| nested(name))
        {
            let call = if name.contains('-') || name.starts_with(|c: char| c.is_ascii_digit()) {
                format!("use the `tools` entry listed as {name} in `ALL_TOOLS`")
            } else {
                format!("`await tools.{name}(...)`")
            };
            ContentBlock::tool_result_content(
                id,
                ToolResultContent::Text(format!(
                    "{name} is not a top-level tool; no handler was invoked. Only exec and wait are top-level. Call {name} from JavaScript inside exec through the global tools object: {call}."
                )),
                true,
            )
        } else {
            ContentBlock::tool_result_content(
                id,
                ToolResultContent::Text(unavailable(name, &cursor.template.tools)),
                true,
            )
        };
        let revived = match &result {
            ContentBlock::ToolResult {
                content: ToolResultContent::Text(text),
                is_error: Some(true),
                ..
            } if text == HOST_CRASHED => {
                super::async_tools::crashed(self, id, name, events, cursor)
            }
            _ => None,
        };
        let result = match revived {
            Some(block) => {
                emit_unknown = false;
                block
            }
            None => result,
        };
        let mut deferred = None;
        if let Some(effect) = &effect {
            let completion = effect.completion(&Completed {
                result: &result,
                tasks: self.task_snapshot()?,
                discovered: &self.discovered.get(),
            })?;
            match timing {
                crate::durability_rt::ResultTiming::NextCommit => deferred = Some(completion),
                crate::durability_rt::ResultTiming::Now => {
                    self.policy_writes(effect, vec![completion]).await?;
                }
            }
        }
        if emit_unknown {
            self.emit(
                events,
                AgentEventKind::ToolResult,
                json!({
                    "call_id": id,
                    "tool": name,
                    "status": "unknown",
                    "result": HOST_CRASHED,
                    "outcome_unknown": true,
                    "duration_ns": 0,
                    "started_after_ns": null,
                }),
            );
        }
        Ok((result, deferred))
    }
    pub(super) async fn policy_writes(
        &self,
        effect: &Effect<'_>,
        writes: Vec<JournalWrite>,
    ) -> Result<()> {
        effect
            .policy
            .commit_writes(effect.operation.to_owned(), writes, None)
            .await
            .map(drop)
    }
}

#[cfg(not(nanocode_gates_only))]
pub(super) fn decode_pages<T: serde::de::DeserializeOwned>(
    payloads: Vec<EncodedPayload>,
) -> Result<Vec<T>> {
    let mut decoded = Vec::with_capacity(payloads.len());
    for payload in payloads {
        let value = payload.decode::<Value>().map_err(provider_error)?;
        drop(payload);
        decoded.push(serde_json::from_value(value).map_err(provider_error)?);
    }
    Ok(decoded)
}

#[cfg(nanocode_gates_only)]
pub(super) async fn retain_code_calls(
    _policy: Option<&dyn ClaudeExecutionPolicy>,
    conversation: &mut Conversation,
    tool_use_id: &str,
    calls: Vec<Value>,
) -> Result<()> {
    conversation.push_code_round(tool_use_id, calls);
    let mut bytes = conversation
        .code_calls
        .iter()
        .map(|round| round.bytes() as u64)
        .sum::<u64>();
    while conversation.code_calls_over(bytes) {
        let dropped = conversation.code_calls.remove(0).bytes() as u64;
        bytes = bytes
            .checked_sub(dropped)
            .expect("a dropped code round was counted in the window's bytes");
        conversation.code_calls_omitted_rounds =
            conversation.code_calls_omitted_rounds.saturating_add(1);
    }
    Ok(())
}

#[cfg(not(nanocode_gates_only))]
pub(crate) use legacy_paging::CodeCallPages;
#[cfg(not(nanocode_gates_only))]
use legacy_paging::{
    BODY_READS_IN_BUDGET, RECORD_READ_BYTES_PER_VALUE_BYTE, RESTORE_BATCH_GROWTH, TemplatePrompt,
    apply_pages, decode_stored, encode_cursor, encode_snapshot, read_cost, template_record,
};
#[cfg(not(nanocode_gates_only))]
pub(super) use legacy_paging::{
    Paging, StoredRecords, load_paged, materialize_code_calls, prepend_compacted,
    retain_code_calls, unpage,
};

#[cfg(not(nanocode_gates_only))]
mod legacy_paging {
    use super::*;

    pub(super) fn apply_pages(
        conversation: &mut Conversation,
        pages: ContinuationPages,
    ) -> Result<()> {
        conversation.messages = decode_stored(pages.messages)?.into();
        if let Some(code_calls) = pages.code_calls {
            conversation.code_calls = decode_pages(code_calls)?;
        }
        if pages.code_call_pages.is_some() && !conversation.code_calls.is_empty() {
            return Err(recovery_error(
                "a paged Claude checkpoint holds both inline and paged code rounds",
            ));
        }
        conversation.code_call_pages = pages.code_call_pages;
        if let Some(compacted) = pages.compacted {
            conversation.compacted = decode_pages(compacted)?;
        }
        if let Some(sequence) = pages.compacted_pages {
            conversation.compacted_pages = Some(sequence);
        }
        Ok(())
    }

    pub(super) fn decode_stored(payloads: Vec<EncodedPayload>) -> Result<Vec<HistoryMessage>> {
        let mut messages = Vec::with_capacity(payloads.len());
        for payload in payloads {
            messages.push(HistoryMessage::restored_stored(payload).map_err(provider_error)?);
        }
        Ok(messages)
    }

    pub(in crate::agent) fn prepend_compacted(
        conversation: &mut Conversation,
        persisted: Vec<EncodedPayload>,
    ) -> Result<()> {
        let mut compacted = decode_stored(persisted)?;
        compacted.append(&mut conversation.compacted);
        conversation.compacted = compacted;
        conversation.compacted_pages = None;
        Ok(())
    }

    #[derive(Clone)]
    pub(crate) struct CodeCallPages {
        sequence: Sequence,
        len: usize,
        skip: usize,
        bytes: Option<u64>,
        references: Option<(usize, Arc<[EncodedPayload]>)>,
    }

    #[derive(Serialize)]
    struct CodeCallPagesRef<'a> {
        sequence: &'a Sequence,
        #[serde(skip_serializing_if = "unskipped")]
        skip: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        bytes: Option<u64>,
    }

    #[derive(Deserialize)]
    struct StoredCodeCallPages {
        sequence: Sequence,
        #[serde(default)]
        skip: usize,
        #[serde(default)]
        bytes: Option<u64>,
    }

    impl Serialize for CodeCallPages {
        fn serialize<S: serde::Serializer>(
            &self,
            serializer: S,
        ) -> std::result::Result<S::Ok, S::Error> {
            CodeCallPagesRef {
                sequence: &self.sequence,
                skip: self.skip,
                bytes: self.bytes,
            }
            .serialize(serializer)
        }
    }

    impl<'de> Deserialize<'de> for CodeCallPages {
        fn deserialize<D: serde::Deserializer<'de>>(
            deserializer: D,
        ) -> std::result::Result<Self, D::Error> {
            let stored = StoredCodeCallPages::deserialize(deserializer)?;
            Self::new(&stored.sequence, stored.skip, stored.bytes).ok_or_else(|| {
                serde::de::Error::custom(format!(
                    "Claude code round pages skip {} of a sequence they do not resume past",
                    stored.skip
                ))
            })
        }
    }

    impl PartialEq for CodeCallPages {
        fn eq(&self, other: &Self) -> bool {
            self.sequence == other.sequence && self.skip == other.skip && self.bytes == other.bytes
        }
    }

    impl CodeCallPages {
        pub(crate) fn new(sequence: &Sequence, skip: usize, bytes: Option<u64>) -> Option<Self> {
            let len = sequence.count()?;
            (skip < len).then(|| Self {
                sequence: sequence.clone(),
                len,
                skip,
                bytes,
                references: None,
            })
        }

        pub(in crate::agent) const fn rounds(&self) -> usize {
            self.len - self.skip
        }

        async fn references(
            &mut self,
            policy: &dyn ClaudeExecutionPolicy,
        ) -> Result<(usize, Arc<[EncodedPayload]>)> {
            if let Some((from, references)) = &self.references
                && *from <= self.skip
            {
                return Ok((*from, Arc::clone(references)));
            }
            let references: Arc<[EncodedPayload]> = policy
                .sequence_references(self.sequence.clone(), self.skip)
                .await?
                .into();
            if references.len() != self.rounds() {
                return Err(recovery_error(format!(
                    "Claude code rounds list {} entries after {}, not {}",
                    references.len(),
                    self.skip,
                    self.rounds()
                )));
            }
            self.references = Some((self.skip, Arc::clone(&references)));
            Ok((self.skip, references))
        }

        async fn loaded(
            &mut self,
            policy: &dyn ClaudeExecutionPolicy,
        ) -> Result<Vec<history::CodeRound>> {
            let (from, references) = self.references(policy).await?;
            let wanted = references
                .get(self.skip - from..)
                .expect("cached code round references start at or before the window")
                .to_vec();
            let loaded = policy.load_records(wanted).await?;
            if loaded.len() != self.rounds() {
                return Err(recovery_error(format!(
                    "loading {} Claude code rounds returned {}",
                    self.rounds(),
                    loaded.len()
                )));
            }
            crate::sim::loaded(loaded.len() as u64, json_bytes(&loaded));
            decode_pages(loaded)
        }

        async fn drop_front(&mut self, policy: &dyn ClaudeExecutionPolicy) -> Result<u64> {
            assert!(
                self.skip < self.len,
                "a deferred code round remains to drop"
            );
            let held = self
                .bytes
                .expect("deferred code rounds drop only while their bytes are known");
            let (from, references) = self.references(policy).await?;
            let reference = references
                .get(self.skip - from)
                .expect("cached code round references cover the window")
                .clone();
            let loaded = policy.load_records(vec![reference]).await?;
            crate::sim::loaded(loaded.len() as u64, json_bytes(&loaded));
            let [round] =
                <[history::CodeRound; 1]>::try_from(decode_pages(loaded)?).map_err(|rounds| {
                    recovery_error(format!("loading a code round returned {}", rounds.len()))
                })?;
            let bytes = round.bytes() as u64;
            self.bytes = Some(held.checked_sub(bytes).ok_or_else(|| {
                recovery_error(format!(
                    "Claude code rounds record {held} bytes, fewer than their round of {bytes}"
                ))
            })?);
            self.skip += 1;
            assert!(
                self.skip <= self.len,
                "a dropped code round was in the window"
            );
            Ok(bytes)
        }
    }

    fn json_bytes(payloads: &[EncodedPayload]) -> u64 {
        payloads
            .iter()
            .filter_map(|payload| payload.json().ok())
            .map(|json| json.len() as u64)
            .sum()
    }

    pub(in crate::agent) async fn materialize_code_calls(
        policy: Option<&dyn ClaudeExecutionPolicy>,
        conversation: &mut Conversation,
    ) -> Result<()> {
        let Some(mut pages) = conversation.code_call_pages.take() else {
            return Ok(());
        };
        let policy = policy.ok_or_else(|| {
            NanocodeError::InvalidRequest("deferred Claude code rounds need their policy".into())
        })?;
        let mut rounds = pages.loaded(policy).await?;
        rounds.append(&mut conversation.code_calls);
        conversation.code_calls = rounds;
        assert!(
            conversation.code_call_pages.is_none(),
            "materialized code rounds leave no pages"
        );
        Ok(())
    }

    pub(in crate::agent) async fn retain_code_calls(
        policy: Option<&dyn ClaudeExecutionPolicy>,
        conversation: &mut Conversation,
        tool_use_id: &str,
        calls: Vec<Value>,
    ) -> Result<()> {
        conversation.push_code_round(tool_use_id, calls);
        if conversation
            .code_call_pages
            .as_ref()
            .is_some_and(|pages| pages.bytes.is_none())
        {
            materialize_code_calls(policy, conversation).await?;
        }
        let held = conversation
            .code_calls
            .iter()
            .map(|round| round.bytes() as u64)
            .sum::<u64>();
        let mut bytes = conversation
            .code_call_pages
            .as_ref()
            .and_then(|pages| pages.bytes)
            .unwrap_or(0)
            + held;
        while conversation.code_calls_over(bytes) {
            let dropped = match conversation.code_call_pages.as_mut() {
                Some(pages) => {
                    let policy = policy.ok_or_else(|| {
                        NanocodeError::InvalidRequest(
                            "deferred Claude code rounds need their policy".into(),
                        )
                    })?;
                    let dropped = pages.drop_front(policy).await?;
                    if pages.rounds() == 0 {
                        conversation.code_call_pages = None;
                    }
                    dropped
                }
                None => conversation.code_calls.remove(0).bytes() as u64,
            };
            bytes = bytes
                .checked_sub(dropped)
                .expect("a dropped code round was counted in the window's bytes");
            conversation.code_calls_omitted_rounds =
                conversation.code_calls_omitted_rounds.saturating_add(1);
        }
        Ok(())
    }

    pub(in crate::agent) async fn load_paged(
        policy: &dyn ClaudeExecutionPolicy,
        messages: &[&HistoryMessage],
    ) -> Result<Vec<HistoryMessage>> {
        let records = messages
            .iter()
            .map(|message| {
                let original = message
                    .paged_original()
                    .expect("only paged messages are loaded");
                EncodedPayload::from_key(&original)
            })
            .collect::<Vec<_>>();
        let loaded = match policy.load_records(records.clone()).await {
            Ok(loaded) => loaded,
            Err(error) if super::facts::missing_record(&error) => {
                let mut kept = Vec::with_capacity(messages.len());
                for (message, record) in messages.iter().zip(records) {
                    match policy.load_records(vec![record]).await {
                        Ok(loaded) => {
                            let [record] =
                                <[EncodedPayload; 1]>::try_from(loaded).map_err(|loaded| {
                                    recovery_error(format!(
                                        "loading a paged message returned {}",
                                        loaded.len()
                                    ))
                                })?;
                            let json = record.json().map_err(provider_error)?;
                            kept.push(HistoryMessage::loaded(json).map_err(provider_error)?);
                        }
                        Err(error) if super::facts::missing_record(&error) => {
                            kept.push(message.cleared());
                        }
                        Err(error) => return Err(error),
                    }
                }
                return Ok(kept);
            }
            Err(error) => return Err(error),
        };
        if loaded.len() != messages.len() {
            return Err(recovery_error(format!(
                "loading {} paged messages returned {}",
                messages.len(),
                loaded.len()
            )));
        }
        loaded
            .iter()
            .map(|record| {
                let json = record.json().map_err(provider_error)?;
                HistoryMessage::loaded(json).map_err(provider_error)
            })
            .collect()
    }

    pub(in crate::agent) async fn unpage(
        conversation: &mut Conversation,
        policy: &dyn ClaudeExecutionPolicy,
    ) -> Result<()> {
        for messages in [conversation.messages.vec_mut(), &mut conversation.compacted] {
            let paged = messages
                .iter()
                .enumerate()
                .filter(|(_, message)| message.paged_original().is_some())
                .map(|(at, _)| at)
                .collect::<Vec<_>>();
            if paged.is_empty() {
                continue;
            }
            let loaded = load_paged(
                policy,
                &paged.iter().map(|&at| &messages[at]).collect::<Vec<_>>(),
            )
            .await?;
            for (at, message) in paged.into_iter().zip(loaded) {
                messages[at] = message;
            }
        }
        Ok(())
    }

    const PAGED_VERSION: u32 = 4;

    #[derive(Serialize)]
    struct PagedConversation {
        messages: Sequence,
        code_calls: Sequence,
        #[serde(skip_serializing_if = "unskipped")]
        code_calls_skip: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        code_calls_bytes: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        compacted: Option<Sequence>,
        #[serde(skip_serializing_if = "Option::is_none")]
        paged: Option<Sequence>,
        #[serde(skip_serializing_if = "Option::is_none")]
        admitted_base: Option<EncodedPayload>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        admitted_tool_ids: Vec<Arc<str>>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        unadmitted_tool_ids: Vec<Arc<str>>,
    }

    #[derive(Serialize)]
    struct PagedSnapshot<'a> {
        provider: &'a str,
        version: u32,
        #[serde(flatten)]
        conversation: PagedConversation,
        #[serde(skip_serializing_if = "Option::is_none")]
        instructions: Option<EncodedPayload>,
        #[serde(skip_serializing_if = "Option::is_none")]
        template: Option<EncodedPayload>,
        snapshot: &'a RawValue,
    }

    #[derive(Serialize)]
    struct PagedCursor<'a> {
        version: u32,
        #[serde(flatten)]
        conversation: PagedConversation,
        pending: Sequence,
        template: EncodedPayload,
        cursor: &'a RawValue,
    }

    #[derive(Serialize)]
    struct AdmittedBase<'a> {
        ids: &'a BTreeSet<&'a str>,
    }

    const fn unskipped(skip: &usize) -> bool {
        *skip == 0
    }

    struct Detached {
        messages: Vec<HistoryMessage>,
        code_calls: Vec<history::CodeRound>,
        code_calls_omitted: u64,
        code_call_pages: Option<CodeCallPages>,
        compacted: Vec<HistoryMessage>,
        compacted_pages: Option<Sequence>,
        admitted_tool_ids: history::AdmittedIds,
    }

    impl Detached {
        fn take(conversation: &mut Conversation) -> Self {
            Self {
                messages: std::mem::take(&mut conversation.messages).into_vec(),
                code_calls: std::mem::take(&mut conversation.code_calls),
                code_calls_omitted: conversation.code_calls_omitted_rounds,
                code_call_pages: conversation.code_call_pages.take(),
                compacted: std::mem::take(&mut conversation.compacted),
                compacted_pages: conversation.compacted_pages.take(),
                admitted_tool_ids: std::mem::take(&mut conversation.admitted_tool_ids),
            }
        }

        fn code_calls_bytes(&self) -> Option<u64> {
            if !crate::formats::writes(crate::formats::CODE_CALL_PAGES)
                || (self.code_calls.is_empty() && self.code_call_pages.is_none())
            {
                return None;
            }
            let held = self
                .code_calls
                .iter()
                .map(|round| round.bytes() as u64)
                .sum::<u64>();
            match &self.code_call_pages {
                Some(pages) => pages.bytes.map(|bytes| bytes + held),
                None => Some(held),
            }
        }

        fn restore(self, conversation: &mut Conversation) {
            conversation.messages = self.messages.into();
            conversation.code_calls = self.code_calls;
            conversation.code_call_pages = self.code_call_pages;
            conversation.compacted = self.compacted;
            conversation.compacted_pages = self.compacted_pages;
            conversation.admitted_tool_ids = self.admitted_tool_ids;
        }

        fn page(
            &mut self,
            records: &mut Vec<EncodedPayload>,
            paging: &mut Paging,
            settled: bool,
        ) -> Result<PagedConversation> {
            let unchanged = paging.messages.unchanged(&self.messages, 0);
            let tools = &mut paging.tools;
            if tools.epoch != self.admitted_tool_ids.epoch()
                || tools.seen > self.admitted_tool_ids.len()
            {
                *tools = ToolIds::new(&self.admitted_tool_ids);
                for message in &paging.messages.items[..unchanged] {
                    tools.list_message(message, &self.admitted_tool_ids);
                }
            }
            for message in &paging.messages.items[unchanged..] {
                tools.unlist_message(message);
            }
            for message in &self.messages[unchanged..] {
                tools.list_message(message, &self.admitted_tool_ids);
            }
            tools.drop_unlisted(&self.admitted_tool_ids);
            tools.admit_new(&self.admitted_tool_ids);
            if settled {
                tools.settle(self.admitted_tool_ids.len());
            }
            let admitted_base = tools.base_record(&self.admitted_tool_ids)?;
            if let Some(base) = &admitted_base {
                records.push(base.clone());
            }
            let (code_calls, code_calls_skip) = paging.code_calls.page(
                &self.code_calls,
                self.code_calls_omitted,
                self.code_call_pages.as_ref(),
                records,
                paging.stored.as_ref(),
            )?;
            let code_calls_bytes = self.code_calls_bytes();
            let groups = paged_groups(&self.messages);
            let paged = if groups.is_empty() {
                paging.paged = Pages::default();
                None
            } else {
                let unchanged = paging.paged.unchanged(&groups, 0);
                Some(
                    paging
                        .paged
                        .page(&groups, 0, unchanged, records, paging.stored.as_ref())?,
                )
            };
            Ok(PagedConversation {
                messages: paging.messages.page(
                    &self.messages,
                    0,
                    unchanged,
                    records,
                    paging.stored.as_ref(),
                )?,
                code_calls,
                code_calls_skip,
                code_calls_bytes,
                compacted: paging.compacted.page(
                    &mut self.compacted,
                    &mut self.compacted_pages,
                    records,
                    paging.stored.as_ref(),
                )?,
                paged,
                admitted_base: admitted_base.as_ref().map(EncodedPayload::reference),
                admitted_tool_ids: tools.recent.iter().cloned().collect(),
                unadmitted_tool_ids: tools.unadmitted.iter().cloned().collect(),
            })
        }
    }

    #[derive(Default)]
    enum BaseRecord {
        #[default]
        Stale,
        Empty,
        Encoded(EncodedPayload),
    }

    #[derive(Default)]
    struct ToolIds {
        epoch: u64,
        seen: usize,
        mark: usize,
        listed: HashMap<Arc<str>, u32>,
        recent: BTreeSet<Arc<str>>,
        unadmitted: BTreeSet<Arc<str>>,
        base: BaseRecord,
        dropped: Vec<Arc<str>>,
    }

    impl ToolIds {
        fn new(admitted: &history::AdmittedIds) -> Self {
            Self {
                epoch: admitted.epoch(),
                mark: admitted.len(),
                ..Self::default()
            }
        }

        fn unlisted(&mut self, id: &str, admitted: &history::AdmittedIds) {
            match admitted.position(id) {
                Some(position) if position < self.mark => {
                    self.base = BaseRecord::Stale;
                }
                Some(_) => {
                    self.recent.insert(id.into());
                }
                None => {
                    self.unadmitted.remove(id);
                }
            }
        }

        fn list_message(&mut self, message: &HistoryMessage, admitted: &history::AdmittedIds) {
            for id in &history::tool_use_ids(message) {
                let id = id.as_str();
                if let Some(count) = self.listed.get_mut(id) {
                    *count += 1;
                    continue;
                }
                self.listed.insert(id.into(), 1);
                if let Some(position) = admitted.position(id) {
                    self.recent.remove(id);
                    if position < self.mark {
                        self.base = BaseRecord::Stale;
                    }
                } else {
                    self.unadmitted.insert(id.into());
                }
            }
        }

        fn unlist_message(&mut self, message: &HistoryMessage) {
            for id in history::tool_use_ids(message) {
                let Some(count) = self.listed.get_mut(id.as_str()).filter(|count| **count > 0)
                else {
                    continue;
                };
                *count -= 1;
                if *count == 0 {
                    self.dropped.push(id.into());
                }
            }
        }

        fn drop_unlisted(&mut self, admitted: &history::AdmittedIds) {
            for id in std::mem::take(&mut self.dropped) {
                if self.listed.get(&id) == Some(&0) {
                    self.listed.remove(&id);
                    self.unlisted(&id, admitted);
                }
            }
            assert!(self.dropped.is_empty(), "every dropped tool id is settled");
        }

        fn admit_new(&mut self, admitted: &history::AdmittedIds) {
            for id in admitted.since(self.seen) {
                if self.listed.contains_key(id) {
                    self.unadmitted.remove(id);
                } else {
                    self.unlisted(id, admitted);
                }
            }
            self.seen = admitted.len();
        }

        fn settle(&mut self, mark: usize) {
            assert!(mark >= self.mark, "a settled mark never moves back");
            self.mark = mark;
            if !self.recent.is_empty() {
                self.recent.clear();
                self.base = BaseRecord::Stale;
            }
            assert!(self.recent.is_empty(), "a settle leaves no recent tool ids");
        }

        fn base_record(
            &mut self,
            admitted: &history::AdmittedIds,
        ) -> Result<Option<EncodedPayload>> {
            if matches!(self.base, BaseRecord::Stale) {
                let ids = admitted
                    .before(self.mark)
                    .filter(|id| !self.listed.contains_key(*id))
                    .collect::<BTreeSet<_>>();
                self.base = if ids.is_empty() {
                    BaseRecord::Empty
                } else {
                    BaseRecord::Encoded(
                        EncodedPayload::encode(&AdmittedBase { ids: &ids })
                            .map_err(provider_error)?,
                    )
                };
            }
            Ok(match &self.base {
                BaseRecord::Encoded(record) => Some(record.clone()),
                BaseRecord::Stale | BaseRecord::Empty => None,
            })
        }
    }

    #[derive(Serialize)]
    pub(super) struct TemplatePrompt<'a> {
        #[serde(skip_serializing_if = "Option::is_none")]
        pub(super) system: Option<&'a Arc<Value>>,
        #[serde(skip_serializing_if = "<[_]>::is_empty")]
        pub(super) tools: &'a [ClaudeToolSpec],
    }

    pub(super) const BODY_READS_IN_BUDGET: u64 = 4;
    const RECORDS_KEPT_IN_BUDGET: u64 = 4;
    const RECORDS_STATE: &str = "";
    pub(super) const RESTORE_BATCH_GROWTH: usize = 2;
    pub(super) const RECORD_READ_BYTES_PER_VALUE_BYTE: u64 = 4;
    const RECORD_READ_IN_BUDGET: u64 = 2;

    pub(super) fn read_cost(bytes: u64, bytes_max: u64) -> u64 {
        let cost = bytes.saturating_mul(RECORD_READ_BYTES_PER_VALUE_BYTE);
        let capped = cost.min(bytes_max / RECORD_READ_IN_BUDGET);
        assert!(
            capped <= bytes_max,
            "a record read reserves at most the whole budget"
        );
        capped
    }

    pub(in crate::agent) struct StoredRecords {
        policy: Arc<dyn ClaudeExecutionPolicy>,
        budget: nanocode_sync::Budget,
        kept: crate::durability_rt::RecordCache,
        hits: std::sync::atomic::AtomicU64,
        spilled: std::sync::atomic::AtomicBool,
    }

    impl StoredRecords {
        pub(in crate::agent) fn new(
            policy: Arc<dyn ClaudeExecutionPolicy>,
            budget: nanocode_sync::Budget,
        ) -> Self {
            let bytes_max = budget
                .bytes_max()
                .expect("stored records read under a bounded budget");
            let kept_bytes = usize::try_from(bytes_max / RECORDS_KEPT_IN_BUDGET)
                .expect("a budget share fits usize");
            let kept = crate::durability_rt::RecordCache::new(kept_bytes)
                .expect("a record cache needs no I/O")
                .with_memory_budget(budget.clone());
            Self {
                policy,
                budget,
                kept,
                hits: std::sync::atomic::AtomicU64::new(0),
                spilled: std::sync::atomic::AtomicBool::new(false),
            }
        }

        fn spilled(&self) -> bool {
            self.spilled.load(std::sync::atomic::Ordering::Acquire)
        }

        fn kept(&self, keys: &[Arc<str>]) -> Vec<Option<Arc<str>>> {
            if self.spilled() {
                return vec![None; keys.len()];
            }
            let keys = keys.iter().map(|key| key.to_string()).collect::<Vec<_>>();
            let kept = self.kept.get(RECORDS_STATE, &keys);
            assert_eq!(kept.len(), keys.len(), "a kept lookup answers every key");
            let hits = kept.iter().flatten().count() as u64;
            self.hits
                .fetch_add(hits, std::sync::atomic::Ordering::AcqRel);
            kept
        }

        async fn load(
            &self,
            keys: Vec<Arc<str>>,
            bytes: u64,
        ) -> std::result::Result<(Vec<Arc<str>>, nanocode_sync::Reservation), crate::ClaudeError>
        {
            let wanted = keys.len();
            let bytes_max = self
                .budget
                .bytes_max()
                .expect("stored records read under a bounded budget");
            let reading = self
                .budget
                .reserve(read_cost(bytes, bytes_max))
                .await
                .map_err(|error| crate::ClaudeError::Protocol(error.to_string()))?;
            let loaded = self
                .policy
                .load_records(
                    keys.iter()
                        .map(|key| EncodedPayload::from_key(key))
                        .collect(),
                )
                .await
                .map_err(|error| crate::ClaudeError::Protocol(error.to_string()))?;
            let records = loaded
                .iter()
                .map(EncodedPayload::shared_json)
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|error| crate::ClaudeError::Protocol(error.to_string()))?;
            assert_eq!(
                records.len(),
                wanted,
                "a record read returns every key it was given"
            );
            self.keep(&keys, &records);
            Ok((records, reading))
        }

        fn keep(&self, keys: &[Arc<str>], records: &[Arc<str>]) {
            if self.spilled() {
                return;
            }
            let batch = || {
                keys.iter()
                    .zip(records)
                    .map(|(key, record)| (key.to_string(), Arc::clone(record)))
                    .collect::<Vec<_>>()
            };
            if self.kept.put_whole(RECORDS_STATE, batch()) {
                return;
            }
            let hits = self.hits.swap(0, std::sync::atomic::Ordering::AcqRel);
            if hits == 0 || !self.kept.put_whole(RECORDS_STATE, batch()) {
                self.spilled
                    .store(true, std::sync::atomic::Ordering::Release);
            }
        }
    }

    impl crate::RecordSource for StoredRecords {
        fn batch_bytes(&self) -> u64 {
            self.budget
                .bytes_max()
                .expect("stored records read under a bounded budget")
                / BODY_READS_IN_BUDGET
                / RECORD_READ_BYTES_PER_VALUE_BYTE
        }

        fn hold(
            &self,
            bytes: u64,
        ) -> crate::transport::layer::BoxFuture<
            '_,
            std::result::Result<crate::Hold, crate::ClaudeError>,
        > {
            Box::pin(async move {
                let held = self
                    .budget
                    .reserve(bytes)
                    .await
                    .map_err(|error| crate::ClaudeError::Protocol(error.to_string()))?;
                assert_eq!(held.bytes(), bytes, "a chunk hold reserves its bytes");
                let hold: crate::Hold = Box::new(held);
                Ok(hold)
            })
        }

        fn read(
            &self,
            keys: Vec<Arc<str>>,
            bytes: u64,
        ) -> crate::transport::layer::BoxFuture<
            '_,
            std::result::Result<crate::RecordBatch, crate::ClaudeError>,
        > {
            Box::pin(async move {
                let wanted = keys.len();
                let mut records = self.kept(&keys);
                let missing = keys
                    .iter()
                    .zip(&records)
                    .filter(|(_, kept)| kept.is_none())
                    .map(|(key, _)| Arc::clone(key))
                    .collect::<Vec<_>>();
                if missing.is_empty() {
                    let records = records.into_iter().flatten().collect::<Vec<_>>();
                    assert_eq!(records.len(), wanted, "kept records answer every key");
                    let hold: crate::Hold = Box::new(());
                    return Ok(crate::RecordBatch { records, hold });
                }
                let kept_bytes = records.iter().flatten().map(|record| record.len() as u64);
                let missing_bytes = bytes.saturating_sub(kept_bytes.sum());
                let (loaded, mut hold) = self.load(missing, missing_bytes).await?;
                let mut loaded = loaded.into_iter();
                for slot in records.iter_mut().filter(|slot| slot.is_none()) {
                    *slot = loaded.next();
                }
                assert!(loaded.next().is_none(), "every loaded record fills a slot");
                let records = records.into_iter().flatten().collect::<Vec<_>>();
                assert_eq!(records.len(), wanted, "a record read returns every key");
                hold.shrink(missing_bytes.min(hold.bytes()));
                Ok(crate::RecordBatch {
                    records,
                    hold: Box::new(hold),
                })
            })
        }
    }

    pub(super) trait Paged: Clone {
        fn same(&self, other: &Self) -> bool;
        fn record(&self) -> serde_json::Result<EncodedPayload>;
        fn committed(&self) {}
    }

    impl Paged for HistoryMessage {
        fn same(&self, other: &Self) -> bool {
            self.ptr_eq(other)
        }

        fn record(&self) -> serde_json::Result<EncodedPayload> {
            Self::record(self)
        }

        fn committed(&self) {
            Self::committed(self);
        }
    }

    const PAGED_GROUP_MESSAGES: usize = 16;

    #[derive(Clone)]
    pub(super) struct PagedGroup(Arc<PagedEntries>);

    struct PagedEntries {
        entries: Vec<(usize, HistoryMessage)>,
        record: std::sync::OnceLock<EncodedPayload>,
    }

    #[derive(Serialize)]
    struct PagedRecord<'a> {
        entries: Vec<(usize, &'a [(usize, u64)], &'a RawValue)>,
    }

    fn paged_groups(messages: &[HistoryMessage]) -> Vec<PagedGroup> {
        let mut groups: Vec<Vec<(usize, HistoryMessage)>> = Vec::new();
        for (at, message) in messages.iter().enumerate() {
            if message.paged_parts().is_none() {
                continue;
            }
            match groups.last_mut() {
                Some(group)
                    if group.first().map(|(first, _)| first / PAGED_GROUP_MESSAGES)
                        == Some(at / PAGED_GROUP_MESSAGES) =>
                {
                    group.push((at, message.clone()));
                }
                _ => groups.push(vec![(at, message.clone())]),
            }
        }
        groups.pop();
        groups
            .into_iter()
            .map(|entries| {
                PagedGroup(Arc::new(PagedEntries {
                    entries,
                    record: std::sync::OnceLock::new(),
                }))
            })
            .collect()
    }

    impl Paged for PagedGroup {
        fn same(&self, other: &Self) -> bool {
            Arc::ptr_eq(&self.0, &other.0)
                || (self.0.entries.len() == other.0.entries.len()
                    && self.0.entries.iter().zip(&other.0.entries).all(
                        |((at, message), (other_at, other))| {
                            at == other_at && message.ptr_eq(other)
                        },
                    ))
        }

        fn record(&self) -> serde_json::Result<EncodedPayload> {
            if let Some(record) = self.0.record.get() {
                return Ok(record.clone());
            }
            let parts = self
                .0
                .entries
                .iter()
                .map(|(at, message)| {
                    let (results, cleared) = message
                        .paged_parts()
                        .expect("a paged group holds paged messages");
                    Ok((
                        *at,
                        results,
                        serde_json::from_str::<&RawValue>(&cleared)?.to_owned(),
                    ))
                })
                .collect::<serde_json::Result<Vec<_>>>()?;
            let json = serde_json::to_string(&PagedRecord {
                entries: parts
                    .iter()
                    .map(|(at, results, cleared)| (*at, &**results, &**cleared))
                    .collect(),
            })?;
            let record = EncodedPayload::from_json(json.into());
            Ok(self.0.record.get_or_init(|| record).clone())
        }
    }

    impl Paged for history::CodeRound {
        fn same(&self, other: &Self) -> bool {
            self.ptr_eq(other)
        }

        fn record(&self) -> serde_json::Result<EncodedPayload> {
            Self::record(self)
        }
    }

    pub(super) struct Pages<T> {
        items: Vec<T>,
        log: SequenceLog,
        released: usize,
    }

    impl<T> Default for Pages<T> {
        fn default() -> Self {
            Self {
                items: Vec::new(),
                log: SequenceLog::default(),
                released: 0,
            }
        }
    }

    impl<T: Paged> Pages<T> {
        fn unchanged(&self, items: &[T], base: usize) -> usize {
            self.items
                .iter()
                .zip(items)
                .take_while(|(cached, item)| cached.same(item))
                .count()
                .min(self.log.len() - base)
        }

        fn page(
            &mut self,
            items: &[T],
            base: usize,
            unchanged: usize,
            records: &mut Vec<EncodedPayload>,
            stored: Option<&HashSet<String>>,
        ) -> Result<Sequence> {
            self.log
                .sync_known(
                    base + unchanged,
                    items[unchanged..].iter().map(|item| {
                        let record = item
                            .record()
                            .map_err(crate::durability_rt::Error::InvalidPayload)?;
                        Ok(match stored {
                            Some(stored) if stored.contains(record.key()) => record.reference(),
                            _ => record,
                        })
                    }),
                    stored,
                )
                .map_err(provider_error)?;
            self.items.truncate(unchanged);
            self.released = self.released.min(unchanged);
            self.items.extend_from_slice(&items[unchanged..]);
            records.extend(self.log.frontier().cloned());
            Ok(self.log.sequence())
        }

        fn committed(&mut self) -> std::ops::Range<usize> {
            let committed = self.released..self.items.len();
            self.items[committed.clone()].iter().for_each(T::committed);
            self.released = self.items.len();
            self.log.release();
            committed
        }
    }

    #[derive(Default)]
    pub(super) struct RoundPages {
        pages: Pages<history::CodeRound>,
        omitted: u64,
        skip: usize,
        deferred: usize,
        adopted: Option<Sequence>,
    }

    impl RoundPages {
        fn adopt(pages: Option<&CodeCallPages>, omitted: u64) -> Result<Self> {
            let Some(pages) = pages else {
                return Ok(Self {
                    omitted,
                    ..Self::default()
                });
            };
            let log = SequenceLog::resume(&pages.sequence)
                .ok_or_else(|| provider_error("Claude code round pages are not resumable"))?;
            assert_eq!(
                log.len(),
                pages.len,
                "a resumed code round log holds its entries"
            );
            Ok(Self {
                pages: Pages {
                    items: Vec::new(),
                    log,
                    released: 0,
                },
                omitted,
                skip: pages.skip,
                deferred: pages.rounds(),
                adopted: Some(pages.sequence.clone()),
            })
        }

        fn forget(&mut self, omitted: u64) -> bool {
            let dropped = omitted
                .checked_sub(self.omitted)
                .and_then(|dropped| usize::try_from(dropped).ok())
                .filter(|dropped| *dropped <= self.deferred + self.pages.items.len());
            let Some(dropped) = dropped else {
                return false;
            };
            let deferred = dropped.min(self.deferred);
            let held = dropped - deferred;
            self.deferred -= deferred;
            self.pages.items.drain(..held);
            self.pages.released = self.pages.released.saturating_sub(held);
            self.skip += dropped;
            self.omitted = omitted;
            true
        }

        fn page(
            &mut self,
            rounds: &[history::CodeRound],
            omitted: u64,
            pages: Option<&CodeCallPages>,
            records: &mut Vec<EncodedPayload>,
            stored: Option<&HashSet<String>>,
        ) -> Result<(Sequence, usize)> {
            let forgot = self.forget(omitted);
            let adopted = pages.is_none_or(|pages| {
                self.adopted.as_ref() == Some(&pages.sequence) && self.skip == pages.skip
            });
            if !forgot || !adopted || self.deferred != pages.map_or(0, CodeCallPages::rounds) {
                *self = Self::adopt(pages, omitted)?;
            }
            let mut base = self.skip + self.deferred;
            if base + self.pages.unchanged(rounds, base) < self.pages.log.floor() {
                assert!(
                    pages.is_none(),
                    "an adopted code round log starts past its floor"
                );
                *self = Self::adopt(None, omitted)?;
                base = 0;
            }
            let unchanged = self.pages.unchanged(rounds, base);
            let sequence = self.pages.page(rounds, base, unchanged, records, stored)?;
            assert_eq!(
                self.pages.log.len(),
                base + rounds.len(),
                "a paged code round log ends with its rounds"
            );
            Ok((sequence, self.skip))
        }

        fn committed(&mut self) {
            self.pages.committed();
        }
    }

    #[derive(Default)]
    pub(super) struct CompactedLog {
        pub(super) log: SequenceLog,
    }

    impl CompactedLog {
        fn page(
            &mut self,
            tail: &mut Vec<HistoryMessage>,
            pages: &mut Option<Sequence>,
            records: &mut Vec<EncodedPayload>,
            stored: Option<&HashSet<String>>,
        ) -> Result<Option<Sequence>> {
            if tail.is_empty() && pages.is_none() {
                return Ok(None);
            }
            let base = pages.take().unwrap_or_default();
            if self.log.sequence() != base {
                self.log = SequenceLog::resume(&base).ok_or_else(|| {
                    provider_error("Claude compacted history pages are not resumable")
                })?;
            }
            let unchanged = self.log.len();
            self.log
                .sync_known(
                    unchanged,
                    tail.drain(..).map(|item| {
                        let record = item
                            .record()
                            .map_err(crate::durability_rt::Error::InvalidPayload)?;
                        Ok(match stored {
                            Some(stored) if stored.contains(record.key()) => record.reference(),
                            _ => record,
                        })
                    }),
                    stored,
                )
                .map_err(provider_error)?;
            records.extend(self.log.frontier().cloned());
            let sequence = self.log.sequence();
            *pages = Some(sequence.clone());
            Ok(Some(sequence))
        }

        fn committed(&mut self) {
            self.log.release();
            if let Some(log) = self.log.forget_sealed() {
                self.log = log;
            }
        }
    }

    #[derive(Default)]
    pub(in crate::agent) struct Paging {
        paged: Pages<PagedGroup>,
        messages: Pages<HistoryMessage>,
        code_calls: RoundPages,
        pub(super) compacted: CompactedLog,
        pending: Pages<HistoryMessage>,
        tools: ToolIds,
        template: Option<Arc<EncodedTemplate>>,
        pub(super) pooled: Option<String>,
        stored: Option<HashSet<String>>,
    }

    impl Paging {
        pub(super) fn stored(&mut self, policy: Option<&dyn ClaudeExecutionPolicy>) {
            if let Some(stored) = policy.and_then(ClaudeExecutionPolicy::take_stored_records) {
                self.stored = Some(stored);
            }
        }

        pub(super) fn committed(&mut self, index_only: bool) {
            self.stored = None;
            let messages = self.messages.committed();
            self.code_calls.committed();
            self.compacted.committed();
            let pending = self.pending.committed();
            self.paged.committed();
            if index_only {
                self.messages.items[messages]
                    .iter()
                    .chain(&self.pending.items[pending])
                    .for_each(HistoryMessage::index_only);
                self.messages
                    .items
                    .iter()
                    .chain(&self.pending.items)
                    .for_each(|message| message.load(None));
            }
        }
    }

    struct EncodedTemplate {
        system: Option<Arc<Value>>,
        tools: Vec<ClaudeToolSpec>,
        record: EncodedPayload,
    }

    impl EncodedTemplate {
        fn encodes(&self, prompt: &TemplatePrompt<'_>) -> bool {
            let system = match (&self.system, prompt.system) {
                (Some(kept), Some(system)) => Arc::ptr_eq(kept, system) || kept == system,
                (kept, system) => kept.is_none() && system.is_none(),
            };
            system && self.tools.as_slice() == prompt.tools
        }
    }

    pub(super) fn template_record(
        prompt: &TemplatePrompt<'_>,
        paging: &mut Paging,
    ) -> Result<EncodedPayload> {
        static LAST: std::sync::LazyLock<nanocode_sync::Atom<Option<Arc<EncodedTemplate>>>> =
            std::sync::LazyLock::new(nanocode_sync::Atom::default);
        if let Some(template) = &paging.template
            && template.encodes(prompt)
        {
            return Ok(template.record.clone());
        }
        let template = match LAST.read(Clone::clone).filter(|last| last.encodes(prompt)) {
            Some(last) => last,
            None => {
                let template = Arc::new(EncodedTemplate {
                    system: prompt.system.cloned(),
                    tools: prompt.tools.to_vec(),
                    record: EncodedPayload::encode(prompt).map_err(provider_error)?,
                });
                LAST.update(|last| *last = Some(Arc::clone(&template)));
                template
            }
        };
        let record = template.record.clone();
        paging.template = Some(template);
        Ok(record)
    }

    pub(super) fn encode_snapshot(
        snapshot: &mut Snapshot,
        paged: bool,
        paging: &mut Paging,
    ) -> Result<EncodedState> {
        if !paged {
            return serde_json::value::to_raw_value(&*snapshot)
                .map(|json| EncodedState {
                    json,
                    records: Vec::new(),
                })
                .map_err(provider_error);
        }
        let mut detached = Detached::take(&mut snapshot.conversation);
        let encoded = paged_snapshot(snapshot, &mut detached, paging);
        detached.restore(&mut snapshot.conversation);
        encoded
    }

    fn paged_snapshot(
        snapshot: &Snapshot,
        detached: &mut Detached,
        paging: &mut Paging,
    ) -> Result<EncodedState> {
        let mut records = Vec::new();
        let conversation = detached.page(&mut records, paging, true)?;
        let instructions = snapshot
            .context
            .as_ref()
            .filter(|_| {
                snapshot
                    .lineage
                    .as_ref()
                    .is_none_or(|lineage| lineage.depth == 0)
            })
            .and_then(|context| context.text.as_deref())
            .map(EncodedPayload::encode)
            .transpose()
            .map_err(provider_error)?;
        let template = snapshot
            .context
            .as_ref()
            .and_then(|context| context.prefix.as_ref())
            .map(|prefix| {
                let template = template_record(
                    &TemplatePrompt {
                        system: prefix.system.as_ref(),
                        tools: &prefix.tools,
                    },
                    paging,
                )?;
                crate::durability::keep_prefix(template.key(), prefix);
                Ok::<_, NanocodeError>(template)
            })
            .transpose()?;
        let inner = serde_json::value::to_raw_value(snapshot).map_err(provider_error)?;
        let json = serde_json::value::to_raw_value(&PagedSnapshot {
            provider: &snapshot.provider,
            version: PAGED_VERSION,
            conversation,
            instructions: instructions.as_ref().map(EncodedPayload::reference),
            template: template.as_ref().map(EncodedPayload::reference),
            snapshot: &inner,
        })
        .map_err(provider_error)?;
        records.extend(instructions);
        records
            .extend(template.filter(|template| paging.pooled.as_deref() != Some(template.key())));
        Ok(EncodedState { json, records })
    }

    fn paged_cursor(
        cursor: &Cursor,
        detached: &mut Detached,
        pending: &[HistoryMessage],
        prompt: &TemplatePrompt<'_>,
        paging: &mut Paging,
    ) -> Result<EncodedState> {
        let mut records = Vec::new();
        let conversation = detached.page(&mut records, paging, false)?;
        let unchanged = paging.pending.unchanged(pending, 0);
        let pending =
            paging
                .pending
                .page(pending, 0, unchanged, &mut records, paging.stored.as_ref())?;
        let template = template_record(prompt, paging)?;
        let inner = serde_json::value::to_raw_value(cursor).map_err(provider_error)?;
        let json = serde_json::value::to_raw_value(&PagedCursor {
            version: PAGED_VERSION,
            conversation,
            pending,
            template: template.reference(),
            cursor: &inner,
        })
        .map_err(provider_error)?;
        if paging.pooled.as_deref() != Some(template.key()) {
            records.push(template);
        }
        Ok(EncodedState { json, records })
    }

    fn pending_shared(cursor: &Cursor) -> (Option<u32>, usize) {
        let shared = cursor
            .snapshot
            .conversation
            .messages
            .iter()
            .zip(&cursor.pending)
            .take_while(|(committed, pending)| committed.ptr_eq(pending))
            .count();
        let base = u32::try_from(shared).ok().filter(|base| *base > 0);
        let skipped = base.map_or(0, |_| shared);
        assert!(
            skipped <= cursor.pending.len(),
            "a pending base is a prefix of the pending list"
        );
        assert!(
            skipped <= cursor.snapshot.conversation.messages.len(),
            "a pending base is a prefix of the conversation"
        );
        (base, skipped)
    }

    pub(super) fn encode_cursor(
        cursor: &mut Cursor,
        paged: bool,
        paging: &mut Paging,
    ) -> Result<EncodedState> {
        let (base, skipped) = pending_shared(cursor);
        if paged {
            let mut detached = Detached::take(&mut cursor.snapshot.conversation);
            let pending = std::mem::take(&mut cursor.pending);
            let system = cursor.template.system.take();
            let tools = std::mem::take(&mut cursor.template.tools);
            let prompt = TemplatePrompt {
                system: system.as_ref(),
                tools: &tools,
            };
            cursor.pending_base = base;
            let unshared = pending.get(skipped..).unwrap_or_default();
            let encoded = paged_cursor(cursor, &mut detached, unshared, &prompt, paging);
            cursor.pending_base = None;
            detached.restore(&mut cursor.snapshot.conversation);
            cursor.pending = pending;
            cursor.template.system = system;
            cursor.template.tools = tools;
            return encoded;
        }
        let pending = std::mem::take(&mut cursor.pending);
        cursor.pending = pending.get(skipped..).unwrap_or_default().to_vec().into();
        cursor.pending_base = base;
        let encoded = serde_json::value::to_raw_value(&*cursor);
        cursor.pending = pending;
        cursor.pending_base = None;
        encoded
            .map(|json| EncodedState {
                json,
                records: Vec::new(),
            })
            .map_err(provider_error)
    }
}

fn settlement_of(result: &Result<TurnResult>, last: Option<&HistoryMessage>) -> Result<Settlement> {
    Ok(match result {
        Ok(result) => Settlement::Complete(turn_output(result, last)?),
        Err(NanocodeError::TurnCancelled) => Settlement::Cancel,
        Err(error @ NanocodeError::TurnStopped) => Settlement::FailAttempt(error.to_string()),
        Err(NanocodeError::Response(error)) if error.retryable() => {
            Settlement::FailAttempt(error.to_string())
        }
        Err(error) => Settlement::Fail(error.to_string()),
    })
}

fn turn_output(result: &TurnResult, last: Option<&HistoryMessage>) -> Result<Box<RawValue>> {
    let final_message = result.final_message();
    let record = last
        .filter(|message| {
            message.role() == Role::Assistant
                && !final_message.is_empty()
                && text_of(&message.view()) == final_message
        })
        .map(HistoryMessage::record)
        .transpose()
        .map_err(provider_error)?;
    #[derive(Serialize)]
    struct Output<'a> {
        #[serde(skip_serializing_if = "Option::is_none")]
        final_message: Option<&'a str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        final_record: Option<&'a str>,
        usage: Option<&'a TurnUsage>,
    }
    serde_json::value::to_raw_value(&Output {
        final_message: record.is_none().then_some(final_message),
        final_record: record.as_ref().map(EncodedPayload::key),
        usage: result.usage(),
    })
    .map_err(provider_error)
}

fn text_of(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

pub(super) fn replay(operation: String, output: Value) -> Result<TurnResult> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Output {
        final_message: String,
        usage: Option<TurnUsage>,
    }
    let output: Output = serde_json::from_value(output).map_err(recovery_error)?;
    Ok(TurnResult::from_backend(
        Some(operation),
        output.final_message,
        output.usage,
        None,
    ))
}
pub(super) fn candidate_id(kind: &str) -> String {
    format!("claude-{kind}-{}", nanocode_platform::uuid_v4())
}

pub(super) fn recovery_error(error: impl std::fmt::Display) -> NanocodeError {
    NanocodeError::execution_policy_with_disposition(
        "Claude recovery",
        nanocode_agent_core::ExecutionPolicyDisposition::Reopen,
        provider_error(error),
    )
}

pub fn rewind_checkpoint(
    source_session_id: &str,
    previous: Option<Value>,
    latest: Value,
) -> Result<Value> {
    let latest = Snapshot::decode(latest)?;

    let source_lineage = latest
        .lineage
        .clone()
        .unwrap_or_else(|| Lineage::root(source_session_id));
    if latest.conversation.pending_continuation {
        return Err(unsupported(
            "conversation rewind refuses a pending tool/provider continuation",
        ));
    }
    let mut selected = match previous {
        Some(value) => Snapshot::decode(value)?,
        None => Snapshot {
            model: latest.model.clone(),
            workspace: latest.workspace.clone(),
            effort: latest.effort,
            thinking_disabled: latest.thinking_disabled,
            fast_mode: latest.fast_mode,
            ..Snapshot::default()
        },
    };
    if selected.conversation.pending_continuation {
        return Err(unsupported(
            "selected checkpoint has a pending tool/provider continuation",
        ));
    }
    selected
        .conversation
        .admitted_tool_ids
        .extend(latest.conversation.admitted_tool_ids);
    for notice in latest.conversation.recovery_notices {
        if !selected.conversation.recovery_notices.contains(&notice) {
            selected.conversation.recovery_notices.push(notice);
        }
    }
    let notice = "This conversation was explicitly rewound into a new session. External effects from discarded turns may still exist; reconcile their current state before repeating any action. Historical tool calls must not be replayed.".to_owned();
    if !selected.conversation.recovery_notices.contains(&notice) {
        selected.conversation.recovery_notices.push(notice);
    }
    selected.conversation.lifecycle_started = false;
    selected.conversation.fallback_latch = FallbackLatch::Main;
    selected.conversation.container = None;
    selected.conversation.previous_message_id = None;

    selected.lineage = Some(Lineage::child_of(
        &source_lineage,
        source_session_id,
        Origin::Branch,
    ));
    selected.conversation_id = None;
    serde_json::to_value(selected).map_err(provider_error)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClaudeCheckpointView {
    pub model: Option<ModelSelection>,

    pub workspace: Option<String>,

    pub lineage: Option<Lineage>,

    pub transcript: Vec<nanocode_agent_core::session::TranscriptItem>,
}

pub fn decode_checkpoint(checkpoint: Value) -> Result<ClaudeCheckpointView> {
    let snapshot: Snapshot = serde_json::from_value::<Snapshot>(checkpoint)
        .map_err(|error| NanocodeError::InvalidCheckpoint(error.to_string()))?
        .validated()?;
    snapshot.view()
}

/// The thinking level [`session_checkpoint`] gives `checkpoint`, read from
/// only the fields it derives it from (the provider, version, model, effort
/// and whether thinking is disabled) rather than decoding and re-encoding
/// the whole conversation: opening a stored session asks for it first, and
/// on a session of thousands of messages the full round trip took as long
/// as the rest of the open.
#[cfg(not(nanocode_gates_only))]
pub fn checkpoint_thinking(checkpoint: &Value) -> Result<Thinking> {
    let invalid = |message: String| NanocodeError::InvalidCheckpoint(message);
    if checkpoint.get("provider").and_then(Value::as_str) != Some("claude")
        || checkpoint.get("version").and_then(Value::as_u64) != Some(1)
    {
        return Err(invalid(
            "unsupported Claude checkpoint version/provider".into(),
        ));
    }
    let model = match checkpoint.get("model") {
        None | Some(Value::Null) => None,
        Some(model) => Some(
            model
                .as_str()
                .ok_or_else(|| invalid("checkpoint model must be a string".into()))?,
        ),
    }
    .filter(|model| !model.trim().is_empty())
    .ok_or_else(|| invalid("checkpoint records no Claude model".into()))?;
    let effort = match checkpoint.get("effort") {
        None | Some(Value::Null) => None,
        Some(effort) => {
            Some(crate::Effort::deserialize(effort).map_err(|error| invalid(error.to_string()))?)
        }
    };
    let thinking_disabled = match checkpoint.get("thinking_disabled") {
        None => false,
        Some(disabled) => {
            bool::deserialize(disabled).map_err(|error| invalid(error.to_string()))?
        }
    };
    Ok(if effort.is_none() && !thinking_disabled {
        ModelSelection::new(HarnessFamily::Claude, model.to_owned()).default_thinking()
    } else {
        effort_thinking(effort)
    })
}

pub fn session_checkpoint(
    session_id: &str,
    lineage: Lineage,
    checkpoint: Value,
) -> Result<SessionCheckpoint> {
    let mut snapshot = Snapshot::decode(checkpoint)?;
    let model = snapshot
        .model
        .clone()
        .filter(|model| !model.trim().is_empty())
        .ok_or_else(|| {
            NanocodeError::InvalidCheckpoint("checkpoint records no Claude model".into())
        })?;
    let conversation_id = snapshot
        .conversation_id
        .clone()
        .unwrap_or_else(|| session_id.to_owned());
    snapshot.lineage = Some(lineage.clone());
    let policy = NativePolicy {
        context_window_tokens: default_context_window_tokens(&model),
        max_tokens: None,
        effort: snapshot.effort,
        adaptive_thinking: snapshot.effort.is_some(),
        thinking_disabled: snapshot.thinking_disabled,
        automatic_cache: false,
        cache_one_hour: false,
        keep_thinking: false,
        fast_mode: snapshot.fast_mode,
        message_diagnostics: false,
        auto_compact_window_tokens: None,
        model,
    };
    ClaudeBoundary {
        snapshot: Arc::new(snapshot),
        policy,
        session_id: session_id.to_owned(),
        lineage,
        conversation_id,
    }
    .checkpoint()
}

pub fn decode_session_checkpoint(checkpoint: &SessionCheckpoint) -> Result<ClaudeCheckpointView> {
    checkpoint.validate()?;
    checkpoint.require_family(HarnessFamily::Claude)?;
    let stored: NativeChildState = checkpoint
        .payload()
        .decode()
        .map_err(|error| NanocodeError::InvalidCheckpoint(error.to_string()))?;
    let mut view = stored.snapshot.validated()?.view()?;
    view.model = Some(checkpoint.model());
    view.lineage = Some(checkpoint.lineage().clone());
    Ok(view)
}

impl Snapshot {
    fn view(&self) -> Result<ClaudeCheckpointView> {
        let model = self
            .model
            .as_deref()
            .map(|model| {
                (!model.trim().is_empty())
                    .then(|| super::claude_selection(model))
                    .ok_or_else(|| {
                        NanocodeError::InvalidCheckpoint(
                            "checkpoint model is not a Claude model".into(),
                        )
                    })
            })
            .transpose()?;
        Ok(ClaudeCheckpointView {
            model,
            workspace: self
                .workspace
                .clone()
                .filter(|workspace| !workspace.is_empty()),
            lineage: self.lineage.clone(),
            transcript: self.transcript(),
        })
    }
    fn transcript(&self) -> Vec<nanocode_agent_core::session::TranscriptItem> {
        use nanocode_agent_core::session::TranscriptItem;
        let mut items = Vec::new();
        if !self.conversation.summary.is_empty() {
            items.push(TranscriptItem::Assistant(format!(
                "Retained conversation summary:\n{}",
                self.conversation.summary
            )));
        }
        for message in &self.conversation.messages {
            let view = message.view();
            for block in &view.content {
                match block {
                    ContentBlock::Text { text, .. } => items.push(match message.role() {
                        Role::Assistant => TranscriptItem::Assistant(text.clone()),
                        Role::User => TranscriptItem::User(text.clone()),
                        Role::System => continue,
                    }),
                    ContentBlock::Thinking { thinking, .. } if !thinking.trim().is_empty() => {
                        items.push(TranscriptItem::Reasoning(thinking.clone()));
                    }
                    ContentBlock::Compaction { content, .. } => {
                        items.push(TranscriptItem::Assistant(format!(
                            "Retained conversation summary:\n{content}"
                        )));
                    }
                    ContentBlock::ToolUse {
                        id, name, input, ..
                    }
                    | ContentBlock::ServerToolUse {
                        id, name, input, ..
                    } => {
                        items.push(TranscriptItem::Tool {
                            call_id: id.clone(),
                            name: name.clone(),
                            arguments: input.to_string(),
                            parent_call_id: None,
                        });
                    }
                    ContentBlock::McpToolUse {
                        id,
                        name,
                        server_name,
                        input,
                        ..
                    } => items.push(TranscriptItem::Tool {
                        call_id: id.clone(),
                        name: format!("mcp__{server_name}__{name}"),
                        arguments: input.to_string(),
                        parent_call_id: None,
                    }),
                    _ => {}
                }
            }
        }
        items
    }
}

fn unavailable(name: &str, tools: &[ClaudeToolSpec]) -> String {
    let offered = tools
        .iter()
        .filter_map(|tool| match tool {
            ClaudeToolSpec::Client(tool) => Some(tool.name.as_str()),
            ClaudeToolSpec::Server(_) => None,
        })
        .collect::<Vec<_>>();
    let hint = match name {
        "Grep" | "Glob" if !offered.contains(&"Bash") => {
            format!(". {name} is disabled for this session.")
        }
        "Grep" => ". Grep is not available in this session \u{2014} search file contents with `grep` via the Bash tool instead.".to_owned(),
        "Glob" => ". Glob is not available in this session \u{2014} find files with `find` via the Bash tool instead.".to_owned(),
        _ => match offered
            .iter()
            .filter(|tool| tool.eq_ignore_ascii_case(name))
            .collect::<Vec<_>>()[..]
        {
            [tool] => format!(". Tool names are case-sensitive: call {tool} instead."),
            _ => String::new(),
        },
    };
    format!("<tool_use_error>Error: No such tool available: {name}{hint}</tool_use_error>")
}

impl ClaudeBuilder {
    pub(crate) fn folded_standing(mut self, standing: crate::durability::Standing) -> Self {
        if crate::sim::mutated(crate::sim::Mutation::StandingUnrestored) {
            return self;
        }
        let Some(snapshot) = self.restored.as_mut() else {
            return self;
        };
        let crate::durability::Standing {
            course,
            effort_pin,
            active_context_tokens,
            tokens_anchor,
            suppressed,
            rapid_compactions,
            rounds_since_compaction,
            tasks,
            code_rounds,
            code_omitted,
        } = standing;
        snapshot.tasks = tasks;
        let conversation = &mut snapshot.conversation;
        conversation.effort_pin = effort_pin;
        conversation.fallback_latch = course.fallback_latch;
        conversation.escalated = course.escalated;
        conversation.summary_refused = course.summary_refused
            && !crate::sim::mutated(crate::sim::Mutation::SummaryRefusalForgotten);
        if let Some(tokens) = active_context_tokens {
            conversation.active_context_tokens = tokens;
        }
        conversation.auto_compaction_suppressed |= suppressed;
        if !crate::sim::mutated(crate::sim::Mutation::CompactionPaceUnrestored) {
            conversation.rapid_compactions = rapid_compactions;
            conversation.rounds_since_compaction = rounds_since_compaction;
        }
        if !crate::sim::mutated(crate::sim::Mutation::TokensAnchorUnrestored) {
            conversation.tokens_anchor = tokens_anchor;
        }
        conversation.tool_error_streak = course.tool_error_streak;
        conversation.code_calls = code_rounds
            .into_iter()
            .map(history::CodeRound::from)
            .collect();
        conversation.code_calls_omitted_rounds = code_omitted;
        self
    }
}

#[cfg(not(target_family = "wasm"))]
fn fresh_tasks(tasks: &Value) -> bool {
    crate::tools::tasks::ClaudeTasks::new()
        .snapshot()
        .is_ok_and(|fresh| fresh == *tasks)
}

#[cfg(target_family = "wasm")]
const fn fresh_tasks(_: &Value) -> bool {
    true
}

impl State {
    pub(super) fn course(&self, conversation: &Conversation) -> crate::durability::ClaudeCourse {
        crate::durability::ClaudeCourse {
            fallback_latch: conversation.fallback_latch.clone(),
            escalated: conversation.escalated,
            tool_error_streak: conversation.tool_error_streak,
            summary_refused: self.summary_refused.load(Ordering::SeqCst),
        }
    }

    pub(super) fn standing_tasks(&self) -> Result<Option<(bool, Value)>> {
        Ok(self
            .task_snapshot()?
            .map(|tasks| (fresh_tasks(&tasks), tasks)))
    }
}

#[cfg(test)]
mod thinking_tests {
    use super::*;

    fn stored(fields: Value) -> Value {
        let mut snapshot = serde_json::to_value(Snapshot::default()).unwrap();
        snapshot["model"] = json!("claude-opus-5-5");
        for (key, value) in fields.as_object().unwrap() {
            snapshot[key] = value.clone();
        }
        snapshot
    }

    #[test]
    fn checkpoint_thinking_matches_session_checkpoint() {
        for fields in [
            json!({}),
            json!({"effort": "low"}),
            json!({"effort": "max"}),
            json!({"effort": null}),
            json!({"thinking_disabled": true}),
            json!({"thinking_disabled": true, "effort": "high"}),
            json!({"model": "claude-sonnet-4-6"}),
            json!({"model": "claude-haiku-4-5", "effort": "medium"}),
        ] {
            let checkpoint = stored(fields.clone());
            let full = session_checkpoint("s", Lineage::root("s"), checkpoint.clone())
                .unwrap()
                .thinking();
            assert_eq!(checkpoint_thinking(&checkpoint).unwrap(), full, "{fields}");
        }
    }

    #[test]
    fn checkpoint_thinking_refuses_what_session_checkpoint_refuses() {
        for fields in [
            json!({"model": null}),
            json!({"model": "  "}),
            json!({"provider": "codex"}),
            json!({"version": 2}),
            json!({"effort": "loud"}),
            json!({"thinking_disabled": "yes"}),
        ] {
            let checkpoint = stored(fields.clone());
            assert!(
                session_checkpoint("s", Lineage::root("s"), checkpoint.clone()).is_err(),
                "{fields}"
            );
            assert!(checkpoint_thinking(&checkpoint).is_err(), "{fields}");
        }
    }
}

#[cfg(test)]
mod scan_tests {
    use super::*;

    #[test]
    fn string_scan_matches_serialized_search() {
        let needle = "0193-abc-bash-";
        let blocks = [
            json!({"type": "text", "text": "nothing here"}),
            json!({"type": "text", "text": "running in background with ID: 0193-abc-bash-7"}),
            json!({"type": "tool_use", "id": "toolu_1", "name": "exec", "input": {"nested": [{"deep": "x 0193-abc-bash-2 y"}]}}),
            json!({"type": "tool_use", "id": "toolu_2", "name": "exec", "input": {"0193-abc-bash-key": 1}}),
            json!({"type": "tool_result", "tool_use_id": "toolu_1", "content": [{"type": "text", "text": "<task-id>0193-abc-bash-7</task-id>"}]}),
            json!({"type": "tool_result", "tool_use_id": "toolu_1", "content": "0193-abc-"}),
        ];
        for block in blocks {
            let block: ContentBlock = serde_json::from_value(block.clone()).unwrap();
            let json = serde_json::to_string(&block).unwrap();
            assert_eq!(
                serializes_str_containing(&block, &memchr::memmem::Finder::new(needle)),
                json.contains(needle),
                "{json}"
            );
        }
    }

    fn history(messages: Value) -> Vec<HistoryMessage> {
        serde_json::from_value(messages).unwrap()
    }

    #[test]
    fn stopped_background_notices_finds_unsettled_commands() {
        for session in ["0193-abc", "odd \"session\""] {
            let messages = history(json!([
                {"role": "user", "content": [{"type": "text", "text": "start"}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": [
                    {"type": "text", "text": format!("Command running in background with ID: {session}-bash-1. Output is being written to /tmp/1")}
                ]}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_2", "content": [
                    {"type": "text", "text": format!("Command running in background with ID: {session}-bash-2.")}
                ]}]},
                {"role": "user", "content": [{"type": "text", "text": format!("<task-notification><task-id>{session}-bash-2</task-id></task-notification>")}]},
                {"role": "assistant", "content": [{"type": "text", "text": "Command running in background with ID: other-bash-3"}]}
            ]));
            let ids = stopped_background_notices(session, &messages, &[])
                .into_iter()
                .map(|(notice, _)| notice)
                .collect::<Vec<_>>();
            let first = format!("{BACKGROUND_NOTICE_PREFIX}{session}-bash-1");
            if session.contains('"') {
                // A session ID JSON escapes takes the old path: every block
                // serialized, matched against its escaped form.
                assert!(ids.is_empty(), "{ids:?}");
            } else {
                assert_eq!(ids, vec![first], "{session}");
            }
            let queued = ids
                .iter()
                .map(|id| (id.clone(), String::new()))
                .collect::<Vec<_>>();
            assert!(stopped_background_notices(session, &messages, &queued).is_empty());
        }
    }
}

#[cfg(test)]
mod compacted_tests {
    use super::*;

    const KEY_BYTES: usize = 64;
    const TURNS: usize = 500;
    const PER_TURN: usize = 4;

    fn compacted_message(turn: usize, index: usize) -> HistoryMessage {
        HistoryMessage::from(Message::text(
            Role::User,
            format!("turn {turn} message {index} {}", "x".repeat(2048)),
        ))
    }

    fn held_compacted_bytes(snapshot: &Snapshot, paging: &Paging) -> usize {
        let tail = snapshot
            .conversation
            .compacted
            .iter()
            .map(|message| serde_json::to_string(message).unwrap().len())
            .sum::<usize>();
        tail + paging.compacted.log.held() * KEY_BYTES
    }

    #[test]
    fn a_running_conversation_holds_only_its_unpersisted_compacted_tail() {
        let mut paging = Paging::default();
        let mut snapshot = Snapshot::default();
        for turn in 0..TURNS {
            for index in 0..PER_TURN {
                snapshot
                    .conversation
                    .compacted
                    .push(compacted_message(turn, index));
            }
            encode_snapshot(&mut snapshot, true, &mut paging).unwrap();
            paging.committed(false);
            let held = held_compacted_bytes(&snapshot, &paging);
            assert!(
                held <= 64 * 1024,
                "turn {turn}: the conversation holds {held} bytes of compacted history"
            );
        }
    }

    #[test]
    fn paged_compacted_history_round_trips_without_decoding() {
        let mut paging = Paging::default();
        let mut snapshot = Snapshot::default();
        let mut staged = HashSet::new();
        let mut full = SequenceLog::default();
        let mut refs = Vec::new();
        let mut last = None;
        for turn in 0..TURNS {
            for index in 0..PER_TURN {
                let message = compacted_message(turn, index);
                let reference = message.record().unwrap().reference();
                full.push(reference.clone()).unwrap();
                refs.push(reference);
                snapshot.conversation.compacted.push(message);
            }
            let encoded = encode_snapshot(&mut snapshot, true, &mut paging).unwrap();
            let mut records: Vec<crate::durability_rt::StoreRecord> = Vec::new();
            for mut record in encoded.records {
                record.stage(&mut records);
            }
            staged.extend(records.into_iter().map(|record| record.key));
            last = Some(encoded.json);
            paging.committed(false);
        }
        let sequence = snapshot.conversation.compacted_pages.clone().unwrap();
        assert!(snapshot.conversation.compacted.is_empty());
        assert_eq!(sequence.count(), Some(TURNS * PER_TURN));
        assert_eq!(
            serde_json::to_string(&sequence).unwrap(),
            serde_json::to_string(&full.sequence()).unwrap()
        );
        let missing = refs
            .iter()
            .filter(|reference| !staged.contains(reference.key()))
            .count();
        assert_eq!(missing, 0, "compacted messages never staged for the store");
        let stored: Value = serde_json::from_str(last.unwrap().get()).unwrap();
        assert_eq!(
            stored["compacted"],
            serde_json::to_value(&sequence).unwrap()
        );
        let decoded = Snapshot::decode_paged(
            stored["snapshot"].clone(),
            ContinuationPages {
                messages: Vec::new(),
                code_calls: None,
                code_call_pages: None,
                compacted: None,
                compacted_pages: Some(sequence.clone()),
                admits: None,
            },
        )
        .unwrap();
        assert!(decoded.conversation.compacted.is_empty());
        assert_eq!(
            decoded
                .conversation
                .compacted_pages
                .as_ref()
                .and_then(Sequence::count),
            Some(TURNS * PER_TURN)
        );
        let whole = Snapshot::decode(serde_json::to_value(&snapshot).unwrap()).unwrap();
        assert!(whole == snapshot);
    }

    fn page_turns(
        snapshot: &mut Snapshot,
        paging: &mut Paging,
        turns: std::ops::Range<usize>,
        paged: bool,
    ) -> Vec<HistoryMessage> {
        let mut added = Vec::new();
        for turn in turns {
            for index in 0..PER_TURN {
                let message = compacted_message(turn, index);
                added.push(message.clone());
                snapshot.conversation.compacted.push(message);
            }
            encode_snapshot(snapshot, paged, paging).unwrap();
            paging.committed(false);
        }
        added
    }

    fn full_sequence(messages: &[HistoryMessage]) -> String {
        let mut full = SequenceLog::default();
        for message in messages {
            full.push(message.record().unwrap().reference()).unwrap();
        }
        serde_json::to_string(&full.sequence()).unwrap()
    }

    #[test]
    fn restoring_an_earlier_snapshot_resumes_its_compacted_pages() {
        let mut paging = Paging::default();
        let mut snapshot = Snapshot::default();
        let mut kept = page_turns(&mut snapshot, &mut paging, 0..10, true);
        let earlier = snapshot.clone();
        page_turns(&mut snapshot, &mut paging, 10..20, true);
        snapshot = earlier;
        kept.extend(page_turns(&mut snapshot, &mut paging, 100..101, true));
        assert!(snapshot.conversation.compacted.is_empty());
        let sequence = snapshot.conversation.compacted_pages.clone().unwrap();
        assert_eq!(sequence.count(), Some(kept.len()));
        assert_eq!(
            serde_json::to_string(&sequence).unwrap(),
            full_sequence(&kept)
        );
    }

    #[test]
    fn a_non_paged_policy_keeps_every_compacted_message() {
        let mut paging = Paging::default();
        let mut snapshot = Snapshot::default();
        let added = page_turns(&mut snapshot, &mut paging, 0..10, false);
        assert!(snapshot.conversation.compacted_pages.is_none());
        assert_eq!(snapshot.conversation.compacted.len(), added.len());
        let encoded = encode_snapshot(&mut snapshot, false, &mut paging).unwrap();
        let stored: Value = serde_json::from_str(encoded.json.get()).unwrap();
        assert_eq!(
            stored["conversation"]["compacted"].as_array().map(Vec::len),
            Some(added.len())
        );
        assert!(stored["conversation"].get("compacted_pages").is_none());
    }

    #[test]
    fn a_fork_writes_the_whole_compacted_history_into_its_child() {
        let mut paging = Paging::default();
        let mut snapshot = Snapshot::default();
        let persisted = page_turns(&mut snapshot, &mut paging, 0..10, true);
        let tail = (0..PER_TURN)
            .map(|index| compacted_message(10, index))
            .collect::<Vec<_>>();
        snapshot.conversation.compacted.extend(tail.iter().cloned());
        let pages = snapshot.conversation.compacted_pages.clone().unwrap();
        assert_eq!(
            serde_json::to_string(&pages).unwrap(),
            full_sequence(&persisted)
        );
        let loaded = persisted
            .iter()
            .map(|message| message.record().unwrap())
            .collect();
        prepend_compacted(&mut snapshot.conversation, loaded).unwrap();
        let child = serde_json::to_value(&snapshot).unwrap();
        assert!(child["conversation"].get("compacted_pages").is_none());
        let expected = persisted
            .iter()
            .chain(&tail)
            .map(|message| serde_json::to_value(message).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(child["conversation"]["compacted"], Value::Array(expected));
    }
}

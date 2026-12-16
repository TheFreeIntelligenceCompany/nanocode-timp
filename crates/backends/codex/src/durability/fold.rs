use std::collections::{BTreeMap, BTreeSet};

use nanocode_durability_core::{
    Base, BlockRef, Decision, DurableFold, EffectResult, Fact, FoldError, Input, InputKind, Intent,
    IntentTarget, Marker, ModelOut, PENDING_AFTER, Seen, TurnStatus,
};
use nanocode_tool_host::{ToolOutput, contract::ToolOutputWire};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, value::RawValue};

use crate::client::{
    Prompt, PromptInput, UserInput,
    responses::{ContentItem, RenderTemplate, ResponseHistory, ResponseItem, ResponsesInput},
    session::{TOOL_OUTPUT_TOKEN_LIMIT, folded_item, install_history_with_provenance},
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexDecision {
    Template {
        request: Box<RawValue>,
        tool_output_tokens: usize,
    },
    Items(Vec<ResponseItem>),
    ClientItems(Vec<ResponseItem>),
    UserContent(Vec<ContentItem>),
    Rendered {
        call_id: String,
        items: Vec<ResponseItem>,
    },
    Compacted {
        item: ResponseItem,
        initial_context: Vec<ResponseItem>,
    },
    Splice {
        from: u32,
        to: u32,
        items: Vec<ResponseItem>,
    },
    Prefix(Vec<ResponseItem>),
    Render(Box<RenderTemplate>),
    LogicalTurn(u64),
    Context {
        workspace: String,
        item: ResponseItem,
    },
    Compacting(Box<Compacting>),
    Settings(Settings),
    Reasoning(crate::reasoning::ReasoningState),
    Continued(Option<(String, usize)>),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Settings {
    pub(crate) thinking: crate::Thinking,
    pub(crate) service_tier: crate::ServiceTier,
    pub(crate) reasoning_mode: crate::ReasoningMode,
}

impl Settings {
    pub(crate) const fn new(
        thinking: crate::Thinking,
        service_tier: crate::ServiceTier,
        reasoning_mode: crate::ReasoningMode,
    ) -> Self {
        Self {
            thinking,
            service_tier,
            reasoning_mode,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Compacting {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    template: Option<Template>,
    prefix: Vec<ResponseItem>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    client_authored: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context: Option<Context>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    render: Option<Rendered>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    settings: Option<Settings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning: Option<crate::reasoning::ReasoningState>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    placed_steers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pre_turn: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct CodexFold {
    template: Option<Template>,
    prefix: Vec<ResponseItem>,
    history: Vec<ResponseItem>,
    client_authored: BTreeSet<String>,
    previous_response_id: Option<String>,
    queued: Vec<ResponseItem>,
    nested: BTreeSet<String>,
    abandoned: BTreeSet<String>,
    phase: Phase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    render: Option<Rendered>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context: Option<Context>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    open: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    prompted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compacting: Option<Box<Compacting>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compaction_pre_turn: Option<bool>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    unrooted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    settings: Option<Settings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning: Option<crate::reasoning::ReasoningState>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    steers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    unplaced: BTreeMap<String, Unplaced>,
    #[serde(skip)]
    predecoded_results:
        std::collections::HashMap<u64, (crate::client::responses::FunctionOutputBody, bool)>,
    #[serde(skip)]
    predecoded_responses: std::collections::HashMap<u64, Response>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Unplaced {
    input: String,
    text: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending: Option<(String, u32)>,
}

pub(crate) enum SteerReceipt<'a> {
    Placed(&'a str),
    Unplaced(&'a str),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Context {
    workspace: String,
    item: ResponseItem,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Rendered {
    template: Box<RenderTemplate>,
    logical_turn: u64,
    sent: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Template {
    request: Map<String, Value>,
    tool_output_tokens: usize,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    #[default]
    Ready,
    Prompting {
        turn: String,
        prompt: Prompt,
    },
    Tools {
        model_out: u64,
        calls: Vec<Call>,
        #[serde(default)]
        round: Box<Round>,
    },
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct Round {
    start: usize,
    id: String,
    output: Vec<ResponseItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous_response_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sent: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    settled: Vec<Call>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Function,
    Custom,
    Rendered,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Call {
    id: String,
    kind: Kind,
    block: u32,
    intended: bool,
    output: bool,
    items: Option<Vec<ResponseItem>>,
    #[serde(default)]
    success: bool,
}

#[derive(Deserialize)]
struct BaseSnapshot {
    history: Vec<ResponseItem>,
    #[serde(default)]
    request_prefix: Option<Vec<ResponseItem>>,
    #[serde(default)]
    client_authored: BTreeSet<String>,
}

#[derive(Deserialize)]
struct Replaced {
    output: Vec<ResponseItem>,
}

#[derive(Clone, Debug, Deserialize)]
struct Response {
    id: String,
    output: Vec<ResponseItem>,
}

fn rejected(seq: u64, reason: impl Into<String>) -> FoldError {
    FoldError::Rejected {
        seq,
        reason: reason.into(),
    }
}

fn decode<T: serde::de::DeserializeOwned>(
    seq: u64,
    what: &str,
    json: &RawValue,
) -> Result<T, FoldError> {
    serde_json::from_str(json.get()).map_err(|error| FoldError::Decode {
        seq,
        reason: format!("Codex {what} does not decode: {error}"),
    })
}

impl DurableFold for CodexFold {
    const FAMILY: &'static str = "codex";
    const FORMAT: u32 = 2;
    type Decision = CodexDecision;

    fn apply(&mut self, seq: u64, fact: Seen<'_, CodexDecision>) -> Result<(), FoldError> {
        if matches!(fact, Fact::Decision(Decision::Backend(_))) && self.pristine() {
            self.unrooted = true;
        }
        match fact {
            Fact::Base(base) => self.base(seq, &base),
            Fact::Input(input) => self.input(seq, &input),
            Fact::ModelOut(out) => self.model_out(seq, &out),
            Fact::Intent(intent) => self.intent(seq, &intent),
            Fact::EffectResult(result) => self.effect_result(seq, &result),
            Fact::Decision(decision) => self.decision(seq, decision),
            Fact::Marker(Marker::Status {
                turn,
                status: TurnStatus::Finished { .. },
            }) => {
                if self.open.as_ref() == Some(&turn) {
                    self.open = None;
                }
                Ok(())
            }
            Fact::Marker(_) => Ok(()),
        }
    }

    fn request(&self) -> Result<Vec<u8>, FoldError> {
        if let Some(rendered) = &self.render {
            return self.render_request(rendered);
        }
        let mut request = self
            .template
            .as_ref()
            .map_or_else(Map::new, |template| template.request.clone());
        let input = self.prefix.iter().chain(&self.history).collect::<Vec<_>>();
        let input =
            serde_json::to_value(input).map_err(|error| FoldError::Encode(error.to_string()))?;
        request.insert("input".into(), input);
        serde_json::to_vec(&request).map_err(|error| FoldError::Encode(error.to_string()))
    }

    fn prepare_replay(&mut self, facts: &[(u64, nanocode_durability::facts::StoredFact)]) {
        #[cfg(not(target_family = "wasm"))]
        {
            enum Work<'a> {
                Result(u64, &'a str),
                Response(u64, &'a str),
            }
            enum Decoded {
                Result(u64, crate::client::responses::FunctionOutputBody, bool),
                Response(u64, Response),
            }
            let mut work: Vec<Work<'_>> = Vec::new();
            for (seq, fact) in facts {
                match fact {
                    Fact::EffectResult(result) => {
                        if let nanocode_durability::facts::Value::Inline(raw) = &result.output {
                            work.push(Work::Result(*seq, raw.get()));
                        }
                    }
                    Fact::ModelOut(out) => {
                        if let nanocode_durability::facts::Value::Inline(raw) = &out.response {
                            work.push(Work::Response(*seq, raw.get()));
                        }
                    }
                    _ => {}
                }
            }
            if work.len() < 16 {
                return;
            }
            let workers = std::thread::available_parallelism()
                .map(std::num::NonZeroUsize::get)
                .unwrap_or(1)
                .min(8)
                .min(work.len());
            if workers <= 1 {
                return;
            }
            let mut buckets: Vec<Vec<Work<'_>>> = (0..workers)
                .map(|_| Vec::with_capacity(work.len().div_ceil(workers)))
                .collect();
            for (index, item) in work.into_iter().enumerate() {
                buckets[index % workers].push(item);
            }
            let mut decoded: Vec<Vec<Decoded>> = Vec::with_capacity(workers);
            std::thread::scope(|scope| {
                let mut handles = Vec::with_capacity(workers);
                for bucket in buckets {
                    if bucket.is_empty() {
                        continue;
                    }
                    handles.push(scope.spawn(move || {
                        let mut local = Vec::with_capacity(bucket.len());
                        for item in bucket {
                            match item {
                                Work::Result(seq, raw) => {
                                    if let Ok(wire) = serde_json::from_str::<ToolOutputWire>(raw)
                                        && let Ok(output) = ToolOutput::from_wire(wire)
                                    {
                                        local.push(Decoded::Result(
                                            seq,
                                            crate::model::function_output(output.output),
                                            output.success,
                                        ));
                                    }
                                }
                                Work::Response(seq, raw) => {
                                    if let Ok(response) = serde_json::from_str::<Response>(raw) {
                                        local.push(Decoded::Response(seq, response));
                                    }
                                }
                            }
                        }
                        local
                    }));
                }
                for handle in handles {
                    decoded.push(handle.join().expect("codex fold decoder worker panicked"));
                }
            });
            let mut results = std::collections::HashMap::new();
            let mut responses = std::collections::HashMap::new();
            for part in decoded {
                for item in part {
                    match item {
                        Decoded::Result(seq, body, success) => {
                            results.insert(seq, (body, success));
                        }
                        Decoded::Response(seq, response) => {
                            responses.insert(seq, response);
                        }
                    }
                }
            }
            self.predecoded_results = results;
            self.predecoded_responses = responses;
        }
        #[cfg(target_family = "wasm")]
        let _ = facts;
    }

    fn finish_replay(&mut self) {
        self.predecoded_results = std::collections::HashMap::new();
        self.predecoded_responses = std::collections::HashMap::new();
    }
}

pub(crate) struct OpenCall {
    pub(crate) block: BlockRef,
    pub(crate) intended: bool,
    pub(crate) output: bool,
}

pub(crate) enum RoundStep {
    Settled {
        items: Vec<ResponseItem>,
        success: bool,
    },
    Intended,
    Undispatched,
}

pub(crate) struct OpenRound {
    pub(crate) history: Vec<ResponseItem>,
    pub(crate) id: String,
    pub(crate) output: Vec<ResponseItem>,
    pub(crate) continuation: Option<(String, usize)>,
    pub(crate) steps: Vec<(String, RoundStep)>,
}

impl CodexFold {
    fn render_request(&self, rendered: &Rendered) -> Result<Vec<u8>, FoldError> {
        let history = ResponseHistory::new(self.history.clone());
        let continuation = self.previous_response_id.as_deref().zip(rendered.sent);
        rendered
            .template
            .render(
                ResponsesInput::history(&self.prefix, &history, None),
                continuation,
                rendered.logical_turn,
            )
            .map(String::into_bytes)
            .map_err(|error| FoldError::Encode(error.to_string()))
    }

    pub(crate) fn logical_turn(&self) -> Option<(u64, Option<&str>)> {
        self.render
            .as_ref()
            .map(|rendered| (rendered.logical_turn, rendered.owner.as_deref()))
    }

    pub(crate) fn rendered_template(&self) -> Option<(&RenderTemplate, u64)> {
        self.render
            .as_ref()
            .map(|rendered| (&*rendered.template, rendered.logical_turn))
    }

    pub(crate) fn prefix(&self) -> &[ResponseItem] {
        &self.prefix
    }

    pub(crate) fn history(&self) -> &[ResponseItem] {
        &self.history
    }

    pub(crate) fn template(&self) -> Option<(&Map<String, Value>, usize)> {
        self.template
            .as_ref()
            .map(|template| (&template.request, template.tool_output_tokens))
    }

    pub(crate) fn previous_response_id(&self) -> Option<&str> {
        self.previous_response_id.as_deref()
    }

    pub(crate) fn context(&self) -> Option<(&str, &ResponseItem)> {
        self.context
            .as_ref()
            .map(|context| (context.workspace.as_str(), &context.item))
    }

    pub(crate) const fn client_authored(&self) -> &BTreeSet<String> {
        &self.client_authored
    }

    pub(crate) fn steer(&self, message_id: &str) -> Option<SteerReceipt<'_>> {
        if let Some(input) = self.steers.get(message_id) {
            return Some(SteerReceipt::Placed(input));
        }
        self.unplaced
            .get(message_id)
            .map(|unplaced| SteerReceipt::Unplaced(&unplaced.input))
    }

    fn place(&mut self, items: &[ResponseItem]) {
        if self.unplaced.is_empty() {
            return;
        }
        let messages: Vec<Vec<&str>> = items
            .iter()
            .filter_map(|item| match item {
                ResponseItem::Message {
                    role: crate::client::MessageRole::User,
                    content,
                    ..
                } => Some(content_text(content)),
                _ => None,
            })
            .collect();
        let placed: Vec<String> = self
            .unplaced
            .iter()
            .filter(|(_, unplaced)| {
                messages.iter().any(|text| {
                    text.iter()
                        .copied()
                        .eq(unplaced.text.iter().map(String::as_str))
                })
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in placed {
            if let Some(unplaced) = self.unplaced.remove(&id) {
                self.steers.insert(id, unplaced.input);
            }
        }
    }

    pub(crate) fn unprepared(&self) -> bool {
        !crate::sim::mutated(crate::sim::Mutation::FactsContextUnreinjected)
            && self.open_turn().is_some()
            && matches!(self.phase, Phase::Ready)
            && self.history.last().is_some_and(|item| {
                matches!(
                    item,
                    ResponseItem::Compaction { .. } | ResponseItem::ContextCompaction { .. }
                ) || crate::client::session::is_summary_message(item)
            })
            && self.compaction_pre_turn.unwrap_or(true)
    }

    pub(crate) fn pending_steers(&self) -> Vec<(String, String, u32)> {
        let Some(open) = self.open_turn() else {
            return Vec::new();
        };
        self.unplaced
            .iter()
            .filter_map(|(id, unplaced)| {
                let (turn, after) = unplaced.pending.as_ref()?;
                (turn == open).then(|| (id.clone(), unplaced.input.clone(), *after))
            })
            .collect()
    }

    pub(crate) fn open_turn(&self) -> Option<&str> {
        self.open
            .as_deref()
            .filter(|_| !matches!(self.phase, Phase::Prompting { .. }))
    }

    const fn renders(&self) -> bool {
        self.render.is_some()
    }

    pub(crate) fn resumable_history(&self) -> Vec<ResponseItem> {
        let mut history = self.history.clone();
        if let Phase::Tools { calls, .. } = &self.phase {
            let tokens = self.tokens();
            for call in calls {
                let items = call.items.clone().unwrap_or_else(|| {
                    let unknown = nanocode_code_mode::contract::ToolOutputBody::Text(
                        crate::model::UNKNOWN_OUTCOME.into(),
                    );
                    vec![match call.kind {
                        Kind::Function => {
                            crate::model::function_tool_output(call.id.clone(), unknown)
                        }
                        Kind::Custom => crate::model::custom_tool_output(call.id.clone(), unknown),
                        Kind::Rendered => {
                            crate::model::tool_search_output(call.id.clone(), Vec::new())
                        }
                    }]
                });
                history.extend(items.into_iter().enumerate().filter_map(|(index, item)| {
                    folded_item(item, tokens, &format!("{}:{index}", call.id))
                }));
            }
            history.extend(self.queued.iter().cloned());
        }
        history
    }

    pub(crate) const fn ready(&self) -> bool {
        matches!(self.phase, Phase::Ready)
    }

    pub(crate) fn open_round(&self) -> Option<OpenRound> {
        let Phase::Tools { calls, round, .. } = &self.phase else {
            return None;
        };
        if round.id.is_empty() || !self.queued.is_empty() || round.start > self.history.len() {
            return None;
        }
        let continuation = self
            .render
            .as_ref()
            .filter(|rendered| {
                rendered.template.stores()
                    || crate::client::sim::mutated(
                        crate::client::sim::Mutation::StoreFalseKeepsContinuation,
                    )
            })
            .and_then(|_| {
                let sent = round.sent?.checked_sub(self.prefix.len())?;
                Some((round.previous_response_id.clone()?, sent))
            });
        let steps = round
            .settled
            .iter()
            .chain(calls)
            .map(|call| {
                let step = match &call.items {
                    Some(items) => RoundStep::Settled {
                        items: items.clone(),
                        success: call.success,
                    },
                    None if call.intended || call.output => RoundStep::Intended,
                    None => RoundStep::Undispatched,
                };
                (call.id.clone(), step)
            })
            .collect();
        Some(OpenRound {
            history: self.history[..round.start].to_vec(),
            id: round.id.clone(),
            output: round.output.clone(),
            continuation,
            steps,
        })
    }

    pub(crate) fn open_call(&self, id: &str) -> Option<OpenCall> {
        let Phase::Tools {
            model_out, calls, ..
        } = &self.phase
        else {
            return None;
        };
        calls
            .iter()
            .find(|call| call.id == id)
            .map(|call| OpenCall {
                block: BlockRef {
                    model_out: *model_out,
                    block: call.block,
                },
                intended: call.intended,
                output: call.output,
            })
    }

    pub(crate) fn settled_output(&self, id: &str) -> Option<&ResponseItem> {
        let answers = |item: &&ResponseItem| match item {
            ResponseItem::FunctionCallOutput { call_id, .. }
            | ResponseItem::CustomToolCallOutput { call_id, .. } => **call_id == *id,
            _ => false,
        };
        if let Phase::Tools { calls, .. } = &self.phase
            && let Some(call) = calls.iter().find(|call| call.id == id)
        {
            return call.items.iter().flatten().find(answers);
        }
        self.history.iter().rev().find(answers)
    }

    pub(crate) fn tool_output_tokens(&self) -> usize {
        self.tokens()
    }

    fn tokens(&self) -> usize {
        self.template
            .as_ref()
            .map_or(TOOL_OUTPUT_TOKEN_LIMIT, |template| {
                template.tool_output_tokens
            })
    }

    fn record(&mut self, items: impl IntoIterator<Item = ResponseItem>, name: &str) {
        let tokens = self.tokens();
        let recorded: Vec<ResponseItem> = items
            .into_iter()
            .enumerate()
            .filter_map(|(index, item)| folded_item(item, tokens, &format!("{name}:{index}")))
            .collect();
        if !recorded.is_empty() {
            self.compaction_pre_turn = None;
        }
        match self.phase {
            Phase::Ready => self.history.extend(recorded),
            Phase::Prompting { .. } | Phase::Tools { .. } => self.queued.extend(recorded),
        }
    }

    fn base(&mut self, seq: u64, base: &Base<&RawValue>) -> Result<(), FoldError> {
        if !self.history.is_empty() || self.template.is_some() {
            return Err(rejected(seq, "a Codex base seeds only an empty fold"));
        }
        let snapshot: BaseSnapshot = decode(seq, "checkpoint", base.checkpoint)?;
        self.history = snapshot.history;
        self.prefix = snapshot.request_prefix.unwrap_or_default();
        self.client_authored = snapshot.client_authored;
        Ok(())
    }

    fn input(&mut self, seq: u64, input: &Input<&RawValue>) -> Result<(), FoldError> {
        if let InputKind::Steer {
            message_id: Some(message_id),
        } = &input.kind
        {
            let prompt: Prompt = decode(seq, "steer", input.value)?;
            let metadata: serde_json::Value = decode(seq, "steer metadata", input.metadata)?;
            let pending = metadata[PENDING_AFTER]
                .as_u64()
                .map(u32::try_from)
                .transpose()
                .map_err(|error| rejected(seq, format!("a pending steer's call: {error}")))?
                .map(|after| (input.turn.clone(), after));
            if !self.steers.contains_key(message_id) && !self.unplaced.contains_key(message_id) {
                self.unplaced.insert(
                    message_id.clone(),
                    Unplaced {
                        input: input.value.get().to_owned(),
                        text: instruction_text(&prompt.instruction),
                        pending,
                    },
                );
            }
            return Ok(());
        }
        if matches!(input.kind, InputKind::Prompt) {
            self.prompted = true;
        }
        if self.prompted == matches!(input.kind, InputKind::Prompt) {
            self.open = Some(input.turn.clone());
        }
        if matches!(input.kind, InputKind::Harness) {
            let decision: CodexDecision = decode(seq, "harness decision", input.value)?;
            self.backend(seq, &decision)?;
            if let (CodexDecision::LogicalTurn(_), Some(rendered)) = (&decision, &mut self.render) {
                rendered.owner = Some(input.turn.clone());
            }
            return Ok(());
        }
        let prompt: Prompt = decode(seq, "prompt", input.value)?;
        match text_content(&prompt.instruction) {
            Some(content) => {
                self.record(crate::model::prompt_messages(&prompt, content), &input.turn);
                Ok(())
            }
            None if matches!(self.phase, Phase::Ready) => {
                self.phase = Phase::Prompting {
                    turn: input.turn.clone(),
                    prompt,
                };
                Ok(())
            }
            None => Err(rejected(
                seq,
                "a Codex prompt with media arrived inside a round",
            )),
        }
    }

    fn model_out(&mut self, seq: u64, out: &ModelOut<&RawValue>) -> Result<(), FoldError> {
        if let Some(compacting) = self.compacting.take() {
            return self.install(seq, *compacting, out);
        }
        if out.content.is_some() {
            return Err(rejected(
                seq,
                "a Codex response names its content by reference, which it never writes",
            ));
        }
        if !matches!(self.phase, Phase::Ready) {
            return Err(rejected(
                seq,
                "a Codex response arrived before its round settled",
            ));
        }
        let response: Response = match self.predecoded_responses.remove(&seq) {
            Some(response) => response,
            None => decode(seq, "response", out.response)?,
        };
        if !self.prompted {
            self.open = Some(out.turn.clone());
        }
        let calls = response
            .output
            .iter()
            .enumerate()
            .filter_map(|(block, item)| call(block, item))
            .collect::<Vec<_>>();
        let round = (!calls.is_empty()).then(|| Round {
            start: self.history.len(),
            id: response.id.clone(),
            output: response.output.clone(),
            previous_response_id: self.previous_response_id.clone(),
            sent: self.render.as_ref().and_then(|rendered| rendered.sent),
            settled: Vec::new(),
        });
        self.previous_response_id = Some(response.id);
        self.record(response.output, &format!("{seq}"));
        let held = self.prefix.len() + self.history.len();
        if let Some(rendered) = &mut self.render {
            rendered.sent = Some(held);
        }
        if let Some(round) = round {
            self.phase = Phase::Tools {
                model_out: seq,
                calls,
                round: Box::new(round),
            };
        }
        Ok(())
    }

    fn intent(&mut self, seq: u64, intent: &Intent<&RawValue>) -> Result<(), FoldError> {
        let block = match &intent.target {
            IntentTarget::Nested { .. } => {
                if !self.nested.insert(intent.call_id.clone()) {
                    return Err(rejected(seq, "a nested Codex call is intended twice"));
                }
                return Ok(());
            }
            IntentTarget::ToolUse(block) => *block,
        };
        let (model_out, call) = self.call(seq, &intent.call_id)?;
        if (BlockRef {
            model_out,
            block: call.block,
        }) != block
        {
            return Err(rejected(
                seq,
                "a Codex intent names another output item than its call",
            ));
        }
        if call.intended {
            return Err(rejected(seq, "a Codex call is intended twice"));
        }
        call.intended = true;
        Ok(())
    }

    fn call(&mut self, seq: u64, id: &str) -> Result<(u64, &mut Call), FoldError> {
        let Phase::Tools {
            model_out, calls, ..
        } = &mut self.phase
        else {
            return Err(rejected(
                seq,
                "a Codex tool call arrived outside a tool round",
            ));
        };
        let model_out = *model_out;
        calls
            .iter_mut()
            .find(|call| call.id == id)
            .map(|call| (model_out, call))
            .ok_or_else(|| rejected(seq, "a Codex tool call names no call of its round"))
    }

    fn effect_result(
        &mut self,
        seq: u64,
        result: &EffectResult<&RawValue>,
    ) -> Result<(), FoldError> {
        if self.nested.remove(&result.call_id) || self.abandoned.remove(&result.call_id) {
            return Ok(());
        }
        let (output_body, output_success) = match self.predecoded_results.remove(&seq) {
            Some(decoded) => decoded,
            None => {
                let wire: ToolOutputWire = decode(seq, "tool output", result.output)?;
                let output = ToolOutput::from_wire(wire)
                    .map_err(|error| rejected(seq, error.to_string()))?;
                (crate::model::function_output(output.output), output.success)
            }
        };
        let renders = self.renders();
        let (_, call) = self.call(seq, &result.call_id)?;
        if !call.intended && !renders {
            return Err(rejected(seq, "a Codex tool result has no intent before it"));
        }
        if call.output {
            return Err(rejected(seq, "a Codex tool result arrived twice"));
        }
        call.output = true;
        call.success = output_success;
        call.items = match call.kind {
            Kind::Function => Some(vec![ResponseItem::function_call_output(
                call.id.clone(),
                output_body,
            )]),
            Kind::Custom => Some(vec![ResponseItem::custom_tool_output(
                call.id.clone(),
                None,
                output_body,
            )]),
            Kind::Rendered => None,
        };
        self.settle();
        Ok(())
    }

    fn settle(&mut self) {
        let Phase::Tools { calls, round, .. } = &mut self.phase else {
            return;
        };
        let done = calls.iter().take_while(|call| call.items.is_some()).count();
        let settled = calls.drain(..done).collect::<Vec<_>>();
        let finished = calls.is_empty();
        if !finished {
            round.settled.extend(settled.iter().cloned());
        }
        if finished {
            self.phase = Phase::Ready;
        }
        let tokens = self.tokens();
        for call in settled {
            let items = call.items.expect("a settled Codex call has its output");
            self.history
                .extend(items.into_iter().enumerate().filter_map(|(index, item)| {
                    folded_item(item, tokens, &format!("{}:{index}", call.id))
                }));
        }
        if finished {
            self.history.append(&mut self.queued);
        }
    }

    fn decision(&mut self, seq: u64, decision: Decision<&CodexDecision>) -> Result<(), FoldError> {
        match decision {
            Decision::Time { .. } | Decision::Id { .. } | Decision::Host { .. } => Ok(()),
            Decision::Route { .. } if self.unrooted && self.template.is_none() => Ok(()),
            Decision::Route { model } => {
                let template = self.template.as_mut().ok_or_else(|| {
                    rejected(seq, "a Codex route switch arrived before its template")
                })?;
                template
                    .request
                    .insert("model".into(), Value::String(model));
                Ok(())
            }
            Decision::Backend(decision) => self.backend(seq, decision),
        }
    }

    fn backend(&mut self, seq: u64, decision: &CodexDecision) -> Result<(), FoldError> {
        match decision {
            CodexDecision::Template {
                request,
                tool_output_tokens,
            } => {
                let request: Map<String, Value> = decode(seq, "request template", request)?;
                if request.contains_key("input") {
                    return Err(rejected(seq, "a Codex template carries input"));
                }
                self.template = Some(Template {
                    request,
                    tool_output_tokens: *tool_output_tokens,
                });
                Ok(())
            }
            CodexDecision::Items(items) => {
                self.place(items);
                self.record(items.iter().cloned(), &format!("{seq}"));
                Ok(())
            }
            CodexDecision::ClientItems(items) => self.client_items(seq, items),
            CodexDecision::UserContent(content) => self.user_content(seq, content),
            CodexDecision::Rendered { call_id, items } => self.rendered(seq, call_id, items),
            CodexDecision::Compacted {
                item,
                initial_context,
            } => self.compacted(seq, item, initial_context),
            CodexDecision::Splice { from, to, items } => {
                self.place(items);
                self.splice(seq, *from, *to, items)
            }
            CodexDecision::Prefix(items) => {
                self.prefix.clone_from(items);
                self.discontinue();
                Ok(())
            }
            CodexDecision::Render(template) => {
                match &mut self.render {
                    Some(rendered) => rendered.template.clone_from(template),
                    None => {
                        self.render = Some(Rendered {
                            template: template.clone(),
                            logical_turn: 0,
                            sent: None,
                            owner: None,
                        });
                    }
                }
                Ok(())
            }
            CodexDecision::LogicalTurn(_) if self.unrooted && self.render.is_none() => Ok(()),
            CodexDecision::LogicalTurn(turn) => {
                let rendered = self.render.as_mut().ok_or_else(|| {
                    rejected(
                        seq,
                        "a Codex logical turn arrived before its render template",
                    )
                })?;
                rendered.logical_turn = *turn;
                Ok(())
            }
            CodexDecision::Context { workspace, item } => {
                self.context = Some(Context {
                    workspace: workspace.clone(),
                    item: item.clone(),
                });
                Ok(())
            }
            CodexDecision::Settings(settings) => {
                self.settings = Some(*settings);
                Ok(())
            }
            CodexDecision::Continued(continued) => {
                let rendered = self.render.as_mut().ok_or_else(|| {
                    rejected(
                        seq,
                        "a Codex continuation arrived before its render template",
                    )
                })?;
                rendered.sent = continued.as_ref().map(|(_, sent)| *sent);
                self.previous_response_id = continued.as_ref().map(|(id, _)| id.clone());
                Ok(())
            }
            CodexDecision::Reasoning(reasoning) => {
                self.reasoning = Some(reasoning.clone());
                Ok(())
            }
            CodexDecision::Compacting(compacting) => {
                if self.compacting.is_some() {
                    return Err(rejected(seq, "a Codex compaction opened twice"));
                }
                self.compacting = Some(compacting.clone());
                Ok(())
            }
        }
    }

    fn pristine(&self) -> bool {
        !self.unrooted
            && !self.prompted
            && self.template.is_none()
            && self.render.is_none()
            && self.history.is_empty()
            && self.prefix.is_empty()
            && self.open.is_none()
            && matches!(self.phase, Phase::Ready)
    }

    pub(crate) fn continued(&self) -> Option<(&str, usize)> {
        self.previous_response_id
            .as_deref()
            .zip(self.render.as_ref().and_then(|rendered| rendered.sent))
    }

    pub(crate) fn continuation(&self) -> Option<(String, usize)> {
        let rendered = self.render.as_ref().filter(|rendered| {
            rendered.template.stores()
                || crate::client::sim::mutated(
                    crate::client::sim::Mutation::StoreFalseKeepsContinuation,
                )
        })?;
        let sent = rendered.sent?.checked_sub(self.prefix.len())?;
        Some((self.previous_response_id.clone()?, sent))
    }

    pub(crate) const fn settings(&self) -> Option<Settings> {
        self.settings
    }

    pub(crate) const fn reasoning(&self) -> Option<&crate::reasoning::ReasoningState> {
        self.reasoning.as_ref()
    }

    pub(crate) fn compaction(
        &self,
        logical_turn: u64,
        owner: &str,
        settings: Option<Settings>,
        pre_turn: bool,
    ) -> Compacting {
        Compacting {
            settings: settings.or(self.settings),
            reasoning: self.reasoning.clone(),
            template: self.template.clone(),
            prefix: self.prefix.clone(),
            client_authored: self.client_authored.clone(),
            context: self.context.clone(),
            render: self.render.as_ref().map(|rendered| Rendered {
                template: rendered.template.clone(),
                logical_turn: if crate::sim::mutated(crate::sim::Mutation::CompactionTurnUncounted)
                {
                    rendered.logical_turn
                } else {
                    logical_turn
                },
                sent: None,
                owner: Some(owner.to_owned()),
            }),
            placed_steers: self.steers.keys().cloned().collect(),
            pre_turn: Some(pre_turn),
        }
    }

    fn install(
        &mut self,
        seq: u64,
        compacting: Compacting,
        out: &ModelOut<&RawValue>,
    ) -> Result<(), FoldError> {
        if matches!(self.phase, Phase::Tools { .. }) {
            return Err(rejected(seq, "a Codex compaction arrived inside a round"));
        }
        let response: Replaced = decode(seq, "compacted history", out.response)?;
        let Compacting {
            template,
            prefix,
            client_authored,
            context,
            render,
            settings,
            reasoning,
            placed_steers,
            pre_turn,
        } = compacting;
        if pre_turn != Some(true) {
            self.phase = Phase::Ready;
            self.prompted = false;
        }
        self.compaction_pre_turn = pre_turn;
        self.settings = settings;
        self.reasoning = reasoning;
        self.template = template;
        self.prefix = prefix;
        self.client_authored = client_authored;
        self.context = context;
        self.render = render;
        for id in placed_steers {
            if let Some(unplaced) = self.unplaced.remove(&id) {
                self.steers.insert(id, unplaced.input);
            }
        }
        self.place(&response.output);
        self.history = response.output;
        self.previous_response_id = None;
        self.queued.clear();
        self.unrooted = false;
        Ok(())
    }

    fn discontinue(&mut self) {
        if let Some(rendered) = &mut self.render {
            rendered.sent = None;
        }
    }

    fn splice(
        &mut self,
        seq: u64,
        from: u32,
        to: u32,
        items: &[ResponseItem],
    ) -> Result<(), FoldError> {
        let from = usize::try_from(from).expect("u32 fits usize");
        let to = usize::try_from(to).expect("u32 fits usize");
        if self.unrooted && to > self.history.len() {
            return Ok(());
        }
        if from > to || to > self.history.len() {
            return Err(rejected(seq, "a Codex splice falls outside the history"));
        }
        if let Phase::Tools { calls, .. } = std::mem::take(&mut self.phase) {
            self.abandoned.extend(
                calls
                    .into_iter()
                    .filter(|call| call.intended && !call.output)
                    .map(|call| call.id),
            );
        }
        self.queued.clear();
        self.compaction_pre_turn = None;
        self.history.splice(from..to, items.iter().cloned());
        let touches_sent = self
            .render
            .as_ref()
            .and_then(|rendered| rendered.sent)
            .is_some_and(|sent| self.prefix.len().saturating_add(from) < sent);
        if crate::sim::mutated(crate::sim::Mutation::TailSpliceDiscontinues) || touches_sent {
            self.discontinue();
        }
        Ok(())
    }

    fn client_items(&mut self, seq: u64, items: &[ResponseItem]) -> Result<(), FoldError> {
        for item in items {
            let Some(id) = item.id().filter(|id| !id.is_empty()) else {
                return Err(rejected(seq, "a client-authored Codex item carries no id"));
            };
            if matches!(
                item,
                ResponseItem::Message {
                    role: crate::client::MessageRole::Developer,
                    ..
                }
            ) {
                self.client_authored.insert(id.to_string());
            }
        }
        self.record(items.iter().cloned(), &format!("{seq}"));
        Ok(())
    }

    fn user_content(&mut self, seq: u64, content: &[ContentItem]) -> Result<(), FoldError> {
        let Phase::Prompting { turn, prompt } = std::mem::take(&mut self.phase) else {
            return Err(rejected(
                seq,
                "Codex user content arrived without a prompt awaiting it",
            ));
        };
        self.record(
            crate::model::prompt_messages(&prompt, content.to_vec()),
            &turn,
        );
        self.history.append(&mut self.queued);
        Ok(())
    }

    fn rendered(
        &mut self,
        seq: u64,
        call_id: &str,
        items: &[ResponseItem],
    ) -> Result<(), FoldError> {
        if let Ok((_, call)) = self.call(seq, call_id) {
            if !call.output {
                return Err(rejected(
                    seq,
                    "a rendered Codex tool output arrived before its result",
                ));
            }
            if call.kind == Kind::Rendered {
                if call.items.is_some() {
                    return Err(rejected(
                        seq,
                        "a rendered Codex tool output has no unrendered call",
                    ));
                }
                call.items = Some(items.to_vec());
                self.settle();
                return Ok(());
            }
            if items.len() > 1 {
                call.items = Some(items.to_vec());
                self.settle();
                return Ok(());
            }
            return Err(rejected(
                seq,
                "a rendered Codex tool output has no unrendered call",
            ));
        }
        if items.len() > 1
            && let Some(pos) = self.history.iter().rposition(|item| match item {
                ResponseItem::FunctionCallOutput { call_id: id, .. }
                | ResponseItem::CustomToolCallOutput { call_id: id, .. } => id.as_ref() == call_id,
                _ => false,
            })
        {
            let tokens = self.tokens();
            let replacement = items
                .iter()
                .cloned()
                .enumerate()
                .filter_map(|(index, item)| {
                    folded_item(item, tokens, &format!("{call_id}:{index}"))
                })
                .collect::<Vec<_>>();
            self.history.splice(pos..=pos, replacement);
            if let Phase::Tools { round, .. } = &mut self.phase
                && let Some(settled) = round.settled.iter_mut().find(|call| call.id == call_id)
            {
                settled.items = Some(items.to_vec());
            }
            return Ok(());
        }
        Err(rejected(
            seq,
            "a rendered Codex tool output has no unrendered call",
        ))
    }

    fn compacted(
        &mut self,
        seq: u64,
        item: &ResponseItem,
        initial_context: &[ResponseItem],
    ) -> Result<(), FoldError> {
        if !matches!(self.phase, Phase::Ready) {
            return Err(rejected(seq, "a Codex compaction arrived inside a round"));
        }
        self.history = install_history_with_provenance(
            &self.history,
            initial_context,
            item.clone(),
            &self.client_authored,
        );
        self.previous_response_id = None;
        self.discontinue();
        Ok(())
    }
}

fn call(block: usize, item: &ResponseItem) -> Option<Call> {
    let (id, kind) = match item {
        ResponseItem::FunctionCall { call_id, .. } => (call_id.to_string(), Kind::Function),
        ResponseItem::CustomToolCall { call_id, .. } => (call_id.to_string(), Kind::Custom),
        ResponseItem::ToolSearchCall {
            call_id: Some(call_id),
            execution,
            ..
        } if &**execution == "client" => (call_id.to_string(), Kind::Rendered),
        _ => return None,
    };
    Some(Call {
        id,
        kind,
        block: u32::try_from(block).expect("a Codex response holds fewer items than u32 counts"),
        intended: false,
        output: false,
        items: None,
        success: false,
    })
}

pub(crate) fn instruction_text(instruction: &PromptInput) -> Vec<String> {
    match instruction {
        PromptInput::Text(text) => vec![text.as_str().to_owned()],
        PromptInput::Content(items) => items
            .iter()
            .filter_map(|item| match item {
                UserInput::Text { text } => Some(text.as_str().to_owned()),
                _ => None,
            })
            .collect(),
    }
}

fn content_text(content: &[ContentItem]) -> Vec<&str> {
    content
        .iter()
        .filter_map(|item| match item {
            ContentItem::InputText { text } => Some(&**text),
            _ => None,
        })
        .collect()
}

pub(crate) fn text_content(instruction: &PromptInput) -> Option<Vec<ContentItem>> {
    match instruction {
        PromptInput::Text(text) => Some(vec![ContentItem::input_text(text.as_str())]),
        PromptInput::Content(items) => items
            .iter()
            .map(|item| match item {
                UserInput::Text { text } => Some(ContentItem::input_text(text.as_str())),
                _ => None,
            })
            .collect(),
    }
}

#[doc(hidden)]
pub fn check_rendered_and_notify_fold(seed: u64) -> Result<(usize, usize), String> {
    let mut fold = CodexFold::default();
    let mut seq = 1u64;
    let next = |seq: &mut u64| -> u64 {
        let current = *seq;
        *seq += 1;
        current
    };

    let make_out =
        |turn: &str, body: serde_json::Value| -> Result<ModelOut<Box<RawValue>>, String> {
            Ok(ModelOut {
                turn: turn.to_owned(),
                response: serde_json::value::to_raw_value(&body).map_err(|e| e.to_string())?,
                content: None,
                duration_ns: None,
                attempt: None,
                time_to_first_event_ns: None,
                time_to_first_output_ns: None,
                replayed: false,
            })
        };
    let make_res = |call_id: &str, text: &str| -> Result<EffectResult<Box<RawValue>>, String> {
        Ok(EffectResult {
            call_id: call_id.to_owned(),
            output: serde_json::value::to_raw_value(&serde_json::json!({
                "success": true,
                "output": text
            }))
            .map_err(|e| e.to_string())?,
            duration_ns: None,
            status: None,
            tool: None,
            structured_result: None,
        })
    };
    let intent_for = |fold: &mut CodexFold, seq: u64, call_id: &str| -> Result<(), String> {
        let (_, call) = fold.call(seq, call_id).map_err(|e| e.to_string())?;
        call.intended = true;
        Ok(())
    };

    let ts_id = format!("ts_{seed}");
    let out = make_out(
        "t1",
        serde_json::json!({
            "id": format!("resp_ts_{seed}"),
            "output": [{
                "type": "tool_search_call",
                "call_id": ts_id,
                "execution": "client",
                "arguments": {"query": "git"}
            }]
        }),
    )?;
    let s = next(&mut seq);
    fold.model_out(
        s,
        &ModelOut {
            turn: out.turn,
            response: out.response.as_ref(),
            content: None,
            duration_ns: None,
            attempt: None,
            time_to_first_event_ns: None,
            time_to_first_output_ns: None,
            replayed: false,
        },
    )
    .map_err(|e| e.to_string())?;
    let s = next(&mut seq);
    intent_for(&mut fold, s, &ts_id)?;
    let res = make_res(&ts_id, "ok")?;
    let s = next(&mut seq);
    fold.effect_result(
        s,
        &EffectResult {
            call_id: res.call_id,
            output: res.output.as_ref(),
            duration_ns: None,
            status: None,
            tool: None,
            structured_result: None,
        },
    )
    .map_err(|e| e.to_string())?;
    let ts_output: ResponseItem = serde_json::from_value(serde_json::json!({
        "type": "tool_search_output",
        "call_id": ts_id,
        "status": "completed",
        "execution": "client",
        "tools": []
    }))
    .map_err(|e| e.to_string())?;
    let s = next(&mut seq);
    fold.rendered(s, &ts_id, &[ts_output])
        .map_err(|e| e.to_string())?;
    if !matches!(fold.phase, Phase::Ready) {
        return Err("ToolSearchCall did not settle to Phase::Ready after Rendered".to_owned());
    }
    let ts_count = fold
        .history
        .iter()
        .filter(|item| matches!(item, ResponseItem::ToolSearchOutput { .. }))
        .count();

    let c1 = format!("exec_single_{seed}");
    let out = make_out(
        "t2",
        serde_json::json!({
            "id": format!("resp_c1_{seed}"),
            "output": [{
                "type": "custom_tool_call",
                "call_id": c1,
                "name": "exec",
                "input": "notify('n1'); text('done');"
            }]
        }),
    )?;
    let s = next(&mut seq);
    fold.model_out(
        s,
        &ModelOut {
            turn: out.turn,
            response: out.response.as_ref(),
            content: None,
            duration_ns: None,
            attempt: None,
            time_to_first_event_ns: None,
            time_to_first_output_ns: None,
            replayed: false,
        },
    )
    .map_err(|e| e.to_string())?;
    let s = next(&mut seq);
    intent_for(&mut fold, s, &c1)?;
    let res = make_res(&c1, "done")?;
    let s = next(&mut seq);
    fold.effect_result(
        s,
        &EffectResult {
            call_id: res.call_id,
            output: res.output.as_ref(),
            duration_ns: None,
            status: None,
            tool: None,
            structured_result: None,
        },
    )
    .map_err(|e| e.to_string())?;
    let c1_items: Vec<ResponseItem> = serde_json::from_value(serde_json::json!([
        {"type": "custom_tool_call_output", "call_id": c1, "output": "done"},
        {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "notify-single-1"}]},
        {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "notify-single-2"}]}
    ]))
    .map_err(|e| e.to_string())?;
    let s = next(&mut seq);
    fold.rendered(s, &c1, &c1_items)
        .map_err(|e| e.to_string())?;

    let ca = format!("exec_a_{seed}");
    let cb = format!("exec_b_{seed}");
    let out = make_out(
        "t3",
        serde_json::json!({
            "id": format!("resp_par_{seed}"),
            "output": [
                {"type": "custom_tool_call", "call_id": ca, "name": "exec", "input": "text('a')"},
                {"type": "custom_tool_call", "call_id": cb, "name": "exec", "input": "notify('nb'); text('b')"}
            ]
        }),
    )?;
    let s = next(&mut seq);
    fold.model_out(
        s,
        &ModelOut {
            turn: out.turn,
            response: out.response.as_ref(),
            content: None,
            duration_ns: None,
            attempt: None,
            time_to_first_event_ns: None,
            time_to_first_output_ns: None,
            replayed: false,
        },
    )
    .map_err(|e| e.to_string())?;
    let s = next(&mut seq);
    intent_for(&mut fold, s, &ca)?;
    let s = next(&mut seq);
    intent_for(&mut fold, s, &cb)?;
    let res_b = make_res(&cb, "b")?;
    let s = next(&mut seq);
    fold.effect_result(
        s,
        &EffectResult {
            call_id: res_b.call_id,
            output: res_b.output.as_ref(),
            duration_ns: None,
            status: None,
            tool: None,
            structured_result: None,
        },
    )
    .map_err(|e| e.to_string())?;
    let cb_items: Vec<ResponseItem> = serde_json::from_value(serde_json::json!([
        {"type": "custom_tool_call_output", "call_id": cb, "output": "b"},
        {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "notify-par-b"}]}
    ]))
    .map_err(|e| e.to_string())?;
    let s = next(&mut seq);
    fold.rendered(s, &cb, &cb_items)
        .map_err(|e| e.to_string())?;
    let res_a = make_res(&ca, "a")?;
    let s = next(&mut seq);
    fold.effect_result(
        s,
        &EffectResult {
            call_id: res_a.call_id,
            output: res_a.output.as_ref(),
            duration_ns: None,
            status: None,
            tool: None,
            structured_result: None,
        },
    )
    .map_err(|e| e.to_string())?;
    if !matches!(fold.phase, Phase::Ready) {
        return Err("parallel notify calls did not settle to Phase::Ready".to_owned());
    }
    let json = serde_json::to_string(&fold.history).map_err(|e| e.to_string())?;
    for marker in ["notify-single-1", "notify-single-2", "notify-par-b"] {
        if !json.contains(marker) {
            return Err(format!("missing notify marker {marker} in folded history"));
        }
    }
    let pos_a = json
        .find(&format!("\"call_id\":\"{ca}\""))
        .ok_or("missing ca in history")?;
    let pos_nb = json
        .find("notify-par-b")
        .ok_or("missing notify-par-b in history")?;
    if pos_nb < pos_a {
        return Err("parallel notify-par-b reordered before exec_a".to_owned());
    }
    let notify_count = fold
        .history
        .iter()
        .filter(|item| matches!(item, ResponseItem::Message { .. }))
        .count();
    Ok((ts_count, notify_count))
}

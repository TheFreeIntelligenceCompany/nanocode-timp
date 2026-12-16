use nanocode_agent_core::{ModelSelection, Thinking};
use nanocode_backend_antigravity_client::{Content, FunctionCall, Part};
use nanocode_durability::facts::{
    Base, BlockRef, Decision, DurableFold, EffectResult, Fact, FoldError, Input, InputKind, Intent,
    IntentTarget, Marker, ModelOut, Seen, TurnStatus,
};
use nanocode_tool_host::{ToolOutput, contract::ToolOutputWire};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct PinnedTemplate {
    pub system: String,
    pub declarations: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clearing: Option<(u32, u64)>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AntigravityDecision {
    Contents(Vec<Content>),
    Splice {
        from: u32,
        to: u32,
        contents: Vec<Content>,
    },
    Settings {
        model: ModelSelection,
        thinking: Thinking,
    },
    Requests(Vec<String>),
    Prompted {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        before: Vec<Content>,
        time: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        settings: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        after: Vec<Content>,
    },
    Compacting(Compaction),
    Appended {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        text: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        reminder: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        after: Vec<Content>,
    },
    Template(PinnedTemplate),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Compaction {
    requests: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    settings: Option<(ModelSelection, Thinking)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    turn: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    call: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    placed_steers: Vec<String>,
}

impl Compaction {
    pub(crate) fn new(
        requests: Vec<String>,
        settings: (ModelSelection, Thinking),
        (turn, call): (Option<String>, Option<u32>),
        placed_steers: Vec<String>,
    ) -> Self {
        Self {
            requests,
            settings: Some(settings),
            turn,
            call,
            placed_steers,
        }
    }
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Summary {
    pub(crate) text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) counters: Option<Counters>,
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct AntigravityFold {
    contents: Vec<Content>,
    answered: Option<(String, u32)>,
    nested: BTreeSet<String>,
    abandoned: BTreeSet<String>,
    settled: Vec<(String, Part)>,
    phase: Phase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    open: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    counters: Option<Counters>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    settings: Option<(ModelSelection, Thinking)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    requests: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    steers: BTreeMap<String, Steer>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    raw: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompted: Option<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compacting: Option<Compaction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    instruction_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    template: Option<PinnedTemplate>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub(crate) struct Counters {
    pub(crate) step: u64,
    pub(crate) calls: u64,
    pub(crate) executions: u64,
    pub(crate) streak: u32,
    pub(crate) prompt_tokens: u64,
    pub(crate) settings_sent: bool,
    pub(crate) usage: crate::driver::Usage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) instruction_revision: Option<u64>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Steer {
    input: String,
    text: String,
    placed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    revision: Option<u64>,
}

pub(crate) enum SteerReceipt<'a> {
    Placed(&'a str),
    Unplaced(&'a str),
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    #[default]
    Ready,
    Tools {
        model_out: u64,
        calls: Vec<Call>,
    },
}

pub(crate) const FORMATTED: &str = r#"{"antigravity":"formatted"}"#;

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Wrap {
    prefix: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    cut: bool,
}

#[derive(Deserialize, Serialize)]
struct Wrapped {
    antigravity: Wrap,
}

impl Wrap {
    pub(crate) const fn new(prefix: String, cut: bool) -> Self {
        Self { prefix, cut }
    }

    pub(crate) fn render(&self, body: &str) -> String {
        self.render_checked(body).0
    }

    pub(crate) fn render_checked(&self, body: &str) -> (String, bool) {
        let joined = format!("{}{body}", self.prefix);
        match self.cut {
            true => {
                let truncated = joined.len() > nanocode_backend_antigravity_tools::TRUNCATE_LIMIT;
                (
                    nanocode_backend_antigravity_tools::truncate(&joined, None),
                    truncated,
                )
            }
            false => (joined, false),
        }
    }

    pub(crate) fn metadata(&self) -> Result<Box<RawValue>, serde_json::Error> {
        serde_json::value::to_raw_value(&Wrapped {
            antigravity: self.clone(),
        })
    }

    fn of(metadata: Option<&RawValue>) -> Option<Self> {
        serde_json::from_str::<Wrapped>(metadata?.get())
            .ok()
            .map(|wrapped| wrapped.antigravity)
    }
}

pub(crate) fn appended_to(content: &mut Content, text: &str, reminder: bool) -> bool {
    if content.role != "user" {
        return false;
    }
    let Some(last) = std::sync::Arc::make_mut(&mut content.parts).last_mut() else {
        return false;
    };
    let Some(serde_json::Value::String(body)) = last
        .function_response
        .as_mut()
        .and_then(|response| response.response.as_object_mut())
        .and_then(|map| map.values_mut().next())
    else {
        return false;
    };
    body.push_str(text);
    if reminder {
        crate::turn::append(
            last,
            &nanocode_backend_antigravity_tools::system_message(
                nanocode_backend_antigravity_tools::REMINDER,
            ),
        );
    }
    true
}

#[derive(Clone, Deserialize, Serialize)]
struct Call {
    id: String,
    call: FunctionCall,
    block: u32,
    intended: bool,
    response: Option<Part>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    raw: bool,
}

pub(crate) struct Seed {
    pub(crate) settings: Option<(ModelSelection, Thinking)>,
    pub(crate) requests: Vec<String>,
    pub(crate) contents: Vec<Content>,
    pub(crate) counters: Option<Counters>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Reply {
    pub(crate) call: u32,
    pub(crate) parts: Vec<Part>,
    pub(crate) ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) counters: Option<Counters>,
}

#[derive(Deserialize)]
struct Checkpoint {
    #[serde(default)]
    contents: Vec<Content>,
    #[serde(default)]
    thinking: Option<Thinking>,
    #[serde(default)]
    requests: Vec<String>,
    #[serde(default)]
    step: u64,
    #[serde(default)]
    calls: u64,
    #[serde(default)]
    executions: u64,
    #[serde(default)]
    streak: u32,
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    settings_sent: Option<bool>,
}

pub(crate) struct OpenCall {
    pub(crate) block: BlockRef,
    pub(crate) intended: bool,
    pub(crate) answered: bool,
}

pub(crate) struct Resumed {
    pub(crate) contents: Vec<Content>,
    pub(crate) round: Option<Vec<(Part, bool)>>,
    pub(crate) counters: Option<Counters>,
    pub(crate) answered: Option<(String, u32)>,
    pub(crate) requests: Vec<String>,
    pub(crate) steers: Vec<(String, String)>,
    pub(crate) instruction_revision: Option<u64>,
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
        reason: format!("antigravity {what} does not decode: {error}"),
    })
}

pub(crate) struct FoldAnswer {
    pub(crate) key: &'static str,
    pub(crate) body: String,
    pub(crate) parts: Vec<Part>,
}

pub(crate) fn answer(output: ToolOutput) -> FoldAnswer {
    let (body, parts) = crate::nanotools::body_parts(&output.output);
    match output.success {
        true => FoldAnswer {
            key: "output",
            body,
            parts,
        },
        false => FoldAnswer {
            key: "error",
            body,
            parts,
        },
    }
}

pub(crate) fn inherited<'a>(requests: &'a [String], contents: &[Content]) -> &'a [String] {
    let visible = requested(contents).count();
    requests
        .len()
        .checked_sub(visible)
        .and_then(|end| requests.get(..end))
        .unwrap_or_default()
}

fn requested(contents: &[Content]) -> impl Iterator<Item = String> + '_ {
    contents
        .iter()
        .filter(|content| content.role == "user")
        .flat_map(|content| content.parts.iter())
        .filter_map(|part| part.text.as_deref())
        .filter_map(crate::durability::requested_text)
}

impl DurableFold for AntigravityFold {
    const FAMILY: &'static str = crate::harness::FAMILY;
    const FORMAT: u32 = 5;
    type Decision = AntigravityDecision;

    fn apply(&mut self, seq: u64, fact: Seen<'_, AntigravityDecision>) -> Result<(), FoldError> {
        match fact {
            Fact::Base(base) => self.base(seq, &base),
            Fact::ModelOut(out) => self.model_out(seq, &out),
            Fact::Intent(intent) => self.intent(seq, &intent),
            Fact::EffectResult(result) => self.effect_result(seq, &result),
            Fact::Decision(Decision::Backend(decision)) => self.backend(seq, decision),
            Fact::Input(input) => self.input(seq, &input),
            Fact::Marker(Marker::Status {
                turn,
                status: TurnStatus::Finished { .. },
            }) => {
                if self
                    .prompted
                    .as_ref()
                    .is_some_and(|(prompted, _)| *prompted == turn)
                {
                    self.prompted = None;
                }
                if self.open.as_ref() == Some(&turn) {
                    self.open = None;
                    self.instruction_revision = None;
                    if let Some(counters) = self.counters.as_mut() {
                        counters.executions += 1;
                    }
                }
                Ok(())
            }
            Fact::Decision(_) | Fact::Marker(_) => Ok(()),
        }
    }

    fn request(&self) -> Result<Vec<u8>, FoldError> {
        serde_json::to_vec(&self.contents).map_err(|error| FoldError::Encode(error.to_string()))
    }
}

impl AntigravityFold {
    pub(crate) fn contents(&self) -> &[Content] {
        &self.contents
    }

    pub(crate) const fn template(&self) -> Option<&PinnedTemplate> {
        self.template.as_ref()
    }

    pub(crate) const fn ready(&self) -> bool {
        matches!(self.phase, Phase::Ready)
    }

    pub(crate) fn inherits(&self) -> bool {
        self.contents.is_empty() && self.requests.is_empty() && self.compacting.is_none()
    }

    pub(crate) fn open_turn(&self) -> Option<&str> {
        self.open.as_deref()
    }

    pub(crate) fn placed_steers(&self) -> Vec<String> {
        self.steers
            .iter()
            .filter_map(|(id, steer)| steer.placed.then(|| id.clone()))
            .collect()
    }

    pub(crate) fn answered_call(&self, turn: &str) -> Option<u32> {
        self.answered
            .as_ref()
            .filter(|(answered, _)| answered == turn)
            .map(|(_, call)| *call)
    }

    pub(crate) fn prompted(&self, turn: &str) -> Option<&str> {
        self.prompted
            .as_ref()
            .filter(|(prompted, _)| prompted == turn)
            .map(|(_, text)| text.as_str())
    }

    pub(crate) const fn settings(&self) -> Option<&(ModelSelection, Thinking)> {
        self.settings.as_ref()
    }

    pub(crate) fn steer(&self, message_id: &str) -> Option<SteerReceipt<'_>> {
        self.steers.get(message_id).map(|steer| match steer.placed {
            true => SteerReceipt::Placed(&steer.input),
            false => SteerReceipt::Unplaced(&steer.input),
        })
    }

    fn just_settled(&self) -> bool {
        !self.settled.is_empty()
            && self.contents.last().is_some_and(|last| {
                last.role == "user"
                    && last.parts.len() == self.settled.len()
                    && last
                        .parts
                        .iter()
                        .zip(&self.settled)
                        .all(|(held, (_, settled))| held == settled)
            })
    }

    pub(crate) fn resumed(&self) -> Resumed {
        let mut contents = self.contents.clone();
        let round = match &self.phase {
            Phase::Tools { calls, .. } => Some(
                calls
                    .iter()
                    .map_while(|call| Some((call.response.clone()?, call.raw)))
                    .collect(),
            ),
            Phase::Ready if self.just_settled() => {
                contents.pop();
                Some(
                    self.settled
                        .iter()
                        .map(|(id, part)| (part.clone(), self.raw.contains(id)))
                        .collect(),
                )
            }
            Phase::Ready => None,
        };
        Resumed {
            contents,
            round,
            counters: self.counters,
            steers: self
                .steers
                .iter()
                .filter(|(_, steer)| !steer.placed && self.open.is_some())
                .map(|(id, steer)| (id.clone(), steer.input.clone()))
                .collect(),
            answered: self.answered.clone(),
            requests: self
                .requests
                .iter()
                .cloned()
                .chain(requested(&self.contents))
                .collect(),
            instruction_revision: self.instruction_revision,
        }
    }

    pub(crate) fn unanswered(&self) -> Vec<String> {
        match &self.phase {
            Phase::Tools { calls, .. } => calls
                .iter()
                .filter(|call| call.response.is_none())
                .map(|call| call.id.clone())
                .collect(),
            Phase::Ready => Vec::new(),
        }
    }

    pub(crate) fn answered(&self, turn: &str, call: u32) -> bool {
        self.answered
            .as_ref()
            .is_some_and(|(answered, index)| answered == turn && *index == call)
    }

    pub(crate) fn open_call(&self, id: &str) -> Option<OpenCall> {
        let Phase::Tools { model_out, calls } = &self.phase else {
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
                answered: call.response.is_some(),
            })
    }

    pub(crate) fn settled(&self, id: &str) -> Option<&Part> {
        if let Phase::Tools { calls, .. } = &self.phase {
            return calls
                .iter()
                .find(|call| call.id == id)
                .and_then(|call| call.response.as_ref());
        }
        self.settled
            .iter()
            .find(|(settled, _)| settled == id)
            .map(|(_, part)| part)
    }

    pub(crate) fn raw(&self, id: &str) -> bool {
        match &self.phase {
            Phase::Tools { calls, .. } => calls.iter().any(|call| call.id == id && call.raw),
            Phase::Ready => false,
        }
    }

    fn base(&mut self, seq: u64, base: &Base<&RawValue>) -> Result<(), FoldError> {
        if !self.contents.is_empty() || !self.ready() {
            return Err(rejected(
                seq,
                "an antigravity base seeds only an empty fold",
            ));
        }
        let checkpoint: Checkpoint = decode(seq, "checkpoint", base.checkpoint)?;
        let payload: serde_json::Value = decode(seq, "checkpoint", base.checkpoint)?;
        if let (Some(model), Some(thinking)) =
            (crate::driver::payload_model(&payload), checkpoint.thinking)
        {
            self.settings = Some((model, thinking));
        }
        self.counters = Some(Counters {
            step: checkpoint.step,
            calls: checkpoint.calls,
            executions: checkpoint.executions,
            streak: checkpoint.streak,
            prompt_tokens: checkpoint.prompt_tokens,
            settings_sent: checkpoint
                .settings_sent
                .unwrap_or(!checkpoint.contents.is_empty()),
            usage: crate::driver::Usage::default(),
            instruction_revision: None,
        });
        self.contents = checkpoint.contents;
        self.requests = checkpoint.requests;
        Ok(())
    }

    pub(crate) fn seeded(checkpoint: &RawValue) -> Result<Seed, FoldError> {
        let mut fold = Self::default();
        fold.base(
            0,
            &Base {
                state: String::new(),
                revision: 0,
                checkpoint,
            },
        )?;
        assert!(fold.steers.is_empty(), "a based fold holds no steer");
        assert!(fold.ready(), "a based fold opens no round");
        Ok(Seed {
            settings: fold.settings,
            requests: fold.requests,
            contents: fold.contents,
            counters: fold.counters,
        })
    }

    fn input(&mut self, seq: u64, input: &Input<&RawValue>) -> Result<(), FoldError> {
        match &input.kind {
            InputKind::Steer {
                message_id: Some(message_id),
            } => {
                let prompt: nanocode_agent_core::input::Prompt = decode(seq, "steer", input.value)?;
                if !self.steers.contains_key(message_id) {
                    let text = crate::driver::prompt_text(&prompt.instruction);
                    let revision = prompt.instruction_revision();
                    let placed = requested(&self.contents).any(|held| held == text);
                    if placed
                        && let Some(revision) = revision
                        && !crate::sim::mutated(crate::sim::Mutation::SteerRevisionIgnored)
                    {
                        self.instruction_revision = Some(revision);
                    }
                    self.steers.insert(
                        message_id.clone(),
                        Steer {
                            input: input.value.get().to_owned(),
                            placed,
                            text,
                            revision,
                        },
                    );
                }
                Ok(())
            }
            InputKind::Steer { message_id: None } => Ok(()),
            InputKind::Harness => {
                let decision: AntigravityDecision = decode(seq, "harness decision", input.value)?;
                self.open = Some(input.turn.clone());
                if let AntigravityDecision::Prompted { .. } = &decision {
                    return self.prompt(seq, &input.turn, &decision);
                }
                self.backend(seq, &decision)
            }
            InputKind::Prompt => {
                let prompt: nanocode_agent_core::input::Prompt =
                    decode(seq, "prompt", input.value)?;
                let text = crate::driver::prompt_text(&prompt.instruction);
                self.instruction_revision = prompt.instruction_revision();
                self.prompted = Some((input.turn.clone(), text));
                if crate::sim::mutated(crate::sim::Mutation::FactsPromptOpens) {
                    self.open = Some(input.turn.clone());
                }
                Ok(())
            }
            InputKind::Edit { .. } | InputKind::AgentMessage(_) => {
                self.open = Some(input.turn.clone());
                Ok(())
            }
        }
    }

    fn prompt(
        &mut self,
        seq: u64,
        turn: &str,
        decision: &AntigravityDecision,
    ) -> Result<(), FoldError> {
        let AntigravityDecision::Prompted {
            before,
            time,
            settings,
            after,
        } = decision
        else {
            return self.backend(seq, decision);
        };
        if !self.ready() {
            return Err(rejected(
                seq,
                "an antigravity prompt arrived inside a tool round",
            ));
        }
        let text = match self.prompted.take() {
            Some((prompted, text)) if prompted == turn => text,
            _ => {
                return Err(rejected(
                    seq,
                    "an antigravity prompt decision names no prompt input of its turn",
                ));
            }
        };
        let request = crate::prompts::user_request(&text, time, settings.as_deref());
        self.contents.extend(before.iter().cloned());
        self.contents.push(Content::user(vec![Part::text(request)]));
        self.contents.extend(after.iter().cloned());
        self.place();
        Ok(())
    }

    fn place(&mut self) {
        if self.steers.values().all(|steer| steer.placed) {
            return;
        }
        let held = requested(&self.contents).collect::<BTreeSet<_>>();
        for steer in self.steers.values_mut() {
            if !steer.placed && held.contains(&steer.text) {
                steer.placed = true;
                if let Some(revision) = steer.revision
                    && !crate::sim::mutated(crate::sim::Mutation::SteerRevisionIgnored)
                {
                    self.instruction_revision = Some(revision);
                }
            }
        }
    }

    fn install(&mut self, seq: u64, out: &ModelOut<&RawValue>) -> Result<bool, FoldError> {
        let Some(compaction) = self.compacting.take() else {
            return Ok(false);
        };
        if !self.ready() {
            return Err(rejected(
                seq,
                "an antigravity compaction arrived inside a tool round",
            ));
        }
        let summary: Summary = decode(seq, "compaction summary", out.response)?;
        self.contents = vec![Content::user(vec![Part::text(summary.text)])];
        self.settled.clear();
        self.raw.clear();
        if let Some(counters) = summary.counters {
            self.counters = Some(counters);
        }
        if let Some(settings) = compaction.settings {
            self.settings = Some(settings);
        }
        if let Some(turn) = compaction.turn {
            self.answered = compaction.call.map(|call| (turn.clone(), call));
            self.open = Some(turn);
        }
        self.prompted = None;
        for (id, steer) in &mut self.steers {
            if compaction.placed_steers.contains(id) || compaction.requests.contains(&steer.text) {
                steer.placed = true;
            }
        }
        self.requests = compaction.requests;
        Ok(true)
    }

    fn model_out(&mut self, seq: u64, out: &ModelOut<&RawValue>) -> Result<(), FoldError> {
        if self.install(seq, out)? {
            return Ok(());
        }
        if out.content.is_some() {
            return Err(rejected(
                seq,
                "an antigravity reply names its content by reference, which it never writes",
            ));
        }
        if !self.ready() {
            return Err(rejected(
                seq,
                "an antigravity reply arrived before its round settled",
            ));
        }
        let reply: Reply = decode(seq, "reply", out.response)?;
        let found = reply
            .parts
            .iter()
            .enumerate()
            .filter_map(|(block, part)| Some((block, part.function_call.clone()?)))
            .collect::<Vec<_>>();
        if found.len() != reply.ids.len() {
            return Err(rejected(
                seq,
                "an antigravity reply names another number of call ids than it has calls",
            ));
        }
        let mut calls = Vec::with_capacity(found.len());
        for ((block, call), id) in found.into_iter().zip(reply.ids) {
            let block = u32::try_from(block).map_err(|_| {
                rejected(seq, "an antigravity reply holds more parts than u32 counts")
            })?;
            calls.push(Call {
                id,
                call,
                block,
                intended: false,
                response: None,
                raw: false,
            });
        }
        self.contents.push(Content::model(reply.parts));
        self.answered = Some((out.turn.clone(), reply.call));
        self.open = Some(out.turn.clone());
        if reply.counters.is_some() {
            self.counters = reply.counters;
            if let Some(revision) = reply
                .counters
                .and_then(|counters| counters.instruction_revision)
            {
                self.instruction_revision = Some(revision);
            }
        }
        self.settled.clear();
        if !calls.is_empty() {
            self.phase = Phase::Tools {
                model_out: seq,
                calls,
            };
        }
        Ok(())
    }

    fn call(&mut self, seq: u64, id: &str) -> Result<(u64, &mut Call), FoldError> {
        let Phase::Tools { model_out, calls } = &mut self.phase else {
            return Err(rejected(
                seq,
                "an antigravity tool call arrived outside a tool round",
            ));
        };
        let model_out = *model_out;
        calls
            .iter_mut()
            .find(|call| call.id == id)
            .map(|call| (model_out, call))
            .ok_or_else(|| rejected(seq, "an antigravity tool call names no call of its round"))
    }

    fn intent(&mut self, seq: u64, intent: &Intent<&RawValue>) -> Result<(), FoldError> {
        let block = match &intent.target {
            IntentTarget::Nested { .. } => {
                if !self.nested.insert(intent.call_id.clone()) {
                    return Err(rejected(seq, "a nested antigravity call is intended twice"));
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
                "an antigravity intent names another part than its call",
            ));
        }
        if call.call.name != intent.tool {
            return Err(rejected(
                seq,
                "an antigravity intent names another tool than its call",
            ));
        }
        if call.intended {
            return Err(rejected(seq, "an antigravity call is intended twice"));
        }
        call.intended = true;
        Ok(())
    }

    fn effect_result(
        &mut self,
        seq: u64,
        result: &EffectResult<&RawValue>,
    ) -> Result<(), FoldError> {
        if self.nested.remove(&result.call_id) || self.abandoned.remove(&result.call_id) {
            return Ok(());
        }
        let wire: ToolOutputWire = decode(seq, "tool output", result.output)?;
        let wrap = Wrap::of(wire.metadata.as_deref());
        let raw = wrap.is_none()
            && wire
                .metadata
                .as_deref()
                .is_none_or(|metadata| metadata.get() != FORMATTED);
        let output =
            ToolOutput::from_wire(wire).map_err(|error| rejected(seq, error.to_string()))?;
        let (_, call) = self.call(seq, &result.call_id)?;
        if call.response.is_some() {
            return Err(rejected(seq, "an antigravity tool result arrived twice"));
        }
        let answer = answer(output);
        let body = wrap.map_or(answer.body.clone(), |wrap| wrap.render(&answer.body));
        call.response = Some(crate::driver::response_with_parts(
            &call.call,
            answer.key,
            body,
            answer.parts,
        ));
        call.raw = raw;
        self.settle();
        Ok(())
    }

    fn settle(&mut self) {
        let Phase::Tools { calls, .. } = &self.phase else {
            return;
        };
        if calls.iter().any(|call| call.response.is_none()) {
            return;
        }
        let Phase::Tools { calls, .. } = std::mem::take(&mut self.phase) else {
            return;
        };
        self.raw = calls
            .iter()
            .filter(|call| call.raw)
            .map(|call| call.id.clone())
            .collect();
        self.settled = calls
            .into_iter()
            .map(|call| {
                let response = call
                    .response
                    .expect("a settled antigravity call has its response");
                (call.id, response)
            })
            .collect();
        self.contents.push(Content::user(
            self.settled.iter().map(|(_, part)| part.clone()).collect(),
        ));
    }

    fn backend(&mut self, seq: u64, decision: &AntigravityDecision) -> Result<(), FoldError> {
        match decision {
            AntigravityDecision::Contents(contents) => {
                if !self.ready() {
                    return Err(rejected(
                        seq,
                        "antigravity contents arrived inside a tool round",
                    ));
                }
                self.contents.extend(contents.iter().cloned());
                self.place();
                Ok(())
            }
            AntigravityDecision::Splice { from, to, contents } => {
                self.splice(seq, *from, *to, contents)?;
                self.place();
                Ok(())
            }
            AntigravityDecision::Settings { model, thinking } => {
                self.settings = Some((model.clone(), *thinking));
                Ok(())
            }
            AntigravityDecision::Requests(requests) => {
                self.requests.clone_from(requests);
                Ok(())
            }
            AntigravityDecision::Prompted { .. } => Err(rejected(
                seq,
                "an antigravity prompt decision arrived outside a harness input",
            )),
            AntigravityDecision::Appended {
                text,
                reminder,
                after,
            } => {
                self.appended(seq, text, *reminder)?;
                self.contents.extend(after.iter().cloned());
                self.place();
                Ok(())
            }
            AntigravityDecision::Compacting(compaction) => {
                if self.compacting.is_some() {
                    return Err(rejected(seq, "an antigravity compaction began twice"));
                }
                self.compacting = Some(compaction.clone());
                Ok(())
            }
            AntigravityDecision::Template(pinned) => {
                self.template = Some(pinned.clone());
                Ok(())
            }
        }
    }

    fn appended(&mut self, seq: u64, text: &str, reminder: bool) -> Result<(), FoldError> {
        if !self.ready() {
            return Err(rejected(
                seq,
                "antigravity notices arrived inside a tool round",
            ));
        }
        let appended = self
            .contents
            .last_mut()
            .is_some_and(|last| appended_to(last, text, reminder));
        if !appended {
            return Err(rejected(seq, "antigravity notices name no settled round"));
        }
        Ok(())
    }

    fn splice(
        &mut self,
        seq: u64,
        from: u32,
        to: u32,
        contents: &[Content],
    ) -> Result<(), FoldError> {
        let from = usize::try_from(from).expect("u32 fits usize");
        let to = usize::try_from(to).expect("u32 fits usize");
        if from > to || to > self.contents.len() {
            return Err(rejected(
                seq,
                "an antigravity splice falls outside the contents",
            ));
        }
        if let Phase::Tools { calls, .. } = std::mem::take(&mut self.phase) {
            self.abandoned.extend(
                calls
                    .into_iter()
                    .filter(|call| call.intended && call.response.is_none())
                    .map(|call| call.id),
            );
        }
        self.settled.clear();
        self.contents.splice(from..to, contents.iter().cloned());
        Ok(())
    }
}

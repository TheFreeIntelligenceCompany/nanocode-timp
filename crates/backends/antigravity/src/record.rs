use crate::driver::Inner;
use crate::facts::AntigravityFacts;
use crate::fold::{AntigravityDecision, Compaction, Counters, Summary};
use nanocode_agent_core::{NanocodeError, Result};
use nanocode_backend_antigravity_client::{Content, Part};
use nanocode_durability::facts::{
    Base, Decision, EffectResult, Fact, FoldError, Input, InputKind, Intent, IntentTarget,
    ModelOut, OwnedFact,
};
use nanocode_tool_host::{
    ToolOutput,
    contract::{ToolOutputBody, ToolOutputContent},
};
use nanocode_types::ImageDetail;
use serde::Serialize;
use serde_json::{Value, json, value::RawValue};
use std::sync::Arc;

fn policy(error: impl std::fmt::Display) -> NanocodeError {
    NanocodeError::InvalidExecutionPolicy(error.to_string())
}

fn raw(value: &impl Serialize) -> Result<Box<RawValue>> {
    serde_json::value::to_raw_value(value)
        .map_err(|error| policy(format!("an antigravity fact does not encode: {error}")))
}

fn decided(
    facts: &AntigravityFacts,
    turn: &str,
    decision: AntigravityDecision,
) -> Result<OwnedFact<AntigravityDecision>> {
    decided_by(facts.keeps_only_facts(), turn, decision)
}

pub(crate) fn decided_by(
    only: bool,
    turn: &str,
    decision: AntigravityDecision,
) -> Result<OwnedFact<AntigravityDecision>> {
    let gated = matches!(
        decision,
        AntigravityDecision::Settings { .. }
            | AntigravityDecision::Compacting(_)
            | AntigravityDecision::Template(_)
    ) && !crate::sim::mutated(crate::sim::Mutation::FactsCompactionSpliced);
    if !only || gated {
        return Ok(Fact::Decision(Decision::Backend(decision)));
    }
    Ok(Fact::Input(Input {
        turn: turn.to_owned(),
        kind: InputKind::Harness,
        value: raw(&decision)?,
        metadata: raw(&())?,
        hand: None,
        first: None,
        session_id: None,
        item_id: None,
    }))
}

fn index(at: usize) -> Result<u32> {
    u32::try_from(at).map_err(|_| policy("antigravity contents outgrow u32 entries"))
}

fn prompted(text: &str, added: &[Content]) -> Option<AntigravityDecision> {
    if crate::sim::mutated(crate::sim::Mutation::FactsPromptTwice) {
        return None;
    }
    added.iter().enumerate().find_map(|(at, content)| {
        let [part] = content.parts.as_slice() else {
            return None;
        };
        let rendered = part.text.as_deref().filter(|_| content.role == "user")?;
        if *part != Part::text(rendered.to_owned()) {
            return None;
        }
        let (time, settings) = crate::prompts::request_parts(text, rendered)?;
        Some(AntigravityDecision::Prompted {
            before: added[..at].to_vec(),
            time,
            settings,
            after: added[at + 1..].to_vec(),
        })
    })
}

fn body(part: &Part) -> Option<&str> {
    part.function_response
        .as_ref()?
        .response
        .as_object()?
        .values()
        .next()?
        .as_str()
}

fn appended(held: &Content, sent: &Content, after: &[Content]) -> Option<AntigravityDecision> {
    if crate::sim::mutated(crate::sim::Mutation::FactsRoundSpliced)
        || held.role != sent.role
        || held.parts.len() != sent.parts.len()
    {
        return None;
    }
    let (last, earlier) = held.parts.split_last()?;
    let (now, before) = sent.parts.split_last()?;
    if earlier != before {
        return None;
    }
    let suffix = body(now)?.strip_prefix(body(last)?)?;
    let mut extended = last.clone();
    crate::turn::append(
        &mut extended,
        &nanocode_backend_antigravity_tools::system_message(
            nanocode_backend_antigravity_tools::REMINDER,
        ),
    );
    let reminder = body(&extended)?.strip_prefix(body(last)?)?;
    let (text, reminder) = match suffix.strip_suffix(reminder) {
        Some(text) => (text, true),
        None => (suffix, false),
    };
    let mut rebuilt = held.clone();
    let same = crate::fold::appended_to(&mut rebuilt, text, reminder) && rebuilt == *sent;
    same.then(|| AntigravityDecision::Appended {
        text: text.to_owned(),
        reminder,
        after: after.to_vec(),
    })
}

pub(crate) fn decision(
    (contents, prompt): (&[Content], Option<&str>),
    sent: &[Content],
    ready: bool,
) -> Result<Option<AntigravityDecision>> {
    let from = contents
        .iter()
        .zip(sent)
        .take_while(|(left, right)| left == right)
        .count();
    if ready
        && from + 1 == contents.len()
        && let (Some(held), Some(now)) = (contents.get(from), sent.get(from))
        && let Some(decision) = appended(held, now, &sent[from + 1..])
    {
        return Ok(Some(decision));
    }
    if from == contents.len() && ready {
        let added = &sent[from..];
        if added.is_empty() {
            return Ok(None);
        }
        return Ok(Some(
            prompt
                .and_then(|text| prompted(text, added))
                .unwrap_or_else(|| AntigravityDecision::Contents(added.to_vec())),
        ));
    }
    let kept = contents[from..]
        .iter()
        .rev()
        .zip(sent[from..].iter().rev())
        .take_while(|(left, right)| left == right)
        .count();
    Ok(Some(AntigravityDecision::Splice {
        from: index(from)?,
        to: index(contents.len() - kept)?,
        contents: sent[from..sent.len() - kept].to_vec(),
    }))
}

pub(crate) fn call_ids(turn: &str, call_index: u64, parts: &[Part]) -> Vec<String> {
    parts
        .iter()
        .filter_map(|part| part.function_call.as_ref())
        .enumerate()
        .map(|(position, call)| {
            call.id
                .clone()
                .unwrap_or_else(|| format!("{turn}-{call_index}-{position}"))
        })
        .collect()
}

pub(crate) async fn import_base(
    facts: &AntigravityFacts,
    state: &str,
    payload: &Value,
) -> Result<()> {
    if facts.seq().await? != 0 {
        return Ok(());
    }
    let base = Fact::Base(Base {
        state: state.to_owned(),
        revision: 0,
        checkpoint: raw(payload)?,
    });
    facts.commit(base).await.map(drop)
}

pub(crate) struct SettledResult {
    pub(crate) key: &'static str,
    pub(crate) body: String,
    pub(crate) parts: Vec<Part>,
    pub(crate) raw: bool,
}

pub(crate) fn answer(part: &Part) -> Option<(&'static str, String)> {
    let response = part.function_response.as_ref()?;
    let (key, body) = response.response.as_object()?.iter().next()?;
    let body = body
        .as_str()
        .map_or_else(|| body.to_string(), str::to_owned);
    Some((if key == "error" { "error" } else { "output" }, body))
}

fn tool_output(key: &str, text: &str, parts: &[Part]) -> ToolOutput {
    if parts.is_empty() {
        return match key {
            "error" => ToolOutput::error(text),
            _ => ToolOutput::text(text),
        };
    }
    let mut items = Vec::with_capacity(parts.len() + 1);
    if !text.is_empty() {
        items.push(ToolOutputContent::InputText {
            text: text.to_owned(),
        });
    }
    for part in parts {
        if let Some(inline) = &part.inline_data {
            let url = if nanocode_durability::BlobUrl::is_blob_url(&inline.data) {
                inline.data.clone()
            } else {
                format!("data:{};base64,{}", inline.mime_type, inline.data)
            };
            if inline.mime_type.starts_with("image/") {
                items.push(ToolOutputContent::InputImage {
                    image_url: url,
                    detail: ImageDetail::Auto,
                });
            } else {
                items.push(ToolOutputContent::InputFile { file_data: url });
            }
        }
    }
    let mut output = match key {
        "error" => ToolOutput::error(""),
        _ => ToolOutput::text(""),
    };
    output.output = ToolOutputBody::Content(items);
    output
}

impl Inner {
    pub(crate) async fn recorded(&self, turn: &str, call: u32) -> Result<bool> {
        let Some(facts) = &self.config.facts else {
            return Ok(false);
        };
        let turn = turn.to_owned();
        facts.read(move |fold| fold.answered(&turn, call)).await
    }

    pub(crate) async fn sync_facts(&self, turn: &str, contents: &Arc<Vec<Content>>) -> Result<()> {
        let Some(facts) = &self.config.facts else {
            return Ok(());
        };
        if crate::sim::mutated(crate::sim::Mutation::FactSyncSkipped) {
            return Ok(());
        }
        self.sync_template(facts, turn).await?;
        if facts.keeps_only_facts() {
            self.sync_settings(facts, turn).await?;
        }
        let sent = Arc::clone(contents);
        let stale = Arc::clone(contents);
        let changed = facts
            .read(move |fold| {
                decision((fold.contents(), None), &stale, fold.ready()).map(|now| now.is_some())
            })
            .await??;
        if !changed {
            return Ok(());
        }
        let only = facts.keeps_only_facts();
        let turn = turn.to_owned();
        facts
            .commit_with(Arc::new(move |fold| {
                let prompt = fold.prompted(&turn).filter(|_| only);
                decision((fold.contents(), prompt), &sent, fold.ready())
                    .and_then(|now| now.map(|now| decided_by(only, &turn, now)).transpose())
                    .map_err(|error| FoldError::Encode(error.to_string()))
            }))
            .await
            .map(drop)
    }

    pub(crate) async fn fact_summary(
        &self,
        turn: &str,
        (text, counters): (String, Counters),
        requests: Vec<String>,
        within: bool,
    ) -> Result<()> {
        let Some(facts) = &self.config.facts else {
            return Ok(());
        };
        self.sync_template(facts, turn).await?;
        self.sync_settings(facts, turn).await?;
        let open = turn.to_owned();
        let (call, placed_steers) = facts
            .read(move |fold| {
                (
                    within.then(|| fold.answered_call(&open)).flatten(),
                    fold.placed_steers(),
                )
            })
            .await?;
        let settings = (self.config.model.clone(), self.thinking());
        let compaction = Compaction::new(
            requests,
            settings,
            (within.then(|| turn.to_owned()), call),
            placed_steers,
        );
        let decision = AntigravityDecision::Compacting(compaction);
        facts.commit(decided(facts, turn, decision)?).await?;
        let summary = Summary {
            text,
            counters: Some(counters),
        };
        let fact = Fact::ModelOut(ModelOut {
            turn: turn.to_owned(),
            response: raw(&summary)?,
            content: None,
            duration_ns: None,
            attempt: None,
            time_to_first_event_ns: None,
            time_to_first_output_ns: None,
            replayed: false,
        });
        facts.commit(fact).await.map(drop)
    }

    async fn sync_template(&self, facts: &AntigravityFacts, turn: &str) -> Result<()> {
        let pinned = facts.read(|fold| fold.template().is_some()).await?;
        if pinned {
            return Ok(());
        }
        let decision = AntigravityDecision::Template(self.config.pinned_template.clone());
        facts
            .commit(decided(facts, turn, decision)?)
            .await
            .map(drop)
    }

    async fn sync_settings(&self, facts: &AntigravityFacts, turn: &str) -> Result<()> {
        let model = self.config.model.clone();
        let thinking = self.thinking();
        let held = model.clone();
        let changed = facts
            .read(move |fold| fold.settings() != Some(&(held, thinking)))
            .await?;
        if !changed {
            return Ok(());
        }
        let decision = AntigravityDecision::Settings { model, thinking };
        facts
            .commit(decided(facts, turn, decision)?)
            .await
            .map(drop)
    }

    pub(crate) async fn sync_inherited(
        &self,
        turn: &str,
        state: &crate::driver::State,
    ) -> Result<()> {
        if !self.facts_only() || crate::sim::mutated(crate::sim::Mutation::FactsForkRequestsDropped)
        {
            return Ok(());
        }
        let inherited = crate::fold::inherited(&state.requests, &state.contents);
        let keep = self.profile.get().max_user_requests;
        let kept = &inherited[inherited.len().saturating_sub(keep)..];
        let Some(facts) = self.config.facts.as_ref().filter(|_| !kept.is_empty()) else {
            return Ok(());
        };
        if !facts.read(crate::fold::AntigravityFold::inherits).await? {
            return Ok(());
        }
        self.fact_requests(turn, kept).await
    }

    pub(crate) async fn fact_requests(&self, turn: &str, requests: &[String]) -> Result<()> {
        let Some(facts) = self
            .config
            .facts
            .as_ref()
            .filter(|facts| facts.keeps_only_facts())
        else {
            return Ok(());
        };
        let decision = AntigravityDecision::Requests(requests.to_vec());
        facts
            .commit(decided(facts, turn, decision)?)
            .await
            .map(drop)
    }

    pub(crate) async fn fact_steer(
        &self,
        turn: &str,
        message_id: &str,
        prompt: &nanocode_agent_core::input::Prompt,
    ) -> Result<()> {
        let Some(facts) = self
            .config
            .facts
            .as_ref()
            .filter(|facts| facts.keeps_only_facts())
        else {
            return Ok(());
        };
        if crate::sim::mutated(crate::sim::Mutation::FactsSteerUnwritten)
            || crate::steers::held(facts, message_id).await?.is_some()
        {
            return Ok(());
        }
        let fact = Fact::Input(Input {
            turn: turn.to_owned(),
            kind: InputKind::Steer {
                message_id: Some(message_id.to_owned()),
            },
            value: raw(prompt)?,
            metadata: raw(&Value::Null)?,
            hand: None,
            first: None,
            session_id: None,
            item_id: None,
        });
        facts.commit(fact).await.map(drop)
    }

    pub(crate) async fn fact_model(
        &self,
        turn: &str,
        call: u32,
        parts: &[Part],
        ids: &[String],
        (counters, output_tokens): (Counters, u64),
        model_duration_ns: Option<u64>,
        model_time_to_first_event_ns: Option<u64>,
        model_time_to_first_output_ns: Option<u64>,
    ) -> Result<()> {
        let Some(facts) = &self.config.facts else {
            return Ok(());
        };
        let reply = match facts.keeps_only_facts() {
            true => json!({
                "call": call,
                "parts": parts,
                "ids": ids,
                "counters": counters,
                "output_tokens": output_tokens,
            }),
            false => json!({"call": call, "parts": parts, "ids": ids}),
        };
        let fact = Fact::ModelOut(ModelOut {
            turn: turn.to_owned(),
            response: raw(&reply)?,
            content: None,
            duration_ns: model_duration_ns,
            attempt: Some("1".to_owned()),
            time_to_first_event_ns: model_time_to_first_event_ns,
            time_to_first_output_ns: model_time_to_first_output_ns,
            replayed: false,
        });
        facts.commit(fact).await.map(drop)
    }

    pub(crate) async fn undispatched(&self, call_id: &str, replayed: bool) -> Result<bool> {
        let Some(facts) = &self.config.facts else {
            return Ok(false);
        };
        let intended = self.intended(call_id).await?;
        let redispatches = facts.keeps_only_facts()
            && crate::sim::mutated(crate::sim::Mutation::FactsRedispatches);
        Ok(match intended {
            Some(false) => true,
            Some(true) => (facts.proves_undispatched() && !replayed) || redispatches,
            None => false,
        })
    }

    pub(crate) async fn intended(&self, call_id: &str) -> Result<Option<bool>> {
        let Some(facts) = &self.config.facts else {
            return Ok(None);
        };
        let id = call_id.to_owned();
        facts
            .read(move |fold| fold.open_call(&id).map(|call| call.intended))
            .await
    }

    pub(crate) async fn fact_intent(&self, turn: &str, call_id: &str, tool: &str) -> Result<()> {
        let cell = self.config.nano.is_cell(tool);
        let Some(facts) = &self.config.facts else {
            return Ok(());
        };
        let id = call_id.to_owned();
        let open = facts
            .read(move |fold| fold.open_call(&id).map(|call| (call.block, call.intended)))
            .await?;
        let block = match open {
            Some((block, false)) => block,
            Some((_, true)) if facts.proves_undispatched() => return Ok(()),
            Some((_, true)) | None => {
                return Err(policy(
                    "the antigravity fact log holds no open call for a tool about to run",
                ));
            }
        };
        let fact = Fact::Intent(Intent {
            turn: Some(turn.to_owned()),
            call_id: call_id.to_owned(),
            tool: tool.to_owned(),
            target: IntentTarget::ToolUse(block),
            cell,
        });
        facts.commit(fact).await.map(drop)
    }

    pub(crate) async fn fact_result(
        &self,
        call_id: &str,
        (key, body): (&str, &str),
        parts: &[Part],
        wrapped: Option<&(String, crate::fold::Wrap)>,
        tool_name: Option<&str>,
        tool_duration_ns: Option<u64>,
    ) -> Result<()> {
        let Some(facts) = &self.config.facts else {
            return Ok(());
        };
        let id = call_id.to_owned();
        let only = facts.keeps_only_facts();
        let open = facts
            .read(move |fold| {
                fold.open_call(&id)
                    .is_some_and(|call| (only || call.intended) && !call.answered)
            })
            .await?;
        if !open {
            return Ok(());
        }
        let wrapped = wrapped
            .filter(|_| only && !crate::sim::mutated(crate::sim::Mutation::FactsResultFormatted));
        let text = wrapped.map_or(body, |(raw, _)| raw.as_str());
        let output = tool_output(key, text, parts);
        let mut wire = output.into_wire().map_err(policy)?;
        wire.metadata = match wrapped {
            Some((_, wrap)) => Some(wrap.metadata().map_err(policy)?),
            None if only => {
                Some(RawValue::from_string(crate::fold::FORMATTED.to_owned()).map_err(policy)?)
            }
            None => None,
        };
        let status_str = match key {
            "error" => "failed",
            _ => "completed",
        };
        let fact = Fact::EffectResult(EffectResult {
            call_id: call_id.to_owned(),
            output: raw(&wire)?,
            duration_ns: tool_duration_ns,
            status: Some(status_str.to_owned()),
            tool: tool_name.map(str::to_owned),
            structured_result: None,
        });
        facts.commit(fact).await.map(drop)
    }

    pub(crate) async fn settled_result(&self, call_id: &str) -> Result<Option<SettledResult>> {
        let Some(facts) = &self.config.facts else {
            return Ok(None);
        };
        let id = call_id.to_owned();
        facts
            .read(move |fold| {
                let raw = fold.raw(&id);
                let settled = fold.settled(&id)?;
                let (key, body) = answer(settled)?;
                let parts = settled
                    .function_response
                    .as_ref()
                    .map(|response| response.parts.clone())
                    .unwrap_or_default();
                Some(SettledResult {
                    key,
                    body,
                    parts,
                    raw,
                })
            })
            .await
    }

    pub(crate) async fn abandon_calls(&self, ids: &[String], answer: &str) -> Result<()> {
        let Some(facts) = &self.config.facts else {
            return Ok(());
        };
        for id in ids {
            let call = id.clone();
            let open = facts
                .read(move |fold| {
                    fold.open_call(&call)
                        .is_some_and(|call| call.intended && !call.answered)
                })
                .await?;
            if !open {
                continue;
            }
            let abandoned = self.config.nano.abandon(id).await.map_err(policy)?;
            if abandoned.is_some() {
                facts.refresh().await?;
            }
            self.fact_result(id, ("error", answer), &[], None, None, None)
                .await?;
        }
        Ok(())
    }
}

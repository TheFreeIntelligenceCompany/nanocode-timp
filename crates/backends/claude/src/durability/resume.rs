use std::sync::Arc;

use nanocode_agent_core::input::Prompt;
use nanocode_durability_core::{DurableFold, Fact, FoldError, Input, InputKind, OwnedFact};
use nanocode_gatelog::{GateStore, Session};
use nanocode_gates::{GateSession, Policy, Resumable, Tools, Workspace, prompt_id};
use nanocode_http::types::header::{CONTENT_TYPE, HeaderMap, HeaderValue};
use serde::Deserialize;
use serde_json::value::{RawValue, to_raw_value};

use super::{ClaudeDecision, ClaudeExtract, ClaudeFold};
use crate::{ANTHROPIC_VERSION, PreparedWire, messages_headers};

pub enum Resumed {
    Declined(&'static str),
    Rendered { body: String, headers: HeaderMap },
}

#[derive(Deserialize)]
struct Named {
    name: String,
}

#[derive(Deserialize)]
struct Templated {
    tools: Vec<Named>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum TemplateDecision {
    Rendering { request: Templated },
    Template { request: Templated },
}

fn raw(value: &impl serde::Serialize) -> Result<Box<RawValue>, FoldError> {
    to_raw_value(value).map_err(|error| FoldError::Encode(error.to_string()))
}

fn decoded(
    seq: u64,
    fact: &OwnedFact<Box<RawValue>>,
) -> Result<OwnedFact<ClaudeDecision>, FoldError> {
    fact.try_map(
        |json| Ok(json.clone()),
        |decision| {
            serde_json::from_str(decision.get()).map_err(|error| FoldError::Decode {
                seq,
                reason: format!("Claude decision does not decode: {error}"),
            })
        },
    )
}

pub fn pending_wire(
    facts: Vec<OwnedFact<Box<RawValue>>>,
) -> Result<Option<PreparedWire>, FoldError> {
    let mut fold = ClaudeFold::default();
    let mut seq = 0;
    for fact in &facts {
        seq += 1;
        fold.apply(seq, decoded(seq, fact)?.seen())?;
    }
    if !fold.suspended() {
        return Ok(None);
    }
    if crate::sim::mutated(crate::sim::Mutation::PendingWireDrops) {
        fold.forget_last_message();
    }
    fold.resumed_wire()
}

pub fn resumed_wire(
    facts: Vec<OwnedFact<Box<RawValue>>>,
    turn: &str,
    prompt: &Prompt,
) -> Result<Option<PreparedWire>, FoldError> {
    let mut fold = ClaudeFold::default();
    let mut seq = 0;
    for fact in &facts {
        seq += 1;
        fold.apply(seq, decoded(seq, fact)?.seen())?;
    }
    let input: OwnedFact<ClaudeDecision> = Fact::Input(Input {
        turn: turn.to_owned(),
        kind: InputKind::Prompt,
        value: raw(prompt)?,
        metadata: raw(&serde_json::Value::Null)?,
        hand: None,
        first: None,
        session_id: None,
        item_id: None,
    });
    seq += 1;
    fold.apply(seq, input.seen())?;
    let messages =
        crate::prompt::messages(prompt).map_err(|error| FoldError::Encode(error.to_string()))?;
    for mut message in messages {
        let decision = match fold.admits(&message) {
            Some((input, within)) => {
                let input = u32::try_from(input)
                    .map_err(|_| FoldError::Encode("queued inputs outgrow u32".to_owned()))?;
                let after = message.content.split_off(within.end);
                message.content.truncate(within.start);
                match (message.content.is_empty(), after.is_empty()) {
                    (true, true) => ClaudeDecision::Admitted { input },
                    _ => ClaudeDecision::Admit {
                        input,
                        before: message.content,
                        after,
                    },
                }
            }
            None => ClaudeDecision::Message(message),
        };
        if crate::sim::mutated(crate::sim::Mutation::ResumeUnadmitted) {
            continue;
        }
        seq += 1;
        let decision: OwnedFact<ClaudeDecision> =
            Fact::Decision(nanocode_durability_core::Decision::Backend(decision));
        fold.apply(seq, decision.seen())?;
    }
    if fold.resumes_total_tokens_reminder() {
        seq += 1;
        let reminder = crate::Message::text(
            crate::Role::System,
            format!(
                "<total_tokens>{} tokens left</total_tokens>",
                crate::environment::TOKEN_BUDGET
            ),
        );
        let decision: OwnedFact<ClaudeDecision> =
            Fact::Decision(nanocode_durability_core::Decision::Backend(
                ClaudeDecision::Message(reminder),
            ));
        fold.apply(seq, decision.seen())?;
    }
    fold.resumed_wire()
}

fn template_tools(body: &[u8]) -> Result<Vec<String>, String> {
    let tools = match serde_json::from_slice::<TemplateDecision>(body)
        .map_err(|error| format!("the live template does not decode: {error}"))?
    {
        TemplateDecision::Rendering { request } | TemplateDecision::Template { request } => {
            request.tools
        }
    };
    Ok(tools.into_iter().map(|tool| tool.name).collect())
}

pub async fn resumed(
    store: Arc<dyn GateStore>,
    session: Session,
    policy: Policy,
    workspace: Option<Arc<dyn Workspace>>,
    tools: &dyn Tools,
    names: Vec<String>,
    turn: &str,
    prompt: &Prompt,
) -> Result<Resumed, String> {
    let gates = GateSession::read(Arc::clone(&store), session, policy)
        .await
        .map_err(|error| format!("{error:?}"))?
        .with_workspace(workspace);
    rendered(store, gates, tools, names, turn, prompt)
        .await
        .map(|(resumed, _)| resumed)
}

pub async fn recovered(
    store: Arc<dyn GateStore>,
    session: Session,
    policy: Policy,
    workspace: Option<Arc<dyn Workspace>>,
    tools: &dyn Tools,
    names: Vec<String>,
    turn: &str,
    prompt: &Prompt,
) -> Result<(Resumed, Option<Resumable>), String> {
    let gates = GateSession::read(store, session, policy)
        .await
        .map_err(|error| format!("{error:?}"))?
        .with_workspace(workspace);
    recovered_session(gates, tools, names, turn, prompt).await
}

pub async fn recovered_session(
    mut gates: GateSession,
    tools: &dyn Tools,
    names: Vec<String>,
    turn: &str,
    prompt: &Prompt,
) -> Result<(Resumed, Option<Resumable>), String> {
    gates
        .prefetch()
        .await
        .map_err(|error| format!("{error:?}"))?;
    let store = Arc::clone(gates.store());
    let (resumed, gates) = rendered(store, gates, tools, names, turn, prompt).await?;
    let resumable = match resumed {
        Resumed::Rendered { .. } => Some(gates.into_resumable()),
        Resumed::Declined(_) => None,
    };
    Ok((resumed, resumable))
}

async fn rendered(
    store: Arc<dyn GateStore>,
    mut gates: GateSession,
    tools: &dyn Tools,
    mut names: Vec<String>,
    turn: &str,
    prompt: &Prompt,
) -> Result<(Resumed, GateSession), String> {
    let session_id = gates.session().id().to_owned();
    let live = gates.live().map_err(|error| format!("{error:?}"))?;
    let pending = live.seen(&prompt_id(turn));
    let Some(digest) = live.template() else {
        return Ok((
            Resumed::Declined("the live context holds no template"),
            gates,
        ));
    };
    let body = match gates.prefetched_template(&digest) {
        Some(body) => body.to_vec(),
        None => store
            .template(&digest)
            .await
            .map_err(|error| error.to_string())?
            .ok_or("the live template is missing")?,
    };
    for name in template_tools(&body)? {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    let extract = ClaudeExtract::new(names);
    gates
        .tool_table(&extract)
        .map_err(|error| format!("{error:?}"))?;
    let Some(facts) = gates
        .read_facts(&extract, tools)
        .await
        .map_err(|error| format!("{error:?}"))?
    else {
        return Ok((
            Resumed::Declined("the live context holds open effects"),
            gates,
        ));
    };
    let wire = match pending {
        true => pending_wire(facts).map_err(|error| error.to_string())?,
        false => resumed_wire(facts, turn, prompt).map_err(|error| error.to_string())?,
    };
    let Some(wire) = wire else {
        let reason = match pending {
            true => "the turn is not suspended at a model request",
            false => "the session is inside a turn",
        };
        return Ok((Resumed::Declined(reason), gates));
    };
    let mut headers = messages_headers(HeaderMap::new(), &wire, None, &session_id, false)
        .map_err(|error| error.to_string())?;
    headers
        .entry("anthropic-version")
        .or_insert(HeaderValue::from_static(ANTHROPIC_VERSION));
    headers.append(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    let rendered = Resumed::Rendered {
        body: wire.body().to_owned(),
        headers,
    };
    Ok((rendered, gates))
}

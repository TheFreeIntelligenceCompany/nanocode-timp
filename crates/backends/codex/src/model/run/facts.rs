use super::*;
use crate::durability::{CodexDecision, CodexFacts, CodexFold, Settings};
use nanocode_durability::facts::{
    Decision, EffectResult, Fact, FoldError, Input, InputKind, Intent, IntentTarget, ModelOut,
    OwnedFact,
};
use nanocode_tool_host::contract::ToolOutputWire;

fn raw(value: &impl Serialize) -> Result<Box<RawValue>> {
    serde_json::value::to_raw_value(value).map_err(|error| {
        NanocodeError::InvalidExecutionPolicy(format!("a Codex fact does not encode: {error}"))
    })
}

fn decided(
    facts: &CodexFacts,
    turn: &str,
    decision: CodexDecision,
) -> Result<OwnedFact<CodexDecision>> {
    decided_by(facts.keeps_only_facts(), turn, decision)
}

pub(crate) fn decided_by(
    only: bool,
    turn: &str,
    decision: CodexDecision,
) -> Result<OwnedFact<CodexDecision>> {
    Ok(match decision {
        CodexDecision::Template { .. } | CodexDecision::Render(_) => {
            Fact::Decision(Decision::Backend(decision))
        }
        decision if only => Fact::Input(Input {
            turn: turn.to_owned(),
            kind: InputKind::Harness,
            value: raw(&decision)?,
            metadata: raw(&())?,
            hand: None,
            first: None,
            session_id: None,
            item_id: None,
        }),
        decision => Fact::Decision(Decision::Backend(decision)),
    })
}

fn same(left: &ResponseItem, right: &ResponseItem) -> bool {
    let encoded = |item: &ResponseItem| {
        serde_json::to_vec(item).expect("a Codex response item encodes as JSON")
    };
    encoded(left) == encoded(right)
}

fn same_all(left: &[ResponseItem], right: &[ResponseItem]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(left, right)| same(left, right))
}

fn index(at: usize) -> Result<u32> {
    u32::try_from(at).map_err(|_| {
        NanocodeError::InvalidExecutionPolicy("a Codex history outgrows u32 items".into())
    })
}

fn synced_history(fold: &CodexFold, sent: &[&ResponseItem]) -> Result<Option<CodexDecision>> {
    let history = fold.history();
    let from = history
        .iter()
        .zip(sent)
        .take_while(|(left, right)| same(left, right))
        .count();
    let kept = history[from..]
        .iter()
        .rev()
        .zip(sent[from..].iter().rev())
        .take_while(|(left, right)| same(left, right))
        .count();
    let to = history.len();
    let owned = |items: &[&ResponseItem]| items.iter().map(|item| (*item).clone()).collect();
    if from == to && fold.ready() {
        return Ok((sent.len() > from).then(|| CodexDecision::Items(owned(&sent[from..]))));
    }
    Ok(Some(CodexDecision::Splice {
        from: index(from)?,
        to: index(to - kept)?,
        items: owned(&sent[from..sent.len() - kept]),
    }))
}

struct Synced {
    history: Result<Option<CodexDecision>>,
    template: bool,
    prefix: bool,
    render: (bool, bool),
    context: bool,
    settings: bool,
    reasoning: bool,
    continued: bool,
}

pub(super) struct FactRequest {
    pub(super) template: serde_json::Map<String, Value>,
    pub(super) tool_output_tokens: usize,
    pub(super) prefix: Arc<[ResponseItem]>,
    pub(super) sent: ResponseHistory,
    pub(super) render: Option<(RenderTemplate, u64)>,
    pub(super) context: Option<(String, ResponseItem)>,
    pub(super) settings: Option<Settings>,
    pub(super) reasoning: Option<crate::reasoning::ReasoningState>,
    pub(super) continued: Option<Option<(String, usize)>>,
    pub(super) turn: String,
}

pub(super) async fn sync_facts(facts: &CodexFacts, request: FactRequest) -> Result<()> {
    let FactRequest {
        template,
        tool_output_tokens,
        prefix,
        sent,
        render,
        context,
        settings,
        reasoning,
        continued,
        turn,
    } = request;
    let render = render
        .map(|(template, turn)| raw(&template).map(|encoded| (template, encoded, turn)))
        .transpose()?;
    let (synced, template, prefix, sent, render, context, reasoning, continued) = facts
        .read(move |fold| {
            let items = sent.iter().collect::<Vec<_>>();
            let synced = Synced {
                history: synced_history(fold, &items),
                template: fold.template() != Some((&template, tool_output_tokens)),
                prefix: !same_all(fold.prefix(), &prefix),
                render: render
                    .as_ref()
                    .map_or((false, false), |(_, encoded, turn)| {
                        let held = fold.rendered_template();
                        (
                            held.is_none_or(|(held, _)| {
                                serde_json::to_string(held).ok().as_deref() != Some(encoded.get())
                            }),
                            held.is_none_or(|(_, held)| held != *turn),
                        )
                    }),
                context: context.as_ref().is_some_and(|(workspace, item)| {
                    fold.context()
                        .is_none_or(|(held, context)| held != workspace || !same(context, item))
                }),
                settings: settings.is_some() && fold.settings() != settings,
                reasoning: reasoning.is_some() && fold.reasoning() != reasoning.as_ref(),
                continued: continued.as_ref().is_some_and(|continued| {
                    fold.continued() != continued.as_ref().map(|(id, sent)| (id.as_str(), *sent))
                }),
            };
            drop(items);
            (
                synced, template, prefix, sent, render, context, reasoning, continued,
            )
        })
        .await?;
    if synced.template {
        let decision = CodexDecision::Template {
            request: raw(&template)?,
            tool_output_tokens,
        };
        facts.commit(decided(facts, &turn, decision)?).await?;
    }
    if synced.prefix {
        facts
            .commit(decided(
                facts,
                &turn,
                CodexDecision::Prefix(prefix.to_vec()),
            )?)
            .await?;
    }
    if synced.context
        && let Some((workspace, item)) = context
    {
        facts
            .commit(decided(
                facts,
                &turn,
                CodexDecision::Context { workspace, item },
            )?)
            .await?;
    }
    if synced.settings
        && let Some(settings) = settings
    {
        facts
            .commit(decided(facts, &turn, CodexDecision::Settings(settings))?)
            .await?;
    }
    if synced.reasoning
        && let Some(reasoning) = reasoning
    {
        facts
            .commit(decided(facts, &turn, CodexDecision::Reasoning(reasoning))?)
            .await?;
    }
    let turn_id = turn.clone();
    if let Some((template, _, logical)) = render {
        if synced.render.0 {
            facts
                .commit(decided(
                    facts,
                    &turn,
                    CodexDecision::Render(Box::new(template)),
                )?)
                .await?;
        }
        if synced.render.1 {
            facts
                .commit(decided(
                    facts,
                    &turn_id,
                    CodexDecision::LogicalTurn(logical),
                )?)
                .await?;
        }
    }
    if synced.continued
        && let Some(continued) = continued
    {
        facts
            .commit(decided(facts, &turn, CodexDecision::Continued(continued))?)
            .await?;
    }
    let Some(stale) = synced.history? else {
        return Ok(());
    };
    if crate::sim::mutated(crate::sim::Mutation::HistoryDiffedStale) {
        return facts.commit(decided(facts, &turn, stale)?).await.map(drop);
    }
    drop(stale);
    let only = facts.keeps_only_facts();
    facts
        .commit_with(move |fold| {
            let sent = sent.iter().collect::<Vec<_>>();
            synced_history(fold, &sent)
                .and_then(|decision| {
                    decision
                        .map(|decision| decided_by(only, &turn, decision))
                        .transpose()
                })
                .map_err(|error| FoldError::Encode(error.to_string()))
        })
        .await
        .map(drop)
}

pub(super) async fn fact_compaction(
    steps: Option<&ExecutionSteps>,
    logical_turn: u64,
    settings: Option<Settings>,
    history: &RequestHistory,
    pre_turn: bool,
) -> Result<()> {
    let Some(steps) = steps else {
        return Ok(());
    };
    let Some(facts) = steps.facts().filter(|facts| facts.keeps_only_facts()) else {
        return Ok(());
    };
    let turn = steps.operation_id().to_owned();
    let compacting = facts
        .read({
            let turn = turn.clone();
            move |fold| fold.compaction(logical_turn, &turn, settings, pre_turn)
        })
        .await?;
    facts
        .commit(Fact::Decision(Decision::Backend(
            CodexDecision::Compacting(Box::new(compacting)),
        )))
        .await?;
    let output = history.full().iter().collect::<Vec<_>>();
    let fact = Fact::ModelOut(ModelOut {
        turn,
        response: raw(&serde_json::json!({ "output": output }))?,
        content: None,
        duration_ns: None,
        attempt: None,
        time_to_first_event_ns: None,
        time_to_first_output_ns: None,
        replayed: false,
    });
    facts.commit(fact).await.map(drop)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn fact_model(
    facts: &CodexFacts,
    turn: &str,
    id: &str,
    model: Option<&str>,
    status: Option<&str>,
    output: &[ResponseItem],
    usage: Option<&Usage>,
    replayed: bool,
    duration_ns: Option<u64>,
    attempt: Option<u32>,
    time_to_first_event_ns: Option<u64>,
    time_to_first_output_ns: Option<u64>,
) -> Result<()> {
    if replayed
        && facts
            .read({
                let id = id.to_owned();
                move |fold| fold.previous_response_id() == Some(id.as_str())
            })
            .await?
    {
        return Ok(());
    }
    let mut response = serde_json::Map::new();
    response.insert("id".to_owned(), serde_json::Value::String(id.to_owned()));
    if let Some(model) = model {
        response.insert(
            "model".to_owned(),
            serde_json::Value::String(model.to_owned()),
        );
    }
    if let Some(status) = status.filter(|s| !s.is_empty()) {
        response.insert(
            "status".to_owned(),
            serde_json::Value::String(status.to_owned()),
        );
    }
    response.insert(
        "output".to_owned(),
        serde_json::to_value(output).map_err(|error| {
            NanocodeError::InvalidExecutionPolicy(format!("a Codex fact does not encode: {error}"))
        })?,
    );
    if let Some(usage) = usage {
        response.insert(
            "usage".to_owned(),
            serde_json::to_value(usage).map_err(|error| {
                NanocodeError::InvalidExecutionPolicy(format!(
                    "a Codex fact does not encode: {error}"
                ))
            })?,
        );
    }
    let fact = Fact::ModelOut(ModelOut {
        turn: turn.to_owned(),
        response: raw(&serde_json::Value::Object(response))?,
        content: None,
        duration_ns,
        attempt: attempt.map(|a| format!("{a}")),
        time_to_first_event_ns,
        time_to_first_output_ns,
        replayed,
    });
    facts.commit(fact).await.map(drop)
}

pub(super) async fn fact_intent(
    steps: &ExecutionSteps,
    call_id: &str,
    tool: &str,
    cell: bool,
) -> Result<()> {
    let Some(facts) = steps.facts() else {
        return Ok(());
    };
    let id = call_id.to_owned();
    let reconciled = facts.keeps_only_facts() && facts.reconciles();
    let open = facts
        .read(move |fold| {
            fold.open_call(&id)
                .map(|call| (call.block, call.intended, call.output))
        })
        .await?;
    let block = match open {
        Some((block, false, _)) => Some(block),
        Some((_, true, false)) if reconciled => return Ok(()),
        Some(_) | None => None,
    };
    let Some(block) = block else {
        return Err(NanocodeError::InvalidExecutionPolicy(
            "the Codex fact log holds no open call for a tool about to run".into(),
        ));
    };
    let fact = Fact::Intent(Intent {
        turn: Some(steps.operation_id().to_owned()),
        call_id: call_id.to_owned(),
        tool: tool.to_owned(),
        target: IntentTarget::ToolUse(block),
        cell,
    });
    facts.commit(fact).await.map(drop)
}

pub(super) async fn fact_result(
    steps: &ExecutionSteps,
    completed: &CompletedToolCall,
) -> Result<()> {
    let Some(facts) = steps.facts() else {
        return Ok(());
    };
    let id = completed.call_id.clone();
    let only = facts.keeps_only_facts();
    let (open, tokens) = facts
        .read(move |fold| {
            (
                fold.open_call(&id)
                    .is_some_and(|call| (call.intended || only) && !call.output),
                fold.tool_output_tokens(),
            )
        })
        .await?;
    if !open {
        return Ok(());
    }
    let output = match &completed.output {
        nanocode_code_mode::contract::ToolOutputBody::Text(text)
            if only && !crate::sim::mutated(crate::sim::Mutation::ResultUntruncated) =>
        {
            crate::client::session::truncated_output(
                &crate::client::FunctionOutputBody::Text(text.as_str().into()),
                tokens,
            )
            .and_then(|truncated| match truncated {
                crate::client::FunctionOutputBody::Text(text) => Some(
                    nanocode_code_mode::contract::ToolOutputBody::Text(text.as_ref().into()),
                ),
                crate::client::FunctionOutputBody::Content(_) => None,
            })
            .unwrap_or_else(|| completed.output.clone())
        }
        _ => completed.output.clone(),
    };
    let wire = ToolOutputWire {
        output,
        success: completed.success,
        structured_result: None,
        metadata: completed.metadata.clone(),
        process_trace: None,
    };
    let status_str = if completed.success {
        "completed"
    } else {
        "failed"
    };
    let derived = match (&completed.output, &completed.structured_result) {
        (ToolOutputBody::Text(text), serde_json::Value::String(value)) => text == value,
        (ToolOutputBody::Text(_), _) => false,
        (ToolOutputBody::Content(_), value) => completed.output.structured_result() == *value,
    };
    let structured_raw = match &completed.structured_result {
        serde_json::Value::Null => None,
        _ if derived => None,
        value => Some(std::sync::Arc::from(raw(value)?)),
    };
    let fact = Fact::EffectResult(EffectResult {
        call_id: completed.call_id.clone(),
        output: raw(&wire)?,
        duration_ns: Some(completed.duration_ns),
        status: Some(status_str.to_owned()),
        tool: Some(completed.tool.clone()),
        structured_result: structured_raw,
    });
    facts.commit(fact).await.map(drop)
}

pub(super) async fn fact_rendered(
    steps: &ExecutionSteps,
    call_id: &str,
    items: &[ResponseItem],
) -> Result<()> {
    let Some(facts) = steps.facts() else {
        return Ok(());
    };
    let decision = CodexDecision::Rendered {
        call_id: call_id.to_owned(),
        items: items.to_vec(),
    };
    let fact = decided(facts, steps.operation_id(), decision)?;
    facts.commit(fact).await.map(drop)
}

pub(super) async fn settled_output(
    steps: &ExecutionSteps,
    call_id: &str,
) -> Result<Option<ResponseItem>> {
    let Some(facts) = steps.facts() else {
        return Ok(None);
    };
    facts
        .read({
            let id = call_id.to_owned();
            move |fold| fold.settled_output(&id).cloned()
        })
        .await
}

pub(super) async fn settled_aborts(
    steps: &ExecutionSteps,
    tools: Option<&ToolRuntime>,
    open: Vec<String>,
) -> Result<HashMap<String, ResponseItem>> {
    let Some(facts) = steps.facts() else {
        return Ok(HashMap::new());
    };
    let intended = facts
        .read(move |fold| {
            open.into_iter()
                .filter(|id| {
                    fold.open_call(id)
                        .is_some_and(|call| call.intended && !call.output)
                })
                .collect::<Vec<_>>()
        })
        .await?;
    if intended.is_empty() {
        return Ok(HashMap::new());
    }
    let mut abandoned = Vec::new();
    if let Some(tools) = tools {
        for id in &intended {
            if tools
                .abandon(id)
                .await
                .map_err(NanocodeError::InvalidExecutionPolicy)?
                .is_some()
            {
                abandoned.push(id.clone());
            }
        }
    }
    facts.refresh().await?;
    let settled = facts
        .read(move |fold| {
            intended
                .iter()
                .filter_map(|id| Some((id.clone(), fold.settled_output(id).cloned()?)))
                .collect::<HashMap<_, _>>()
        })
        .await?;
    if abandoned.iter().any(|id| !settled.contains_key(id)) {
        return Err(NanocodeError::InvalidExecutionPolicy(
            "a Codex call the runtime abandoned has no result in its fact log".into(),
        ));
    }
    Ok(settled)
}

pub(super) fn named_outputs(
    call_id: &str,
    tokens: usize,
    items: Vec<ResponseItem>,
) -> Vec<ResponseItem> {
    items
        .into_iter()
        .enumerate()
        .filter_map(|(at, item)| {
            crate::client::session::folded_item(item, tokens, &format!("{call_id}:{at}"))
        })
        .collect()
}

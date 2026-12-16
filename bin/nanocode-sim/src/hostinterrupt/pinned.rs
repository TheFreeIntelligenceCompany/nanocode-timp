use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

use nanocode::{
    ClaudeClient, Nanocode, PromptRequest, Thinking, Tools,
    backend::Prompt,
    claude::{
        durability::{ClaudeExtract, Resumed, recovered},
        transport::SenderTransport,
    },
    session_host::{Submission, Submitted, TurnLog, TurnState},
};
use nanocode_agent::GateLog;
use nanocode_gatelog::{AtRisk, Codec, GateStore, MemoryGates, Reads, Session, ThinkingRetention};
use nanocode_gates::{GateConfig, GateFacts, GateStateStore, Policy, Resumable, SharedGates, Window};
use nanocode_sync::Atom;
use nanocode_turnlog::EffectClass;
use serde_json::json;

use super::{
    BASE_URL, TOOL,
    delivered::{
        EARLIER, LIVES_MAX, Ledger, Lived, Lookup, MAIN, MAIN_ID, Model, NEXT, NEXT_ID, Plan, Wire,
        difference, judged,
    },
};
use crate::{
    executor::{Clock, Ended},
    rng::{FNV_OFFSET, Rng},
    steercarry::epoch,
};

const SESSION: &str = "0190f5a2-7c1e-7000-8000-0000000057a5";
const SEEN_TURNS: u64 = 8;
const HISTORY_MAX: u64 = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Pinning {
    Pinned,
    PinnedAtRisk,
}

pub(super) const PINNINGS: [Pinning; 2] = [Pinning::Pinned, Pinning::PinnedAtRisk];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Host {
    Runtime,
    Direct,
}

pub(super) const HOSTS: [Host; 2] = [Host::Runtime, Host::Direct];

impl Pinning {
    const fn at_risk(self) -> AtRisk {
        match self {
            Self::Pinned => AtRisk { max: None },
            Self::PinnedAtRisk => AtRisk { max: Some(0) },
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Case {
    pinning: Pinning,
    host: Host,
    effect: EffectClass,
    history: u64,
}

impl Case {
    pub(super) fn of(seed: u64, pinning: Pinning, host: Host) -> Self {
        let mut rng = Rng::derive(seed, &format!("host_interrupt pinned {pinning:?}"));
        let effect = if rng.chance(500_000) {
            EffectClass::External
        } else {
            EffectClass::None
        };
        let history = rng.range(0, HISTORY_MAX);
        Self {
            pinning,
            host,
            effect,
            history,
        }
    }

    fn policy(self) -> Policy {
        Policy {
            codec: Codec::Plain,
            at_risk: self.pinning.at_risk(),
            seen: Window::Turns(SEEN_TURNS),
            thinking: ThinkingRetention::Session,
        }
    }
}

struct Effects(EffectClass);

fn names() -> Vec<String> {
    ["exec", "wait", TOOL].map(str::to_owned).to_vec()
}

impl nanocode_gates::Tools for Effects {
    fn effect(&self, _tool: &str) -> EffectClass {
        self.0
    }
}

fn facts(gates: &Arc<MemoryGates>, case: Case) -> Arc<GateFacts> {
    Arc::new(
        GateFacts::new(GateConfig {
            store: Arc::clone(gates) as SharedGates,
            policy: case.policy(),
            extract: Arc::new(ClaudeExtract::new(names())),
            tools: Arc::new(Effects(case.effect)),
            workspace: None,
        })
        .pin_model_boundaries(),
    )
}

fn runtime(model: &Arc<Model>, facts: Arc<GateFacts>, host: Host) -> Result<Nanocode, String> {
    let tools = Tools::builder()
        .without_defaults()
        .tool(nanocode::FunctionTool::new(
            TOOL,
            "Look the value up",
            json!({"type": "object", "properties": {}}),
            Arc::new(Lookup(Arc::clone(model))),
        ))
        .build()
        .map_err(|error| format!("tools: {error}"))?;
    let client = ClaudeClient::messages_api(
        BASE_URL,
        "sk-sim",
        Duration::from_secs(10),
        Duration::from_secs(600),
    )
    .map_err(|error| format!("claude client: {error}"))?
    .with_transport(SenderTransport(Wire(Arc::clone(model))));
    let builder = Nanocode::builder()
        .tools(tools)
        .runner_management(false)
        .thinking(Thinking::Low)
        .workspace(std::env::temp_dir());
    let builder = match host {
        Host::Runtime => builder.gates(facts),
        Host::Direct => builder.durability(GateStateStore::new(facts)),
    };
    builder
        .claude(nanocode::ClaudeHarness::new(client).direct_tools_for(|_| true))
        .build()
        .map_err(|error| format!("runtime build: {error}"))
}

async fn turn(agent: &nanocode::Agent, id: &str, prompt: &str) -> Result<String, String> {
    let turn = agent
        .prompt(PromptRequest::new(prompt).request_id(id))
        .await
        .map_err(|error| format!("{id}: {error}"))?;
    turn.result()
        .await
        .map(|result| result.final_message)
        .map_err(|error| format!("{id} result: {error}"))
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Meters {
    pub(super) gates: u64,
    pub(super) turns: u64,
    pub(super) rounds: u64,
    pub(super) render_reads: u64,
    pub(super) renders: u64,
    pub(super) history: u64,
    pub(super) open_reads: u64,
    pub(super) opens: u64,
    pub(super) life_reads: u64,
    recovered_from: Option<Reads>,
}

fn settled(gates: &MemoryGates, meters: &Atom<Meters>) -> u64 {
    let now = gates.reads();
    meters.update(|meters| {
        let read = meters.recovered_from.take().map_or(0, |from| rows(from, now));
        meters.life_reads += read;
        read
    })
}

fn rows(before: Reads, after: Reads) -> u64 {
    after.gates - before.gates + after.chunks - before.chunks
}

async fn rendered(
    gates: &Arc<MemoryGates>,
    case: Case,
    model: &Model,
    meters: &Atom<Meters>,
) -> Result<Option<Resumable>, String> {
    let held = model.ledger.read(|ledger| {
        ledger
            .delivered
            .first()
            .map(|held| (held.round, held.body.clone()))
    });
    let Some((round, held)) = held else {
        return Err("a new host life found no delivered response waiting".to_owned());
    };
    let read = settled(gates, meters);
    if read > 0 {
        return Err(format!(
            "model_delivery_life_reread: a host life opened from its render read {read} gate and chunk rows before it ended"
        ));
    }
    if round == 0 {
        return Ok(None);
    }
    let before = gates.reads();
    let store = Arc::clone(gates) as Arc<dyn GateStore>;
    let (render, resumable) = recovered(
        store,
        Session::new(SESSION),
        case.policy(),
        None,
        &Effects(case.effect),
        names(),
        MAIN_ID,
        &Prompt::new(MAIN),
    )
    .await
    .map_err(|error| format!("model_delivery_pending_render: the resume render failed: {error}"))?;
    match render {
        Resumed::Rendered { body, .. } if body == held => {
            let after = gates.reads();
            meters.update(|meters| {
                meters.render_reads += rows(before, after);
                meters.renders += 1;
            });
            resumable.map(Some).ok_or_else(|| {
                "model_delivery_open_reread: a rendered turn came with nothing to open it from"
                    .to_owned()
            })
        }
        Resumed::Rendered { body, .. } => Err(format!(
            "model_delivery_pending_render: {}",
            difference(held.as_bytes(), body.as_bytes())
        )),
        Resumed::Declined(reason) => Err(format!(
            "model_delivery_pending_render: the resume render declined the suspended turn: {reason}"
        )),
    }
}

async fn life(
    gates: &Arc<MemoryGates>,
    case: Case,
    model: &Arc<Model>,
    plan: &Plan,
    number: u64,
    answers: &Atom<BTreeMap<String, String>>,
    meters: &Atom<Meters>,
) -> Result<(), String> {
    let resumable = match number {
        0 => None,
        _ => rendered(gates, case, model, meters).await?,
    };
    let facts = facts(gates, case);
    let runtime = runtime(model, Arc::clone(&facts), case.host)?;
    let before = gates.reads();
    let recovered = resumable.is_some();
    let (log, resumable) = match (case.host, resumable) {
        (Host::Direct, Some(resumable)) => (
            Some(
                GateLog::open_recovered(facts.log(SESSION), SESSION, resumable)
                    .await
                    .map_err(|error| format!("open the recovered gate log: {error}"))?,
            ),
            None,
        ),
        (_, resumable) => (None, resumable),
    };
    let (agent, events) = match (number, resumable) {
        (0, _) => {
            runtime
                .spawn()
                .session_id(SESSION)
                .backend::<nanocode::Claude>()
                .model(nanocode::ClaudeModel::Haiku55)
                .build()
                .await
        }
        (_, Some(resumable)) => runtime.open_recovered(SESSION, resumable).await,
        (_, None) => runtime.open_session(SESSION).await,
    }
    .map_err(|error| format!("open: {error}"))?;
    drop(events);
    let log = match (case.host, log) {
        (Host::Direct, None) => Some(
            GateLog::open(facts.log(SESSION), SESSION)
                .await
                .map_err(|error| format!("open the gate log: {error}"))?,
        ),
        (_, log) => log,
    };
    if recovered {
        let read = rows(before, gates.reads());
        meters.update(|meters| {
            meters.open_reads += read;
            meters.opens += 1;
            meters.recovered_from = Some(before);
        });
        if read > 0 {
            return Err(format!(
                "model_delivery_open_reread: opening a turn recovered from its render read {read} gate and chunk rows after {} earlier turns",
                plan.earlier
            ));
        }
    }
    let mut prompts: Vec<(String, &str)> = Vec::new();
    if number == 0 {
        prompts.extend((0..plan.earlier).map(|at| (format!("delivered-earlier-{at}"), EARLIER)));
    }
    prompts.push((MAIN_ID.to_owned(), MAIN));
    prompts.push((NEXT_ID.to_owned(), NEXT));
    for (id, prompt) in prompts {
        if let Some(log) = &log
            && !submitted(log, &id, prompt, recovered).await?
        {
            continue;
        }
        let answer = turn(&agent, &id, prompt).await?;
        answers.update(|answers| {
            answers.insert(id.clone(), answer.clone());
        });
        if let Some(log) = &log {
            log.finish(&id, TurnState::Completed, &serde_json::Map::new())
                .await
                .map_err(|error| format!("finish {id}: {error}"))?;
        }
    }
    Ok(())
}

async fn submitted(log: &GateLog, id: &str, prompt: &str, recovered: bool) -> Result<bool, String> {
    let submission = Submission {
        request_id: id.to_owned(),
        prompt: Prompt::new(prompt),
        hand: None,
        metadata: serde_json::value::to_raw_value(&json!({})).expect("json"),
    };
    let running = match log.submit(&submission).await {
        Ok(Submitted::Accepted { .. }) => false,
        Ok(Submitted::Existing(record)) if record.state == TurnState::Running => true,
        Ok(Submitted::Existing(record)) if !(recovered && id == MAIN_ID) => {
            if record.state.is_terminal() {
                return Ok(false);
            }
            false
        }
        answer => {
            return Err(format!(
                "model_delivery_turn_not_pending: submitting {id} to a gate log opened for a running turn answered {answer:?}"
            ));
        }
    };
    if recovered && id == MAIN_ID && !running {
        return Err(format!(
            "model_delivery_turn_not_pending: {id} was running when the last host life ended, but the recovered gate log accepted it as new"
        ));
    }
    log.start(id)
        .await
        .map_err(|error| format!("start {id}: {error}"))?;
    Ok(true)
}

fn lived(
    seed: u64,
    plan: &Plan,
    case: Case,
    holds: BTreeSet<u64>,
) -> Result<(Lived, Meters), String> {
    let meters = Atom::new(Meters::default());
    let clock = Clock::new();
    crate::host::enter(seed, &clock);
    let gates = Arc::new(MemoryGates::new());
    let model = Arc::new(Model {
        backend: plan.backend,
        rounds: plan.rounds,
        ledger: Atom::new(Ledger {
            holds,
            ..Ledger::default()
        }),
        store: Atom::new(None),
    });
    let answers = Atom::new(BTreeMap::new());
    for number in 0..LIVES_MAX {
        let held = model.ledger.read(|ledger| ledger.held);
        let (ended, result) = epoch(
            seed,
            &clock,
            &format!("host_interrupt pinned {case:?} {plan:?} {number}"),
            life(&gates, case, &model, plan, number, &answers, &meters),
        );
        match (ended, result) {
            (Ended::Finished, Some(Ok(()))) => {
                let read = settled(&gates, &meters);
                if read > 0 {
                    return Err(format!(
                        "host life {number}: model_delivery_life_reread: a host life opened from its render read {read} gate and chunk rows before it ended"
                    ));
                }
                let answers = answers.read(Clone::clone);
                let ids = (0..plan.earlier)
                    .map(|at| format!("delivered-earlier-{at}"))
                    .chain([MAIN_ID.to_owned(), NEXT_ID.to_owned()]);
                let lived = Lived {
                    ledger: model.ledger.read(Clone::clone),
                    answers: ids
                        .map(|id| match answers.get(&id) {
                            Some(answer) => (TurnState::Completed, answer.clone()),
                            None => (TurnState::Failed, String::new()),
                        })
                        .collect(),
                    lives: number + 1,
                };
                let mut measured = meters.read(Clone::clone);
                measured.gates = gates.meter().appends;
                measured.turns = plan.earlier + 2;
                measured.rounds = plan.rounds;
                return Ok((lived, measured));
            }
            (_, Some(Err(error))) => return Err(format!("host life {number}: {error}")),
            (ended, None) if model.ledger.read(|ledger| ledger.held) > held => {
                assert!(
                    ended != Ended::Finished,
                    "a life with a held model call never finishes"
                );
            }
            (ended, _) => {
                return Err(format!(
                    "host life {number} ended {ended:?} with no model call in flight"
                ));
            }
        }
    }
    Err(format!(
        "the turn was still open after {LIVES_MAX} host lives"
    ))
}

pub(super) fn simulate_case(seed: u64, plan: &Plan, case: Case) -> (Vec<String>, u64, u64, Meters) {
    let plan = &Plan {
        earlier: plan.earlier + case.history,
        ..plan.clone()
    };
    let reference = match lived(seed, plan, case, BTreeSet::new()) {
        Ok(reference) => reference,
        Err(error) => {
            return (
                vec![format!("the uninterrupted run: {error}")],
                0,
                FNV_OFFSET,
                Meters::default(),
            );
        }
    };
    let delivered = match lived(seed, plan, case, plan.holds.clone()) {
        Ok(delivered) => delivered,
        Err(error) => {
            return (
                vec![format!("the delivered run: {error}")],
                0,
                FNV_OFFSET,
                reference.1,
            );
        }
    };
    let (wrong, calls, digest) = judged(plan, &reference.0, &delivered.0);
    let meters = Meters {
        render_reads: delivered.1.render_reads,
        renders: delivered.1.renders,
        history: plan.earlier,
        open_reads: delivered.1.open_reads,
        opens: delivered.1.opens,
        life_reads: delivered.1.life_reads,
        ..reference.1
    };
    (wrong, calls, digest, meters)
}

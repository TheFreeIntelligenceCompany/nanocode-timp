use std::{collections::BTreeMap, sync::Arc};

use nanocode_agent_core::backend::ChildJournal;
use nanocode_agent_core::{NanocodeError, Result as AgentResult, SteerReceiptStatus};
use nanocode_durability::{
    DurableSession, EncodedPayload, SharedStore, StepRecovery, agent_error, facts::FactLog,
};
use nanocode_sync::SwapOption;
use serde_json::Value;

use crate::{
    CodexBuilder,
    client::{
        responses::{ResponseHistory, ResponseItem},
        tower::{CodeCall, qualified_tool_name},
    },
    execution::{
        ExecutionAdmission, ExecutionContinuation, ExecutionFuture, ExecutionOutput,
        ExecutionPolicy, ExecutionSteer, ExecutionStepAdmission, IdentifiedExecutionSteer,
    },
    session::{SessionId, SessionSnapshot},
};

use super::{
    CodexFacts, CodexFold, DurableExecution,
    fold::{OpenRound, RoundStep},
    raw, steers,
};

struct Resumed {
    snapshot: SessionSnapshot,
    settings: Option<super::Settings>,
    prompt_cache_retention: Option<crate::client::PromptCacheRetention>,
    prompt_cache_ttl: Option<crate::client::PromptCacheTtl>,
    open: Option<String>,
    logical_turn: (u64, Option<String>),
    round: Option<Round>,
    steers: Vec<(String, String, u32)>,
}

struct Round {
    model: String,
    steps: BTreeMap<String, RoundStep>,
}

fn replayed(round: OpenRound) -> (Vec<ResponseItem>, Option<(String, usize)>, Round) {
    let model = serde_json::json!({
        "response": {
            "id": round.id,
            "status": "completed",
            "end_turn": null,
            "output_items": round.output,
            "usage": null,
            "time_to_first_event_ns": 0,
            "time_to_first_output_ns": null,
        },
        "attempt": 0,
        "connection_generation": 0,
        "server_reasoning_included": false,
        "duration_ns": 0,
    })
    .to_string();
    (
        round.history,
        round.continuation,
        Round {
            model,
            steps: round.steps.into_iter().collect(),
        },
    )
}

fn invalid(reason: &str) -> NanocodeError {
    NanocodeError::InvalidCheckpoint(format!("a facts-only Codex session {reason}"))
}

fn resumed(fold: &CodexFold, state_id: &str) -> AgentResult<Option<Resumed>> {
    let history = fold.resumable_history();
    if history.is_empty() {
        return Ok(None);
    }
    let open = fold.open_turn().map(str::to_owned);
    let (history, continuation, round) = match fold.open_round().filter(|_| {
        open.is_some() && !crate::sim::mutated(crate::sim::Mutation::FactsRoundUnreplayed)
    }) {
        Some(round) => {
            let (history, continuation, round) = replayed(round);
            (history, continuation, Some(round))
        }
        None => (history, fold.continuation(), None),
    };
    let template = fold.template().map(|(template, _)| template);
    let model = template
        .and_then(|template| template.get("model"))
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| invalid("holds history without its request template"))?;
    let rendered = fold.rendered_template();
    let lineage_id = (!crate::sim::mutated(crate::sim::Mutation::FactsSessionIdUnrestored))
        .then(|| {
            rendered
                .map(|(template, _)| template.session_id())
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    template
                        .and_then(|template| template.get("client_metadata"))
                        .and_then(|metadata| metadata.get("session_id"))
                        .and_then(serde_json::Value::as_str)
                        .filter(|value| !value.is_empty())
                })
        })
        .flatten()
        .unwrap_or(state_id);
    let Some((workspace, context)) = fold.context() else {
        if fold.open_round().is_none() && fold.continuation().is_none() {
            return Ok(None);
        }
        return Err(invalid("holds history without its canonical context"));
    };
    let prompt_cache_key = (!crate::sim::mutated(crate::sim::Mutation::FactsCacheKeyUnrestored))
        .then(|| {
            rendered
                .map(|(template, _)| template.prompt_cache_key())
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    template
                        .and_then(|template| template.get("prompt_cache_key"))
                        .and_then(serde_json::Value::as_str)
                        .filter(|value| !value.is_empty())
                })
        })
        .flatten()
        .unwrap_or(state_id);
    let continuation_policy =
        (!crate::sim::mutated(crate::sim::Mutation::ResumedContinuationPolicyUnseeded))
            .then(|| {
                rendered.and_then(|(template, _)| {
                    let raw_model = template.model();
                    let parsed_model = crate::client::Model::known(raw_model)
                        .or_else(|| {
                            raw_model
                                .rsplit_once('/')
                                .and_then(|(_, suffix)| crate::client::Model::known(suffix))
                        })
                        .or_else(|| raw_model.parse::<crate::client::Model>().ok())?;
                    let thinking = template
                        .reasoning_effort()
                        .parse::<crate::client::Thinking>()
                        .ok()?;
                    let service_tier = match template.service_tier() {
                        None => crate::client::pricing::ServiceTier::Standard,
                        Some("priority") => {
                            if let Some(settings) = fold.settings()
                                && matches!(
                                    settings.service_tier,
                                    crate::client::pricing::ServiceTier::Fast
                                        | crate::client::pricing::ServiceTier::Priority
                                )
                            {
                                settings.service_tier
                            } else {
                                crate::client::pricing::ServiceTier::Priority
                            }
                        }
                        Some("ultrafast") => crate::client::pricing::ServiceTier::Ultrafast,
                        Some("fast") => crate::client::pricing::ServiceTier::Fast,
                        _ => crate::client::pricing::ServiceTier::Standard,
                    };
                    Some(crate::model::run::ContinuationPolicy {
                        model: parsed_model,
                        thinking,
                        service_tier,
                        reasoning_effort_updates: template.reasoning_effort_updates(),
                    })
                })
            })
            .flatten();
    let prompt_cache_retention =
        rendered.and_then(|(template, _)| template.prompt_cache_retention());
    let prompt_cache_ttl = rendered.and_then(|(template, _)| template.prompt_cache_ttl());
    let logical_turn = fold
        .logical_turn()
        .map_or((0, None), |(turn, owner)| (turn, owner.map(str::to_owned)));
    let prefix = (!fold.prefix().is_empty()).then(|| Arc::from(fold.prefix().to_vec()));
    Ok(Some(Resumed {
        snapshot: SessionSnapshot::from_facts(
            model.to_owned(),
            lineage_id.to_owned(),
            prompt_cache_key.to_owned(),
            workspace.to_owned(),
            prefix,
            context.clone(),
            ResponseHistory::new(history),
            fold.client_authored().clone(),
            fold.settings(),
            fold.reasoning().cloned().unwrap_or_default(),
        )
        .continuing(
            continuation
                .filter(|_| !crate::sim::mutated(crate::sim::Mutation::ContinuationUnrestored)),
        )
        .with_continuation_policy(continuation_policy),
        settings: fold
            .settings()
            .filter(|_| !crate::sim::mutated(crate::sim::Mutation::SettingsUnrestored)),
        prompt_cache_retention,
        prompt_cache_ttl,
        open,
        logical_turn,
        round,
        steers: fold.pending_steers(),
    }))
}

pub(crate) struct FactsOpened {
    pub(crate) policy: Arc<dyn ExecutionPolicy>,
    pub(crate) snapshot: Option<SessionSnapshot>,
    pub(crate) settings: Option<super::Settings>,
    pub(crate) prompt_cache_retention: Option<crate::client::PromptCacheRetention>,
    pub(crate) prompt_cache_ttl: Option<crate::client::PromptCacheTtl>,
}

async fn opened(
    state: &DurableSession,
    log: Arc<dyn FactLog>,
    explicit_prompt_cache_key: Option<String>,
) -> AgentResult<FactsOpened> {
    let state_id = state.state_id().to_owned();
    let facts = CodexFacts::open(log)?.keeping_only_facts(true);
    let resumed = facts
        .read({
            let state_id = state_id.clone();
            move |fold| resumed(fold, &state_id)
        })
        .await??;
    let (
        snapshot,
        settings,
        prompt_cache_retention,
        prompt_cache_ttl,
        open,
        logical_turn,
        round,
        steers,
    ) = match resumed {
        Some(resumed) => (
            Some(resumed.snapshot),
            resumed.settings,
            resumed.prompt_cache_retention,
            resumed.prompt_cache_ttl,
            resumed.open,
            resumed.logical_turn,
            resumed.round,
            resumed.steers,
        ),
        None => (None, None, None, None, None, (0, None), None, Vec::new()),
    };
    let steps = round.map(|round| {
        facts.replay_model(round.model);
        round.steps
    });
    let scratch = DurableSession::open_scratch(
        nanocode_durability::MemoryStore::owned().map_err(agent_error)?,
        state_id.clone(),
        None,
    )
    .await
    .map_err(agent_error)?;
    let (owner, _) = scratch.acquire_agent().await.map_err(agent_error)?;
    let policy = FactsExecution {
        journal: DurableExecution::ready(owner, scratch, state_id.clone(), None),
        store: state.shared_store(),
        state_id,
        facts,
        open: SwapOption::empty(),
        logical_turn,
        round: SwapOption::from_pointee(steps),
        pending: nanocode_sync::Slot::new(Some(steers)),
        explicit_prompt_cache_key,
    };
    if let Some(open) = open {
        policy.open.store(Some(Arc::new(open)));
    }
    Ok(FactsOpened {
        policy: Arc::new(policy),
        snapshot,
        settings,
        prompt_cache_retention,
        prompt_cache_ttl,
    })
}

pub(crate) async fn open_child(
    store: SharedStore,
    child: String,
    record: Option<nanocode_durability::SessionRecord>,
    explicit_prompt_cache_key: Option<String>,
) -> AgentResult<(FactsOpened, ChildJournal)> {
    let state = DurableSession::open_shared_described(store, child, None, record)
        .await
        .map_err(agent_error)?;
    let log = state
        .facts()
        .ok_or_else(|| invalid("spawned a child on a store that keeps no facts"))?;
    Ok((
        opened(&state, log, explicit_prompt_cache_key).await?,
        state.child_journal(),
    ))
}

pub(super) async fn keep_only_facts<F>(
    mut builder: CodexBuilder<F>,
    state: &DurableSession,
    log: Arc<dyn FactLog>,
) -> AgentResult<CodexBuilder<F>> {
    let state_id = state.state_id().to_owned();
    let explicit_prompt_cache_key = builder.explicit_prompt_cache_key().map(str::to_owned);
    builder = builder
        .child_journal(state.child_journal())
        .inlined_images();
    if builder.explicit_session_id().is_none()
        && let Ok(session_id) = state_id.parse::<SessionId>()
    {
        builder = builder.session_id(session_id);
    }
    builder = builder.default_prompt_cache_key(state_id);
    let opened = opened(state, log, explicit_prompt_cache_key).await?;
    if !builder.prompt_cache_retention_explicit
        && let Some(retention) = opened.prompt_cache_retention
    {
        builder.config.prompt_cache_retention = Some(retention);
    }
    if !builder.prompt_cache_ttl_explicit
        && let Some(ttl) = opened.prompt_cache_ttl
    {
        builder.config.prompt_cache_ttl = Some(ttl);
    }
    if let Some(snapshot) = opened.snapshot {
        builder = builder.resume_native_snapshot(snapshot);
        if let Some(settings) = opened.settings {
            builder = builder.folded_settings(settings);
        }
    }
    Ok(builder.execution_policy(opened.policy))
}

struct FactsExecution {
    state_id: String,
    store: SharedStore,
    facts: CodexFacts,
    open: SwapOption<String>,
    logical_turn: (u64, Option<String>),
    round: SwapOption<BTreeMap<String, RoundStep>>,
    journal: DurableExecution,
    pending: nanocode_sync::Slot<Vec<(String, String, u32)>>,
    explicit_prompt_cache_key: Option<String>,
}

impl FactsExecution {
    fn model_step(&self) -> ExecutionStepAdmission {
        if let Some(model) = self.facts.take_replay() {
            return ExecutionStepAdmission::Replay(model);
        }
        self.round.store(None);
        ExecutionStepAdmission::Execute
    }

    fn tool_step(&self, input_json: &str) -> AgentResult<ExecutionStepAdmission> {
        let Some(round) = self.round.load_full() else {
            return Ok(ExecutionStepAdmission::Execute);
        };
        let call: CodeCall = serde_json::from_str(input_json)
            .map_err(|error| invalid(&format!("began a tool step it cannot read: {error}")))?;
        Ok(match round.get(&call.call_id) {
            Some(RoundStep::Settled { items, success }) => ExecutionStepAdmission::Replay(
                serde_json::json!({
                    "cell": null,
                    "call_id": call.call_id,
                    "tool": qualified_tool_name(&call.name, call.namespace.as_deref()),
                    "success": success,
                    "duration_ns": 0,
                    "work_duration_ns": 0,
                    "metadata": null,
                    "response_items": items,
                })
                .to_string(),
            ),
            Some(RoundStep::Intended)
                if self.facts.reconciles()
                    && !(call.namespace.is_none()
                        && nanocode_gates::cells::replayed(&call.name))
                    && !crate::sim::mutated(crate::sim::Mutation::UndispatchedUnknown) =>
            {
                ExecutionStepAdmission::Execute
            }
            Some(RoundStep::Intended)
                if !crate::sim::mutated(crate::sim::Mutation::FactsRedispatches) =>
            {
                ExecutionStepAdmission::Interrupted
            }
            Some(RoundStep::Intended | RoundStep::Undispatched) | None => {
                ExecutionStepAdmission::Execute
            }
        })
    }

    async fn admitted(&self, operation_id: String, input_json: String) -> AgentResult<()> {
        self.journal
            .owner
            .admit_typed::<_, Value, Value>(operation_id, &raw(input_json)?)
            .await
            .map(drop)
            .map_err(agent_error)
    }

    async fn pend(&self, operation_id: &str) -> AgentResult<()> {
        if !self.resumes(operation_id) {
            return Ok(());
        }
        for (message_id, input, after) in self.pending.take().unwrap_or_default() {
            self.journal
                .accept_identified_steer(operation_id.to_owned(), message_id, after, input)
                .await?;
        }
        Ok(())
    }

    fn resumes(&self, operation_id: &str) -> bool {
        !crate::sim::mutated(crate::sim::Mutation::FactsResumeExecutes)
            && self
                .open
                .load_full()
                .is_some_and(|open| *open == operation_id)
    }
}

fn done<'a>() -> ExecutionFuture<'a, AgentResult<()>> {
    Box::pin(async { Ok(()) })
}

fn unset() -> AgentResult<EncodedPayload> {
    EncodedPayload::encode(&Value::Null).map_err(agent_error)
}

impl ExecutionPolicy for FactsExecution {
    fn durable_state_id(&self) -> Option<String> {
        Some(self.state_id.clone())
    }

    fn facts(&self) -> Option<&CodexFacts> {
        Some(&self.facts)
    }

    fn facts_store(&self) -> Option<SharedStore> {
        (!crate::sim::mutated(crate::sim::Mutation::FactsChildInMemory)).then(|| self.store.clone())
    }

    fn logical_turn(&self) -> Option<(u64, Option<String>)> {
        if crate::sim::mutated(crate::sim::Mutation::FactsTurnUnseeded) {
            return None;
        }
        Some(self.logical_turn.clone())
    }

    fn commit_checkpoint<'a>(
        &'a self,
        _snapshot: SessionSnapshot,
    ) -> ExecutionFuture<'a, AgentResult<()>> {
        done()
    }

    fn commits_initial(&self) -> bool {
        true
    }

    fn commit_initial_checkpoint<'a>(
        &'a self,
        _snapshot: Option<SessionSnapshot>,
        settings: crate::execution::InitialSettings,
    ) -> ExecutionFuture<'a, AgentResult<()>> {
        Box::pin(async move {
            if self.facts.read(|fold| fold.template().is_some()).await? {
                return Ok(());
            }
            let mut template = serde_json::Map::new();
            template.insert("model".into(), Value::from(settings.model.as_str()));
            template.insert(
                "service_tier".into(),
                Value::from(settings.service_tier.as_str()),
            );
            if let Some(prompt_cache_key) = self.explicit_prompt_cache_key.as_deref() {
                template.insert("prompt_cache_key".into(), Value::from(prompt_cache_key));
            }
            let decision = super::CodexDecision::Template {
                request: serde_json::value::to_raw_value(&template).map_err(|error| {
                    invalid(&format!(
                        "holds a request template that does not encode: {error}"
                    ))
                })?,
                tool_output_tokens: crate::model::run::spawned_tool_output_tokens(settings.model),
            };
            let fact = crate::model::run::facts::decided_by(true, &self.state_id, decision)?;
            self.facts.commit(fact).await.map(drop)
        })
    }

    fn admit<'a>(
        &'a self,
        operation_id: String,
        input_json: String,
    ) -> ExecutionFuture<'a, AgentResult<ExecutionAdmission>> {
        Box::pin(async move {
            self.admitted(operation_id.clone(), input_json).await?;
            Ok(if self.resumes(&operation_id) {
                ExecutionAdmission::Resume
            } else {
                ExecutionAdmission::Execute
            })
        })
    }

    fn admit_automatic<'a>(
        &'a self,
        candidate_operation_id: String,
        input_json: String,
    ) -> ExecutionFuture<'a, AgentResult<(String, ExecutionAdmission)>> {
        Box::pin(async move {
            self.admitted(candidate_operation_id.clone(), input_json)
                .await?;
            Ok((candidate_operation_id, ExecutionAdmission::Execute))
        })
    }

    fn release<'a>(&'a self, operation_id: String) -> ExecutionFuture<'a, ()> {
        self.journal.release(operation_id)
    }

    fn cancel<'a>(
        &'a self,
        operation_id: String,
        _snapshot: Option<SessionSnapshot>,
    ) -> ExecutionFuture<'a, AgentResult<()>> {
        Box::pin(async move {
            self.journal
                .owner
                .cancel(operation_id, Some(unset()?))
                .await
                .map_err(agent_error)
        })
    }

    fn begin_attempt<'a>(&'a self, operation_id: String) -> ExecutionFuture<'a, AgentResult<()>> {
        self.journal.begin_attempt(operation_id)
    }

    fn accept_steer<'a>(
        &'a self,
        operation_id: String,
        accepted_after_model_call_index: u32,
        input_json: String,
    ) -> ExecutionFuture<'a, AgentResult<u32>> {
        self.journal
            .accept_steer(operation_id, accepted_after_model_call_index, input_json)
    }

    fn supports_steer_receipts(&self) -> bool {
        !crate::sim::mutated(crate::sim::Mutation::FactsSteerReceiptsUnsupported)
    }

    fn identified_steer_accepted<'a>(
        &'a self,
        message_id: String,
        input_json: String,
    ) -> ExecutionFuture<'a, AgentResult<bool>> {
        self.journal
            .identified_steer_accepted(message_id, input_json)
    }

    fn unfinished_operation<'a>(&'a self, id: String) -> ExecutionFuture<'a, AgentResult<bool>> {
        self.journal.unfinished_operation(id)
    }

    fn steer_receipt<'a>(
        &'a self,
        message_id: String,
        input_json: String,
    ) -> ExecutionFuture<'a, AgentResult<SteerReceiptStatus>> {
        Box::pin(steers::receipt(
            &self.journal.owner,
            &self.facts,
            message_id,
            input_json,
        ))
    }

    fn carry_steers<'a>(
        &'a self,
        operation_id: String,
        steers: Vec<(String, String)>,
    ) -> ExecutionFuture<'a, AgentResult<Vec<Option<(u32, u32)>>>> {
        Box::pin(steers::carry(
            &self.journal.owner,
            &self.facts,
            operation_id,
            steers,
        ))
    }

    fn accept_identified_steer<'a>(
        &'a self,
        operation_id: String,
        message_id: String,
        accepted_after_model_call_index: u32,
        input_json: String,
    ) -> ExecutionFuture<'a, AgentResult<Option<u32>>> {
        Box::pin(async move {
            let accepted = self
                .journal
                .accept_identified_steer(
                    operation_id.clone(),
                    message_id.clone(),
                    accepted_after_model_call_index,
                    input_json.clone(),
                )
                .await?;
            if accepted.is_some() && self.facts.reconciles() {
                steers::write(
                    &self.facts,
                    operation_id,
                    message_id,
                    input_json,
                    accepted_after_model_call_index,
                )
                .await?;
            }
            Ok(accepted)
        })
    }

    fn retained_steers<'a>(
        &'a self,
        operation_id: String,
    ) -> ExecutionFuture<'a, AgentResult<Vec<ExecutionSteer>>> {
        Box::pin(async move {
            self.pend(&operation_id).await?;
            self.journal.retained_steers(operation_id).await
        })
    }

    fn retained_identified_steers<'a>(
        &'a self,
        operation_id: String,
    ) -> ExecutionFuture<'a, AgentResult<Vec<IdentifiedExecutionSteer>>> {
        Box::pin(async move {
            self.pend(&operation_id).await?;
            self.journal.retained_identified_steers(operation_id).await
        })
    }

    fn withdraw_steer<'a>(
        &'a self,
        operation_id: String,
        steer_index: u32,
    ) -> ExecutionFuture<'a, AgentResult<()>> {
        self.journal.withdraw_steer(operation_id, steer_index)
    }

    fn bind_steer<'a>(
        &'a self,
        operation_id: String,
        steer_index: u32,
        model_call_index: u32,
    ) -> ExecutionFuture<'a, AgentResult<()>> {
        Box::pin(steers::bind(
            &self.journal.owner,
            &self.facts,
            operation_id,
            steer_index,
            model_call_index,
        ))
    }

    fn continuation<'a>(
        &'a self,
        operation_id: String,
    ) -> ExecutionFuture<'a, AgentResult<Option<ExecutionContinuation>>> {
        Box::pin(async move {
            if !self.resumes(&operation_id) {
                return Ok(None);
            }
            self.open.store(None);
            Ok(Some(ExecutionContinuation {
                state_json: String::new(),
                history: Vec::new(),
                prefix: Vec::new(),
            }))
        })
    }

    fn advance<'a>(
        &'a self,
        _operation_id: String,
        _continuation: ExecutionContinuation,
    ) -> ExecutionFuture<'a, AgentResult<()>> {
        done()
    }

    fn advance_history<'a>(
        &'a self,
        _operation_id: String,
        _state_json: String,
        _history: ResponseHistory,
        _prefix: Arc<[ResponseItem]>,
        _next_step: Option<(String, String, String)>,
    ) -> ExecutionFuture<'a, AgentResult<Option<ExecutionStepAdmission>>> {
        Box::pin(async { Ok(None) })
    }

    fn begin_step<'a>(
        &'a self,
        operation_id: String,
        step_id: String,
        kind: String,
        input_json: String,
    ) -> ExecutionFuture<'a, AgentResult<ExecutionStepAdmission>> {
        Box::pin(async move {
            match kind.as_str() {
                "model_call" => {
                    let admission = self.model_step();
                    self.journal
                        .owner
                        .admit_step(
                            operation_id.clone(),
                            Vec::new(),
                            step_id.clone(),
                            kind.clone(),
                            unset()?,
                            StepRecovery::Rerun,
                        )
                        .await
                        .map_err(agent_error)?;
                    if matches!(admission, ExecutionStepAdmission::Replay(_)) {
                        self.journal
                            .owner
                            .complete_step(operation_id, step_id, &Value::Null)
                            .await
                            .map_err(agent_error)?;
                    }
                    Ok(admission)
                }
                "tool_call" => self.tool_step(&input_json),
                _ => Ok(ExecutionStepAdmission::Execute),
            }
        })
    }

    fn complete_step<'a>(
        &'a self,
        _operation_id: String,
        _step_id: String,
        _output_json: String,
    ) -> ExecutionFuture<'a, AgentResult<()>> {
        done()
    }

    fn complete_model_step<'a>(
        &'a self,
        operation_id: String,
        step_id: String,
        _output_json: String,
    ) -> ExecutionFuture<'a, AgentResult<()>> {
        Box::pin(async move {
            self.journal
                .owner
                .complete_step(operation_id, step_id, &Value::Null)
                .await
                .map_err(agent_error)
        })
    }

    fn complete<'a>(
        &'a self,
        operation_id: String,
        _snapshot: SessionSnapshot,
        _output: ExecutionOutput,
    ) -> ExecutionFuture<'a, AgentResult<()>> {
        Box::pin(async move {
            self.journal
                .owner
                .complete(operation_id, unset()?, &Value::Null)
                .await
                .map_err(agent_error)
        })
    }

    fn fail_attempt<'a>(
        &'a self,
        operation_id: String,
        error: String,
    ) -> ExecutionFuture<'a, AgentResult<()>> {
        self.journal.fail_attempt(operation_id, error)
    }

    fn fail<'a>(
        &'a self,
        operation_id: String,
        _snapshot: SessionSnapshot,
        error: String,
    ) -> ExecutionFuture<'a, AgentResult<()>> {
        Box::pin(async move {
            self.journal
                .owner
                .fail(operation_id, unset()?, error)
                .await
                .map_err(agent_error)
        })
    }
}

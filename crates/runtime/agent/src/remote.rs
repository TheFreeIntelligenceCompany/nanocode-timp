use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, Ordering},
};

use nanocode_agent_core::{
    Agent, AgentEvents, AgentHandle, AgentSessionContext, Capabilities, ForkRequest, HarnessFamily,
    Lineage, ModelSelection, NanocodeError, Origin, ReasoningMode, Result, SessionCheckpoint,
    SpawnOptions, Thinking, TurnResult,
    backend::{
        AgentFactory, BackendFuture, BackendPrompt, BackendPromptRoute, BackendRuntime,
        BackendTurn, BackendTurnKey, LifecycleBackend,
    },
    events::{AgentEventKind, AgentEventPublisher, EventPayload},
    input::Prompt,
};
use nanocode_subagents::sim::{Mutation, mutated};
use nanocode_sync::{Atom, AtomMap};
use nanocode_tool_contracts::{Tool, ToolContext, ToolDefinition, ToolInput, ToolOutput};
use serde_json::{Value, json};

pub const MAX_REMOTE_DISPATCH_ATTEMPTS: u32 = 12;

const REMOTE_MARKER: &str = "remote_child";

pub type ChildTurn = BackendFuture<Result<TurnResult>>;

pub struct ChildSpec {
    pub host_context: Option<Arc<str>>,
    pub lineage: Lineage,
    pub model: ModelSelection,
    pub reasoning_mode: ReasoningMode,
    pub restored: bool,
    pub session_id: Arc<str>,
    pub thinking: Thinking,
    pub tools: Vec<ToolDefinition>,
}

pub struct ChildToolCall<'a> {
    pub call_id: &'a str,
    pub host_context: Option<&'a str>,
    pub input: ToolInput,
    pub instruction_revision: Option<u64>,
    pub name: &'a str,
    pub output_budget: usize,
    pub turn_id: Option<&'a str>,
}

pub trait ChildHost: Send + Sync + 'static {
    fn cancel(&self, session_id: Arc<str>, request_id: Option<String>)
    -> BackendFuture<Result<()>>;

    fn close(&self, session_id: Arc<str>) -> BackendFuture<Result<()>>;

    fn open(&self, child: ChildSpec) -> BackendFuture<Result<()>>;

    fn pending(&self, session_id: Arc<str>) -> BackendFuture<Result<Option<(String, Value)>>>;

    fn run(
        &self,
        session_id: Arc<str>,
        request_id: String,
        prompt: Prompt,
    ) -> BackendFuture<Result<ChildTurn>>;

    fn steer(
        &self,
        session_id: Arc<str>,
        request_id: String,
        id: Option<String>,
        prompt: Prompt,
    ) -> BackendFuture<Result<()>>;

    fn reruns_resent_turns(&self) -> bool {
        false
    }
}

#[derive(Clone)]
struct Child {
    events: AgentEventPublisher,
    host_context: Option<Arc<str>>,
    lineage: Lineage,
    model: ModelSelection,
    reasoning_mode: ReasoningMode,
    thinking: Thinking,
    tools: Arc<Vec<Arc<dyn Tool>>>,
}

pub struct RemoteChildren {
    children: AtomMap<Arc<str>, Child>,
    host: Arc<dyn ChildHost>,
    registry: Weak<nanocode_subagents::Registry>,
    restored: AtomMap<Arc<str>, ()>,
    spawn_factory: Atom<Option<Arc<dyn AgentFactory>>>,
}

impl RemoteChildren {
    pub(crate) fn new(
        host: Arc<dyn ChildHost>,
        registry: &Arc<nanocode_subagents::Registry>,
    ) -> Arc<Self> {
        let children = Arc::new(Self {
            children: AtomMap::new(),
            host,
            registry: Arc::downgrade(registry),
            restored: AtomMap::new(),
            spawn_factory: Atom::new(None),
        });
        registry.set_remote_reruns(children.host.reruns_resent_turns());
        let remote = Arc::downgrade(&children);
        registry.set_pending_turn_resolver(Arc::new(move |session_id: &str| {
            let remote = remote.upgrade()?;
            remote.restored.remove_if(session_id, |()| true)?;
            let session_id: Arc<str> = session_id.into();
            Some(Box::pin(async move {
                let pending = remote.host.pending(Arc::clone(&session_id)).await;
                if pending.is_err() {
                    remote.restored.insert(session_id, ());
                }
                pending.map_err(std::io::Error::other)
            }))
        }));
        children
    }

    pub(crate) fn factory(self: &Arc<Self>) -> Arc<dyn AgentFactory> {
        Arc::new(ChildFactory(Arc::downgrade(self)))
    }

    pub(crate) fn set_spawn_factory(&self, factory: Arc<dyn AgentFactory>) {
        self.spawn_factory.set(Some(factory));
    }

    #[must_use]
    pub fn is_remote(checkpoint: &SessionCheckpoint) -> bool {
        checkpoint
            .payload()
            .decode::<Value>()
            .is_ok_and(|payload| payload.get(REMOTE_MARKER) == Some(&Value::Bool(true)))
    }

    #[must_use]
    pub fn contains(&self, session_id: &str) -> bool {
        self.children.contains_key(session_id)
    }

    #[must_use]
    pub fn tools(&self, session_id: &str) -> Option<Vec<Arc<dyn Tool>>> {
        self.children
            .get(session_id)
            .map(|child| child.tools.as_ref().clone())
    }

    pub fn publish(
        &self,
        session_id: &str,
        kind: AgentEventKind,
        payload: impl Into<EventPayload>,
    ) -> bool {
        self.children
            .get(session_id)
            .is_some_and(|child| child.events.publish_next(kind, payload.into()).is_ok())
    }

    pub async fn call_tool(&self, session_id: &str, call: ChildToolCall<'_>) -> Result<ToolOutput> {
        let child = self.children.get(session_id).ok_or_else(|| {
            NanocodeError::InvalidRequest(format!("no remote child {session_id}"))
        })?;
        let tool = child
            .tools
            .iter()
            .find(|tool| tool.definition().name() == call.name)
            .cloned()
            .ok_or_else(|| {
                NanocodeError::InvalidRequest(format!(
                    "remote child {session_id} has no tool {}",
                    call.name
                ))
            })?;
        let model = child.model.as_str().to_owned();
        let host_context = call.host_context.or(child.host_context.as_deref());
        let registry = self.registry.upgrade();
        if let Some(registry) = &registry {
            registry
                .facts_remote_call(
                    session_id,
                    call.call_id,
                    call.name,
                    call.input.function_raw().ok(),
                    None,
                    call.instruction_revision,
                )
                .await
                .map_err(|error| NanocodeError::Backend {
                    backend: "remote child",
                    source: Arc::new(error),
                })?;
        }
        let context = ToolContext::new(&model, session_id, call.call_id, &[], call.output_budget)
            .with_root_session_id(Some(child.lineage.root_session_id.as_str()))
            .with_turn_id(call.turn_id)
            .with_instruction_revision(call.instruction_revision)
            .with_host_context(host_context);
        let output = match tool.execute(call.input, context).await {
            Ok(output) => output,
            Err(error) => ToolOutput::error(error.to_string()),
        };
        if let Some(registry) = &registry
            && let nanocode_tool_contracts::ToolOutputBody::Text(text) = &output.output
            && let Err(error) = registry
                .facts_remote_call(
                    session_id,
                    call.call_id,
                    call.name,
                    None,
                    Some(text.clone()),
                    call.instruction_revision,
                )
                .await
        {
            nanocode_trace::warn!(%error, session_id, call_id = call.call_id, "could not record a remote child's delegation result");
        }
        Ok(output)
    }

    fn parent_lineage(&self, parent: &AgentHandle) -> Lineage {
        self.children
            .get(parent.session_id())
            .map_or_else(|| Lineage::root(parent.session_id()), |child| child.lineage)
    }

    async fn agent(self: Arc<Self>, spec: ChildSpec) -> Result<(Agent, AgentEvents)> {
        let session_id = Arc::clone(&spec.session_id);
        let mut handle = AgentHandle::new(
            Arc::clone(&session_id),
            spec.model.clone(),
            Arc::new(ChildFactory(Arc::downgrade(&self))) as Arc<dyn AgentFactory>,
        )
        .with_root_session_id(spec.lineage.root_session_id.as_str())
        .with_origin(spec.lineage.origin);
        if let Some(factory) = Option::clone(&self.spawn_factory.get()) {
            handle = handle.with_spawn_factory(factory);
        }

        let registry = self.registry.upgrade().ok_or(NanocodeError::TurnStopped)?;
        let Ok(SharedTools(tools)) = if spec.model.family() == HarnessFamily::Claude {
            nanocode_subagents::install_claude_tools(SharedTools(Vec::new()), handle, registry)
        } else {
            nanocode_subagents::install_tools(SharedTools(Vec::new()), handle, registry)
        };
        let spec = ChildSpec {
            tools: tools.iter().map(|tool| tool.definition()).collect(),
            ..spec
        };

        let (runtime, events) = BackendRuntime::new(Arc::clone(&session_id));
        let runtime = runtime.with_lineage(spec.lineage.clone());
        let child = Child {
            events: runtime.events(),
            host_context: spec.host_context.clone(),
            lineage: spec.lineage.clone(),
            model: spec.model.clone(),
            reasoning_mode: spec.reasoning_mode,
            thinking: spec.thinking,
            tools: Arc::new(tools),
        };
        self.children.insert(Arc::clone(&session_id), child.clone());
        if spec.restored {
            self.restored.insert(Arc::clone(&session_id), ());
        }
        let restored = spec.restored;
        if let Err(error) = self.host.open(spec).await {
            self.children.remove_if(&session_id, |_| true);
            self.restored.remove_if(&session_id, |()| true);
            return Err(error);
        }
        let conversation = restored && self.host_holds_turns(&session_id).await;

        let backend = RemoteBackend {
            child,
            children: Arc::clone(&self),
            requests: Arc::new(AtomMap::new()),
            session_id,
            stopped: Atom::new(false),
            conversation: Arc::new(AtomicBool::new(conversation)),
        };
        Ok((runtime.bind(backend), events))
    }

    async fn host_holds_turns(&self, session_id: &Arc<str>) -> bool {
        match self.host.pending(Arc::clone(session_id)).await {
            Ok(pending) => pending.is_some(),
            Err(error) => {
                nanocode_trace::warn!(%error, session_id = &**session_id, "could not ask a restored remote child for its turns; assuming it has a conversation");
                true
            }
        }
    }

    pub(crate) async fn spawn(
        self: Arc<Self>,
        parent: AgentHandle,
        options: SpawnOptions,
        host_context: Option<Arc<str>>,
    ) -> Result<(Agent, AgentEvents)> {
        self.open_child(parent, options, host_context, false).await
    }

    pub(crate) async fn respawn(
        self: Arc<Self>,
        parent: AgentHandle,
        options: SpawnOptions,
        host_context: Option<Arc<str>>,
    ) -> Result<(Agent, AgentEvents)> {
        if options.session_id.is_none() {
            return Err(NanocodeError::InvalidRequest(
                "a remote child keeps its session only under the session id it was spawned with"
                    .into(),
            ));
        }
        self.open_child(parent, options, host_context, true).await
    }

    async fn open_child(
        self: Arc<Self>,
        parent: AgentHandle,
        options: SpawnOptions,
        host_context: Option<Arc<str>>,
        restored: bool,
    ) -> Result<(Agent, AgentEvents)> {
        let (model, thinking) = parent.settings().await?;
        let options = options.resolve(model, thinking)?;
        let model = options.selected_harness_model().ok_or_else(|| {
            NanocodeError::InvalidRequest("a remote child requires a resolved model".into())
        })?;
        let thinking = options.selected_thinking().ok_or_else(|| {
            NanocodeError::InvalidRequest("a remote child requires a resolved effort".into())
        })?;
        let reasoning_mode = options.selected_reasoning_mode().unwrap_or_default();
        let session_id: Arc<str> = options
            .session_id
            .clone()
            .unwrap_or_else(|| nanocode_platform::uuid_v7().to_string())
            .into();
        let lineage = Lineage::child_of(
            &self.parent_lineage(&parent),
            parent.session_id(),
            Origin::Subagent,
        );

        self.agent(ChildSpec {
            host_context,
            lineage,
            model,
            reasoning_mode,
            restored,
            session_id,
            thinking,
            tools: Vec::new(),
        })
        .await
    }

    pub(crate) async fn restore(
        self: Arc<Self>,
        checkpoint: SessionCheckpoint,
        host_context: Option<Arc<str>>,
    ) -> Result<(Agent, AgentEvents)> {
        self.agent(ChildSpec {
            host_context,
            lineage: checkpoint.lineage().clone(),
            model: checkpoint.model(),
            reasoning_mode: checkpoint.reasoning_mode(),
            restored: true,
            session_id: checkpoint.session_id().into(),
            thinking: checkpoint.thinking(),
            tools: Vec::new(),
        })
        .await
    }
}

struct SharedTools(Vec<Arc<dyn Tool>>);

impl nanocode_tool_contracts::ToolCollection for SharedTools {
    type Error = std::convert::Infallible;

    fn add_shared_tool(mut self, tool: Arc<dyn Tool>) -> std::result::Result<Self, Self::Error> {
        self.0.push(tool);
        Ok(self)
    }
}

struct ChildFactory(Weak<RemoteChildren>);

impl ChildFactory {
    fn children(&self) -> Result<Arc<RemoteChildren>> {
        self.0.upgrade().ok_or(NanocodeError::TurnStopped)
    }
}

impl AgentFactory for ChildFactory {
    fn spawn(
        &self,
        parent: AgentHandle,
        options: SpawnOptions,
        host_context: Option<Arc<str>>,
    ) -> BackendFuture<Result<(Agent, AgentEvents)>> {
        let children = self.children();
        Box::pin(async move { children?.spawn(parent, options, host_context).await })
    }

    fn respawn(
        &self,
        parent: AgentHandle,
        options: SpawnOptions,
        host_context: Option<Arc<str>>,
    ) -> Option<BackendFuture<Result<(Agent, AgentEvents)>>> {
        let children = self.children();
        Some(Box::pin(async move {
            children?.respawn(parent, options, host_context).await
        }))
    }

    fn settings(&self, parent: AgentHandle) -> BackendFuture<Result<(ModelSelection, Thinking)>> {
        let settings = self
            .children()
            .ok()
            .and_then(|children| children.children.get(parent.session_id()))
            .map(|child| (child.model, child.thinking))
            .ok_or_else(|| {
                NanocodeError::InvalidRequest(format!("no remote child {}", parent.session_id()))
            });
        Box::pin(async move { settings })
    }

    fn reasoning_mode(&self, parent: AgentHandle) -> BackendFuture<Result<ReasoningMode>> {
        let mode = self
            .children()
            .ok()
            .and_then(|children| children.children.get(parent.session_id()))
            .map(|child| child.reasoning_mode)
            .ok_or_else(|| {
                NanocodeError::InvalidRequest(format!("no remote child {}", parent.session_id()))
            });
        Box::pin(async move { mode })
    }

    fn restore(
        &self,
        _parent: AgentHandle,
        checkpoint: SessionCheckpoint,
        host_context: Option<Arc<str>>,
    ) -> BackendFuture<Result<(Agent, AgentEvents)>> {
        let children = self.children();
        Box::pin(async move { children?.restore(checkpoint, host_context).await })
    }
}

/// Tries to cancel each of a closing child's requests, so a close stays well inside
/// its deadline while a cancel's answer is lost.
const SHUTDOWN_CANCEL_ATTEMPTS: u32 = 3;

struct RemoteBackend {
    child: Child,
    children: Arc<RemoteChildren>,
    requests: Arc<AtomMap<u64, String>>,
    session_id: Arc<str>,
    stopped: Atom<bool>,
    conversation: Arc<AtomicBool>,
}

fn unsupported<T: 'static>(capability: &'static str) -> BackendFuture<Result<T>> {
    Box::pin(async move { Err(NanocodeError::UnsupportedCapability { capability }) })
}

impl RemoteBackend {
    fn start(&self, prompt: BackendPrompt) -> BackendFuture<Result<BackendTurn>> {
        let key = prompt.key.0;
        let request_id = prompt
            .request_id
            .clone()
            .unwrap_or_else(|| nanocode_platform::uuid_v7().to_string());
        self.requests.insert(key, request_id.clone());
        let children = Arc::clone(&self.children);
        let input = prompt.prompt;
        let requests = Arc::clone(&self.requests);
        let session_id = Arc::clone(&self.session_id);
        let conversation = Arc::clone(&self.conversation);
        Box::pin(async move {
            if children.host.reruns_resent_turns()
                && let Some(registry) = children.registry.upgrade()
                && let Err(error) = registry
                    .facts_remote_dispatching(&session_id, &request_id)
                    .await
            {
                nanocode_trace::warn!(%error, session_id = &*session_id, request_id, "could not record that a remote child may take its turn");
            }
            let mut attempt = 0_u32;
            let turn: ChildTurn = loop {
                match children
                    .host
                    .run(Arc::clone(&session_id), request_id.clone(), input.clone())
                    .await
                {
                    Ok(turn) => break turn,
                    Err(error @ NanocodeError::Backend { .. })
                        if children.contains(&session_id)
                            && attempt < MAX_REMOTE_DISPATCH_ATTEMPTS =>
                    {
                        attempt = attempt.saturating_add(1);
                        let delay = nanocode_subagents::completion_retry_delay(attempt);
                        nanocode_trace::warn!(%error, session_id = &*session_id, request_id, ?delay, "remote child did not take the turn; retrying the same request");
                        nanocode_platform::sleep(delay).await;
                    }
                    Err(error) => {
                        requests.remove_if(&key, |_| true);
                        return Err(error);
                    }
                }
            };
            conversation.store(true, Ordering::Release);
            if let Some(registry) = children.registry.upgrade()
                && let Err(error) = registry
                    .facts_remote_dispatched(&session_id, &request_id)
                    .await
            {
                nanocode_trace::warn!(%error, session_id = &*session_id, request_id, "could not record that a remote child took its turn");
            }
            Ok(BackendTurn {
                request_id: Some(request_id),
                result: Box::pin(async move {
                    let result = turn.await;
                    requests.remove_if(&key, |_| true);
                    result
                }),
            })
        })
    }

    fn steer_turn(
        &self,
        key: BackendTurnKey,
        id: Option<String>,
        prompt: Prompt,
    ) -> BackendFuture<Result<()>> {
        let Some(request_id) = self.requests.get(&key.0) else {
            return Box::pin(async { Err(NanocodeError::TurnNotSteerable) });
        };
        let children = Arc::clone(&self.children);
        let session_id = Arc::clone(&self.session_id);
        Box::pin(async move {
            let steer = id.clone();
            children
                .host
                .steer(Arc::clone(&session_id), request_id, id, prompt)
                .await?;
            if let Some(steer) = steer
                && let Some(registry) = children.registry.upgrade()
                && let Err(error) = registry.facts_remote_dispatched(&session_id, &steer).await
            {
                nanocode_trace::warn!(%error, session_id = &*session_id, steer, "could not record that a remote child took a steer");
            }
            Ok(())
        })
    }
}

impl LifecycleBackend for RemoteBackend {
    fn harness_family(&self) -> HarnessFamily {
        self.child.model.family()
    }

    fn capabilities(&self) -> Capabilities {
        let mut capabilities = Capabilities::NONE;
        capabilities.checkpoint = true;
        capabilities.identified_steering = true;
        capabilities.resume = true;
        capabilities.steering = true;
        capabilities
    }

    fn submit(&self, prompt: BackendPrompt) -> BackendFuture<Result<BackendTurn>> {
        if !prompt.carried_steers.is_empty() {
            return Box::pin(async {
                Err(NanocodeError::UnsupportedCapability {
                    capability: "carried_steers",
                })
            });
        }
        self.start(prompt)
    }

    fn route(&self, prompt: BackendPrompt) -> BackendFuture<Result<BackendPromptRoute>> {
        let begun = prompt.begun.clone();
        let turn = self.start(prompt);
        Box::pin(async move {
            let turn = turn.await?;
            if let Some(begun) = begun {
                begun().await?;
            }
            Ok(BackendPromptRoute::Started(turn))
        })
    }

    fn steer(&self, key: BackendTurnKey, prompt: Prompt) -> BackendFuture<Result<()>> {
        self.steer_turn(key, None, prompt)
    }

    fn steer_with_id(
        &self,
        key: BackendTurnKey,
        id: String,
        prompt: Prompt,
    ) -> BackendFuture<Result<()>> {
        self.steer_turn(key, Some(id), prompt)
    }

    fn cancel(&self, key: BackendTurnKey) -> BackendFuture<Result<()>> {
        let Some(request_id) = self.requests.get(&key.0) else {
            return Box::pin(async { Err(NanocodeError::TurnNotCancellable) });
        };
        let children = Arc::clone(&self.children);
        let requests = Arc::clone(&self.requests);
        let session_id = Arc::clone(&self.session_id);
        Box::pin(async move {
            let mut attempt = 0_u32;
            loop {
                match children
                    .host
                    .cancel(Arc::clone(&session_id), Some(request_id.clone()))
                    .await
                {
                    Err(NanocodeError::Backend { .. }) if requests.get(&key.0).is_none() => {
                        return Ok(());
                    }
                    Err(error @ NanocodeError::Backend { .. })
                        if children.contains(&session_id)
                            && attempt < MAX_REMOTE_DISPATCH_ATTEMPTS
                            && !mutated(Mutation::CancelUnretried) =>
                    {
                        attempt = attempt.saturating_add(1);
                        let delay = nanocode_subagents::completion_retry_delay(attempt);
                        nanocode_trace::warn!(%error, session_id = &*session_id, request_id, ?delay, "remote child did not take the cancel; retrying");
                        nanocode_platform::sleep(delay).await;
                    }
                    result => return result,
                }
            }
        })
    }

    fn cancel_active(&self) -> BackendFuture<Result<()>> {
        self.children
            .host
            .cancel(Arc::clone(&self.session_id), None)
    }

    fn set_harness_model(&self, _model: ModelSelection) -> BackendFuture<Result<()>> {
        unsupported("remote_child_model")
    }

    fn set_thinking(&self, _thinking: Thinking) -> BackendFuture<Result<()>> {
        unsupported("remote_child_thinking")
    }

    fn set_fast_mode(&self, _enabled: bool) -> BackendFuture<Result<()>> {
        unsupported("remote_child_fast_mode")
    }

    fn compact(&self) -> BackendFuture<Result<()>> {
        unsupported("compaction")
    }

    fn append_developer_message(
        &self,
        _text: String,
    ) -> BackendFuture<Result<AgentSessionContext>> {
        unsupported("developer_messages")
    }

    fn context(&self) -> BackendFuture<Result<AgentSessionContext>> {
        unsupported("context")
    }

    fn checkpoint(&self) -> BackendFuture<Result<SessionCheckpoint>> {
        let checkpoint = SessionCheckpoint::native(
            self.session_id.to_string(),
            self.child.model.clone(),
            self.child.thinking,
            self.child.lineage.clone(),
            self.session_id.to_string(),
            None,
            self.conversation.load(Ordering::Acquire)
                || mutated(Mutation::RemoteConversationClaimed),
            json!({ REMOTE_MARKER: true }),
        )
        .with_reasoning_mode(self.child.reasoning_mode);
        Box::pin(async move { Ok(checkpoint) })
    }

    fn spawn(&self, _options: SpawnOptions) -> BackendFuture<Result<(Agent, AgentEvents)>> {
        unsupported("spawn")
    }

    fn fork(&self, _request: ForkRequest) -> BackendFuture<Result<(Agent, AgentEvents)>> {
        unsupported("fork")
    }

    fn flush(&self) -> BackendFuture<Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn shutdown(&self) -> BackendFuture<Result<()>> {
        if self
            .stopped
            .update(|stopped| std::mem::replace(stopped, true))
        {
            return Box::pin(async { Ok(()) });
        }
        let children = Arc::clone(&self.children);
        let requests = Arc::clone(&self.requests);
        let session_id = Arc::clone(&self.session_id);
        Box::pin(async move {
            // Closing the child does not stop a turn it runs, such as one a restarted
            // host picked up again, so the close would wait on it to its natural end.
            // Cancel every request first, including a start the close gave up, which
            // the child may have taken.
            let mut outstanding = requests.update(|requests| {
                requests
                    .iter()
                    .map(|(key, request_id)| (*key, request_id.clone()))
                    .collect::<Vec<_>>()
            });
            outstanding.sort_unstable();
            for (_, request_id) in outstanding {
                let mut attempt = 0_u32;
                loop {
                    match children
                        .host
                        .cancel(Arc::clone(&session_id), Some(request_id.clone()))
                        .await
                    {
                        Err(error @ NanocodeError::Backend { .. })
                            if attempt < SHUTDOWN_CANCEL_ATTEMPTS =>
                        {
                            attempt = attempt.saturating_add(1);
                            let delay = std::time::Duration::from_millis(250_u64 << attempt);
                            nanocode_trace::warn!(%error, session_id = &*session_id, request_id, ?delay, "remote child did not take the cancel at close; retrying");
                            nanocode_platform::sleep(delay).await;
                        }
                        Ok(()) | Err(_) => break,
                    }
                }
            }
            children.children.remove_if(&session_id, |_| true);
            children.host.close(session_id).await
        })
    }

    fn is_stopped(&self) -> bool {
        self.stopped.read(|stopped| *stopped)
    }
}

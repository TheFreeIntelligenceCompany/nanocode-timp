use crate::{ClaudeBuilder, ClaudeClient};
use nanocode_agent_config::{
    HarnessRequest,
    configuration::{AgentResult, AgentTools, RuntimeBackend, RuntimeRequest, Settings},
};
use nanocode_agent_core::{
    AgentHandle, BackendId, HarnessFamily, ModelSelection, NanocodeError, Result,
    backend::BackendFuture,
};
#[cfg(target_family = "wasm")]
use std::path::PathBuf;
use std::sync::Arc;
type Hook = Arc<dyn Fn(&HarnessRequest, ClaudeBuilder) -> Result<ClaudeBuilder> + Send + Sync>;
type Route = Arc<dyn Fn(&HarnessRequest) -> Option<ClaudeClient> + Send + Sync>;
type Direct = Arc<dyn Fn(&HarnessRequest) -> bool + Send + Sync>;
#[derive(Clone)]
pub struct ClaudeHarness {
    client: ClaudeClient,
    settings: Settings,
    configure: Option<Hook>,
    client_for: Option<Route>,
    direct_tools_for: Option<Direct>,
    direct_subagents: bool,
    headless: bool,
    host_reinvokes_root: bool,
    codesign: bool,
    deadline: Option<crate::Deadline>,
}
impl ClaudeHarness {
    #[must_use]
    pub fn new(client: ClaudeClient) -> Self {
        Self {
            client,
            settings: Settings::default(),
            configure: None,
            client_for: None,
            direct_tools_for: None,
            direct_subagents: false,
            headless: false,
            host_reinvokes_root: false,
            codesign: true,
            deadline: None,
        }
    }

    #[must_use]
    pub const fn headless(mut self, headless: bool) -> Self {
        self.headless = headless;
        self
    }

    #[must_use]
    pub const fn host_reinvokes_root(mut self, reinvokes: bool) -> Self {
        self.host_reinvokes_root = reinvokes;
        self
    }

    #[must_use]
    pub const fn codesign(mut self, codesign: bool) -> Self {
        self.codesign = codesign;
        self
    }

    #[must_use]
    pub fn instructions(mut self, instructions: impl Into<Arc<str>>) -> Self {
        self.settings.instructions = Some(instructions.into());
        self
    }

    #[must_use]
    pub fn tools(mut self, tools: nanocode_tool_host::Tools) -> Self {
        self.settings.tools = Some(AgentTools::Shared(tools));
        self
    }
    #[must_use]
    pub fn tools_factory<F>(mut self, factory: F) -> Self
    where
        F: Fn(
                AgentHandle,
            ) -> std::result::Result<
                nanocode_tool_host::Tools,
                nanocode_tool_host::ToolsBuildError,
            > + Send
            + Sync
            + 'static,
    {
        self.settings.tools = Some(AgentTools::PerAgent(Arc::new(factory)));
        self
    }

    #[must_use]
    pub fn configure<F>(self, configure: F) -> Self
    where
        F: Fn(ClaudeBuilder) -> Result<ClaudeBuilder> + Send + Sync + 'static,
    {
        self.configure_for(move |_, builder| configure(builder))
    }

    #[must_use]
    pub fn configure_for<F>(mut self, configure: F) -> Self
    where
        F: Fn(&HarnessRequest, ClaudeBuilder) -> Result<ClaudeBuilder> + Send + Sync + 'static,
    {
        self.configure = Some(Arc::new(configure));
        self
    }

    #[must_use]
    pub fn client_for<F>(mut self, client_for: F) -> Self
    where
        F: Fn(&HarnessRequest) -> Option<ClaudeClient> + Send + Sync + 'static,
    {
        self.client_for = Some(Arc::new(client_for));
        self
    }

    #[must_use]
    pub fn direct_tools_for<F>(mut self, direct_tools_for: F) -> Self
    where
        F: Fn(&HarnessRequest) -> bool + Send + Sync + 'static,
    {
        self.direct_tools_for = Some(Arc::new(direct_tools_for));
        self
    }

    #[must_use]
    pub const fn direct_subagents(mut self, enabled: bool) -> Self {
        self.direct_subagents = enabled;
        self
    }

    #[must_use]
    pub const fn deadline(mut self, deadline: crate::Deadline) -> Self {
        self.deadline = Some(deadline);
        self
    }
}
impl From<ClaudeClient> for ClaudeHarness {
    fn from(client: ClaudeClient) -> Self {
        Self::new(client)
    }
}

#[cfg(not(target_family = "wasm"))]
impl Default for ClaudeHarness {
    fn default() -> Self {
        Self::new(ClaudeClient::default())
    }
}

impl RuntimeBackend for ClaudeHarness {
    fn is_harness(&self) -> bool {
        true
    }
    fn id(&self) -> BackendId {
        BackendId::new("claude")
    }
    fn default_model(&self) -> ModelSelection {
        HarnessFamily::Claude.default_model()
    }
    fn validate_model(&self, model: &str) -> Result<()> {
        ModelSelection::new(self.id(), model).validate()
    }
    fn checkpoint_format(&self) -> Option<Arc<dyn crate::durability_rt::CheckpointFormat>> {
        Some(Arc::new(crate::durability::ClaudeCheckpointFormat))
    }
    fn gate_extract(&self, tools: Vec<String>) -> Option<Arc<dyn nanocode_gates::Extract>> {
        Some(Arc::new(crate::durability::ClaudeExtract::new(tools)))
    }
    fn build(&self, request: RuntimeRequest) -> BackendFuture<AgentResult> {
        let RuntimeRequest {
            request: spec,
            settings,
            defaults,
            workspace,
            subagents,
            services,
        } = request;
        let client = self
            .client_for
            .as_ref()
            .and_then(|client_for| client_for(&spec))
            .unwrap_or_else(|| self.client.clone());
        let settings = settings.or(&self.settings.clone().or(&defaults));
        let configure = self.configure.clone();
        let direct = self
            .direct_tools_for
            .as_ref()
            .is_some_and(|direct_tools_for| direct_tools_for(&spec));
        let direct_subagents = self.direct_subagents;
        let deadline = self.deadline;
        let headless = self.headless;
        let mode = crate::claude_tools::InstallMode {
            headless,
            host_reinvokes_root: self.host_reinvokes_root,
        };
        let codesign = self.codesign;
        Box::pin(async move {
            let remote = settings
                .tools
                .as_ref()
                .is_some_and(AgentTools::has_code_mode_host);
            let subagents = subagents
                .filter(|_| !direct || remote || direct_subagents || spec.parent.is_some());
            let direct = direct && (cfg!(target_family = "wasm") || !remote);
            #[cfg(not(nanocode_gates_only))]
            let fold_notice = !remote
                && configure.is_none()
                && spec.checkpoint.is_none()
                && !matches!(settings.tools, Some(AgentTools::PerAgent(_)));
            #[cfg(not(nanocode_gates_only))]
            let host = services.clone();
            let mixed = !services.direct_code_tools().is_empty();
            let shared = services.shared_tools(remote).await?;
            if spec.model.family() != HarnessFamily::Claude {
                return Err(NanocodeError::InvalidRequest(
                    "the Claude harness requires a Claude model".into(),
                ));
            }
            let placement = Arc::clone(&spec.spawn_factory);
            let mut builder = nanocode_agent_core::Agent::builder(crate::Claude::new(
                client,
                spec.model.as_str(),
            ))
            .thinking(spec.thinking)?
            .spawn_factory(Arc::clone(&spec.spawn_factory))
            .host_context(spec.host_context.clone())
            .workspace(workspace.to_string_lossy().into_owned());
            if let Some(instructions) = settings.instructions {
                builder = builder.system(instructions.to_string());
            }
            for (model, instructions) in &settings.model_instructions {
                if model.family() == HarnessFamily::Claude {
                    builder = builder.model_instructions(model.as_str(), Arc::clone(instructions));
                }
            }
            if let Some(images) = settings.images {
                builder = builder.images(images);
            }
            if let Some(configure) = configure {
                builder =
                    configure(&spec, builder)?.workspace(workspace.to_string_lossy().into_owned());
            }
            if let Some(deadline) = deadline {
                builder = builder.deadline(deadline);
            }
            builder = builder.headless(headless).codesign(codesign);
            if direct {
                #[cfg(not(target_family = "wasm"))]
                {
                    builder = builder.upstream_web();
                }
                builder = builder.upstream_context();
            }
            if remote && let Some(AgentTools::Shared(hand)) = settings.tools.clone() {
                let described = hand.clone();
                builder = builder.hand_environment(move |session_id| {
                    described
                        .hand_working_directory(session_id)
                        .map(|directory| {
                            crate::ClaudeEnvironment::of_hand(
                                directory,
                                described.hand_environment(session_id),
                            )
                        })
                });
                let fallback = workspace.to_string_lossy().into_owned();
                builder = builder.workspace_resolver(move |session_id| {
                    hand.hand_working_directory(session_id)
                        .unwrap_or_else(|| fallback.clone())
                });
            }
            let tools = settings.tools;
            #[cfg(not(target_family = "wasm"))]
            let providers = settings.providers;
            let root = workspace.to_path_buf();
            let process_store = spec
                .durable_state
                .as_ref()
                .map(|state| state.shared_store());
            builder = builder.tools_factory(move |handle| {
                let root = placement
                    .working_directory(handle.session_id())?
                    .unwrap_or_else(|| root.clone());
                let selected = tools
                    .as_ref()
                    .map(|tools| tools.materialize(handle.clone()))
                    .transpose()
                    .map_err(|error| NanocodeError::InvalidRequest(error.to_string()))?;
                let prepare = |tools| {
                    services
                        .prepare_tools(&handle, tools, process_store.clone())
                        .map_err(|error| NanocodeError::InvalidRequest(error.to_string()))
                };
                let mut additive = if selected
                    .as_ref()
                    .is_some_and(nanocode_tool_host::Tools::has_code_mode_host)
                {
                    Vec::new()
                } else {
                    shared.clone()
                };
                if let Some(subagents) = &subagents {
                    let authority = nanocode_agent_config::configuration::DelegationAuthority::Turn;
                    additive.extend(match direct {
                        true => subagents.direct_tools(handle.clone(), authority),
                        false => subagents.tools(handle.clone(), authority),
                    });
                }
                #[cfg(not(target_family = "wasm"))]
                {
                    crate::defaults::install_default_tools_with_providers(
                        root.clone(),
                        &handle,
                        selected,
                        prepare,
                        additive,
                        process_store
                            .clone()
                            .map(|store| services.process_routes(store)),
                        services.runner_routing(),
                        services.process_executors().foreground(),
                        &providers,
                        mode,
                        direct,
                    )
                }
                #[cfg(target_family = "wasm")]
                {
                    claude_tools(
                        root.clone(),
                        &handle,
                        selected.map(prepare).transpose()?,
                        additive,
                        direct,
                        mode,
                    )
                }
            });
            builder = builder
                .code_only(!direct && !mixed && (cfg!(not(target_family = "wasm")) || remote));
            if let Some(checkpoint) = spec.checkpoint {
                builder = builder.resume(checkpoint)?;
            }

            if let Some(state) = spec.durable_state {
                use crate::durability_rt::DurableAgentExt as _;
                #[cfg(not(nanocode_gates_only))]
                if fold_notice
                    && let Some(record) = state
                        .described_record()
                        .filter(|record| record.initial.is_none())
                        .cloned()
                    && let Some(text) = host.initial_notice(
                        state.state_id(),
                        spec.parent.as_ref().map(AgentHandle::session_id),
                    )
                {
                    let (deferred, existing, _seed) = builder
                        .clone()
                        .deferred_durability(&state, record, text.clone())
                        .await?;
                    let deferred = if spec.parent.is_some() {
                        deferred.subagent_defaults()
                    } else {
                        deferred
                    };
                    match nanocode_agent_core::Agent::persist_created(deferred.build()).await {
                        Ok((agent, events)) => {
                            host.initial_notice_committed(&agent, text);
                            return Ok((agent, events));
                        }
                        Err(_) if existing.load(std::sync::atomic::Ordering::SeqCst) => {
                            builder = crate::sim::reopened(builder, &text);
                        }
                        Err(error) => return Err(error),
                    }
                }
                builder = nanocode_trace::Instrument::instrument(
                    builder.durability(state),
                    nanocode_trace::info_span!(target: "nanocode", "claude.open.durability"),
                )
                .await?;
            } else if let Some(session_id) = spec.options.session_id.clone() {
                builder = builder.session_id(session_id);
            }
            if spec.parent.is_some() {
                builder = builder.subagent_defaults();
            }
            nanocode_trace::info_span!(target: "nanocode", "claude.open.build")
                .in_scope(|| builder.build())
        })
    }
}
#[cfg(target_family = "wasm")]
fn claude_tools(
    workspace: PathBuf,
    handle: &AgentHandle,
    selected: Option<nanocode_tool_host::Tools>,
    additive: Vec<Arc<dyn nanocode_tool_contracts::Tool>>,
    direct: bool,
    mode: crate::claude_tools::InstallMode,
) -> Result<crate::ClaudeTools> {
    use nanocode_tool_contracts::ToolCollection as _;
    if let Some(selected) = selected {
        let selected = selected.add_shared_tools(additive)?;
        let selected = match direct {
            true => selected
                .into_builder()
                .exposure(nanocode_tool_host::ToolExposure::DirectOnly)
                .build()
                .map_err(|error| NanocodeError::InvalidRequest(error.to_string()))?,
            false => selected,
        };
        return crate::claude_tools::install(&selected, workspace, handle, mode);
    }
    crate::ClaudeTools::new().add_shared_tools(additive)
}

impl nanocode_agent_config::configuration::DefaultRuntimeBackend for ClaudeHarness {
    fn backend_id() -> BackendId {
        BackendId::new("claude")
    }
    fn native_default() -> Option<Self> {
        #[cfg(not(target_family = "wasm"))]
        {
            Some(Self::default())
        }
        #[cfg(target_family = "wasm")]
        {
            None
        }
    }
    fn builtin_format() -> Arc<dyn crate::durability_rt::CheckpointFormat> {
        Arc::new(crate::durability::ClaudeCheckpointFormat)
    }
}

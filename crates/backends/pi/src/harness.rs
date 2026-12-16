use crate::anthropic::AnthropicEndpoint;
#[cfg(not(target_family = "wasm"))]
use crate::anthropic::DEFAULT_ANTHROPIC_BASE_URL;
use crate::driver::{Driver, DriverConfig, decode_checkpoint_messages};
use crate::durability::{FAMILY, PiCheckpointFormat, decode_messages};
use crate::extract::PiExtract;
use crate::fold::PiFold;
use crate::google::GoogleEndpoint;
#[cfg(not(target_family = "wasm"))]
use crate::openai::DEFAULT_OPENAI_BASE_URL;
use crate::openai::OpenAiEndpoint;
use crate::prompts::ContextFile;
use crate::tools::local_tools;
use crate::types::CacheRetention;
use nanocode_agent_config::configuration::{
    AgentResult, BuiltinFormats, RuntimeBackend, RuntimeRequest,
};
use nanocode_agent_core::{
    Agent, AgentHandle, BackendId, ForkRequest, HarnessFamily, Lineage, ModelSelection,
    NanocodeError, Origin, Result, SpawnOptions, Thinking,
    backend::{AgentFactory, BackendFuture, BackendRuntime},
    events::AgentEvents,
};
use nanocode_durability::{CheckpointFormat, agent_error, facts::fold_facts};
use nanocode_http::layer::Sender;
use nanocode_process_contracts::ShellExecutor;
use nanocode_tool_host::deadline::Deadline;
use nanocode_tool_host::runtime::ToolRuntime;
use nanocode_tool_host::{ToolExposure, Tools};
use std::path::PathBuf;
use std::sync::Arc;

pub const DEFAULT_MODEL: &str = "claude-opus-5-5";

struct UnsupportedFactory;

impl AgentFactory for UnsupportedFactory {
    fn spawn(
        &self,
        _parent: AgentHandle,
        _options: SpawnOptions,
        _host_context: Option<Arc<str>>,
    ) -> BackendFuture<Result<(Agent, AgentEvents)>> {
        Box::pin(async {
            Err(NanocodeError::UnsupportedCapability {
                capability: "spawn",
            })
        })
    }

    fn fork(
        &self,
        _parent: AgentHandle,
        _request: ForkRequest,
    ) -> BackendFuture<Result<(Agent, AgentEvents)>> {
        Box::pin(async { Err(NanocodeError::UnsupportedCapability { capability: "fork" }) })
    }
}

#[cfg(not(target_family = "wasm"))]
struct NativeSender(nanocode_http::Client);

#[cfg(not(target_family = "wasm"))]
impl Sender for NativeSender {
    fn send(
        &self,
        request: nanocode_http::layer::Request,
    ) -> nanocode_http::layer::BoxFuture<
        '_,
        std::result::Result<nanocode_http::layer::Response, nanocode_http::layer::Error>,
    > {
        Box::pin(async move {
            nanocode_http::ClientSender::new(&self.0)
                .send(request)
                .await
        })
    }
}

#[cfg(not(target_family = "wasm"))]
pub fn native_sender() -> Result<Arc<dyn Sender>> {
    nanocode_tls::install_default_rustls_crypto_provider();
    let http = nanocode_http::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(30))
        .read_timeout(std::time::Duration::from_secs(600))
        .build()
        .map_err(|error| NanocodeError::InvalidRequest(error.to_string()))?;
    Ok(Arc::new(NativeSender(http)))
}

#[cfg(target_family = "wasm")]
pub fn native_sender() -> Result<Arc<dyn Sender>> {
    Err(NanocodeError::InvalidRequest(
        "the pi harness on wasm needs a host sender: PiHarness::sender".into(),
    ))
}

#[cfg(not(target_family = "wasm"))]
fn default_anthropic_endpoint() -> Option<AnthropicEndpoint> {
    let key = std::env::var("ANTHROPIC_API_KEY")
        .ok()
        .filter(|val| !val.trim().is_empty())?;
    let base_url = std::env::var("ANTHROPIC_BASE_URL")
        .ok()
        .filter(|val| !val.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_ANTHROPIC_BASE_URL.to_owned());
    Some(AnthropicEndpoint {
        base_url,
        api_key: Some(key),
        subscription: false,
    })
}

#[cfg(target_family = "wasm")]
fn default_anthropic_endpoint() -> Option<AnthropicEndpoint> {
    None
}

#[cfg(not(target_family = "wasm"))]
fn default_openai_endpoint() -> Option<OpenAiEndpoint> {
    let key = std::env::var("OPENAI_API_KEY")
        .ok()
        .filter(|val| !val.trim().is_empty())?;
    let base_url = std::env::var("OPENAI_BASE_URL")
        .ok()
        .filter(|val| !val.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_OPENAI_BASE_URL.to_owned());
    Some(OpenAiEndpoint {
        base_url,
        api_key: Some(key),
        subscription: false,
        model_prefix: None,
    })
}

#[cfg(target_family = "wasm")]
fn default_openai_endpoint() -> Option<OpenAiEndpoint> {
    None
}

#[cfg(not(target_family = "wasm"))]
fn default_google_endpoint() -> Option<GoogleEndpoint> {
    GoogleEndpoint::from_env()
}

#[cfg(target_family = "wasm")]
fn default_google_endpoint() -> Option<GoogleEndpoint> {
    None
}

#[cfg(not(target_family = "wasm"))]
fn default_shell(
    services: &dyn nanocode_agent_config::configuration::HostServices,
) -> Result<Arc<dyn ShellExecutor>> {
    Ok(services.process_executors().shell(Vec::new()))
}

#[cfg(target_family = "wasm")]
fn default_shell(
    _services: &dyn nanocode_agent_config::configuration::HostServices,
) -> Result<Arc<dyn ShellExecutor>> {
    Err(NanocodeError::InvalidRequest(
        "the pi harness on wasm needs its tools from the host: pi::host_tools".into(),
    ))
}

#[derive(Clone, Default)]
pub struct PiHarness {
    anthropic: Option<AnthropicEndpoint>,
    anthropic_sender: Option<Arc<dyn Sender>>,
    openai: Option<OpenAiEndpoint>,
    google: Option<GoogleEndpoint>,
    google_sender: Option<Arc<dyn Sender>>,
    sender: Option<Arc<dyn Sender>>,
    workspace: Option<Arc<std::path::Path>>,
    tools: Option<Tools>,
    instructions: Option<String>,
    context_files: Vec<ContextFile>,
    max_output_tokens: Option<u32>,
    context_window_tokens: Option<u64>,
    auto_compact_window_tokens: Option<u64>,
    headless: bool,
    cache_retention: Option<CacheRetention>,
    deadline: Option<Deadline>,
}

impl PiHarness {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn selection(model: impl Into<String>) -> ModelSelection {
        ModelSelection::new(HarnessFamily::new(FAMILY), model)
    }

    #[must_use]
    pub fn anthropic(mut self, endpoint: AnthropicEndpoint) -> Self {
        self.anthropic = Some(endpoint);
        self
    }

    #[must_use]
    pub fn anthropic_sender(mut self, sender: Arc<dyn Sender>) -> Self {
        self.anthropic_sender = Some(sender);
        self
    }

    #[must_use]
    pub fn openai(mut self, endpoint: OpenAiEndpoint) -> Self {
        self.openai = Some(endpoint);
        self
    }

    #[must_use]
    pub fn google(mut self, endpoint: GoogleEndpoint) -> Self {
        self.google = Some(endpoint);
        self
    }

    #[must_use]
    pub fn google_sender(mut self, sender: Arc<dyn Sender>) -> Self {
        self.google_sender = Some(sender);
        self
    }

    #[must_use]
    pub fn context_files(mut self, files: Vec<ContextFile>) -> Self {
        self.context_files = files;
        self
    }

    #[must_use]
    pub fn sender(mut self, sender: Arc<dyn Sender>) -> Self {
        self.sender = Some(sender);
        self
    }

    #[must_use]
    pub fn workspace(mut self, workspace: impl Into<PathBuf>) -> Self {
        self.workspace = Some(Arc::from(workspace.into()));
        self
    }

    #[must_use]
    pub fn tools(mut self, tools: Tools) -> Self {
        self.tools = Some(tools);
        self
    }

    #[must_use]
    pub fn instructions(mut self, instructions: impl Into<String>) -> Self {
        let text = instructions.into();
        if !text.trim().is_empty() {
            self.instructions = Some(text);
        }
        self
    }

    #[must_use]
    pub const fn max_output_tokens(mut self, tokens: u32) -> Self {
        self.max_output_tokens = Some(tokens);
        self
    }

    #[must_use]
    pub const fn cache_retention(mut self, retention: CacheRetention) -> Self {
        self.cache_retention = Some(retention);
        self
    }

    #[must_use]
    pub const fn context_window_tokens(mut self, tokens: u64) -> Self {
        self.context_window_tokens = Some(tokens);
        self
    }

    #[must_use]
    pub const fn auto_compact_window_tokens(mut self, tokens: Option<u64>) -> Self {
        self.auto_compact_window_tokens = tokens;
        self
    }

    #[must_use]
    pub const fn headless(mut self, headless: bool) -> Self {
        self.headless = headless;
        self
    }

    #[must_use]
    pub const fn deadline(mut self, deadline: Deadline) -> Self {
        self.deadline = Some(deadline);
        self
    }
}

impl BuiltinFormats for PiHarness {
    fn builtin_formats() -> Vec<Arc<dyn CheckpointFormat>> {
        vec![Arc::new(PiCheckpointFormat)]
    }

    fn gate_extracts() -> Vec<(BackendId, Arc<dyn nanocode_gates::Extract>)> {
        vec![(
            BackendId::new(FAMILY),
            Arc::new(PiExtract::new(
                crate::tools::HAND_TOOLS
                    .iter()
                    .map(|name| (*name).to_owned())
                    .collect(),
            )),
        )]
    }
}

impl RuntimeBackend for PiHarness {
    fn id(&self) -> BackendId {
        BackendId::new(FAMILY)
    }

    fn is_harness(&self) -> bool {
        true
    }

    fn default_model(&self) -> ModelSelection {
        Self::selection(DEFAULT_MODEL)
    }

    fn default_thinking(&self) -> Option<Thinking> {
        None
    }

    fn validate_model(&self, model: &str) -> Result<()> {
        if model.trim().is_empty() {
            return Err(NanocodeError::InvalidRequest(
                "Pi model identifier must not be empty".into(),
            ));
        }
        Ok(())
    }

    fn checkpoint_format(&self) -> Option<Arc<dyn CheckpointFormat>> {
        Some(Arc::new(PiCheckpointFormat))
    }

    fn gate_extract(&self, tools: Vec<String>) -> Option<Arc<dyn nanocode_gates::Extract>> {
        Some(Arc::new(PiExtract::new(tools)))
    }

    fn build(&self, request: RuntimeRequest) -> BackendFuture<AgentResult> {
        let harness = self.clone();
        Box::pin(async move {
            let RuntimeRequest {
                request: mut spec,
                settings,
                defaults,
                workspace,
                services,
                ..
            } = request;

            let workspace = harness.workspace.clone().unwrap_or(workspace);
            let settings = settings.or(&defaults);
            let model = spec.model.clone();
            let session_id = spec
                .durable_state
                .as_ref()
                .map(|state| state.state_id().to_owned())
                .or_else(|| spec.options.session_id.clone())
                .unwrap_or_else(|| format!("pi-{}", nanocode_platform::uuid_v4()));

            let workspace = spec
                .spawn_factory
                .working_directory(&session_id)?
                .map_or(workspace, Arc::from);

            let (
                durable,
                durable_journal,
                durable_store,
                fact_log,
                initial_fold,
                stored_messages,
                durable_payload,
            ) = match spec.durable_state.take() {
                Some(state) => {
                    let journal = state.child_journal();
                    let store = state.shared_store();
                    let facts = state.facts();
                    let initial_fold = match &facts {
                        Some(log) => Some(
                            fold_facts::<PiFold>(log.as_ref())
                                .await
                                .map_err(|error| agent_error(error.into()))?,
                        ),
                        None => None,
                    };
                    if state.facts_only() && facts.is_some() {
                        let msgs = initial_fold
                            .as_ref()
                            .map(|folded| folded.state().messages.clone())
                            .unwrap_or_default();
                        (
                            None,
                            Some(journal),
                            Some(store),
                            facts,
                            initial_fold,
                            msgs,
                            None,
                        )
                    } else {
                        let (owner, checkpoint) =
                            state.acquire_agent().await.map_err(agent_error)?;
                        let decoded_val = checkpoint
                            .as_ref()
                            .and_then(|encoded| encoded.decode::<serde_json::Value>().ok());
                        let checkpoint_payload = decoded_val.as_ref().and_then(|val| {
                            serde_json::from_value::<crate::durability::PiCheckpointPayload>(
                                val.clone(),
                            )
                            .ok()
                        });
                        let checkpoint_msgs = decoded_val
                            .as_ref()
                            .map(decode_messages)
                            .unwrap_or_default();
                        let fold_msgs = initial_fold
                            .as_ref()
                            .map(|folded| folded.state().messages.clone())
                            .unwrap_or_default();
                        let msgs = if !fold_msgs.is_empty() {
                            fold_msgs
                        } else {
                            checkpoint_msgs
                        };
                        (
                            Some(Arc::new(owner)),
                            Some(journal),
                            Some(store),
                            facts,
                            initial_fold,
                            msgs,
                            checkpoint_payload,
                        )
                    }
                }
                None => (None, None, None, None, None, Vec::new(), None),
            };

            let checkpoint_payload = durable_payload.or_else(|| {
                spec.checkpoint.as_ref().and_then(|checkpoint| {
                    checkpoint
                        .payload()
                        .decode::<crate::durability::PiCheckpointPayload>()
                        .ok()
                })
            });

            let initial_messages = if !stored_messages.is_empty() {
                stored_messages
            } else if let Some(checkpoint) = &spec.checkpoint {
                decode_checkpoint_messages(checkpoint)
            } else {
                Vec::new()
            };

            let lineage = spec
                .checkpoint
                .as_ref()
                .map(|checkpoint| checkpoint.lineage().clone())
                .or_else(|| {
                    spec.parent.as_ref().map(|parent| {
                        Lineage::new(
                            parent.root_session_id(),
                            Some(parent.session_id().to_owned()),
                            Origin::Subagent,
                            1,
                        )
                    })
                })
                .unwrap_or_else(|| Lineage::root(session_id.clone()));

            let (backend_runtime, events) = BackendRuntime::new(session_id.clone());
            let handle = AgentHandle::new(
                session_id.clone(),
                model.clone(),
                Arc::new(UnsupportedFactory),
            )
            .with_root_session_id(lineage.root_session_id.clone())
            .with_origin(lineage.origin)
            .with_spawn_factory(spec.spawn_factory.clone())
            .with_child_journal(durable_journal);

            let selected_tools = if let Some(tools) = harness.tools.clone() {
                tools
            } else if let Some(tools) = settings.tools.as_ref() {
                tools
                    .materialize(handle.clone())
                    .map_err(|error| NanocodeError::InvalidRequest(error.to_string()))?
            } else {
                let shell = default_shell(services.as_ref())?;
                local_tools(workspace.to_path_buf(), shell)
                    .map_err(|error| NanocodeError::InvalidRequest(error.to_string()))?
            };

            let selected_tools = services
                .prepare_tools(&handle, selected_tools, durable_store)
                .map_err(|error| NanocodeError::InvalidRequest(error.to_string()))?;

            let selected_tools = selected_tools
                .into_builder()
                .exposure(ToolExposure::DirectOnly)
                .build()
                .map_err(|error| NanocodeError::InvalidRequest(error.to_string()))?
                .for_session(&handle.session_environment())
                .for_backend(handle.session_id(), FAMILY);

            let tool_runtime =
                ToolRuntime::new_with_tools(workspace.to_path_buf(), Vec::new(), &selected_tools);

            let anthropic = harness
                .anthropic
                .clone()
                .or_else(default_anthropic_endpoint);
            let openai = harness.openai.clone().or_else(default_openai_endpoint);
            let google = harness.google.clone().or_else(default_google_endpoint);
            let sender = match harness.sender.clone() {
                Some(sender) => Some(sender),
                None => native_sender().ok(),
            };
            let anthropic_sender = harness.anthropic_sender.clone().or_else(|| sender.clone());
            let google_sender = harness.google_sender.clone().or_else(|| sender.clone());

            let append_system_prompt = harness
                .instructions
                .clone()
                .or_else(|| settings.instructions.as_deref().map(str::to_owned));

            let restored_thinking =
                (!crate::sim::mutated(crate::sim::Mutation::ResumeDropsThinking))
                    .then(|| {
                        initial_fold
                            .as_ref()
                            .and_then(|folded| folded.state().thinking)
                            .or_else(|| {
                                checkpoint_payload.as_ref().and_then(|payload| {
                                    crate::durability::parse_thinking(&payload.thinking)
                                })
                            })
                    })
                    .flatten();
            let thinking = restored_thinking.unwrap_or(spec.thinking);
            let initial_template =
                (!crate::sim::mutated(crate::sim::Mutation::ResumeRebuildsPrefix))
                    .then(|| {
                        initial_fold
                            .as_ref()
                            .and_then(|folded| folded.state().template.clone())
                            .or_else(|| {
                                checkpoint_payload
                                    .as_ref()
                                    .and_then(|payload| payload.template.clone())
                            })
                    })
                    .flatten();
            let (restored_cache_retention, initial_last_request_unix_ms) =
                if crate::sim::mutated(crate::sim::Mutation::ResumeDropsOneHourCache) {
                    (None, 0)
                } else if let Some(folded) = initial_fold.as_ref() {
                    (
                        folded.state().resolved_cache_retention(),
                        folded.state().last_request_unix_ms,
                    )
                } else if let Some(payload) = checkpoint_payload.as_ref() {
                    (
                        payload.resolved_cache_retention(),
                        payload.last_request_unix_ms,
                    )
                } else {
                    (None, 0)
                };
            let is_subagent = lineage.depth > 0 && lineage.origin == Origin::Subagent;
            let cache_retention = if is_subagent {
                if crate::sim::mutated(crate::sim::Mutation::SubagentPromotesOneHourCache) {
                    CacheRetention::Long
                } else {
                    restored_cache_retention.unwrap_or(CacheRetention::Short)
                }
            } else {
                harness
                    .cache_retention
                    .or(restored_cache_retention)
                    .unwrap_or(CacheRetention::Short)
            };
            let (initial_last_input_tokens, initial_last_est_tokens) =
                if let Some(folded) = initial_fold.as_ref() {
                    (
                        folded.state().last_input_tokens,
                        folded.state().last_est_tokens,
                    )
                } else if let Some(payload) = checkpoint_payload.as_ref() {
                    (payload.last_input_tokens, payload.last_est_tokens)
                } else {
                    (0, 0)
                };
            let driver = Driver::new(DriverConfig {
                session_id,
                lineage,
                workspace: workspace.to_path_buf(),
                model,
                thinking,
                max_output_tokens: harness.max_output_tokens,
                context_window: harness.context_window_tokens,
                auto_compact_window: harness.auto_compact_window_tokens,
                headless: harness.headless,
                deadline: harness.deadline,
                append_system_prompt,
                context_files: harness.context_files.clone(),
                anthropic,
                anthropic_sender,
                openai,
                google,
                google_sender,
                sender,
                runtime: tool_runtime,
                handle,
                durable,
                fact_log,
                initial_fold,
                initial_messages,
                initial_template,
                cache_retention,
                initial_last_request_unix_ms,
                initial_last_input_tokens,
                initial_last_est_tokens,
            });

            let agent = backend_runtime.bind(driver);
            Ok((agent, events))
        })
    }
}

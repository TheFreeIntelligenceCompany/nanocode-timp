#![deny(rustdoc::broken_intra_doc_links)]

pub use nanocode_agent::Agent;
pub use nanocode_agent::hedge;
pub use nanocode_agent::input::PromptMessage;
pub use nanocode_agent::{
    AgentEvents, AgentSessionContext, Capabilities, ClaudeModel, CostStatus, EstimatedUsdCost,
    ExecutionPolicyDisposition, ForkPoint, ForkRequest, GeminiTokens, HarnessFamily, Lineage,
    ModelCapabilities, ModelTransport, Mutability, NanocodeError, Origin, Persistence,
    PromptRequest, PromptRoute, ReportedTurnUsage, ServiceTier, SessionCheckpoint, SessionInfo,
    SessionTitle, SideAnswer, SteerReceiptStatus, Turn, TurnControl, TurnResult, TurnUsage,
    UsageRecord, UsdAmount, WeakAgent, estimate_gemini_cost,
};
pub use nanocode_agent::{
    BackendId, BackendKind, BackendRegistration as Backend, BackendRequest, ModelSelection,
};
pub use nanocode_agent::{ModelInfo, model_catalog};
pub use nanocode_platform as platform;
pub use nanocode_process_contracts as process;

pub use nanocode_agent::HarnessRequest;
pub use nanocode_backend_claude::ClaudeHarness;
#[cfg(all(
    feature = "antigravity",
    not(any(nanocode_claude_only, nanocode_claude_codex_only))
))]
pub mod antigravity {
    pub use nanocode_backend_antigravity::{
        AntigravityHarness, Auth, AuthMethod, Client, ClientError, DEFAULT_MODEL, Endpoint, FAMILY,
        Failure, GoogleAuth, GoogleConfig, HOST_TOOLS, LocalFiles, PLAN_CALLBACK_PATH,
        PLAN_CLIENT_ID_VAR, PLAN_CLIENT_SECRET_VAR, PLAN_LOGIN_COMMAND, PLAN_STATE_FILE,
        PLAN_USER_AGENT, PlanAuth, PlanClient, PlanCredentials, PlanLogin, PlanStorage, PlanStore,
        Probe, Profile, Project, ProjectSource, Projects, RetryPolicy, Route, SETUP_COMMAND,
        SUBSCRIPTION_BASE_URL, SUBSCRIPTION_LOGIN_COMMAND, SUBSCRIPTION_REDIRECT_URI, Saved, Store,
        SubscriptionAuth, SubscriptionCredentials, SubscriptionLogin, SubscriptionStorage,
        SubscriptionStore, USER_AGENT_SUBSCRIPTION, VERTEX_GLOBAL_LOCATION, VERTEX_SERVICE,
        host_tools, vertex_base_url,
    };

    pub trait GoogleBuilder {
        #[must_use]
        fn google(self, harness: impl Into<AntigravityHarness>) -> Self;
    }

    impl<B> GoogleBuilder for crate::NanocodeBuilder<B> {
        fn google(self, harness: impl Into<AntigravityHarness>) -> Self {
            self.harness(harness.into())
        }
    }
}
#[cfg(all(
    feature = "pi",
    not(any(nanocode_claude_only, nanocode_claude_codex_only))
))]
pub mod pi {
    pub use nanocode_backend_pi::{
        ADDITIONAL_TOOLS_NOTE, AnthropicEndpoint, AnthropicRequestOptions, BASH_DESCRIPTION,
        CacheRetention, ContextFile, DEFAULT_ANTHROPIC_BASE_URL, DEFAULT_ANTHROPIC_BETAS,
        DEFAULT_ANTHROPIC_VERSION, DEFAULT_CODEX_BASE_URL, DEFAULT_KEEP_RECENT_TOKENS,
        DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, DEFAULT_MODEL, DEFAULT_OPENAI_BASE_URL,
        DEFAULT_RESERVE_TOKENS, Deadline, EDIT_DESCRIPTION, EditItem, ExtraToolPrompt, FAMILY,
        FORMAT, HAND_TOOLS, LocalFiles, NAMES, OpenAiEndpoint, PREAMBLE, PiCheckpointFormat,
        PiCheckpointPayload, PiContent, PiExtract, PiHarness, PiMessage, PiModelResponse,
        PiToolCall, PiToolSpec, PiUsage, ProviderKind, READ_DESCRIPTION, ReadOutput,
        SUBSCRIPTION_ANTHROPIC_BETAS, SUMMARIZATION_PROMPT, SUMMARIZATION_SYSTEM_PROMPT,
        SystemPromptOptions, ToolRunOutput, TruncatedBy, TruncationResult,
        UPDATE_SUMMARIZATION_PROMPT, WRITE_DESCRIPTION, anthropic, apply_edits,
        build_system_prompt, builtin_tool_specs, default_context_window, default_max_output_tokens,
        description, estimate_messages_tokens, expand_path, format_size, host_tools, local_tools,
        native_sender, normalize_for_fuzzy_match, openai, parameters, prepare_edit_arguments,
        prompt_guidelines, prompt_snippet, resolve_to_cwd, truncate_head,
        truncate_string_to_bytes_from_end, truncate_tail,
    };

    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct Pi;

    impl crate::BackendKind for Pi {
        type Model = String;

        fn backend_id() -> crate::BackendId {
            crate::BackendId::new(FAMILY)
        }

        fn model_id(model: &Self::Model) -> &str {
            model.as_str()
        }
    }

    pub trait PiBuilder {
        #[must_use]
        fn pi(self, harness: impl Into<PiHarness>) -> Self;
    }

    impl<B> PiBuilder for crate::NanocodeBuilder<B> {
        fn pi(self, harness: impl Into<PiHarness>) -> Self {
            self.harness(harness.into())
        }
    }
}
#[cfg(all(feature = "codex", not(nanocode_claude_only)))]
pub use nanocode_backend_codex::CodexHarness;
pub type Harness = nanocode_agent::Harness<Defaults>;
pub type HarnessBuilder = nanocode_agent::HarnessBuilder<Defaults>;
#[cfg(all(not(target_family = "wasm"), not(nanocode_gates_only)))]
pub mod runners {
    pub use nanocode_agent_host::*;
    pub use nanocode_store_sqlite::{
        DumpOptions, DumpStats, GATES, dump_jsonl, home_gates, resolve_db_and_session,
    };
}
#[cfg(all(feature = "codex", not(nanocode_claude_only)))]
pub use nanocode_backend_codex::CodexBuilder;

pub use nanocode_agent::{CustomModel, Model, ReasoningMode, Thinking};
pub use nanocode_backend_claude::{Claude, ClaudeClient};
#[cfg(not(target_family = "wasm"))]
pub use runners::{
    AttachmentError, Runner, RunnerEvent, RunnerHandle, RunnerInfo, RunnerPool, RunnerProtocol,
    RunnerServer, RunnerServerConfig, RunnerSpec, RunnerStatus,
};

#[cfg(all(feature = "codex", not(nanocode_claude_only)))]
pub use nanocode_backend_codex::{Codex, client::OpenAi};
#[cfg(all(feature = "code-mode", not(nanocode_gates_only)))]
pub use nanocode_code_mode::Tool;
pub use nanocode_tool_host::image::{ImageHistory, SharedBlobStore};

#[cfg(all(feature = "code-mode", not(nanocode_gates_only)))]
pub use nanocode_code_mode::embedded::{
    CodeModeExecution, CodeModeHost, CodeModeHostError, CodeModeObserver, CodeModeUpdate,
    HostFuture,
};
#[cfg(all(feature = "code-mode", not(nanocode_gates_only)))]
pub use nanocode_code_mode::remote::{
    CodeModeExecutors, ExecutorSelection, HandAuthorizer, HandCallDecision, HandCapability,
    HandDescription, HandEnvironment, HandHostInfo, HandList, HandListener, HandPermission,
    HandProgram, HandRequestDecision, HandTailscale, HandTailscalePeer, HandToolSelection,
    HostInfoLimits, HostInfoSource, RemoteCatalog, RemoteClient, RemoteCodeModeHost, RemoteContext,
    RemoteDelivery, RemoteFrame, RemoteLink, RemoteOperation, RemoteTransport, ResumedReply,
};
#[cfg(all(feature = "code-mode", not(nanocode_gates_only)))]
pub use nanocode_code_mode::tool;
#[cfg(nanocode_gates_only)]
pub use nanocode_tool_host::{
    Failure, FunctionHandler, FunctionTool, ToolRecovery, Tools, ToolsBuilder, TypedHandler,
};
#[cfg(not(nanocode_gates_only))]
pub use nanocode_tool_runtime::{
    Failure, FunctionHandler, FunctionTool, ToolRecovery, Tools, ToolsBuilder, TypedHandler,
};

pub use nanocode_agent::durability::DurableAgentExt;

#[cfg(all(
    not(target_family = "wasm"),
    feature = "codex",
    feature = "pi",
    not(any(nanocode_claude_only, nanocode_claude_codex_only))
))]
pub mod hand {
    use std::{net::SocketAddr, path::PathBuf};

    pub use crate::claude::HandFiles;
    pub use nanocode_tool_runtime::remote::{
        Hand, HandCapabilities, HandEndpoint, HandEvent, HandPricing, PricedOperation,
        SocketPolicy, local_host_info,
    };

    pub fn tools(directory: impl Into<PathBuf>) -> Result<crate::Tools, crate::NanocodeError> {
        tools_with(directory, HandFiles::Machine)
    }

    pub fn tools_with(
        directory: impl Into<PathBuf>,
        files: HandFiles,
    ) -> Result<crate::Tools, crate::NanocodeError> {
        let directory = directory.into();
        let pi_tools = crate::pi::local_tools(
            directory.clone(),
            std::sync::Arc::new(nanocode_process::ShellSessions::with_environment(
                std::sync::Arc::new(Vec::new()),
            )),
        )
        .map_err(|error| crate::NanocodeError::InvalidRequest(error.to_string()))?;
        let base = crate::claude::hand_tools_with(directory.clone(), files)?
            .into_builder()
            .add(crate::tools::WorkspaceTools::with_jobs(directory))
            .build()
            .map_err(|error| crate::NanocodeError::InvalidRequest(error.to_string()))?;
        use nanocode_tools::ToolCollection;
        let mut combined = base;
        for tool in pi_tools.registered_tools() {
            combined = combined
                .add_shared_tool(std::sync::Arc::clone(tool))
                .map_err(|error| crate::NanocodeError::InvalidRequest(error.to_string()))?;
        }
        Ok(combined)
    }

    pub fn connect(
        url: impl Into<String>,
        token: impl Into<String>,
        directory: impl Into<PathBuf>,
    ) -> Result<Hand, crate::NanocodeError> {
        connect_with(url, token, directory, HandFiles::Machine)
    }

    pub fn connect_with(
        url: impl Into<String>,
        token: impl Into<String>,
        directory: impl Into<PathBuf>,
        files: HandFiles,
    ) -> Result<Hand, crate::NanocodeError> {
        let directory = directory.into();
        Ok(Hand::connect(url, token, tools_with(directory.clone(), files)?).directory(directory))
    }

    pub fn listen(
        address: SocketAddr,
        token: impl Into<String>,
        directory: impl Into<PathBuf>,
    ) -> Result<Hand, crate::NanocodeError> {
        listen_with(address, token, directory, HandFiles::Machine)
    }

    pub fn listen_with(
        address: SocketAddr,
        token: impl Into<String>,
        directory: impl Into<PathBuf>,
        files: HandFiles,
    ) -> Result<Hand, crate::NanocodeError> {
        let directory = directory.into();
        Ok(
            Hand::listen(address, token, tools_with(directory.clone(), files)?)
                .directory(directory),
        )
    }
}

pub fn session_store<S: durability::StateStore + 'static>(
    store: S,
) -> durability::Result<durability::SessionStore> {
    nanocode_agent::session_store::<Defaults, S>(store)
}

#[cfg(not(nanocode_gates_only))]
pub mod turnlog {
    pub use nanocode_agent::{Fire, Heard, WakeError, session_log_sim};
    pub use nanocode_tool_runtime::effects::{EffectCall, EffectGate};
    pub use nanocode_turnlog::*;
}

#[cfg(feature = "subagents-lite")]
pub use nanocode_subagents::{
    AgentContext, AgentDescriptor, AgentId, AgentMessageUpdate, AgentStatus, AgentUpdate,
    RunningSubagents, ScopedAgentUpdate, SubagentCompletion, SubagentControl, SubagentRuntimeId,
};
#[cfg(all(feature = "codex", not(nanocode_claude_only)))]
type CodexBackend = CodexHarness;
#[cfg(not(all(feature = "codex", not(nanocode_claude_only))))]
type CodexBackend = Absent<ClaudeHarness>;
#[derive(Clone, Default)]
pub struct BuiltinExtraFormats;

impl nanocode_agent_config::configuration::BuiltinFormats for BuiltinExtraFormats {
    fn builtin_formats() -> Vec<std::sync::Arc<dyn durability::CheckpointFormat>> {
        let formats: &[fn() -> Vec<std::sync::Arc<dyn durability::CheckpointFormat>>] = &[
            #[cfg(all(
                feature = "antigravity",
                not(any(nanocode_claude_only, nanocode_claude_codex_only))
            ))]
            <antigravity::AntigravityHarness as nanocode_agent_config::configuration::BuiltinFormats>::builtin_formats,
            #[cfg(all(
                feature = "pi",
                not(any(nanocode_claude_only, nanocode_claude_codex_only))
            ))]
            <pi::PiHarness as nanocode_agent_config::configuration::BuiltinFormats>::builtin_formats,
        ];
        formats.iter().flat_map(|formats| formats()).collect()
    }

    fn gate_extracts() -> Vec<(BackendId, std::sync::Arc<dyn nanocode_gates::Extract>)> {
        let extracts: &[fn() -> Vec<(BackendId, std::sync::Arc<dyn nanocode_gates::Extract>)>] = &[
            #[cfg(all(
                feature = "antigravity",
                not(any(nanocode_claude_only, nanocode_claude_codex_only))
            ))]
            <antigravity::AntigravityHarness as nanocode_agent_config::configuration::BuiltinFormats>::gate_extracts,
            #[cfg(all(
                feature = "pi",
                not(any(nanocode_claude_only, nanocode_claude_codex_only))
            ))]
            <pi::PiHarness as nanocode_agent_config::configuration::BuiltinFormats>::gate_extracts,
        ];
        extracts.iter().flat_map(|extracts| extracts()).collect()
    }

    #[cfg(not(target_family = "wasm"))]
    fn home_gates(
        home: std::path::PathBuf,
    ) -> Option<nanocode_agent_config::configuration::HomeGates> {
        Some(Box::pin(async move {
            nanocode_store_sqlite::home_gates(&home).await
        }))
    }
}

type Formats = BuiltinExtraFormats;
#[cfg(nanocode_gates_only)]
mod gates_defaults {
    use std::{marker::PhantomData, sync::Arc};

    use nanocode_agent::configuration::{
        BuiltinFormats, DefaultRuntimeBackend, HostServices, RuntimeBackend, RuntimeDefaults,
    };
    use nanocode_agent_core::{Agent, AgentHandle, BackendId, Result, backend::BackendFuture};
    use nanocode_tool_host::{Tool, Tools, ToolsBuildError};

    pub struct Defaults<C, A, F = ()>(PhantomData<fn() -> (C, A, F)>);

    impl<C, A, F> Clone for Defaults<C, A, F> {
        fn clone(&self) -> Self {
            Self(PhantomData)
        }
    }

    impl<C, A, F> Default for Defaults<C, A, F> {
        fn default() -> Self {
            Self(PhantomData)
        }
    }

    impl<C, A, F> nanocode_agent::CheckpointFormats for Defaults<C, A, F> {
        fn register_formats(
            _store: &crate::durability::SessionStore,
        ) -> crate::durability::Result<()> {
            Ok(())
        }
    }

    pub struct Services;

    impl<C: DefaultRuntimeBackend, A: DefaultRuntimeBackend, F: BuiltinFormats + Clone + 'static>
        RuntimeDefaults for Defaults<C, A, F>
    {
        type Codex = C;
        type Claude = A;
        type Host = Services;

        fn preferred_backend(existing: &[BackendId]) -> Option<BackendId> {
            [C::backend_id(), A::backend_id()]
                .into_iter()
                .find(|id| existing.contains(id))
        }

        fn default_backends(existing: &[BackendId]) -> Vec<Arc<dyn RuntimeBackend>> {
            let mut backends: Vec<Arc<dyn RuntimeBackend>> = Vec::new();
            if !existing.contains(&C::backend_id())
                && let Some(backend) = C::native_default()
            {
                backends.push(Arc::new(backend));
            }
            if !existing.contains(&A::backend_id())
                && let Some(backend) = A::native_default()
            {
                backends.push(Arc::new(backend));
            }
            backends
        }

        fn default_store() -> crate::durability::Result<crate::durability::SessionStore> {
            Err(crate::durability::Error::InvalidState(
                "a gates-only build requires an explicit gate store".into(),
            ))
        }

        fn default_gates() -> Option<crate::durability::Result<Arc<nanocode_gates::GateFacts>>> {
            None
        }

        fn build(self) -> Result<Arc<Services>> {
            Ok(Arc::new(Services))
        }

        fn disable_machine_tools(&mut self) {}
    }

    impl HostServices for Services {
        fn prepare_tools(
            &self,
            _handle: &AgentHandle,
            tools: Tools,
            _store: Option<crate::durability::SharedStore>,
        ) -> std::result::Result<Tools, ToolsBuildError> {
            Ok(tools)
        }

        fn shared_tools(&self, _direct: bool) -> BackendFuture<Result<Vec<Arc<dyn Tool>>>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn register<'a>(
            &'a self,
            _agent: &'a Agent,
            _direct: bool,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + 'a>> {
            Box::pin(async { Ok(()) })
        }

        fn unregister(&self, _session_id: &str) {}

        fn unavailable(&self) -> Option<String> {
            None
        }

        fn close(&self) {}

        fn shutdown(&self) -> BackendFuture<Result<()>> {
            Box::pin(async { Ok(()) })
        }
    }
}

#[cfg(not(nanocode_gates_only))]
pub type Defaults = nanocode_agent_host::Defaults<CodexBackend, ClaudeHarness, Formats>;
#[cfg(nanocode_gates_only)]
pub type Defaults = gates_defaults::Defaults<CodexBackend, ClaudeHarness, Formats>;
pub type Nanocode = nanocode_agent::Runtime<Defaults>;
pub use nanocode_agent::{AgentRuntime, CheckpointFormats, Runtime, RuntimeBuilder};
pub use nanocode_agent_config::configuration::{RuntimeBackend, RuntimeDefaults};
#[cfg(not(nanocode_gates_only))]
pub type ClaudeDefaults =
    nanocode_agent_host::Defaults<Absent<ClaudeHarness>, ClaudeHarness, Formats>;
#[cfg(nanocode_gates_only)]
pub type ClaudeDefaults = gates_defaults::Defaults<Absent<ClaudeHarness>, ClaudeHarness, Formats>;
#[cfg(all(feature = "codex", not(nanocode_claude_only), not(nanocode_gates_only)))]
pub type CodexDefaults = nanocode_agent_host::Defaults<CodexHarness, Absent<CodexHarness>, Formats>;

pub enum Absent<F> {
    Never(
        std::convert::Infallible,
        std::marker::PhantomData<fn() -> F>,
    ),
}

impl<F> Clone for Absent<F> {
    fn clone(&self) -> Self {
        match *self {
            Self::Never(never, _) => match never {},
        }
    }
}

impl<F: 'static> nanocode_agent_config::configuration::RuntimeBackend for Absent<F> {
    fn id(&self) -> BackendId {
        match *self {
            Self::Never(never, _) => match never {},
        }
    }
    fn default_model(&self) -> ModelSelection {
        match *self {
            Self::Never(never, _) => match never {},
        }
    }
    fn validate_model(&self, _model: &str) -> nanocode_agent_core::Result<()> {
        match *self {
            Self::Never(never, _) => match never {},
        }
    }
    fn checkpoint_format(&self) -> Option<std::sync::Arc<dyn durability::CheckpointFormat>> {
        match *self {
            Self::Never(never, _) => match never {},
        }
    }
    fn build(
        &self,
        _request: nanocode_agent_config::configuration::RuntimeRequest,
    ) -> nanocode_agent_core::backend::BackendFuture<
        nanocode_agent_config::configuration::AgentResult,
    > {
        match *self {
            Self::Never(never, _) => match never {},
        }
    }
}

impl<F: nanocode_agent_config::configuration::DefaultRuntimeBackend>
    nanocode_agent_config::configuration::DefaultRuntimeBackend for Absent<F>
{
    fn backend_id() -> BackendId {
        F::backend_id()
    }
    fn native_default() -> Option<Self> {
        None
    }
    fn builtin_format() -> std::sync::Arc<dyn durability::CheckpointFormat> {
        F::builtin_format()
    }
}
pub type NanocodeBuilder<B = nanocode_agent::Unselected> =
    nanocode_agent::RuntimeBuilder<B, Defaults>;
#[cfg(feature = "subagents-lite")]
pub use nanocode_agent::SubagentUpdates;
#[cfg(feature = "subagents-lite")]
pub use nanocode_agent::{ChildHost, ChildSpec, ChildToolCall, ChildTurn, RemoteChildren};
pub use nanocode_agent::{
    DurableOutcome, EventSink, PromptRejection, SessionEvent, SessionEvents, SpawnBuilder,
    Unselected, admit_prompt, router_sim,
};

#[cfg(all(not(nanocode_gates_only), feature = "log-query"))]
pub use nanocode_log_query_runtime as log_query;
#[cfg(not(nanocode_gates_only))]
pub use nanocode_mcp_events as mcp_events;
#[cfg(not(nanocode_gates_only))]
pub use nanocode_scope as scope;

pub mod gates {
    pub use nanocode_agent::GateLog;
    #[cfg(feature = "subagents-lite")]
    pub use nanocode_agent::gate_children;
    #[cfg(not(target_family = "wasm"))]
    pub use nanocode_agent_host::{GateLogs, gate_sessions};
    #[cfg(all(
        feature = "antigravity",
        not(any(nanocode_claude_only, nanocode_claude_codex_only))
    ))]
    pub use nanocode_backend_antigravity::{AntigravityExtract, AntigravityFold};
    pub use nanocode_backend_claude::durability::{ClaudeExtract, ClaudeFold};
    #[cfg(all(feature = "codex", not(nanocode_claude_only)))]
    pub use nanocode_backend_codex::durability::{CodexExtract, CodexFold};
    #[cfg(all(
        feature = "pi",
        not(any(nanocode_claude_only, nanocode_claude_codex_only))
    ))]
    pub use nanocode_backend_pi::{PiExtract, PiFold};
    pub use nanocode_gatelog as log;
    pub use nanocode_gates::*;
    #[cfg(not(target_family = "wasm"))]
    pub use nanocode_store_sqlite::home_gates;
}

pub mod session_host {
    pub use nanocode_agent::Guarded;
    pub use nanocode_agent::{
        Attach, Delivery, Dispatch, Driven, EventLog, Halt, ImportedTurn, InboxError, InboxHost,
        LogEntry, LogPage, LoggedEvent, MovedQueued, Next, PassEnd, Recording, Replaced,
        SessionLog, Started, Submission, Submitted, TurnInbox, TurnLog, TurnRecord, TurnRetry,
        TurnState, Verdict, Wake, inbox_sim, submission_digest,
    };
}

pub mod agent {

    pub use crate::durability;
    pub use nanocode_agent::Agent;
    pub use nanocode_agent::{
        AgentEvents, AgentSessionContext, BuilderBackend, CostStatus, EstimatedUsdCost,
        ExecutionPolicyDisposition, NanocodeError, PromptRequest, PromptRoute, ReportedTurnUsage,
        Result, ServiceTier, SpawnOptions, Turn, TurnControl, TurnResult, TurnUsage, UsdAmount,
        WeakAgent, events, input, session, usage,
    };
    pub use nanocode_agent::{
        AgentHandle, Capabilities, ForkPoint, ForkRequest, Lineage, Mutability, Origin,
        Persistence, SessionCheckpoint, SessionInfo,
    };

    #[cfg(all(feature = "codex", not(nanocode_claude_only)))]
    pub use nanocode_backend_codex::{
        CodexBuilder, ExecutionEnvironment, durability::DurableSessionExt, execution,
    };
}

#[doc(inline)]
pub use nanocode_backend_claude as claude;

#[doc(inline)]
pub use nanocode_agent::durability;

#[cfg(feature = "subagents-lite")]
#[doc(inline)]
pub use nanocode_subagents as subagents;

#[cfg(all(feature = "codex", not(nanocode_claude_only)))]
#[doc(inline)]
pub use nanocode_backend_codex::client as oai;

#[cfg(all(feature = "codex", not(nanocode_claude_only)))]
pub use nanocode_backend_codex::client as codex;

#[cfg(all(feature = "codex", not(nanocode_claude_only)))]
#[doc(inline)]
pub use nanocode_backend_codex_client::transport::layer as http;

pub mod tools;

#[doc(inline)]
pub use tools as oai_tools;

#[doc(inline)]
pub use nanocode_backend_claude::tools as claude_tools;

#[cfg(all(not(target_family = "wasm"), feature = "cua"))]
pub use nanocode_computer as cua;
#[cfg(all(not(target_family = "wasm"), feature = "cua"))]
pub use nanocode_computer::{ComputerConfig, ComputerTools};

pub mod prelude {
    pub use crate::ClaudeHarness;
    #[cfg(all(feature = "codex", not(nanocode_claude_only)))]
    pub use crate::CodexHarness;

    pub use crate::DurableAgentExt;
    pub use crate::Nanocode;
    #[cfg(feature = "subagents-lite")]
    pub use crate::SubagentUpdates;
    #[cfg(all(feature = "code-mode", not(nanocode_gates_only)))]
    pub use crate::Tool;
    #[cfg(feature = "subagents-lite")]
    pub use crate::{AgentStatus, AgentUpdate, ScopedAgentUpdate, SubagentControl};
    #[cfg(not(target_family = "wasm"))]
    pub use crate::{Runner, RunnerPool, RunnerServerConfig};

    pub use crate::Tools;
    #[cfg(all(feature = "code-mode", not(nanocode_gates_only)))]
    pub use crate::tool;
    pub use crate::{Agent, ClaudeModel, HarnessFamily, Model, ModelSelection, Thinking};
    pub use crate::{Claude, ClaudeClient};

    pub use crate::AgentEvents;
    #[cfg(all(
        feature = "antigravity",
        not(any(nanocode_claude_only, nanocode_claude_codex_only))
    ))]
    pub use crate::antigravity::{AntigravityHarness, GoogleBuilder, GoogleConfig};
    #[cfg(not(nanocode_gates_only))]
    pub use crate::durability::MemoryStore;
    pub use crate::durability::SessionStore;
    #[cfg(all(
        feature = "pi",
        not(any(nanocode_claude_only, nanocode_claude_codex_only))
    ))]
    pub use crate::pi::{AnthropicEndpoint, OpenAiEndpoint, PiBuilder, PiHarness};
    #[cfg(all(feature = "codex", not(nanocode_claude_only)))]
    pub use crate::{CodexBuilder, OpenAi};
    #[cfg(all(not(target_family = "wasm"), feature = "cua"))]
    pub use crate::{ComputerConfig, ComputerTools};
}

#[doc(hidden)]
pub mod __private {
    #[cfg(nanocode_gates_only)]
    pub use nanocode_tool_host::__private::*;
    #[cfg(not(nanocode_gates_only))]
    pub use nanocode_tool_runtime::__private::*;
}

#[cfg(all(feature = "codex", not(nanocode_claude_only)))]
pub mod codex_tools {
    #[cfg(not(target_family = "wasm"))]
    pub use crate::tools::attachment;
    pub use nanocode_backend_codex::builtin_tools::*;
}

#[cfg(not(nanocode_gates_only))]
pub use tools as code_mode;

pub use nanocode_tools as tool_contract;

pub mod backend {
    pub use nanocode_agent::backend::*;
    pub use nanocode_agent::durability::{CheckpointFormat, DurableBackendRegistration};
    pub use nanocode_agent::input::{Prompt, PromptInput};
    pub use nanocode_agent::{
        Agent, AgentHandle, AgentSessionContext, AgentToolsFactory, BackendId, BackendKind,
        BackendRegistration, BackendRequest, Capabilities, ForkRequest, HarnessFamily,
        ModelSelection, NanocodeError, Result, RuntimeTools, SessionCheckpoint, SpawnOptions,
        Thinking, TurnResult,
    };
    pub use nanocode_tools::{Tool, ToolCollection, ToolContext, ToolInput};
}

pub use nanocode_tools::tool;
pub mod upstream;

#[doc(hidden)]
pub mod __private {
    pub use nanocode_tools::__private::*;
}

pub use nanocode_backend_claude_client::*;

mod environment;
#[doc(hidden)]
pub use agent::images::check_missing_blob_for_sim;
#[cfg(not(target_family = "wasm"))]
pub use agent::{ClaudeParityProbe, check_cache_ttl, check_claude_parity};
pub use environment::{ClaudeEnvironment, format_git_status};
mod hooks;
mod instructions;
mod prompt;
pub use hooks::{
    ClaudeHookFuture, ClaudeLifecycleDecision, ClaudeLifecycleEvent, ClaudeLifecycleInvocation,
    ClaudeLifecycleOutcome, ClaudeToolDecision, ClaudeToolHooks,
};

pub use nanocode_agent_core::ClaudeModel;

mod deadline;
pub use deadline::Deadline;
mod notification;

mod agent;
pub use agent::{
    Claude, ClaudeBuilder, ClaudeCheckpointView, ClaudeNestedToolUpdate, ClaudeToolInvocation,
    ClaudeToolProgress, ClaudeToolReply, ClaudeTools, DEFAULT_COMPACTION_RESERVED_TOKENS,
    DEFAULT_OUTPUT_CONTINUATIONS, DEFAULT_REFUSAL_CONTINUATIONS, Escalation, EscalationTrigger,
    RefusalFallbackScope, ThinkingRetention, decode_checkpoint, decode_session_checkpoint,
    default_auto_compact_token_limit, default_context_window_tokens, rewind_checkpoint,
    session_checkpoint, web_search_tool,
};

#[cfg(nanocode_gates_only)]
pub(crate) use nanocode_agent_config::gates_durability as durability_rt;
#[cfg(not(nanocode_gates_only))]
pub(crate) use nanocode_durability as durability_rt;
#[cfg(not(nanocode_gates_only))]
pub mod durability;
#[cfg(nanocode_gates_only)]
#[path = "durability/gates_mod.rs"]
pub mod durability;
pub mod formats;
#[doc(hidden)]
pub mod session;
#[doc(hidden)]
pub mod sim;

pub mod execution;

#[cfg(not(target_family = "wasm"))]
mod claude_bash;
#[cfg(not(target_family = "wasm"))]
mod claude_files;
mod claude_output;
mod claude_tools;
pub use claude_tools::install_shared_tools;
mod code_mode_policy;
pub use code_mode_policy::HAND_TOOLS;
mod host_tools;
pub use host_tools::{host_file_tools, host_tools};
#[cfg(not(target_family = "wasm"))]
mod defaults;
#[cfg(not(target_family = "wasm"))]
pub use defaults::{
    HandFiles, hand_tools, hand_tools_with, install_default_tools,
    install_default_tools_with_executor, install_default_tools_with_process_routes,
    install_default_tools_with_runner_pool, runner_tools, runner_tools_with_executor,
};

pub use nanocode_backend_claude_tools::tools;

mod runtime;
pub use runtime::ClaudeHarness;

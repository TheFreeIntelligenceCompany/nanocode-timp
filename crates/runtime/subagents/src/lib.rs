mod coordination;
pub use coordination::{BoardAgents, Coordination};
#[cfg(feature = "board")]
mod board;
#[cfg(feature = "board")]
pub use board::{
    BoardCoordination, BoardStats, DISPATCH_LABEL, DISPATCH_POLL_MS, DISPATCH_POSTER,
    DISPATCH_ROLE, Dispatching, ENTRIES_MAX, HostedView, MAX_WORKER_BOARDS, SETTLED_MAX, bounded,
    dispatch_policy, dispatch_scope,
};
mod capacity;
pub use capacity::SpawnQueued;
mod diagnostics;
mod durable;
pub mod facts;
pub use durable::{
    MemorySubagentStore, RestoreReport, SubagentStore, SubagentStoreFuture, checkpoint_key,
};

pub use diagnostics::{CompletionError, CompletionErrorCode};
mod authority;
mod harness;
mod message;
mod model;
mod platform;
mod policy;
#[cfg(feature = "board")]
mod pool;
#[cfg(feature = "board")]
pub use pool::{Ended, PoolClock, SubagentPool};
mod roster;
mod routing;
mod runtime;
pub mod sim;
pub use authority::{AuthorityError, RootAgentAuthority};
pub use policy::{SpawnPolicy, SpawnPolicyError, SpawnProvider};
pub use roster::{SubagentNode, SubagentRoster};
pub use routing::{SpawnDecision, SpawnRoute, SpawnRouter};
mod task_tree;
mod tools;

pub use model::{
    AgentContext, AgentDescriptor, AgentId, AgentMessage, AgentMessageUpdate, AgentStatus,
    AgentThread, AgentUpdate, MessageDeliveryState, MessageDisposition, MessageId, MessagePriority,
    MessagePurpose, MessageSender, ScopedAgentUpdate, SubagentRuntimeId, ThreadId,
};
pub use runtime::{
    AgentDirectoryEntry, AgentSummary, COMPLETION_INSTRUCTIONS_LEAD, CompletionPrompt,
    CompletionStatus, MessageReceipt, ParentResolver, PendingTurnResolver, ProvidersLoader,
    Registry, Restoration, RunningSubagents, SessionReleased, SubagentActivity, SubagentCompletion,
    SubagentControl, channel, completion_continuation_prompt, completion_retry_delay,
    parse_completion_prompt, resumable_sessions,
    completion_coalesce_delay_for_sim,
};
pub use tools::{
    AgentStartReport, AgentTask, AgentToolResult, install_tools, list_facts, reopen_facts, start_agent,
    start_agent_called, start_agent_with, start_agents, start_agents_observed, start_fork_agent,
};

pub const DEFAULT_MAX_SUBAGENTS: usize = usize::MAX;

pub use nanocode_durability_core::COMPLETION_REQUEST_PREFIX;

pub const DEFAULT_MAX_RESIDENT_SUBAGENTS: usize = 16;

pub const DURABLE_MAX_RESIDENT_SUBAGENTS: usize = 2;

pub use tools::{install_claude_tools, install_direct_claude_tools, install_direct_tools};

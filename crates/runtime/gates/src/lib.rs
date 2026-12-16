pub mod cells;
mod compact;
mod effects;
mod extract;
mod facts;
mod input;
mod kept;
mod open;
mod roots;
pub mod sim;
mod task;
mod turns;
mod waypoints;
mod writer;

pub use compact::Window;
pub use effects::{GateEffects, Tools, Workspace};
pub use extract::{Decided, Extract, Extracted, Intended, Messages, Summarized, Used, used};
pub use facts::{GateConfig, GateFactLog, GateFacts, GateStateStore, SharedGates};
pub use input::{framed_turn, prompt_id, unframed, unframed_slices};
pub use open::{Recovery, UNKNOWN_OUTCOME, Unresolved};
pub use roots::GateRoots;
pub use task::GateTask;
pub use turns::{IndexedTurn, TurnIndex};
pub use writer::{Batch, GateSession, GatesError, Policy, Resumable};

#[cfg(not(target_family = "wasm"))]
pub type GateFuture<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;
#[cfg(target_family = "wasm")]
pub type GateFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + 'a>>;

const _: () = assert!(nanocode_gatelog::ID_BYTES == nanocode_tool_contracts::EFFECT_KEY_BYTES);

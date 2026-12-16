#[doc(hidden)]
pub(crate) mod compaction;
pub use compaction::CONTEXT_WINDOW_TRUNCATED_OUTPUT_MESSAGE;
#[doc(hidden)]
pub(crate) mod context;

mod builder;
mod response;
#[doc(hidden)]
pub(crate) mod state;
pub mod working_state;

pub use builder::{ResponseTurn, Session, SessionBuildError, SessionBuilder};
pub use compaction::{
    estimate_item_tokens, install_history_with_provenance, is_summary_message,
    truncate_middle_with_token_budget,
};
pub use context::{
    TOOL_OUTPUT_TOKEN_LIMIT, folded_item, truncated_output, with_serialization_allowance,
};
pub use response::{
    CompletedCompaction, CompletedResponse, Response, ResponseError, ResponseErrorKind,
    ResponseInput,
};
pub use state::{SessionId, SessionIdError};

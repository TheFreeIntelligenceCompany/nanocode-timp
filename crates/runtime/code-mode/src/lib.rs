#![deny(rustdoc::broken_intra_doc_links)]
#![cfg_attr(target_family = "wasm", allow(clippy::module_name_repetitions))]

#[cfg(any(not(target_family = "wasm"), feature = "local-cells"))]
pub mod code_mode;

#[path = "code_mode/description.rs"]
pub mod code_mode_description;

pub mod code_mode_order;

#[path = "code_mode/spec.rs"]
pub mod code_mode_spec;

pub mod embedded;
pub mod remote;
pub mod sim;
mod toolset;

pub use nanocode_image as image;
pub use nanocode_tools::tool;
pub use toolset::{CodeModeToolObservation, CodeModeToolset, shared_tool_metadata};

pub mod contract {
    pub use nanocode_tool_contracts::{
        CellGate, DEFAULT_TOOL_OUTPUT_TOKENS, HistorySource, SharedHistory, Tool, ToolContext,
        ToolDefinition, ToolError, ToolInput, ToolInputError, ToolOutput, ToolOutputBody,
        ToolCallFuture, ToolOutputContent, ToolOutputWire, ToolProcessTraceWire, ToolResult,
    };
}

pub use contract::{
    Tool, ToolContext, ToolDefinition, ToolInput, ToolOutput, ToolOutputBody, ToolOutputContent,
    ToolResult,
};

#[cfg(all(target_family = "wasm", not(feature = "local-cells")))]
pub mod code_mode {
    #[expect(
        dead_code,
        reason = "the local cell runtime reads the replay internals that host cells leave unused"
    )]
    mod replay;

    pub use crate::code_mode_description::ExecLayout;
    pub use crate::code_mode_spec::{
        exec_spec, exec_spec_budgeted, exec_spec_with, exec_spec_yielding, source_budgeted,
        source_with_options, source_yielding, wait_budgeted, wait_spec, wait_spec_with,
        wait_spec_yielding, wait_yielding,
    };
    pub use crate::embedded::{
        CodeModeCell, CodeModeExecution, CodeModeNotification, CodeModeObserver, CodeModeUpdate,
        NestedToolCall,
    };
    pub use crate::{CodeModeToolObservation, CodeModeToolset};
    pub use nanocode_cell_journal::JournalEntry;
    pub use replay::{
        CELL_JOURNAL_VERSION, CellHold, CellJournal, CellJournalHeader, CellJournalSink,
        CellJournalState, CellJournalUpdate, CellJournals, JournaledCall, JournaledCallState,
        MovedCells, PendingRestore,
    };

    fn spawn(future: impl std::future::Future<Output = ()> + 'static) {
        nanocode_platform::spawn_local(future);
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "replay shares the fallible owner spawn of the local cell runtime"
    )]
    fn spawn_owner(
        future: impl std::future::Future<Output = ()> + 'static,
    ) -> std::io::Result<()> {
        nanocode_platform::spawn_local(future);
        Ok(())
    }

    async fn answer<R>(
        mut reply: nanocode_sync::oneshot::Sender<R>,
        work: impl std::future::Future<Output = R>,
    ) {
        if reply.is_closed() {
            return;
        }
        let output = {
            let work = std::pin::pin!(work);
            let abandoned = std::pin::pin!(reply.closed());
            match nanocode_sync::future::select(work, abandoned).await {
                nanocode_sync::future::Either::Left((output, _)) => Some(output),
                nanocode_sync::future::Either::Right(_) => None,
            }
        };
        if let Some(output) = output {
            let _ = reply.send(output);
        }
    }
}

#[doc(hidden)]
pub mod __private {
    pub use nanocode_tools::__private::*;
}

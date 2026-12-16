#[cfg(all(feature = "codex", not(nanocode_claude_only)))]
pub use nanocode_backend_codex::tools::*;
#[cfg(all(
    feature = "code-mode",
    not(nanocode_gates_only),
    any(not(target_family = "wasm"), feature = "local-cells")
))]
pub use nanocode_code_mode::code_mode::{cell_memory, set_cell_memory, set_interrupt_checks};

#[cfg(all(target_family = "wasm", not(nanocode_gates_only)))]
pub use nanocode_tool_runtime::mcp;
#[cfg(all(not(target_family = "wasm"), not(nanocode_gates_only)))]
pub use nanocode_tool_runtime::{
    ForegroundOutput, ambient_sensitive_environment, mcp, remote, run_bash, shell,
};

#[cfg(all(
    not(target_family = "wasm"),
    feature = "codex",
    not(nanocode_claude_only)
))]
pub mod attachment {
    pub use nanocode_tool_runtime::attachment::*;

    use nanocode_tool_runtime::Tools;

    pub fn run_runner(
        config: RunnerConfig,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), AttachmentError>> + Send>>
    {
        Box::pin(async move {
            let tools = Tools::builder()
                .without_defaults()
                .build()
                .map_err(|error| AttachmentError::Catalog(error.to_string().into()))?;
            run_runner_with_tools(config, tools).await
        })
    }

    pub fn run_runner_with_tools(
        config: RunnerConfig,
        tools: Tools,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), AttachmentError>> + Send>>
    {
        nanocode_agent_host::run_runner_with_workspace_tools(config, tools, |workspace| {
            nanocode_backend_codex::tools::WorkspaceTools::with_jobs(workspace).into_source()
        })
    }
}

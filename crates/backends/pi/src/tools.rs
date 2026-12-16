use crate::types::{PiContent, PiToolSpec};
use nanocode_backend_pi_tools::{
    Engine, LocalFiles, NAMES, ToolRunOutput, description, parameters,
};
use nanocode_process_contracts::{FileHost, SessionEnvironment, ShellExecutor};
use nanocode_tool_contracts::{
    Tool, ToolContext, ToolDefinition, ToolInput, ToolOutput, ToolResult,
};
use nanocode_tool_contracts::{ToolOutputBody, ToolOutputContent};
use nanocode_tool_host::{Tools, ToolsBuildError};
use nanocode_types::ImageDetail;
use serde_json::Value;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

pub const HAND_TOOLS: [&str; 4] = NAMES;

#[derive(Clone)]
struct PiTool {
    name: &'static str,
    definition: ToolDefinition,
    engine: Engine,
}

impl PiTool {
    fn new(name: &'static str, engine: Engine) -> Result<Self, ToolsBuildError> {
        let desc = description(name).ok_or_else(|| {
            ToolsBuildError::HostInitialization(format!("unknown Pi tool {name:?}"))
        })?;
        let params = parameters(name).ok_or_else(|| {
            ToolsBuildError::HostInitialization(format!("missing Pi tool schema {name:?}"))
        })?;
        Ok(Self {
            name,
            definition: ToolDefinition::function(name, desc, params),
            engine,
        })
    }
}

impl Tool for PiTool {
    fn definition(&self) -> ToolDefinition {
        self.definition.clone()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        matches!(self.name, "read")
    }

    #[cfg(not(target_family = "wasm"))]
    fn execute<'life0, 'life1, 'async_trait>(
        &'life0 self,
        input: ToolInput,
        context: ToolContext<'life1>,
    ) -> Pin<Box<dyn Future<Output = ToolResult> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.run_inner(input, context).await })
    }

    #[cfg(target_family = "wasm")]
    fn execute<'life0, 'life1, 'async_trait>(
        &'life0 self,
        input: ToolInput,
        context: ToolContext<'life1>,
    ) -> Pin<Box<dyn Future<Output = ToolResult> + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.run_inner(input, context).await })
    }
}

impl PiTool {
    async fn run_inner(&self, input: ToolInput, context: ToolContext<'_>) -> ToolResult {
        let args: Value = input.decode_json()?;
        let session = context.session_id().to_owned();
        let environment = SessionEnvironment::new(session.clone(), context.root_session_id());
        match self
            .engine
            .run(Some(&environment), &session, self.name, &args)
            .await
        {
            Ok(ToolRunOutput::Text(text)) => Ok(ToolOutput::text(text)),
            Ok(ToolRunOutput::Image {
                text,
                mime,
                data_base64,
            }) => Ok(ToolOutput::content(vec![
                ToolOutputContent::InputText { text },
                ToolOutputContent::InputImage {
                    image_url: format!("data:{mime};base64,{data_base64}"),
                    detail: ImageDetail::Auto,
                },
            ])),
            Err(error) => Ok(ToolOutput::error(error)),
        }
    }
}

pub fn host_tools(
    workspace: PathBuf,
    files: Arc<dyn FileHost>,
    shell: Arc<dyn ShellExecutor>,
) -> Result<Tools, ToolsBuildError> {
    let engine = Engine::new(shell, files, workspace);
    let mut builder = Tools::builder().without_defaults();
    for name in HAND_TOOLS {
        builder = builder.tool(PiTool::new(name, engine.clone())?);
    }
    builder.build()
}

pub fn local_tools(
    workspace: PathBuf,
    shell: Arc<dyn ShellExecutor>,
) -> Result<Tools, ToolsBuildError> {
    host_tools(workspace, Arc::new(LocalFiles), shell)
}

#[must_use]
pub fn builtin_tool_specs() -> Vec<PiToolSpec> {
    HAND_TOOLS
        .iter()
        .filter_map(|name| {
            Some(PiToolSpec {
                name: (*name).to_owned(),
                description: description(name)?.to_owned(),
                parameters: parameters(name)?,
            })
        })
        .collect()
}

#[must_use]
pub fn tool_output_to_pi_content(output: &ToolOutput) -> (Vec<PiContent>, bool) {
    let is_error = !output.success;
    let mut content = Vec::new();
    match &output.output {
        ToolOutputBody::Text(text) => {
            content.push(PiContent::Text { text: text.clone() });
        }
        ToolOutputBody::Content(items) => {
            for item in items {
                match item {
                    ToolOutputContent::InputText { text } => {
                        if !text.is_empty() {
                            content.push(PiContent::Text { text: text.clone() });
                        }
                    }
                    ToolOutputContent::InputImage { image_url, .. } => {
                        if let Some(rest) = image_url.strip_prefix("data:")
                            && let Some((mime_part, data)) = rest.split_once(";base64,")
                        {
                            content.push(PiContent::Image {
                                mime_type: mime_part.to_owned(),
                                data: data.to_owned(),
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    if content.is_empty() {
        content.push(PiContent::Text {
            text: String::new(),
        });
    }
    (content, is_error)
}

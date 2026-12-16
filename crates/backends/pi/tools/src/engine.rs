use crate::read::ReadOutput;
use nanocode_process_contracts::{FileHost, SessionEnvironment, ShellExecutor};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolRunOutput {
    Text(String),
    Image {
        text: String,
        mime: &'static str,
        data_base64: String,
    },
}

#[derive(Clone)]
pub struct Engine {
    shell: Arc<dyn ShellExecutor>,
    files: Arc<dyn FileHost>,
    workspace: PathBuf,
}

impl Engine {
    #[must_use]
    pub fn new(
        shell: Arc<dyn ShellExecutor>,
        files: Arc<dyn FileHost>,
        workspace: PathBuf,
    ) -> Self {
        Self {
            shell,
            files,
            workspace,
        }
    }

    #[must_use]
    pub const fn workspace(&self) -> &PathBuf {
        &self.workspace
    }

    pub async fn run(
        &self,
        environment: Option<&SessionEnvironment>,
        caller: &str,
        name: &str,
        args: &Value,
    ) -> Result<ToolRunOutput, String> {
        match name {
            "read" => match crate::read::run(self.files.as_ref(), &self.workspace, args).await? {
                ReadOutput::Text(text) => Ok(ToolRunOutput::Text(text)),
                ReadOutput::Image {
                    text,
                    mime,
                    data_base64,
                } => Ok(ToolRunOutput::Image {
                    text,
                    mime,
                    data_base64,
                }),
            },
            "write" => crate::write::run(self.files.as_ref(), &self.workspace, args)
                .await
                .map(ToolRunOutput::Text),
            "edit" => crate::edit::run(self.files.as_ref(), &self.workspace, args)
                .await
                .map(ToolRunOutput::Text),
            "bash" => crate::bash::run(
                self.shell.as_ref(),
                self.files.as_ref(),
                &self.workspace,
                environment,
                caller,
                args,
            )
            .await
            .map(ToolRunOutput::Text),
            other => Err(format!("Unknown Pi tool: {other}")),
        }
    }
}

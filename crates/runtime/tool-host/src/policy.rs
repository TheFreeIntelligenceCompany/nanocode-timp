use std::sync::Arc;

use nanocode_code_mode::CodeModeToolObservation;
use nanocode_tools::{ToolDefinition, ToolOutputContent};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FileAccess {
    Read(String),
    Write(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkspaceToolRouting {
    ProcessStart,
    ProcessInput,
    Path,
    Patch,
    Shell,
    File,
}

impl WorkspaceToolRouting {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProcessStart => "process_start",
            Self::ProcessInput => "process_input",
            Self::Path => "path",
            Self::Patch => "patch",
            Self::Shell => "shell",
            Self::File => "file",
        }
    }

    #[must_use]
    pub fn from_wire(value: &str) -> Option<Self> {
        [
            Self::ProcessStart,
            Self::ProcessInput,
            Self::Path,
            Self::Patch,
            Self::Shell,
            Self::File,
        ]
        .into_iter()
        .find(|routing| routing.as_str() == value)
    }
}

pub trait CodeModeToolPolicy: Send + Sync {
    fn direct_host_tool(&self, _name: &str) -> bool {
        false
    }

    fn hidden_host_tool(&self, _name: &str) -> bool {
        false
    }

    fn workspace_routing(&self, _name: &str) -> Option<WorkspaceToolRouting> {
        None
    }

    fn file_access(&self, _name: &str, _input: &serde_json::Value) -> Vec<FileAccess> {
        Vec::new()
    }

    fn append_observation_content(
        &self,
        _calls: &[CodeModeToolObservation<'_>],
        _content: &mut Vec<ToolOutputContent>,
    ) {
    }

    fn session_notices(&self, _session_id: &str) -> Vec<String> {
        Vec::new()
    }

    fn session_notice<'a>(&'a self, _session_id: &'a str) -> crate::embedded::HostFuture<'a, ()> {
        Box::pin(std::future::pending())
    }

    fn session_busy(&self, _session_id: &str) -> bool {
        false
    }

    fn close_session<'a>(&'a self, _session_id: &'a str) -> crate::embedded::HostFuture<'a, ()> {
        Box::pin(std::future::ready(()))
    }

    fn running_output<'a>(
        &'a self,
        _call_id: &'a str,
    ) -> crate::embedded::HostFuture<'a, Option<String>> {
        Box::pin(std::future::ready(None))
    }

    fn returns_within(
        &self,
        _name: &str,
        _input: &serde_json::Value,
    ) -> Option<std::time::Duration> {
        None
    }

    fn code_mode_definition(&self, _definition: &ToolDefinition) -> Option<ToolDefinition> {
        None
    }
}

pub(crate) fn code_mode_definition(
    policies: &[Arc<dyn CodeModeToolPolicy>],
    definition: ToolDefinition,
) -> ToolDefinition {
    policies
        .iter()
        .find_map(|policy| policy.code_mode_definition(&definition))
        .unwrap_or(definition)
}

pub(crate) fn augment_direct_definition(
    policies: &[Arc<dyn CodeModeToolPolicy>],
    mut definition: ToolDefinition,
) -> ToolDefinition {
    let Some(nested) = policies
        .iter()
        .find_map(|policy| policy.code_mode_definition(&definition))
    else {
        return crate::code_mode_description::augment_definition_for_code_mode(definition);
    };
    let augmented = crate::code_mode_description::augment_definition_for_code_mode(nested);
    match &mut definition {
        ToolDefinition::Function { description, .. }
        | ToolDefinition::Custom { description, .. } => {
            *description = Arc::from(augmented.description());
        }
        ToolDefinition::Namespace { .. }
        | ToolDefinition::ToolSearch { .. }
        | ToolDefinition::WebSearch { .. } => {}
    }
    definition
}

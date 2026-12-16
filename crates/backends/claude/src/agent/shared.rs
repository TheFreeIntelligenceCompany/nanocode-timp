use std::sync::Arc;

use nanocode_agent_core::{NanocodeError, Result};
use nanocode_tool_host::{Tool, ToolContext, ToolInput};
use serde_json::Value;

use super::{ClaudeToolInvocation, ClaudeToolReply, Handler};
use crate::ToolDefinition;

pub(super) fn bridge<T: Tool>(tool: T) -> Result<(ToolDefinition, Handler)> {
    bridge_shared(Arc::new(tool))
}

pub(super) fn bridge_shared(tool: Arc<dyn Tool>) -> Result<(ToolDefinition, Handler)> {
    let shared = tool.definition();
    let parameters = shared.parameters().ok_or_else(|| {
        NanocodeError::InvalidRequest(format!(
            "Claude can only call function tools; `{}` is not one",
            shared.name()
        ))
    })?;

    let description = shared.description().to_owned();
    let definition = ToolDefinition {
        name: shared.name().to_owned(),
        description: description.into(),
        input_schema: parameters.clone(),
        strict: None,
        defer_loading: false,
        cache_control: None,
    };
    let handler: Handler = Arc::new(move |input, invocation| {
        let tool = Arc::clone(&tool);
        Box::pin(async move { execute(&*tool, input, &invocation).await })
    });
    Ok((definition, handler))
}

async fn execute<T: Tool + ?Sized>(
    tool: &T,
    input: Value,
    invocation: &ClaudeToolInvocation,
) -> std::result::Result<ClaudeToolReply, String> {
    let raw = serde_json::value::to_raw_value(&input).map_err(|error| error.to_string())?;
    let context = ToolContext::new(
        &invocation.model,
        &invocation.session_id,
        &invocation.call_id,
        &[],
        usize::MAX,
    )
    .with_root_session_id(Some(&invocation.root_session_id))
    .with_turn_id(Some(&invocation.turn_id))
    .with_host_context(invocation.host_context.as_deref())
    .with_instruction_revision(invocation.instruction_revision);
    let output = tool
        .execute(ToolInput::Function(raw), context)
        .await
        .map_err(|error| error.to_string())?
        .into_wire()
        .map_err(|error| error.to_string())?;
    let decode = |value: Option<Box<serde_json::value::RawValue>>| {
        value
            .map(|value| serde_json::from_str(value.get()))
            .transpose()
            .map_err(|error| error.to_string())
    };
    Ok(crate::claude_tools::reply(
        output.output,
        output.success,
        decode(output.metadata)?,
        decode(output.structured_result)?,
    ))
}

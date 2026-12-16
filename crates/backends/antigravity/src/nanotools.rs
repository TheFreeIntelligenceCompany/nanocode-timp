use nanocode_agent_core::events::{AgentEventKind, AgentEventPublisher};
use nanocode_backend_antigravity_client::{InlineData, Json, Part};
use nanocode_backend_antigravity_tools::READ_FILE_CLAUDE;
use nanocode_tool_host::contract::{ToolOutputBody, ToolOutputContent};
use nanocode_tool_host::embedded::{CodeModeObserver, CodeModeUpdate, OwnedToolContext};
use nanocode_tool_host::runtime::ToolRuntime;
use nanocode_tool_host::{CodeModeToolPolicy, ToolContext, ToolDefinition, ToolInput, Tools};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

const HAND_RETRY: Duration = Duration::from_secs(2);

pub struct NanoTools {
    runtime: ToolRuntime,
    session: String,
    routes: BTreeMap<String, Route>,
    builtins: BTreeSet<String>,
    policies: Vec<Arc<dyn CodeModeToolPolicy>>,
    hold: Duration,
    pub declarations: Vec<String>,
}

pub struct Notices {
    pub notices: Vec<String>,
    pub busy: bool,
    pub unavailable: bool,
}

pub(crate) struct ToolCallOutput {
    pub(crate) text: String,
    pub(crate) parts: Vec<Part>,
    pub(crate) truncated: bool,
}

impl ToolCallOutput {
    fn error(text: String) -> Self {
        Self {
            text,
            parts: Vec::new(),
            truncated: false,
        }
    }
}

#[derive(Clone)]
enum Route {
    Function(String),
    Exec,
    Wait,
    Freeform(String),
}

struct Observer<'a> {
    events: &'a AgentEventPublisher,
    parent_call_id: &'a str,
    model_call_index: u64,
}

impl<'a> Observer<'a> {
    fn parent<'b>(&self, call_id: &'b str) -> &'b str
    where
        'a: 'b,
    {
        call_id
            .rsplit_once("/code-")
            .map_or(self.parent_call_id, |(parent, _)| parent)
    }
}

impl CodeModeObserver for Observer<'_> {
    fn update(&mut self, update: CodeModeUpdate<'_>) {
        match update {
            CodeModeUpdate::NestedCallStarted {
                call_id,
                name,
                input,
            } => {
                let parent = self.parent(call_id);
                crate::driver::emit(
                    self.events,
                    AgentEventKind::ToolCall,
                    json!({
                        "call_id": call_id,
                        "parent_call_id": parent,
                        "tool": name,
                        "arguments": input,
                        "model_call_index": self.model_call_index,
                    }),
                );
            }
            CodeModeUpdate::NestedCallCompleted(call) => {
                let mut payload = json!({
                    "call_id": call.call_id,
                    "tool": call.name,
                    "status": if call.success { "completed" } else { "failed" },
                    "duration_ns": call.duration_ns,
                    "started_after_ns": call.started_after_ns,
                    "result": call.output,
                });
                if !crate::sim::mutated(crate::sim::Mutation::NestedResultUnparented) {
                    payload["parent_call_id"] = json!(self.parent(&call.call_id));
                }
                if !call.structured_result.is_null() {
                    payload["structured_result"] = call.structured_result.clone();
                }
                crate::driver::emit(self.events, AgentEventKind::ToolResult, payload);
            }
            CodeModeUpdate::Notification(notification) => {
                crate::driver::emit(
                    self.events,
                    AgentEventKind::ToolNotification,
                    json!({
                        "call_id": notification.call_id,
                        "text": notification.text,
                    }),
                );
            }
        }
    }
}

enum Builtin {
    Pinned(&'static str),
    Wrapped,
}

fn builtin(
    name: &str,
    description: &str,
    parameters: &Value,
    claude_read_file: bool,
) -> Option<Builtin> {
    let pinned = nanocode_backend_antigravity_tools::declaration(name)?;
    let parsed: Value = serde_json::from_str(pinned).ok()?;
    if parsed["description"].as_str() != Some(description) {
        return None;
    }
    if crate::tools::normalize_schema(parsed["parameters"].clone()) != *parameters {
        return Some(Builtin::Wrapped);
    }
    Some(Builtin::Pinned(
        match name == "read_file" && claude_read_file {
            true => READ_FILE_CLAUDE.trim_end(),
            false => pinned,
        },
    ))
}

fn declaration(name: &str, description: &str, schema: Value) -> String {
    Json::object([
        ("name", Json::str(name)),
        ("description", Json::str(description)),
        ("parametersJsonSchema", Json::sorted(&schema)),
    ])
    .encode()
}

fn exec_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "code": {"type": "string", "description": "JavaScript source to evaluate."},
            "yield_time_ms": {"type": "number", "description": "How long to wait before a script that is still running yields."},
            "max_output_tokens": {"type": "number", "description": "Token budget for this call's direct results."}
        },
        "required": ["code"]
    })
}

impl NanoTools {
    pub fn new(runtime: ToolRuntime, tools: &Tools, session: &str, claude_read_file: bool) -> Self {
        let mut routes = BTreeMap::new();
        let mut builtins = BTreeSet::new();
        let mut builtin_declarations = Vec::new();
        let mut extra_declarations = Vec::new();
        let mut raw_declarations = Vec::new();
        let shuffled = crate::sim::mutated(crate::sim::Mutation::ToolsOrderShuffled);
        let mut add = |name: String, declared: String, route: Route, is_builtin: bool| {
            if routes.contains_key(&name) {
                return;
            }
            if shuffled {
                raw_declarations.push(declared);
            } else if is_builtin {
                builtin_declarations.push(declared);
            } else {
                extra_declarations.push((name.clone(), declared));
            }
            routes.insert(name, route);
        };
        for definition in flatten(runtime.model_specs(session)) {
            match definition {
                ToolDefinition::Function {
                    name,
                    description,
                    parameters,
                    ..
                } => {
                    let schema =
                        serde_json::to_value(&parameters).unwrap_or(json!({"type": "object"}));
                    let found = builtin(&name, &description, &schema, claude_read_file);
                    let is_builtin = found.is_some();
                    if is_builtin {
                        builtins.insert(name.to_string());
                    }
                    let declared = match found {
                        Some(Builtin::Pinned(pinned)) => pinned.to_owned(),
                        Some(Builtin::Wrapped) | None => declaration(&name, &description, schema),
                    };
                    let route = match &*name {
                        "wait" => Route::Wait,
                        _ => Route::Function(name.to_string()),
                    };
                    add(name.to_string(), declared, route, is_builtin);
                }
                ToolDefinition::Custom {
                    name, description, ..
                } => {
                    if &*name == "exec" {
                        let declared = declaration(&name, &description, exec_schema());
                        add(name.to_string(), declared, Route::Exec, false);
                    } else {
                        let declared = declaration(
                            &name,
                            &description,
                            json!({
                                "type": "OBJECT",
                                "properties": {
                                    "input": {
                                        "type": "STRING",
                                        "description": "Raw freeform input for the tool."
                                    }
                                },
                                "required": ["input"]
                            }),
                        );
                        add(
                            name.to_string(),
                            declared,
                            Route::Freeform(name.to_string()),
                            false,
                        );
                    }
                }
                _ => {}
            }
        }
        let declarations = if shuffled {
            raw_declarations
        } else {
            extra_declarations.sort_by(|left, right| left.0.cmp(&right.0));
            builtin_declarations
                .extend(extra_declarations.into_iter().map(|(_, declared)| declared));
            builtin_declarations
        };
        Self {
            runtime,
            session: session.to_owned(),
            routes,
            builtins,
            policies: tools.code_mode_policies(),
            hold: tools
                .cell_yield()
                .filter(|hold| !hold.is_zero())
                .unwrap_or(nanocode_tool_host::code_mode_spec::DEFAULT_YIELD),
            declarations,
        }
    }

    pub fn handles(&self, name: &str) -> bool {
        self.routes.contains_key(name)
    }

    pub(crate) fn is_cell(&self, name: &str) -> bool {
        matches!(self.routes.get(name), Some(Route::Exec))
    }

    pub fn is_code_mode(&self, name: &str) -> bool {
        matches!(self.routes.get(name), Some(Route::Exec | Route::Wait))
    }

    pub(crate) fn has_code_mode(&self) -> bool {
        !crate::sim::mutated(crate::sim::Mutation::CodeModeReminded)
            && matches!(self.routes.get("exec"), Some(Route::Exec))
    }

    pub async fn call(
        &self,
        name: &str,
        args: &Value,
        context: ToolContext<'_>,
        events: &AgentEventPublisher,
        model_call_index: u64,
    ) -> std::result::Result<ToolCallOutput, ToolCallOutput> {
        let route = self
            .routes
            .get(name)
            .cloned()
            .ok_or_else(|| ToolCallOutput::error(format!("unknown tool {name:?}")))?;
        let mut observer = Observer {
            events,
            parent_call_id: context.call_id(),
            model_call_index,
        };
        match route {
            Route::Exec => {
                let Some(source) = args.get("code").and_then(Value::as_str) else {
                    return Err(ToolCallOutput::error(
                        "exec requires a string 'code' argument".to_owned(),
                    ));
                };
                let code = nanocode_tool_host::code_mode::source_with_options(
                    source,
                    args.get("yield_time_ms"),
                    args.get("max_output_tokens"),
                )
                .map_err(ToolCallOutput::error)?;
                let execution = self
                    .runtime
                    .execute_code_owned_with_updates(
                        &code,
                        OwnedToolContext::from_context(context),
                        &mut observer,
                    )
                    .await
                    .map_err(|error| ToolCallOutput::error(error.to_string()))?;
                rendered(execution)
            }
            Route::Freeform(target) => {
                let Some(input) = args.get("input").and_then(Value::as_str) else {
                    return Err(ToolCallOutput::error(format!(
                        "{target} requires a string 'input' argument"
                    )));
                };
                let output = self
                    .runtime
                    .execute_tool(&target, ToolInput::Freeform(input.to_owned()), context)
                    .await
                    .map_err(|error| ToolCallOutput::error(error.to_string()))?;
                let (text, parts) = body_parts(&output.output);
                let result = ToolCallOutput {
                    text,
                    parts,
                    truncated: false,
                };
                match output.success {
                    true => Ok(result),
                    false => Err(result),
                }
            }
            Route::Wait => {
                let execution = self
                    .runtime
                    .wait_for_code_with_updates(&args.to_string(), context, &mut observer)
                    .await
                    .map_err(|error| ToolCallOutput::error(error.to_string()))?;
                rendered(execution)
            }
            Route::Function(target) => {
                let raw = serde_json::value::to_raw_value(args)
                    .map_err(|error| ToolCallOutput::error(error.to_string()))?;
                let output = self
                    .runtime
                    .execute_tool(&target, ToolInput::Function(raw), context)
                    .await
                    .map_err(|error| ToolCallOutput::error(error.to_string()))?;
                let (text, parts) = body_parts(&output.output);
                let result = ToolCallOutput {
                    text,
                    parts,
                    truncated: false,
                };
                match output.success {
                    true => Ok(result),
                    false => Err(result),
                }
            }
        }
    }
}

impl NanoTools {
    pub fn begin_turn(&self) {
        self.runtime.control().begin_turn();
    }

    pub async fn preempt_turn(&self) {
        self.runtime.control().preempt_turn().await;
    }

    pub fn settle_preempt(&self) {
        self.runtime.control().settle_preempt();
    }

    pub async fn cancel_turn(&self) {
        self.runtime.control().cancel_turn().await;
    }

    pub async fn shutdown(&self) {
        self.runtime.control().cancel().await;
        if !crate::sim::mutated(crate::sim::Mutation::CloseSkipped) {
            self.runtime.close_session(&self.session).await;
        }
    }

    pub fn is_builtin(&self, name: &str) -> bool {
        self.builtins.contains(name)
    }

    pub async fn notices(&self, wait: bool) -> Notices {
        let (mut notices, mut busy) = self.local();
        if wait && notices.is_empty() && busy {
            let waits = self
                .policies
                .iter()
                .map(|policy| policy.session_notice(&self.session))
                .collect::<Vec<_>>();
            nanocode_sync::select! {
                _ = nanocode_sync::future::select_all(waits) => {}
                () = nanocode_platform::sleep(self.hold) => {}
            }
            (notices, busy) = self.local();
        }
        let hold = match wait && notices.is_empty() && !busy {
            true => self.hold,
            false => Duration::ZERO,
        };
        let unavailable = match self.runtime.hand_notices(&self.session, hold).await {
            Ok(hand) => {
                notices.extend(hand.notices);
                busy |= hand.busy;
                false
            }
            Err(_) => {
                if wait {
                    nanocode_platform::sleep(self.hold.min(HAND_RETRY)).await;
                }
                true
            }
        };
        Notices {
            notices,
            busy: busy && !crate::sim::mutated(crate::sim::Mutation::BusyIgnored),
            unavailable,
        }
    }

    fn local(&self) -> (Vec<String>, bool) {
        let notices = self
            .policies
            .iter()
            .flat_map(|policy| policy.session_notices(&self.session))
            .collect();
        let busy = self
            .policies
            .iter()
            .any(|policy| policy.session_busy(&self.session));
        (notices, busy)
    }

    pub async fn abandon(
        &self,
        call_id: &str,
    ) -> std::result::Result<Option<nanocode_tool_host::ToolOutput>, String> {
        self.runtime.abandon(call_id).await
    }

    pub async fn recover(
        &self,
        name: &str,
        context: ToolContext<'_>,
    ) -> Option<std::result::Result<ToolCallOutput, ToolCallOutput>> {
        match self.routes.get(name)? {
            Route::Exec | Route::Wait => {
                let execution = self.runtime.recover_code(context).await.ok()??;
                Some(rendered(execution))
            }
            Route::Function(target) | Route::Freeform(target) => {
                let output = self.runtime.recover_tool(target, context).await?;
                let (text, parts) = body_parts(&output.output);
                let result = ToolCallOutput {
                    text,
                    parts,
                    truncated: false,
                };
                Some(match output.success {
                    true => Ok(result),
                    false => Err(result),
                })
            }
        }
    }
}

fn flatten(definitions: Vec<ToolDefinition>) -> Vec<ToolDefinition> {
    let mut flat = Vec::new();
    for definition in definitions {
        match definition {
            ToolDefinition::Namespace {
                name: namespace,
                tools,
                ..
            } => {
                for mut tool in tools {
                    match &mut tool {
                        ToolDefinition::Function { name, .. }
                        | ToolDefinition::Custom { name, .. } => {
                            *name = format!("{namespace}__{name}").into();
                        }
                        _ => continue,
                    }
                    flat.push(tool);
                }
            }
            definition => flat.push(definition),
        }
    }
    flat
}

fn rendered(
    execution: nanocode_tool_host::embedded::CodeModeExecution,
) -> std::result::Result<ToolCallOutput, ToolCallOutput> {
    let truncated = execution.truncated;
    let (body, parts) = body_parts(&execution.output);
    let text = std::iter::once(body)
        .chain(
            execution
                .notifications
                .into_iter()
                .map(|notification| notification.text),
        )
        .collect::<Vec<_>>()
        .join("\n\n");
    let result = ToolCallOutput {
        text,
        parts,
        truncated,
    };
    match execution.success {
        true => Ok(result),
        false => Err(result),
    }
}

pub(crate) fn body_parts(body: &ToolOutputBody) -> (String, Vec<Part>) {
    match body {
        ToolOutputBody::Text(text) => (text.clone(), Vec::new()),
        ToolOutputBody::Content(items) => {
            let mut texts = Vec::new();
            let mut parts = Vec::new();
            for item in items {
                match item {
                    ToolOutputContent::InputText { text } => texts.push(text.clone()),
                    ToolOutputContent::InputImage { image_url, .. } => {
                        if let Some(blob) = nanocode_durability::BlobUrl::parse(image_url) {
                            parts.push(Part::inline_data(blob.media_type(), image_url.clone()));
                        } else if let Some(inline) = InlineData::from_data_url(image_url) {
                            parts.push(Part::inline_data(inline.mime_type, inline.data));
                        } else {
                            texts.push(
                                "[image omitted: Antigravity requires base64 data URLs for tool images]"
                                    .to_owned(),
                            );
                        }
                    }
                    ToolOutputContent::InputFile { file_data } => {
                        if let Some(blob) = nanocode_durability::BlobUrl::parse(file_data) {
                            parts.push(Part::inline_data(blob.media_type(), file_data.clone()));
                        } else if let Some(inline) = InlineData::from_data_url(file_data) {
                            parts.push(Part::inline_data(inline.mime_type, inline.data));
                        } else {
                            texts.push(
                                "[file omitted: Antigravity requires base64 data URLs for tool files]"
                                    .to_owned(),
                            );
                        }
                    }
                    ToolOutputContent::InputImageFile { .. } => texts.push(
                        "[image omitted: Antigravity does not support image file references]"
                            .to_owned(),
                    ),
                    ToolOutputContent::InputAudio { .. } => texts.push(
                        "[audio omitted: Antigravity does not support audio tool output]"
                            .to_owned(),
                    ),
                    ToolOutputContent::EncryptedContent { .. } => texts
                        .push("[encrypted content omitted: unsupported by Antigravity]".to_owned()),
                }
            }
            (texts.join("\n"), parts)
        }
    }
}

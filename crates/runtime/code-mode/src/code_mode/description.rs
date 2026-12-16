use std::{collections::BTreeSet, fmt::Write as _, sync::Arc};

use nanocode_tool_contracts::ToolDefinition;
use nanocode_types_core::responses::JsonSchema;
use serde_json::Value;

mod schema_types;
use schema_types::render_json_schema_to_typescript;

const DEFERRED_NESTED_TOOLS_GUIDANCE: &str = r"Some deferred nested tools may be omitted from this description. They are still available on the global `tools` object and listed in `ALL_TOOLS`.
To find one, filter `ALL_TOOLS` by `name` and `description`.

Tool availability can change between calls.";

const MCP_TYPESCRIPT_PREAMBLE: &str = r#"type Role = "user" | "assistant";
type MetaObject = Record<string, unknown>;
type Annotations = {
  audience?: Role[];
  priority?: number;
  lastModified?: string;
};
type Icon = {
  src: string;
  mimeType?: string;
  sizes?: string[];
  theme?: "light" | "dark";
};
type TextResourceContents = {
  uri: string;
  mimeType?: string;
  _meta?: MetaObject;
  text: string;
};
type BlobResourceContents = {
  uri: string;
  mimeType?: string;
  _meta?: MetaObject;
  blob: string;
};
type TextContent = {
  type: "text";
  text: string;
  annotations?: Annotations;
  _meta?: MetaObject;
};
type ImageContent = {
  type: "image";
  data: string;
  mimeType: string;
  annotations?: Annotations;
  _meta?: MetaObject;
};
type AudioContent = {
  type: "audio";
  data: string;
  mimeType: string;
  annotations?: Annotations;
  _meta?: MetaObject;
};
type ResourceLink = {
  icons?: Icon[];
  name: string;
  title?: string;
  uri: string;
  description?: string;
  mimeType?: string;
  annotations?: Annotations;
  size?: number;
  _meta?: MetaObject;
  type: "resource_link";
};
type EmbeddedResource = {
  type: "resource";
  resource: TextResourceContents | BlobResourceContents;
  annotations?: Annotations;
  _meta?: MetaObject;
};
type ContentBlock =
  | TextContent
  | ImageContent
  | AudioContent
  | ResourceLink
  | EmbeddedResource;
type CallToolResult<TStructured = { [key: string]: unknown }> = {
  _meta?: MetaObject;
  content: ContentBlock[];
  isError?: boolean;
  structuredContent?: TStructured;
  [key: string]: unknown;
};"#;
const EXEC_DESCRIPTION: &str = r#"Run JavaScript code to orchestrate tool calls in a fresh async module.
- Nested tools live on `tools` as normalized identifiers (for example `await tools.example_tool(...)`, `await tools.mcp__ologs__get_profile(...)`), accepting and returning a string or object per their description.
- Send raw JavaScript source text (no JSON, quotes, or markdown fences); no Node, file system, network, or console.
- Batch independent work (reads, verification, cleanup, diffs) into existing `exec` cells; prefer `Promise.all([tools.exec_command(...)])` inside a cell over cross-cell `job_start` + `job_wait` unless work outlives a cell.
- Optional first-line pragma: `// @exec: {"yield_time_ms": 10000, "max_output_tokens": 1000}`.
- `yield_time_ms` yields early if still running. Defaults to 10000 ms. Without it, a script waiting only on foreground commands yields once they return or time out.
- `max_output_tokens` sets the direct `exec` token budget. Omit it for no budget of its own; the agent may still shorten a long result in its context, marking the cut with `…N tokens truncated…`.
- When evaluation ends, timers are discarded, unawaited nested calls finish and report with the cell (values unread), and unhandled rejections fail the script.

- Global helpers:
- `exit()`: Ends the script successfully at once (no `catch`/`finally`).
- `text(value)`: Appends text (process results format as unescaped text; other non-strings use `JSON.stringify(...)`).
- `image(imageUrlOrItem, detail?)`: Appends an image from a base64 `data:` URL, `{ image_url }` or `{ file_id }` (never a local path; optional `detail`: `"auto"|"low"|"high"|"original"|null`), or an MCP `ImageContent` block (`image(result.content[0])`, optional `_meta["codex/imageDetail"]`). The second `detail` arg overrides embedded detail.
- `audio(audioUrlOrItem)`: Appends audio from a base64 `data:` URL, `{ audio_url }`, or MCP `AudioContent` block (reaches the model only as an omission note).
- `generatedImage(result)`: Appends `{ image_url | file_id, output_hint? }` (no HTTP(S) URLs).
- `store(key, value)` / `load(key)`: Persist/read serializable values across `exec` cells in the session.
- `copy(from, to)`: Copies files or directories between hands (or locally) with SHA-256 verification via direct peer tunnel when reachable (`"hand:path"`, `"./path"`, or `{ hand?, path }`).
- `notify(value)`: Adds a separate output item after the cell's next result (stringified like `text(...)`).
- `setTimeout(cb, delayMs?)` / `clearTimeout(id?)`: Schedule/cancel timers (pending timers do not keep `exec` alive; await a promise).
- `ALL_TOOLS`: `{ name, description }` entries for enabled nested tools.
- `yield_control()`: Yields accumulated output immediately while the script keeps running."#;

const EXEC_DESCRIPTION_COMPACT: &str = r#"Run JavaScript to orchestrate tool calls in a fresh async module.
- Nested tools are async functions on `tools` (for example `await tools.example_tool(...)`, `await tools.mcp__ologs__get_profile(...)`), taking/returning a string or object. Send raw JS (no JSON, quotes, or fences).
- Batch independent work (reads, verification, cleanup, diffs) into existing `exec` cells; prefer `Promise.all([tools.exec_command(...)])` over cross-cell `job_start` + `job_wait`.
- Optional first line `// @exec: {"yield_time_ms": 10000, "max_output_tokens": 1000}` sets when a cell that is still running yields (default 10000 ms, or when foreground commands finish) and output budget (default none, though the agent may still cut a long result, marked `…N tokens truncated…`).
- Await every promise: timers drop when code ends, started nested calls still finish without returning values, and unhandled rejections fail the script.
- Cells run in a strict-mode JavaScript engine with a subset of Node's built-in modules and no npm: `require` and `import()` load `node:path`, `node:crypto`, `node:zlib`, `node:util`, `node:url`, `node:events` and `node:os`, among others, and any module they do not have throws. `child_process` cannot start processes, and `node:fs` is an in-memory tree that ends with the cell unless the host connects its workspace. Assigning to an undeclared name throws. `WebAssembly` exports run synchronously when provided.
- Globals: `text(value)` (process results unescaped; other non-strings JSON); `image(urlOrItem, detail?)` (`data:` URL, `{ image_url }`, `{ file_id }`, or `ImageContent`); `audio(urlOrItem)` (omission note only); `generatedImage(result)`; `notify(value)`; `store(k, v)`/`load(k)`; `copy(from, to)` (`"hand:path"` direct tunnel); `yield_control()`; `exit()`; `setTimeout`/`clearTimeout`; `ALL_TOOLS`."#;

const EXEC_DESCRIPTION_HEADLESS: &str = r#"Run JavaScript code to orchestrate tool calls in a fresh async module.
- Nested tools live on `tools` as normalized identifiers (for example `await tools.example_tool(...)`, `await tools.mcp__ologs__get_profile(...)`), accepting and returning a string or object per their description.
- Send raw JavaScript source text (no JSON, quotes, or markdown fences); no Node, file system, network, or console.
- Batch independent work (reads, verification, cleanup, diffs) into existing `exec` cells; prefer `Promise.all([tools.exec_command(...)])` inside a cell over cross-cell `job_start` + `job_wait` unless work outlives a cell.
- Optional first-line pragma: `// @exec: {"yield_time_ms": 10000, "max_output_tokens": 1000}`.
- `yield_time_ms` yields early if still running. Defaults to 10000 ms. Without it, a script waiting only on foreground commands yields once they return or time out.
- `max_output_tokens` sets the direct `exec` token budget. Omit it for no budget of its own; the agent may still shorten a long result in its context, marking the cut with `…N tokens truncated…`.
- When evaluation ends, timers are discarded, unawaited nested calls finish and report with the cell (values unread), and unhandled rejections fail the script.

- Global helpers:
- `exit()`: Ends the script successfully at once (no `catch`/`finally`).
- `text(value)`: Appends text (process results format as unescaped text; other non-strings use `JSON.stringify(...)`).
- `image(imageUrlOrItem, detail?)`: Appends an image from a base64 `data:` URL, `{ image_url }` or `{ file_id }` (never a local path; optional `detail`: `"auto"|"low"|"high"|"original"|null`), or an MCP `ImageContent` block (`image(result.content[0])`, optional `_meta["codex/imageDetail"]`). The second `detail` arg overrides embedded detail.
- `store(key, value)` / `load(key)`: Persist/read serializable values across `exec` cells in the session.
- `copy(from, to)`: Copies files or directories between hands (or locally) with SHA-256 verification via direct peer tunnel when reachable (`"hand:path"`, `"./path"`, or `{ hand?, path }`).
- `setTimeout(cb, delayMs?)` / `clearTimeout(id?)`: Schedule/cancel timers (pending timers do not keep `exec` alive; await a promise).
- `ALL_TOOLS`: `{ name, description }` entries for enabled nested tools."#;

const EXEC_DESCRIPTION_COMPACT_HEADLESS: &str = r#"Run JavaScript to orchestrate tool calls in a fresh async module.
- Nested tools are async functions on `tools` (for example `await tools.example_tool(...)`, `await tools.mcp__ologs__get_profile(...)`), taking/returning a string or object. Send raw JS (no JSON, quotes, or fences).
- Batch independent work (reads, verification, cleanup, diffs) into existing `exec` cells; prefer `Promise.all([tools.exec_command(...)])` over cross-cell `job_start` + `job_wait`.
- Optional first line `// @exec: {"yield_time_ms": 10000, "max_output_tokens": 1000}` sets when a cell that is still running yields (default 10000 ms, or when foreground commands finish) and output budget (default none, though the agent may still cut a long result, marked `…N tokens truncated…`).
- Await every promise: timers drop when code ends, started nested calls still finish without returning values, and unhandled rejections fail the script.
- Cells run in a strict-mode JavaScript engine with a subset of Node's built-in modules and no npm: `require` and `import()` load `node:path`, `node:crypto`, `node:zlib`, `node:util`, `node:url`, `node:events` and `node:os`, among others, and any module they do not have throws. `child_process` cannot start processes, and `node:fs` is an in-memory tree that ends with the cell unless the host connects its workspace. Assigning to an undeclared name throws. `WebAssembly` exports run synchronously when provided.
- Globals: `text(value)` (process results unescaped; other non-strings JSON); `image(urlOrItem, detail?)` (`data:` URL, `{ image_url }`, `{ file_id }`, or `ImageContent`); `store(k, v)`/`load(k)`; `copy(from, to)`; `exit()`; `setTimeout`/`clearTimeout`; `ALL_TOOLS`."#;

const MCP_TYPESCRIPT_COMPACT: &str = r#"type ImageContent = { type: "image"; data: string; mimeType: string };
type ContentBlock = { type: "text"; text: string } | ImageContent | { type: "audio"; data: string; mimeType: string } | { type: "resource_link"; uri: string; name: string } | { type: "resource"; resource: { uri: string; text?: string; blob?: string } };
type CallToolResult<TStructured = { [key: string]: unknown }> = { content: ContentBlock[]; isError?: boolean; structuredContent?: TStructured; [key: string]: unknown };"#;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExecLayout {
    pub heading: Option<Arc<str>>,
    pub undeclared: Arc<[String]>,
    pub headless: bool,
    pub omit_copy: bool,
}

pub(crate) fn has_node_builtins() -> bool {
    !crate::sim::mutated(crate::sim::Mutation::ExecDescPlatformDrift)
}

pub fn exec_description(
    definitions: &[ToolDefinition],
    provider_summaries: &[(String, String)],
    has_deferred_tools: bool,
    code_mode_only: bool,
    compact: bool,
) -> String {
    exec_description_with(
        definitions,
        provider_summaries,
        has_deferred_tools,
        code_mode_only,
        compact,
        &ExecLayout::default(),
    )
}

pub fn exec_description_with(
    definitions: &[ToolDefinition],
    provider_summaries: &[(String, String)],
    has_deferred_tools: bool,
    code_mode_only: bool,
    compact: bool,
    layout: &ExecLayout,
) -> String {
    let base = match (compact, layout.headless) {
        (true, true) => EXEC_DESCRIPTION_COMPACT_HEADLESS,
        (true, false) => EXEC_DESCRIPTION_COMPACT,
        (false, true) => EXEC_DESCRIPTION_HEADLESS,
        (false, false) => EXEC_DESCRIPTION,
    };
    let example = definitions
        .iter()
        .find(|definition| definition.name() == "exec_command")
        .or_else(|| definitions.first());
    let mut description = example.map_or_else(
        || base.to_owned(),
        |definition| {
            base.replacen(
                "tools.example_tool(...)",
                &format!("tools.{}(...)", normalize_identifier(definition.name())),
                1,
            )
        },
    );
    if layout.omit_copy {
        description = description
            .replace(
                "\n- `copy(from, to)`: Copies files or directories between hands (or locally) with SHA-256 verification via direct peer tunnel when reachable (`\"hand:path\"`, `\"./path\"`, or `{ hand?, path }`).",
                "",
            )
            .replace("; `copy(from, to)` (`\"hand:path\"` direct tunnel)", "")
            .replace("; `copy(from, to)`", "");
    }
    if code_mode_only {
        description.push_str("\n- `ALL_TOOLS` is the catalog of callable nested tools for this execution. All tools must be called through `tools` inside `exec`; only `exec` and `wait` are top-level entrypoints.");
    } else {
        description.push_str("\n- `ALL_TOOLS` is the catalog of callable nested tools for this execution. A tool exposed separately by the host is not necessarily callable through `tools`; use its direct tool entry when it is absent from this catalog.");
    }
    if !layout.headless {
        description.push_str("\n- Nanocode extension: a call to a name missing from `ALL_TOOLS` is still a nested call the host answers: it runs that hand's tool of that name when its input names a `hand` (such as one only a phone offers) or a tool the host found since the cell started, and otherwise rejects with `TOOL_NOT_AVAILABLE`. An unfinished nested call may have executed even when its cell ends; an `outcome: unknown` receipt is not permission to retry it.");
    }
    let has_node_builtins = has_node_builtins();
    if !compact && has_node_builtins {
        description.push_str("\n- Nanocode extension: despite \"no Node, no file system\" above, cells have a subset of Node's built-in modules and no npm: `require` and `import()` load `node:path`, `node:crypto`, `node:zlib`, `node:util`, `node:url`, `node:events` and `node:os`, among others, and any module they do not have throws. `child_process` cannot start processes, and `node:fs` is an in-memory tree that ends with the cell unless the host connects its workspace.");
    }
    if compact && !has_node_builtins {
        description = description.replacen(
            "- Cells run in a strict-mode JavaScript engine with a subset of Node's built-in modules and no npm: `require` and `import()` load `node:path`, `node:crypto`, `node:zlib`, `node:util`, `node:url`, `node:events` and `node:os`, among others, and any module they do not have throws. `child_process` cannot start processes, and `node:fs` is an in-memory tree that ends with the cell unless the host connects its workspace. Assigning to an undeclared name throws.",
            "- Cells run in a strict-mode JavaScript engine with no Node, no file system, no network access and no console. Assigning to an undeclared name throws.",
            1,
        );
    }
    let reader = definitions.iter().find_map(|definition| {
        image_reader(definition.name()).map(|field| (definition.name(), field))
    });
    if let Some((name, field)) = reader {
        let _ = write!(
            description,
            "\n- Nanocode extension: `image` takes an image file's path, which it reads with `tools.{name}({{ {field} }})`, so to show a chart, have the script save it to a file (with matplotlib, `savefig` rather than `show`) and pass that path to `image`. It also takes an array of image items, or a tool result whose `content` is one. Do not base64-encode it through a shell, whose output is cut off."
        );
    }
    if !provider_summaries.is_empty() {
        description.push_str("\n\nAdditional runtime-provided nested tools:");
        for (name, summary) in provider_summaries {
            let _ = write!(description, "\n- `tools.{name}`: {}", summary.trim());
        }
        description.push_str(
            "\nBefore using one for the first time, read its `ALL_TOOLS` entry for complete guidance and `toolSchema(name)` for its input schema.",
        );
    }
    if has_deferred_tools {
        let _ = write!(description, "\n\n{DEFERRED_NESTED_TOOLS_GUIDANCE}");
    }
    let mut heading = layout.heading.as_deref();
    if !code_mode_only {
        if let Some(heading) = heading {
            let _ = write!(description, "\n\n{heading}");
        }
        return description;
    }
    if has_deferred_tools
        || definitions.iter().any(|spec| {
            spec.output_schema()
                .and_then(|schema| mcp_structured_content_schema(schema.as_value()))
                .is_some()
        })
    {
        let _ = write!(
            description,
            "\n\nShared MCP Types:\n```ts\n{}\n```",
            if compact {
                MCP_TYPESCRIPT_COMPACT
            } else {
                MCP_TYPESCRIPT_PREAMBLE
            }
        );
    }
    let mut rendered_namespaces = BTreeSet::new();
    for spec in definitions {
        if let Some((namespace, _)) = code_mode_namespace_and_name(spec.name())
            && rendered_namespaces.insert(namespace)
        {
            let _ = write!(
                description,
                "\n\n## {namespace}\nTools in the {namespace} namespace."
            );
        }
        let Some(declaration) = exec_tool_declaration(spec) else {
            continue;
        };
        if let Some(heading) = heading.take() {
            let _ = write!(description, "\n\n{heading}");
        }
        let global_name = normalize_identifier(spec.name());
        if global_name == spec.name() {
            let _ = write!(description, "\n\n### `{global_name}`");
        } else {
            let _ = write!(description, "\n\n### `{global_name}` (`{}`)", spec.name());
        }
        let _ = write!(description, "\n{}", spec.description());
        if !layout
            .undeclared
            .iter()
            .any(|name| *name == global_name || name == spec.name())
        {
            let _ = write!(description, "\n\n{declaration}");
        }
    }
    if let Some(heading) = heading {
        let _ = write!(description, "\n\n{heading}");
    }
    description
}

pub fn augment_definition_for_code_mode(mut definition: ToolDefinition) -> ToolDefinition {
    let Some(declaration) = exec_tool_declaration(&definition) else {
        return definition;
    };
    match &mut definition {
        ToolDefinition::Function { description, .. }
        | ToolDefinition::Custom { description, .. } => {
            *description = format!("{description}\n\n{declaration}").into();
        }
        ToolDefinition::Namespace { .. }
        | ToolDefinition::ToolSearch { .. }
        | ToolDefinition::WebSearch { .. } => {}
    }
    definition
}

fn exec_tool_declaration(spec: &ToolDefinition) -> Option<String> {
    let member = tool_declaration(spec)?;
    Some(format!(
        "exec tool declaration:\n```ts\ndeclare const tools: {{ {member} }};\n```"
    ))
}

#[must_use]
pub fn tool_declaration(spec: &ToolDefinition) -> Option<String> {
    let (input_name, input_type) = match spec {
        ToolDefinition::Function { .. } => (
            "args",
            spec.parameters()
                .map(JsonSchema::as_value)
                .map_or_else(|| "unknown".to_owned(), render_json_schema_to_typescript),
        ),
        ToolDefinition::Custom { .. } => ("input", "string".to_owned()),
        ToolDefinition::Namespace { .. }
        | ToolDefinition::ToolSearch { .. }
        | ToolDefinition::WebSearch { .. } => return None,
    };
    let output_type = match spec.output_schema().map(JsonSchema::as_value) {
        Some(schema) => match mcp_structured_content_schema(schema) {
            Some(structured) => {
                let structured = render_json_schema_to_typescript(structured);
                if structured == "unknown" {
                    "CallToolResult".to_owned()
                } else {
                    format!("CallToolResult<{structured}>")
                }
            }
            None => render_json_schema_to_typescript(schema),
        },
        None => "unknown".to_owned(),
    };
    let global_name = normalize_identifier(spec.name());
    Some(format!(
        "{global_name}({input_name}: {input_type}): Promise<{output_type}>;"
    ))
}

fn code_mode_namespace_and_name(name: &str) -> Option<(&str, &str)> {
    let (namespace, name) = name.split_once("__")?;
    (!namespace.is_empty() && !name.is_empty()).then_some((namespace, name))
}

fn mcp_structured_content_schema(output_schema: &Value) -> Option<&Value> {
    let properties = output_schema.get("properties")?.as_object()?;
    let content_schema = properties.get("content")?.as_object()?;
    if content_schema.get("type").and_then(Value::as_str) != Some("array")
        || content_schema
            .get("items")
            .and_then(Value::as_object)
            .is_none_or(|items| items.get("type").and_then(Value::as_str) != Some("object"))
        || properties
            .get("isError")
            .and_then(Value::as_object)
            .is_none_or(|schema| schema.get("type").and_then(Value::as_str) != Some("boolean"))
        || properties
            .get("_meta")
            .and_then(Value::as_object)
            .is_none_or(|schema| schema.get("type").and_then(Value::as_str) != Some("object"))
    {
        return None;
    }
    Some(
        properties
            .get("structuredContent")
            .unwrap_or(&Value::Bool(true)),
    )
}

#[must_use]
pub fn image_reader(name: &str) -> Option<&'static str> {
    match name {
        "Read" => Some("file_path"),
        "view_image" => Some("path"),
        _ => None,
    }
}

pub fn normalize_identifier(name: &str) -> String {
    name.chars()
        .enumerate()
        .map(|(index, character)| {
            let valid = character == '_'
                || character == '$'
                || if index == 0 {
                    character.is_ascii_alphabetic()
                } else {
                    character.is_ascii_alphanumeric()
                };
            if valid { character } else { '_' }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omit_copy_removes_copy_helper_in_all_variants() {
        for compact in [false, true] {
            for headless in [false, true] {
                let with_copy = exec_description_with(
                    &[],
                    &[],
                    false,
                    true,
                    compact,
                    &ExecLayout {
                        headless,
                        omit_copy: false,
                        ..ExecLayout::default()
                    },
                );
                assert!(
                    with_copy.contains("copy(from, to)"),
                    "compact={compact} headless={headless}"
                );
                let without_copy = exec_description_with(
                    &[],
                    &[],
                    false,
                    true,
                    compact,
                    &ExecLayout {
                        headless,
                        omit_copy: true,
                        ..ExecLayout::default()
                    },
                );
                assert!(
                    !without_copy.contains("copy(from, to)"),
                    "compact={compact} headless={headless}"
                );
            }
        }
    }
}

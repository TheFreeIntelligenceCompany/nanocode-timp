use std::sync::Arc;

use crate::client::{
    __private::{ManagedSessionState, ModelConfig},
    Model,
    responses::{ContentItem, MessageRole, ResponseItem},
};

use crate::agent::ExecutionEnvironment;
pub(crate) use crate::session::{
    AgentsMdSnapshot, ContextBaseline, ContextSnapshot, EnvironmentSnapshot,
};

const REPLACEMENT_NOTICE: &str =
    "These AGENTS.md instructions replace all previously provided AGENTS.md instructions.";
const REMOVAL_NOTICE: &str = "The previously provided AGENTS.md instructions no longer apply.";
pub(super) const HOST_INSTRUCTIONS_ID_PREFIX: &str = "msg_host_";

pub(super) fn permissions_instructions() -> String {
    let sandbox =
        include_str!("prompts/danger_full_access.md").replace("{{ network_access }}", "enabled");
    format!(
        "<permissions instructions>\n{sandbox}{}</permissions instructions>",
        include_str!("prompts/never.md"),
    )
}

impl ContextBaseline {
    pub(crate) fn reconstruct(history: &[ResponseItem]) -> Self {
        Self::reconstruct_iter(history.iter())
    }

    pub(crate) fn reconstruct_iter<'a>(
        history: impl IntoIterator<Item = &'a ResponseItem>,
    ) -> Self {
        let reconstructed = ContextSnapshot::reconstruct_iter(history);
        if reconstructed.is_empty() {
            Self::Missing
        } else {
            Self::Known(reconstructed)
        }
    }
}

#[derive(Clone)]
pub(crate) struct ContextState {
    selected_agents_md: Option<Arc<str>>,
    visible: Option<ContextSnapshot>,
    host_instructions: Option<String>,
    persistent_mode: Option<String>,
}

pub(crate) struct ContextUpdate {
    pub(crate) item: ResponseItem,
    pub(crate) full: bool,
}

impl ContextState {
    pub(crate) fn new(selected_agents_md: Option<Arc<str>>, baseline: ContextBaseline) -> Self {
        Self {
            selected_agents_md,
            visible: match baseline {
                ContextBaseline::Missing => None,
                ContextBaseline::Known(snapshot) => Some(snapshot),
            },
            host_instructions: None,
            persistent_mode: None,
        }
    }

    pub(crate) fn capture(
        &self,
        cwd: &str,
        shell: &str,
        execution_environment: Option<&ExecutionEnvironment>,
    ) -> ContextSnapshot {
        ContextSnapshot::capture(
            cwd,
            shell,
            self.selected_agents_md.as_deref(),
            execution_environment,
        )
    }

    pub(crate) fn update(&mut self, current: ContextSnapshot) -> Option<ContextUpdate> {
        let full = self.visible.is_none();
        let item = self.visible.as_ref().map_or_else(
            || Some(current.full_item()),
            |previous| current.diff_item(previous),
        );
        self.visible = Some(current);
        item.map(|item| ContextUpdate { item, full })
    }

    pub(crate) fn establish(&mut self, current: ContextSnapshot) {
        self.visible = Some(current);
    }

    pub(crate) fn require_full_reinjection(&mut self) {
        self.visible = None;
        self.host_instructions = None;
    }

    pub(crate) fn observe_persistent_mode(&mut self, current: Option<String>) -> Option<String> {
        std::mem::replace(&mut self.persistent_mode, current)
    }

    pub(crate) fn observe_host_instructions(&mut self, current: &str) -> bool {
        if self.host_instructions.as_deref() == Some(current) {
            return false;
        }
        self.host_instructions = Some(current.to_owned());
        true
    }

    pub(crate) fn restore_host_instructions(
        &mut self,
        managed: &ManagedSessionState,
        config: &ModelConfig,
    ) {
        let latest = managed
            .history()
            .filter_map(|item| {
                let ResponseItem::Message {
                    id,
                    role: MessageRole::Developer,
                    content,
                    status: None,
                    phase: None,
                    internal_chat_message_metadata_passthrough: None,
                } = item
                else {
                    return None;
                };
                let [ContentItem::InputText { text }] = content.as_slice() else {
                    return None;
                };
                let id = id.as_ref();
                if id.is_some_and(|id| managed.client_authored().contains(id.as_str()))
                    || super::input::is_persistent_message(text)
                {
                    return None;
                }
                Some((text.as_ref(), id))
            })
            .last();
        self.persistent_mode = managed
            .history()
            .filter_map(|item| {
                let ResponseItem::Message {
                    role: MessageRole::Developer,
                    content,
                    ..
                } = item
                else {
                    return None;
                };
                let [ContentItem::InputText { text }] = content.as_slice() else {
                    return None;
                };
                super::input::visible_persistent_mode(text)
            })
            .last()
            .flatten();
        let current = config.host_instructions();
        let legacy_identity = config.codesign && !matches!(config.model, Model::Custom(_));
        let already_visible = latest.is_some_and(|(text, id)| {
            if id.is_some_and(|id| id.starts_with(HOST_INSTRUCTIONS_ID_PREFIX)) {
                text == current
            } else {
                (legacy_identity && text == current)
                    || canonical_host_instructions(text) == Some(current.trim_end())
            }
        });
        self.host_instructions = already_visible.then_some(current);
    }

    pub(crate) const fn snapshot(&self) -> Option<&ContextSnapshot> {
        self.visible.as_ref()
    }

    pub(crate) fn baseline(&self) -> ContextBaseline {
        self.visible
            .as_ref()
            .map_or(ContextBaseline::Missing, |snapshot| {
                ContextBaseline::Known(snapshot.clone())
            })
    }
}

fn canonical_host_instructions(text: &str) -> Option<&str> {
    let tail = text.strip_prefix(&permissions_instructions())?;
    let tail = tail
        .strip_suffix(super::input::PERSISTENT_MODE_CLOSE)
        .and_then(|tail| tail.rsplit_once(super::input::PERSISTENT_MODE_OPEN))
        .and_then(|(tail, _)| tail.strip_suffix("\n\n"))
        .unwrap_or(tail);
    let tail = super::input::MULTI_AGENT_MODES
        .iter()
        .find_map(|mode| tail.strip_suffix(mode)?.strip_suffix("\n\n"))
        .unwrap_or(tail);
    if tail.is_empty() {
        Some(tail)
    } else {
        tail.strip_prefix("\n\n")
    }
}

impl ContextSnapshot {
    pub(crate) fn capture(
        cwd: &str,
        shell: &str,
        agents_md: Option<&str>,
        execution_environment: Option<&ExecutionEnvironment>,
    ) -> Self {
        let detected;
        let environment = if let Some(configured) = execution_environment {
            configured
        } else {
            detected = detected_execution_environment();
            &detected
        };
        Self::capture_at(
            environment.working_directory.as_deref().unwrap_or(cwd),
            environment.shell.as_deref().unwrap_or(shell),
            agents_md,
            &environment.current_date(),
            &environment.timezone,
        )
    }

    pub(super) fn capture_at(
        cwd: &str,
        shell: &str,
        agents_md: Option<&str>,
        current_date: &str,
        timezone: &str,
    ) -> Self {
        Self {
            agents_md: agents_md.map(|text| AgentsMdSnapshot {
                directory: cwd.to_owned(),
                text: text.to_owned(),
            }),
            environment: Some(EnvironmentSnapshot {
                cwd: cwd.to_owned(),
                shell: shell.to_owned(),
                current_date: current_date.to_owned(),
                timezone: timezone.to_owned(),
            }),
        }
    }

    pub(crate) fn reconstruct_iter<'a>(
        history: impl IntoIterator<Item = &'a ResponseItem>,
    ) -> Self {
        let mut agents_md = None;
        let mut environment = None;
        for text in contextual_text_iter(history) {
            if text.starts_with("# AGENTS.md instructions") {
                agents_md = parse_agents_md(text);
            }
            if text.starts_with("<environment_context>") {
                apply_environment_fragment(&mut environment, text);
            }
        }
        Self {
            agents_md,
            environment,
        }
    }

    pub(crate) const fn is_empty(&self) -> bool {
        self.agents_md.is_none() && self.environment.is_none()
    }

    pub(crate) fn full_item(&self) -> ResponseItem {
        let mut content = Vec::with_capacity(2);
        if let Some(agents_md) = &self.agents_md {
            content.push(ContentItem::InputText {
                text: render_agents_md(agents_md, &agents_md.text).into_boxed_str(),
            });
        }
        if let Some(environment) = &self.environment {
            content.push(ContentItem::InputText {
                text: render_environment(environment, true).into_boxed_str(),
            });
        }
        ResponseItem::message(MessageRole::User, content)
    }

    fn diff_item(&self, previous: &Self) -> Option<ResponseItem> {
        let mut content = Vec::with_capacity(2);
        match (&previous.agents_md, &self.agents_md) {
            (before, after) if before == after => {}
            (Some(_), Some(after)) => content.push(ContentItem::InputText {
                text: render_agents_md(after, &format!("{REPLACEMENT_NOTICE}\n\n{}", after.text))
                    .into_boxed_str(),
            }),
            (Some(_), None) => content.push(ContentItem::InputText {
                text: render_agents_md_removal().into_boxed_str(),
            }),
            (None, Some(after)) => content.push(ContentItem::InputText {
                text: render_agents_md(after, &after.text).into_boxed_str(),
            }),
            (None, None) => {}
        }
        match (&previous.environment, &self.environment) {
            (before, after) if before == after => {}
            (Some(before), Some(after)) => {
                if let Some(rendered) = render_environment_diff(before, after) {
                    content.push(ContentItem::InputText {
                        text: rendered.into_boxed_str(),
                    });
                }
            }
            (_, Some(after)) => content.push(ContentItem::InputText {
                text: render_environment(after, true).into_boxed_str(),
            }),
            (Some(_), None) | (None, None) => {}
        }
        (!content.is_empty()).then(|| ResponseItem::message(MessageRole::User, content))
    }
}

fn contextual_text_iter<'a>(
    history: impl IntoIterator<Item = &'a ResponseItem>,
) -> impl Iterator<Item = &'a str> {
    history.into_iter().flat_map(|item| match item {
        ResponseItem::Message {
            role: MessageRole::User,
            content,
            ..
        } => content
            .iter()
            .filter_map(|content| match content {
                ContentItem::InputText { text } => Some(text.as_ref()),
                _ => None,
            })
            .collect::<Vec<_>>(),
        _ => Vec::new(),
    })
}

fn parse_agents_md(text: &str) -> Option<AgentsMdSnapshot> {
    if text.contains(REMOVAL_NOTICE) {
        return None;
    }
    let instructions = between(text, "<INSTRUCTIONS>\n", "\n</INSTRUCTIONS>")?;
    let instructions = instructions
        .strip_prefix(REPLACEMENT_NOTICE)
        .and_then(|instructions| instructions.strip_prefix("\n\n"))
        .unwrap_or(instructions);
    let directory = text
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("# AGENTS.md instructions for "))
        .unwrap_or_default()
        .to_owned();
    Some(AgentsMdSnapshot {
        directory,
        text: instructions.to_owned(),
    })
}

fn apply_environment_fragment(current: &mut Option<EnvironmentSnapshot>, fragment: &str) {
    let cwd = xml_value(fragment, "cwd");
    let shell = xml_value(fragment, "shell");
    let current_date = xml_value(fragment, "current_date");
    let timezone = xml_value(fragment, "timezone");
    match current {
        Some(current) => {
            if let Some(cwd) = cwd {
                current.cwd = cwd;
            }
            if let Some(shell) = shell {
                current.shell = shell;
            }
            if let Some(current_date) = current_date {
                current.current_date = current_date;
            }
            if let Some(timezone) = timezone {
                current.timezone = timezone;
            }
        }
        None => {
            *current = Some(EnvironmentSnapshot {
                cwd: cwd.unwrap_or_default(),
                shell: shell.unwrap_or_default(),
                current_date: current_date.unwrap_or_default(),
                timezone: timezone.unwrap_or_default(),
            });
        }
    }
}

fn render_agents_md(snapshot: &AgentsMdSnapshot, text: &str) -> String {
    format!(
        "# AGENTS.md instructions for {}\n\n<INSTRUCTIONS>\n{text}\n</INSTRUCTIONS>",
        snapshot.directory
    )
}

fn render_agents_md_removal() -> String {
    format!("# AGENTS.md instructions\n\n<INSTRUCTIONS>\n{REMOVAL_NOTICE}\n</INSTRUCTIONS>")
}

fn render_environment(snapshot: &EnvironmentSnapshot, full: bool) -> String {
    let mut output = String::from("<environment_context>\n");
    push_xml_line(&mut output, "cwd", &snapshot.cwd);
    push_xml_line(&mut output, "shell", &snapshot.shell);
    push_xml_line(&mut output, "current_date", &snapshot.current_date);
    push_xml_line(&mut output, "timezone", &snapshot.timezone);
    if full {
        push_filesystem(&mut output, &snapshot.cwd);
    }
    output.push_str("</environment_context>");
    output
}

fn render_environment_diff(
    before: &EnvironmentSnapshot,
    after: &EnvironmentSnapshot,
) -> Option<String> {
    let mut output = String::from("<environment_context>\n");
    let initial_len = output.len();
    if before.cwd != after.cwd {
        push_xml_line(&mut output, "cwd", &after.cwd);
    }
    if before.shell != after.shell {
        push_xml_line(&mut output, "shell", &after.shell);
    }
    let turn_context_changed =
        before.current_date != after.current_date || before.timezone != after.timezone;
    if turn_context_changed {
        push_xml_line(&mut output, "current_date", &after.current_date);
        push_xml_line(&mut output, "timezone", &after.timezone);
        push_filesystem(&mut output, &after.cwd);
    }
    if output.len() == initial_len {
        return None;
    }
    output.push_str("</environment_context>");
    Some(output)
}

fn push_filesystem(output: &mut String, cwd: &str) {
    output.push_str("  <filesystem><workspace_roots><root>");
    push_xml_escaped_text(output, cwd);
    output.push_str(
        "</root></workspace_roots><permission_profile type=\"disabled\"><file_system type=\"unrestricted\" /></permission_profile></filesystem>\n",
    );
}

fn push_xml_line(output: &mut String, tag: &str, value: &str) {
    output.push_str("  <");
    output.push_str(tag);
    output.push('>');
    push_xml_escaped_text(output, value);
    output.push_str("</");
    output.push_str(tag);
    output.push_str(">\n");
}

fn push_xml_escaped_text(output: &mut String, text: &str) {
    for character in text.chars() {
        match character {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            '\'' => output.push_str("&apos;"),
            _ => output.push(character),
        }
    }
}

fn xml_value(fragment: &str, tag: &str) -> Option<String> {
    let value = between(fragment, &format!("<{tag}>"), &format!("</{tag}>"))?;
    Some(unescape_xml(value))
}

fn unescape_xml(value: &str) -> String {
    value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn between<'a>(text: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let start = text.find(start)? + start.len();
    let end = text[start..].find(end)? + start;
    Some(&text[start..end])
}

#[cfg(not(target_family = "wasm"))]
pub(crate) fn detected_execution_environment() -> ExecutionEnvironment {
    ExecutionEnvironment::local()
}

#[cfg(not(target_family = "wasm"))]
impl ExecutionEnvironment {
    #[must_use]
    pub fn local() -> Self {
        match system_timezone() {
            Some(timezone) => Self::dated(timezone, || {
                nanocode_platform::local_date(nanocode_platform::system_time())
            }),
            None => Self::dated(Arc::<str>::from("Etc/UTC"), || {
                nanocode_platform::utc_date(nanocode_platform::system_time())
            }),
        }
    }
}

#[cfg(target_os = "macos")]
fn system_timezone() -> Option<String> {
    const TZDIR: &str = "/var/db/timezone/zoneinfo/";
    static KNOWN: nanocode_sync::SwapOption<(std::path::PathBuf, String)> =
        nanocode_sync::SwapOption::const_empty();
    if std::env::var_os("TZFILE").is_none()
        && std::env::var_os("TZ").is_none()
        && let Ok(link) = std::fs::read_link("/etc/localtime")
    {
        if let Some(known) = KNOWN.load().as_deref()
            && known.0 == link
        {
            return Some(known.1.clone());
        }
        if let Some(name) = indexed_timezone(&link, TZDIR) {
            KNOWN.store(Some(Arc::new((link, name.clone()))));
            return Some(name);
        }
    }
    nanocode_platform::time_zone_name()
}

#[cfg(target_os = "macos")]
fn indexed_timezone(link: &std::path::Path, tzdir: &str) -> Option<String> {
    if let Some(name) = link.to_str().and_then(|link| link.strip_prefix(tzdir))
        && !name.starts_with("GMT")
        && !name.starts_with("UTC")
        && let Ok(index) = std::fs::read(format!("{tzdir}tzdata.zi"))
        && index.split(|byte| *byte == b'\n').any(|line| {
            let mut fields = line.split(|byte| *byte == b' ');
            match fields.next() {
                Some(b"Z") => fields.next() == Some(name.as_bytes()),
                Some(b"L") => fields.nth(1) == Some(name.as_bytes()),
                _ => false,
            }
        })
    {
        return Some(name.to_owned());
    }
    None
}

#[cfg(all(not(target_family = "wasm"), not(target_os = "macos")))]
use nanocode_platform::time_zone_name as system_timezone;

#[cfg(target_family = "wasm")]
pub(crate) fn detected_execution_environment() -> ExecutionEnvironment {
    ExecutionEnvironment::new(
        nanocode_platform::utc_date(nanocode_platform::system_time()),
        Arc::from("Etc/UTC"),
    )
}

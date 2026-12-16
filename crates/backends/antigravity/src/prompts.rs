use std::path::Path;

pub const SYSTEM: &str = include_str!("../prompts/system.md");
pub const SKILLS: &str = include_str!("../prompts/skills.md");
pub const SEARCH: &str = include_str!("../prompts/search_web.md");
const LOGS: &str = "<appDataDir>/brain/<conversation-id>/.system_generated/logs";
pub const COMPACTION: &str = include_str!("../prompts/compaction.md");

pub struct Environment<'a> {
    pub os: &'a str,
    pub workspace: &'a Path,
    pub skills: &'a [(String, String, String)],
}

pub fn system(environment: &Environment<'_>) -> String {
    assert!(!environment.os.is_empty());
    assert!(!environment.workspace.as_os_str().is_empty());
    let skills = match environment.skills.is_empty() {
        true => String::new(),
        false => SKILLS.replace(
            "{{skill_list}}",
            &environment
                .skills
                .iter()
                .map(|(name, path, description)| format!("- {name} ({path}): {description}"))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
    };
    SYSTEM
        .replace("{{skills}}", &skills)
        .replace("{{os}}", environment.os)
        .replace(
            "{{workspaces}}",
            &format!("- {}", environment.workspace.display()),
        )
        .replace("{{cwd}}", &environment.workspace.display().to_string())
}

pub fn session_information(app_data: &Path, conversation: &str) -> String {
    assert!(!app_data.as_os_str().is_empty());
    assert!(!conversation.is_empty());
    let artifacts = app_data.join("brain").join(conversation);
    format!(
        "<session_information>\nApp Data Directory: {}\nConversation ID: {conversation}\nArtifact Directory Path: {}\n</session_information>",
        app_data.display(),
        artifacts.display()
    )
}

const REQUEST_HEAD: &str = "<USER_REQUEST>\n";
const REQUEST_TIME: &str = "\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: ";
const REQUEST_TAIL: &str = ".\n</ADDITIONAL_METADATA>";
const SETTINGS_HEAD: &str =
    "\n<USER_SETTINGS_CHANGE>\nThe user changed setting `Model Selection` from None to ";
const SETTINGS_TAIL: &str = ". No need to comment on this change if the user doesn't ask about it. If reporting what model you are, please use a human readable name instead of the exact string.\n</USER_SETTINGS_CHANGE>";

pub fn user_request(text: &str, local_time: &str, settings_change: Option<&str>) -> String {
    let mut out = format!("{REQUEST_HEAD}{text}{REQUEST_TIME}{local_time}{REQUEST_TAIL}");
    if let Some(model) = settings_change {
        out.push_str(SETTINGS_HEAD);
        out.push_str(model);
        out.push_str(SETTINGS_TAIL);
    }
    out
}

pub(crate) fn request_parts(text: &str, rendered: &str) -> Option<(String, Option<String>)> {
    let rest = rendered
        .strip_prefix(REQUEST_HEAD)?
        .strip_prefix(text)?
        .strip_prefix(REQUEST_TIME)?;
    let end = rest.find(REQUEST_TAIL)?;
    let time = rest.get(..end)?;
    let tail = rest.get(end + REQUEST_TAIL.len()..)?;
    let settings = match tail.is_empty() {
        true => None,
        false => Some(
            tail.strip_prefix(SETTINGS_HEAD)?
                .strip_suffix(SETTINGS_TAIL)?,
        ),
    };
    let parts = (time.to_owned(), settings.map(str::to_owned));
    (user_request(text, &parts.0, parts.1.as_deref()) == rendered).then_some(parts)
}

pub fn context_summary(generated: &str, requests: &[String], summary: &str, logs: bool) -> String {
    let requests = requests
        .iter()
        .enumerate()
        .map(|(index, request)| format!("{}. {request}", index + 1))
        .collect::<Vec<_>>()
        .join("\n");
    let mut out = format!(
        "<CONTEXT_SUMMARY>\nThe following is a summary of the conversation history that has been truncated to fit within the context window:\n\nThis summary was generated at {generated}.\n\n# User Requests\nThe following were the most recent user requests in chronological order:\n{requests}\n\n# Previous Session Summary:\n{summary}\n"
    );
    if !logs {
        out.push_str("</CONTEXT_SUMMARY>");
        return out;
    }
    out.push_str(&format!(
        "\n# Conversation Logs\nStart with the compact transcript; if a step has `truncated_fields`, read only that specific line in `transcript_full.jsonl`:\n- `{}/transcript.jsonl`\n- `{}/transcript_full.jsonl`\n</CONTEXT_SUMMARY>",
        LOGS,
        LOGS
    ));
    out
}

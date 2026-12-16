use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    io::{self, Write},
    num::NonZeroU16,
    path::PathBuf,
};

use nanocode::agent::input::{Prompt, PromptInput, UserInput};
use nanocode_platform::{TemporaryFile, Uuid};
use nanocode_tui::transcript::NoticeLevel;
use serde::Deserialize;

use crate::rex::{Error, blocks, current_block, json, run};

const PANE: &str = "pane:";
const ATTACHMENTS: &str = "\n\n<rex_pane_attachments>\n";
const ATTACHMENTS_END: &str = "</rex_pane_attachments>";

#[derive(Deserialize)]
struct Windows {
    windows: Vec<Window>,
}

#[derive(Deserialize)]
struct Window {
    window_id: String,
    label: String,
}

#[derive(Deserialize)]
struct Title {
    title: Option<String>,
}

#[derive(Default)]
pub(crate) enum FinderPanes {
    #[default]
    Idle,
    Loading,
    Listed(Vec<Pane>),
    Unavailable,
}

pub(crate) struct Pane {
    id: String,
    choice: String,
}

impl Pane {
    pub(crate) fn choice(&self) -> &str {
        &self.choice
    }

    pub(crate) fn token(&self) -> String {
        format!("@{}#{}", self.choice, self.id)
    }
}

pub(crate) async fn list(current: &str) -> Result<Vec<Pane>, Error> {
    let blocks = blocks(current).await?;
    let windows: Windows = json(&["window", "ls", "--session", current, "--json"]).await?;
    let windows = windows
        .windows
        .into_iter()
        .map(|window| (window.window_id, window.label))
        .collect::<BTreeMap<_, _>>();
    let titles = blocks
        .into_iter()
        .filter(|block| block.id() != current && block.is_terminal() && block.window_id().is_some())
        .map(|block| async {
            let title: Title =
                json(&["block", "call", "-s", current, "-b", block.id(), "title"]).await?;
            Ok((block, title.title))
        });
    let mut names = BTreeSet::new();
    let mut panes = Vec::new();
    for (block, title) in nanocode_sync::try_join_in_order(titles).await? {
        let window = block.window_id().and_then(|id| windows.get(id));
        let name = [
            title.as_deref(),
            window.map(String::as_str),
            Some(block.label()),
        ]
        .into_iter()
        .flatten()
        .map(slug)
        .find(|name| !name.is_empty())
        .unwrap_or_else(|| "terminal".to_owned());
        let id = block.id().to_owned();
        let mut choice = format!("{PANE}{name}");
        if !names.insert(choice.clone()) {
            choice = format!("{choice}~{id}");
        }
        panes.push(Pane { id, choice });
    }
    Ok(panes)
}

fn slug(name: &str) -> String {
    name.split(|ch: char| !ch.is_alphanumeric() && ch != '-' && ch != '_')
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_lowercase()
}

#[derive(Debug)]
enum CaptureError {
    Rex(Error),
    File(io::Error),
    Worker(nanocode_executor::JoinError),
    OwnPane,
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rex(error) => error.fmt(f),
            Self::File(error) => write!(f, "could not save capture: {error}"),
            Self::Worker(error) => write!(f, "capture worker failed: {error}"),
            Self::OwnPane => f.write_str("cannot capture nanocode's own pane"),
        }
    }
}

#[derive(Deserialize)]
struct Size {
    rows: NonZeroU16,
}

#[derive(serde::Serialize)]
struct Capture {
    name: String,
    screen: String,
    captured_lines: usize,
    full_capture_path: Option<PathBuf>,
}

async fn capture(current: &str, id: &str, name: &str) -> Result<Capture, CaptureError> {
    if id == current {
        return Err(CaptureError::OwnPane);
    }
    let size: Size = json(&["block", "call", "-s", current, "-b", id, "size"])
        .await
        .map_err(CaptureError::Rex)?;
    let text = run(&["capture", "-s", current, "-b", id])
        .await
        .map_err(CaptureError::Rex)?;
    let name = name.to_owned();
    nanocode_platform::spawn_blocking(move || {
        let rows = usize::from(size.rows.get());
        let captured_lines = text.lines().count();
        let screen = text
            .lines()
            .skip(captured_lines.saturating_sub(rows))
            .map(str::trim_end)
            .collect::<Vec<_>>()
            .join("\n")
            .trim_end_matches('\n')
            .to_owned();
        let full_capture_path = if captured_lines > rows {
            Some(save_capture(&text)?)
        } else {
            None
        };
        Ok(Capture {
            name,
            screen,
            captured_lines,
            full_capture_path,
        })
    })
    .await
    .map_err(CaptureError::Worker)?
    .map_err(CaptureError::File)
}

fn save_capture(text: &str) -> io::Result<PathBuf> {
    let directory = std::env::temp_dir();
    let mut file = TemporaryFile::create_in(&directory, "nanocode-rex-", None)?;
    file.write_all(text.as_bytes())?;
    let path = file.path().with_extension("txt");
    file.persist_noclobber(&path).map_err(|error| error.error)?;
    Ok(path)
}

fn mention(token: &str) -> Option<(&str, &str)> {
    let (name, id) = token
        .strip_prefix('@')?
        .strip_prefix(PANE)?
        .rsplit_once('#')?;
    let uuid = id.strip_prefix("block:")?;
    (uuid.parse::<Uuid>().is_ok() && !name.is_empty()).then_some((name, id))
}

pub(crate) fn prompt_display(text: &str) -> &str {
    if let Some((prompt, _)) = text.split_once(ATTACHMENTS)
        && text.ends_with(ATTACHMENTS_END)
        && prompt
            .split_whitespace()
            .any(|token| mention(token).is_some())
    {
        return prompt;
    }
    text
}

pub(crate) async fn attach_text(text: &mut String, notice: &impl Fn(NoticeLevel, String)) {
    if prompt_display(text) != text {
        return;
    }
    let Some(current) = current_block() else {
        return;
    };
    let mut context = String::new();
    let mut attached = BTreeSet::new();
    for (name, id) in text.split_whitespace().filter_map(mention) {
        if !attached.insert(id) {
            continue;
        }
        let captured = match capture(&current, id, name).await {
            Ok(data) => data,
            Err(error) if matches!(&error, CaptureError::Rex(error) if error.is_missing_cli()) => {
                return;
            }
            Err(error) => {
                notice(NoticeLevel::Error, format!("Rex pane {name}: {error}"));
                continue;
            }
        };
        match serde_json::to_string(&captured) {
            Ok(data) => {
                context.push_str(&data);
                context.push('\n');
                notice(
                    NoticeLevel::Info,
                    format!(
                        "Attached Rex pane {name} ({} lines)",
                        captured.captured_lines
                    ),
                );
            }
            Err(error) => notice(NoticeLevel::Error, format!("Rex pane {name}: {error}")),
        }
    }
    if !context.is_empty() {
        text.push_str(ATTACHMENTS);
        text.push_str("Captured terminal output. If a full_capture_path is present, read or search that local file for scrollback.\n");
        text.push_str(&context);
        text.push_str(ATTACHMENTS_END);
    }
}

pub(crate) async fn attach_prompt(
    mut prompt: Prompt,
    notice: &impl Fn(NoticeLevel, String),
) -> Prompt {
    let text = match &mut prompt.instruction {
        PromptInput::Text(text) => Some(text),
        PromptInput::Content(items) => items.iter_mut().find_map(|item| match item {
            UserInput::Text { text } => Some(text),
            _ => None,
        }),
    };
    if let Some(text) = text {
        attach_text(text, notice).await;
    }
    prompt
}

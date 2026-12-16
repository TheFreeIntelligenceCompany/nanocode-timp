use std::{
    fmt, io,
    process::{ExitStatus, Stdio},
    string::FromUtf8Error,
};

use nanocode_executor::process::Command;
use serde::{Deserialize, de::DeserializeOwned};

const TERMINAL: &str = "com.superlogical.terminal";

pub(crate) enum Error {
    Io(io::Error),
    Command { args: String, status: ExitStatus },
    Utf8(FromUtf8Error),
    Json(serde_json::Error),
    MissingWindow(String),
}

impl Error {
    pub(crate) fn is_missing_cli(&self) -> bool {
        matches!(self, Self::Io(error) if error.kind() == io::ErrorKind::NotFound)
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for Error {}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "could not run rex: {error}"),
            Self::Command { args, status } => write!(f, "rex {args} failed with {status}"),
            Self::Utf8(error) => write!(f, "rex returned invalid UTF-8: {error}"),
            Self::Json(error) => write!(
                f,
                "rex returned invalid JSON at line {}, column {}",
                error.line(),
                error.column()
            ),
            Self::MissingWindow(block) => write!(f, "rex did not report a tab for block {block}"),
        }
    }
}

pub(crate) fn current_block() -> Option<String> {
    std::env::var("REX_BLOCK").ok().filter(|id| !id.is_empty())
}

pub(crate) async fn run(args: &[&str]) -> Result<String, Error> {
    let output = Command::new("rex")
        .arg("--autostart=false")
        .args(args)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(Error::Io)?;
    if !output.status.success() {
        return Err(Error::Command {
            args: args
                .iter()
                .copied()
                .take_while(|arg| !arg.starts_with('-'))
                .collect::<Vec<_>>()
                .join(" "),
            status: output.status,
        });
    }
    String::from_utf8(output.stdout).map_err(Error::Utf8)
}

pub(crate) async fn json<T: DeserializeOwned>(args: &[&str]) -> Result<T, Error> {
    serde_json::from_str(&run(args).await?).map_err(Error::Json)
}

#[derive(Deserialize)]
pub(crate) struct Block {
    block_id: String,
    creator_name: String,
    label: String,
    window_id: Option<String>,
}

impl Block {
    pub(crate) fn id(&self) -> &str {
        &self.block_id
    }

    pub(crate) fn is_terminal(&self) -> bool {
        self.creator_name == TERMINAL
    }

    pub(crate) fn label(&self) -> &str {
        &self.label
    }

    pub(crate) fn window_id(&self) -> Option<&str> {
        self.window_id.as_deref()
    }
}

#[derive(Deserialize)]
struct Blocks {
    blocks: Vec<Block>,
}

pub(crate) async fn blocks(current: &str) -> Result<Vec<Block>, Error> {
    let result: Blocks = json(&["block", "ls", "--session", current, "--json"]).await?;
    Ok(result.blocks)
}

#[derive(Default)]
pub(crate) struct LiveSessions(Vec<LiveBlock>);

struct LiveBlock {
    block: String,
    window: String,
    rex_session: String,
    session_ids: Vec<String>,
}

impl LiveSessions {
    pub(crate) fn windows<'a>(&'a self, session_id: &'a str) -> impl Iterator<Item = &'a str> {
        self.0
            .iter()
            .filter(move |live| live.has_session(session_id))
            .map(|live| live.window.as_str())
    }
}

impl LiveBlock {
    fn has_session(&self, session_id: &str) -> bool {
        self.session_ids.iter().any(|id| id == session_id)
    }
}

#[derive(Deserialize)]
struct RexSessions {
    sessions: Vec<RexSession>,
}

#[derive(Deserialize)]
struct RexSession {
    session_id: String,
}

#[derive(Deserialize)]
struct RexWindows {
    windows: Vec<RexWindow>,
}

#[derive(Deserialize)]
struct RexWindow {
    window_id: String,
    label: String,
}

#[derive(Deserialize)]
struct Records<T> {
    records: Vec<T>,
}

#[derive(PartialEq, Eq, Deserialize)]
struct Owner {
    pid: u32,
    name: String,
}

#[derive(Deserialize)]
struct ProgramStatus {
    app: Option<String>,
    owner: Option<Owner>,
}

#[derive(Deserialize)]
struct TerminalProcess {
    child: Option<Owner>,
    foreground: Option<Owner>,
    ancestors: Option<Vec<Owner>>,
}

impl TerminalProcess {
    fn has_owner(&self, owner: &Owner) -> bool {
        self.child
            .iter()
            .chain(&self.foreground)
            .chain(self.ancestors.iter().flatten())
            .any(|process| process == owner)
    }
}

#[derive(Deserialize)]
struct ResumeRecord {
    owner: Owner,
    command: Vec<String>,
}

pub(crate) async fn live_sessions() -> Result<LiveSessions, Error> {
    if current_block().is_none() {
        return Ok(LiveSessions::default());
    }
    let sessions: RexSessions = match json(&["session", "ls", "--json"]).await {
        Ok(sessions) => sessions,
        Err(error) if error.is_missing_cli() => return Ok(LiveSessions::default()),
        Err(error) => return Err(error),
    };
    Ok(LiveSessions(
        nanocode_sync::try_join_in_order(
            sessions
                .sessions
                .iter()
                .map(|session| live_blocks(&session.session_id)),
        )
        .await?
        .into_iter()
        .flatten()
        .collect(),
    ))
}

async fn live_blocks(rex_session: &str) -> Result<Vec<LiveBlock>, Error> {
    let blocks = blocks(rex_session).await?;
    let found =
        nanocode_sync::try_join_in_order(blocks.iter().filter(|block| block.is_terminal()).map(
            |block| async move {
                live_session_ids(rex_session, block.id())
                    .await
                    .map(|ids| (block, ids))
            },
        ))
        .await?;
    if found.iter().all(|(_, ids)| ids.is_empty()) {
        return Ok(Vec::new());
    }
    let windows: RexWindows = json(&["window", "ls", "--session", rex_session, "--json"]).await?;
    found
        .into_iter()
        .filter(|(_, ids)| !ids.is_empty())
        .map(|(block, session_ids)| {
            let window = windows
                .windows
                .iter()
                .find(|window| Some(window.window_id.as_str()) == block.window_id())
                .ok_or_else(|| Error::MissingWindow(block.id().to_owned()))?;
            Ok(LiveBlock {
                block: block.id().to_owned(),
                window: window.label.clone(),
                rex_session: rex_session.to_owned(),
                session_ids,
            })
        })
        .collect()
}

async fn block_call<T: DeserializeOwned>(
    rex_session: &str,
    block: &str,
    method: &str,
) -> Result<T, Error> {
    json(&[
        "block",
        "call",
        "--session",
        rex_session,
        "-b",
        block,
        method,
    ])
    .await
}

async fn live_session_ids(rex_session: &str, block: &str) -> Result<Vec<String>, Error> {
    let status: Records<ProgramStatus> = block_call(rex_session, block, "program_status").await?;
    let mut owners: Vec<_> = status
        .records
        .into_iter()
        .filter(|record| record.app.as_deref() == Some("nanocode"))
        .filter_map(|record| record.owner)
        .collect();
    if owners.is_empty() {
        return Ok(Vec::new());
    }
    let process: TerminalProcess = block_call(rex_session, block, "process").await?;
    owners.retain(|owner| process.has_owner(owner));
    if owners.is_empty() {
        return Ok(Vec::new());
    }
    let resume: Records<ResumeRecord> =
        block_call(rex_session, block, "program_resume_records").await?;
    Ok(resume
        .records
        .into_iter()
        .filter(|record| owners.contains(&record.owner))
        .filter_map(|record| match record.command.as_slice() {
            [_, flag, id, ..] if flag == "--resume" => Some(id.clone()),
            _ => None,
        })
        .collect())
}

pub(crate) async fn focus_live_session(
    current: &str,
    session_id: &str,
) -> Result<Option<String>, Error> {
    let live = live_sessions().await?;
    let Some(target) = live
        .0
        .into_iter()
        .find(|live| live.block != current && live.has_session(session_id))
    else {
        return Ok(None);
    };
    run(&["focus", "--session", &target.rex_session, &target.block]).await?;
    Ok(Some(target.window))
}

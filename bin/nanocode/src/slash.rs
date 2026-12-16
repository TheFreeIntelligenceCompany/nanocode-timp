use std::path::Path;

use nanocode_tui::{
    picker::{Picker, PickerItem},
    terminal::{Notifications, TerminalSession},
    theme::Theme,
    transcript::NoticeLevel,
};

use crate::app::{App, Overlay, PickerPurpose, TurnState};
use crate::commands::COMMANDS;
use crate::host::Result;

pub const INTERRUPTED_TURN: &str = "Interrupted turn · /resume to continue";

const SECTIONS: [&str; 6] = [
    "Sessions",
    "Model and runtime",
    "Agents and panes",
    "Inspection and settings",
    "Tools and local data",
    "Account",
];

fn section(command: &str) -> &'static str {
    match command {
        "/new" | "/clear" | "/reset" | "/resume" | "/sessions" | "/fork" | "/rename"
        | "/compact" | "/reload" | "/quit" | "/exit" => SECTIONS[0],
        "/model" | "/harness" | "/thinking" | "/effort" | "/fast" | "/ultrafast" | "/default"
        | "/hands" => SECTIONS[1],
        "/agents" | "/agent" | "/stop" | "/btw" | "/collapse" | "/split" | "/close" | "/zoom" => {
            SECTIONS[2]
        }
        "/login" | "/provider" | "/fund" | "/account" | "/pass" | "/timp" | "/proof"
        | "/keeper" => SECTIONS[5],
        "/image" | "/img" | "/images" | "/paste" | "/detach" | "/copy" | "/skills" | "/mcp" => {
            SECTIONS[4]
        }
        _ => SECTIONS[3],
    }
}

const PROVIDERS: [(&str, &str); 8] = [
    ("codex", "ChatGPT sign-in for Codex models"),
    ("claude", "Claude sign-in for Claude models"),
    ("google", "Google sign-in for Gemini"),
    ("antigravity", "Google's Antigravity subscription"),
    ("google-ai-plan", "your Google AI plan's quota"),
    ("vertex", "Vertex AI in a Google Cloud project"),
    ("tempo", "Tempo ID, which pays for tools and tempo/ models"),
    ("opencode", "OpenCode sign-in"),
];

#[derive(Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Field {
    Model,
    Context,
    Tokens,
    Cost,
    Session,
    Workspace,
}

impl Field {
    const ALL: [Self; 6] = [
        Self::Model,
        Self::Context,
        Self::Tokens,
        Self::Cost,
        Self::Session,
        Self::Workspace,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::Context => "context",
            Self::Tokens => "tokens",
            Self::Cost => "cost",
            Self::Session => "session",
            Self::Workspace => "workspace",
        }
    }

    const fn about(self) -> &'static str {
        match self {
            Self::Model => "the harness, model, thinking level and speed tier",
            Self::Context => "input tokens of the latest model call",
            Self::Tokens => "input, output and cached tokens this session",
            Self::Cost => "what this session's turns cost",
            Self::Session => "the end of the session id",
            Self::Workspace => "the workspace path",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|field| field.name() == text)
    }
}

#[derive(Clone, serde::Deserialize)]
pub struct StatusLine {
    #[serde(default)]
    pub left: Vec<Field>,
    #[serde(default)]
    pub right: Vec<Field>,
}

impl StatusLine {
    pub fn shown(&self, field: Field) -> bool {
        self.left.contains(&field) || self.right.contains(&field)
    }

    fn toggle(&mut self, field: Field) -> bool {
        let shown = self.shown(field);
        if shown {
            self.left.retain(|listed| *listed != field);
            self.right.retain(|listed| *listed != field);
        } else {
            self.left.push(field);
        }
        !shown
    }
}

impl Default for StatusLine {
    fn default() -> Self {
        Self {
            left: vec![Field::Model, Field::Session, Field::Workspace],
            right: Vec::new(),
        }
    }
}

#[derive(Default, serde::Deserialize)]
pub struct Style {
    #[serde(default)]
    pub statusline: StatusLine,
    #[serde(flatten)]
    pub theme: Theme,
}

pub async fn style(home: &Path) -> Result<Style> {
    let path = home.join("tui.json");
    let (read, path) =
        nanocode_platform::spawn_blocking(move || (std::fs::read(&path), path)).await?;
    match read {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)
            .map_err(|error| format!("{}: {error}", path.display()))?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Style::default()),
        Err(error) => Err(format!("{}: {error}", path.display()).into()),
    }
}

pub enum TerminalRequest {
    Stats,
    Sound(Option<bool>),
}

pub enum LastSession {
    NotChecked,
    Settled,
    Interrupted,
    Unreadable(String),
}

#[derive(Default)]
pub struct Slash {
    pub statusline: StatusLine,
    pub terminal: Option<TerminalRequest>,
    pub unmuted: Option<Notifications>,
    pub resizes: u64,
    pub stream_events: u64,
}

pub enum HelpEntry {
    Keys,
    Command(&'static str, bool),
}

pub async fn last_session(host: &crate::host::Host) -> LastSession {
    let Some(store) = host.config.store.as_ref() else {
        return LastSession::NotChecked;
    };
    let latest = match store
        .brief_page(
            Some(host.config.workspace.as_path()),
            1,
            crate::sessions::user_facing,
        )
        .await
    {
        Ok(page) => page.into_iter().next(),
        Err(error) => return LastSession::Unreadable(error.to_string()),
    };
    let Some(latest) = latest else {
        return LastSession::Settled;
    };
    match store.turns(&latest.session_id).await {
        Ok(turns)
            if turns
                .iter()
                .any(|turn| turn.status == nanocode::durability::TurnStatus::Pending) =>
        {
            LastSession::Interrupted
        }
        Ok(_) => LastSession::Settled,
        Err(error) => LastSession::Unreadable(error.to_string()),
    }
}

impl App {
    pub(crate) fn show_last_session(&mut self, last: LastSession) {
        match last {
            LastSession::Interrupted => self.trace(INTERRUPTED_TURN),
            LastSession::Unreadable(error) => self.notice(
                NoticeLevel::Warning,
                format!("could not read the last session's turns: {error}"),
            ),
            LastSession::NotChecked | LastSession::Settled => {}
        }
    }

    pub(crate) fn open_help(&mut self) {
        let extra = self.host.config.clients.panel_command();
        let listed = COMMANDS
            .iter()
            .map(|(command, usage, about)| (*command, *usage, *about))
            .chain(extra.map(|(command, about)| (command, "", about)))
            .collect::<Vec<_>>();
        let mut items =
            vec![PickerItem::choice("keyboard shortcuts").detail("F1 · every key binding")];
        let mut entries = vec![Some(HelpEntry::Keys)];
        for name in SECTIONS {
            items.push(PickerItem::header(name));
            entries.push(None);
            for (command, usage, about) in listed.iter().filter(|row| section(row.0) == name) {
                let detail = match usage.is_empty() {
                    true => (*about).to_owned(),
                    false => format!("{usage} · {about}"),
                };
                items.push(PickerItem::choice(*command).detail(detail));
                entries.push(Some(HelpEntry::Command(command, usage.is_empty())));
            }
        }
        let picker = Picker::new("Help", items).filterable().footer(
            "type to filter commands, descriptions and sections · enter run or fill in · esc close",
        );
        self.overlay = Some(Overlay::Picker(PickerPurpose::Help(entries), picker));
    }

    pub(crate) fn help_picked(&mut self, entry: &HelpEntry) {
        match entry {
            HelpEntry::Keys => self.overlay = Some(Overlay::Help(0)),
            HelpEntry::Command(command, true) => self.command(&command[1..]),
            HelpEntry::Command(command, false) => self.composer.set_text(format!("{command} ")),
        }
    }

    pub(crate) fn open_login(&mut self) {
        let items = PROVIDERS
            .iter()
            .map(|(name, about)| PickerItem::choice(*name).detail(*about))
            .collect();
        let picker = Picker::new("Sign in", items).footer("enter signs in · esc cancel");
        self.overlay = Some(Overlay::Picker(PickerPurpose::Login, picker));
    }

    pub(crate) fn login_picked(&mut self, index: usize) {
        if let Some((name, _)) = PROVIDERS.get(index) {
            self.login(name);
        }
    }

    pub(crate) fn mcp_servers(&mut self) {
        let path = self.home.join(crate::mcp_config::FILE);
        let names = self
            .host
            .config
            .clients
            .mcp_server_names()
            .collect::<Vec<_>>();
        let report = match names.is_empty() {
            true => format!(
                "no MCP servers; add them under mcpServers in {} and restart",
                path.display()
            ),
            false => format!(
                "{} MCP server(s) from {}: {}",
                names.len(),
                path.display(),
                names.join(", ")
            ),
        };
        self.notice(NoticeLevel::Info, report);
    }

    pub(crate) fn reset_session(&mut self) {
        if !matches!(self.turn, TurnState::Idle) {
            self.flash("interrupt the running turn (esc) before resetting the session");
            return;
        }
        let shells = self.shells.len();
        self.interrupt_shells();
        self.new_session();
        if shells > 0 {
            self.notice(
                NoticeLevel::Info,
                format!("stopped {shells} shell command(s)"),
            );
        }
    }

    pub(crate) fn attach_image(&mut self, argument: &str) {
        if argument.is_empty() {
            self.paste_image();
            return;
        }
        match crate::extras::image_path(argument, &self.host.config.workspace) {
            Some(path) => self.attach(path),
            None => self.notice(
                NoticeLevel::Error,
                format!(
                    "{argument} is not an image file; /image takes the path of a {} file",
                    crate::extras::IMAGE_EXTENSIONS.join(" | ")
                ),
            ),
        }
    }

    pub(crate) fn images(&mut self, argument: &str) {
        match argument {
            "clear" => {
                let count = self.attachments.len();
                self.attachments.clear();
                self.flash(format!("removed {count} pending image(s)"));
            }
            "" if self.attachments.is_empty() => {
                self.flash("no pending images; /image <path> or /paste attaches one");
            }
            "" => {
                let listed = self
                    .attachments
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>()
                    .join("\n");
                self.notice(
                    NoticeLevel::Info,
                    format!(
                        "{} pending image(s), sent with your next message · /images clear removes them\n{listed}",
                        self.attachments.len()
                    ),
                );
            }
            other => self.notice(
                NoticeLevel::Error,
                format!("unknown /images argument {other:?}; use /images or /images clear"),
            ),
        }
    }

    pub(crate) fn switch_tier(&mut self, tier: nanocode::ServiceTier) {
        let capabilities = self.model.capabilities(nanocode::ModelTransport::Native);
        if !capabilities.service_tiers().any(|offered| offered == tier) {
            self.notice(
                NoticeLevel::Error,
                format!(
                    "{} does not offer the {} tier",
                    self.route.label(&self.model),
                    tier.as_str()
                ),
            );
            return;
        }
        self.request_switch(self.model.clone(), self.thinking, tier, self.route);
    }

    pub(crate) fn ultrafast(&mut self, argument: &str) {
        match argument {
            "on" => self.switch_tier(nanocode::ServiceTier::Ultrafast),
            "off" => self.switch_tier(nanocode::ServiceTier::Standard),
            "" | "status" => {
                let on = self.tier == nanocode::ServiceTier::Ultrafast;
                self.trace(format!(
                    "ultrafast is {} · tier {}",
                    if on { "on" } else { "off" },
                    self.tier.as_str()
                ));
            }
            other => self.notice(
                NoticeLevel::Error,
                format!("unknown /ultrafast argument {other:?}; use on, off or status"),
            ),
        }
    }

    pub(crate) fn status_report(&mut self) {
        let session = self.session_id().unwrap_or_else(|| "not started".into());
        let store = if self.host.config.store.is_some() {
            "durable"
        } else {
            "ephemeral"
        };
        let title = self
            .title()
            .map_or_else(String::new, |title| format!("title {title}\n"));
        let route = self
            .host
            .config
            .gateway
            .as_ref()
            .map_or_else(String::new, |gateway| {
                format!("\nroute {}", gateway.describe())
            });
        let report = format!(
            "session {session} ({store})\n{title}model {} · {} harness · thinking {} · tier {}\nworkspace {}\ntools {}{route}",
            self.route.label(&self.model),
            crate::app::family_label(&self.model.family()),
            self.thinking,
            self.tier.as_str(),
            self.host.config.workspace.display(),
            self.runner_status(),
        );
        self.notice(NoticeLevel::Info, report);
    }

    pub(crate) fn version(&mut self) {
        self.notice(
            NoticeLevel::Info,
            format!("nanocode {}", env!("CARGO_PKG_VERSION")),
        );
    }

    pub(crate) fn timp_slash(&mut self, argument: &str) {
        let report = match argument.trim() {
            "proof" => crate::timp::format_proof_report(),
            "keeper" => crate::timp::format_keeper_report(),
            _ => crate::timp::format_status_report(),
        };
        self.notice(NoticeLevel::Info, report);
    }

    pub(crate) fn proof_slash(&mut self) {
        self.notice(NoticeLevel::Info, crate::timp::format_proof_report());
    }

    pub(crate) fn keeper_slash(&mut self) {
        self.notice(NoticeLevel::Info, crate::timp::format_keeper_report());
    }

    pub(crate) fn sound(&mut self, argument: &str) {
        let wanted = match argument {
            "" => None,
            "on" => Some(true),
            "off" => Some(false),
            other => {
                self.notice(
                    NoticeLevel::Error,
                    format!("unknown /sound argument {other:?}; use on or off"),
                );
                return;
            }
        };
        self.slash.terminal = Some(TerminalRequest::Sound(wanted));
    }

    pub(crate) fn statusline(&mut self, argument: &str) {
        if argument.is_empty() {
            let items = Field::ALL
                .into_iter()
                .map(|field| {
                    PickerItem::choice(field.name())
                        .detail(field.about())
                        .badge(if self.slash.statusline.shown(field) {
                            "on"
                        } else {
                            "off"
                        })
                })
                .collect();
            let picker =
                Picker::new("Status line", items).footer("enter toggles the field · esc close");
            self.overlay = Some(Overlay::Picker(PickerPurpose::StatusLine, picker));
            return;
        }
        match Field::parse(argument) {
            Some(field) => self.toggle_field(field),
            None => self.notice(
                NoticeLevel::Error,
                format!(
                    "unknown status line field {argument:?}; use model, context, tokens, cost, session or workspace"
                ),
            ),
        }
    }

    pub(crate) fn statusline_picked(&mut self, index: usize) {
        if let Some(field) = Field::ALL.get(index) {
            self.toggle_field(*field);
        }
    }

    fn toggle_field(&mut self, field: Field) {
        let shown = self.slash.statusline.toggle(field);
        self.flash(format!(
            "{} {} the status line",
            field.name(),
            if shown { "shown in" } else { "hidden from" }
        ));
    }

    pub(crate) fn terminal_request(&mut self, terminal: &mut TerminalSession) {
        match self.slash.terminal.take() {
            Some(TerminalRequest::Stats) => {
                let stats = terminal.stats();
                self.notice(
                    NoticeLevel::Info,
                    format!(
                        "terminal · {} bytes written · {} frames drawn · {} skipped · {} full repaints · {} resizes · {} stream events\nfor token usage, use /usage",
                        stats.bytes,
                        stats.frames,
                        stats.skipped,
                        stats.full_repaints,
                        self.slash.resizes,
                        self.slash.stream_events,
                    ),
                );
            }
            Some(TerminalRequest::Sound(wanted)) => {
                let current = terminal.options().notifications;
                let on = current != Notifications::Off;
                let next = match wanted.unwrap_or(!on) {
                    false => {
                        if on {
                            self.slash.unmuted = Some(current);
                        }
                        Notifications::Off
                    }
                    true if on => current,
                    true => self.slash.unmuted.unwrap_or(Notifications::Bell),
                };
                terminal.set_notifications(next);
                self.flash(match next {
                    Notifications::Off => "sound off: no bell or notification when a turn ends",
                    Notifications::Bell => {
                        "sound on: the bell rings when a turn ends while you are away"
                    }
                    _ => "sound on: a notification or bell when a turn ends while you are away",
                });
            }
            None => {}
        }
    }
}

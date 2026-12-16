pub const COMMANDS: [(&str, &str, &str); 58] = [
    (
        "/model",
        "[model]",
        "choose the model, thinking and speed for a new thread; tempo/<model> runs on the Tempo gateway; /default saves the selection for future launches",
    ),
    (
        "/harness",
        "[codex|claude]",
        "run the thread on the Codex or Claude harness",
    ),
    (
        "/thinking",
        "[none|low|medium|high|xhigh|max|ultra]",
        "set the thinking level, or open the thinking dial",
    ),
    (
        "/effort",
        "[none|low|medium|high|xhigh|max|ultra]",
        "set the thinking level, or open the thinking dial",
    ),
    (
        "/fast",
        "[on|off|standard|fast|ultrafast]",
        "turn Fast mode on or off, set the service tier, or cycle it",
    ),
    (
        "/ultrafast",
        "[on|off|status]",
        "turn the Ultrafast tier on or off; alone or with status shows it",
    ),
    (
        "/btw",
        "[question]",
        "open the side pane: a forked side thread that never interrupts the turn; /btw agent|stop #id for its subagents",
    ),
    ("/resume", "", "resume a saved session"),
    (
        "/sessions",
        "",
        "list this workspace's saved sessions to resume one",
    ),
    (
        "/login",
        "[codex|claude|google|antigravity|google-ai-plan|vertex|tempo|opencode]",
        "sign in with ChatGPT, Claude, Google (Antigravity subscription), Vertex AI, Tempo ID or OpenCode; alone opens the provider picker; explicit Google API key, gateway and Vertex configuration is preserved",
    ),
    (
        "/provider",
        "[codex|claude|google|antigravity|google-ai-plan|vertex|tempo|opencode]",
        "choose a provider to sign in to (as /login)",
    ),
    (
        "/fund",
        "[usd]",
        "buy MACH by card on Tempo ID for the Tempo account that pays for tools and tempo/ models",
    ),
    (
        "/account",
        "",
        "open Tempo ID and show the Tempo account nanocode pays from",
    ),
    (
        "/pass",
        "[email|code]",
        "answer an MPP service that asks for an email pass; alone declines",
    ),
    (
        "/timp",
        "[status|proof|keeper]",
        "show TIMP local wallet, Base Sepolia balances, and confidential TEE proxy health",
    ),
    (
        "/proof",
        "",
        "verify live TIMP TDX + NVIDIA H200 attestation, pinned TLS SPKI, and latest receipt",
    ),
    (
        "/keeper",
        "",
        "show TIMP Base Sepolia DeliveryChannel settlement status",
    ),
    ("/new", "", "start a new session"),
    (
        "/reset",
        "",
        "start a new session and stop running shell commands",
    ),
    (
        "/rename",
        "[title]",
        "name this session; alone names it from its latest messages",
    ),
    (
        "/fork",
        "",
        "start a new session from before a chosen prompt, with that prompt in the composer",
    ),
    (
        "/agents",
        "[all]",
        "toggle the tree of active subagents; all lists finished ones too",
    ),
    ("/compact", "", "compact the conversation context"),
    (
        "/context",
        "",
        "token usage for the last turn and the session",
    ),
    (
        "/usage",
        "",
        "token usage for the last turn and the session",
    ),
    ("/copy", "", "copy the last reply to the clipboard"),
    (
        "/mcp",
        "[list]",
        "list the MCP servers configured in mcp.json",
    ),
    ("/theme", "[auto|dark|light]", "choose the theme"),
    ("/skills", "", "insert a skill from this workspace"),
    (
        "/image",
        "[path]",
        "attach an image file; alone attaches the clipboard image",
    ),
    ("/img", "[path]", "attach an image file (alias of /image)"),
    (
        "/images",
        "[clear]",
        "list pending images, or remove them with clear",
    ),
    ("/paste", "", "attach an image from the clipboard"),
    ("/detach", "", "remove pending image attachments"),
    (
        "/default",
        "[show | reset | [harness] [model] [thinking] [tier]]",
        "save the selected harness, model, thinking and tier for new launches; show displays the saved settings",
    ),
    ("/session", "", "show session, model and tool details"),
    (
        "/status",
        "",
        "show the session id, model, harness, workspace and tools",
    ),
    (
        "/stats",
        "",
        "show terminal rendering counters: bytes written, frames, repaints, resizes and stream events",
    ),
    ("/version", "", "show the installed version"),
    (
        "/statusline",
        "[model|context|tokens|cost|session|workspace]",
        "choose which fields the footer shows, or toggle the one you name",
    ),
    (
        "/sound",
        "[on|off]",
        "turn the bell or notification for finished turns on or off; alone toggles it",
    ),
    (
        "/id",
        "",
        "show the session id and copy it to the clipboard",
    ),
    (
        "/hands",
        "[list|connect <url>|listen <address>|select [name]|disconnect <name>|stop-listening]",
        "list, connect, listen, select or disconnect hands",
    ),
    ("/expand", "", "expand or collapse tools and reasoning"),
    (
        "/quiet",
        "",
        "toggle one line per reasoning step and tool call for this session; failures keep their output",
    ),
    (
        "/mouse",
        "",
        "toggle mouse capture for native text selection",
    ),
    (
        "/help",
        "",
        "browse every command; type to filter by name, description or section",
    ),
    ("/keys", "", "show key bindings"),
    ("/clear", "", "start a new session"),
    (
        "/collapse",
        "",
        "send the side pane's conversation to its thread and close it",
    ),
    ("/split", "", "open the side thread in a new terminal pane"),
    (
        "/close",
        "",
        "close the side pane without touching the thread",
    ),
    (
        "/zoom",
        "",
        "toggle the focused pane between split and full width",
    ),
    (
        "/agent",
        "[#id|role]",
        "focus a subagent and message it; alone returns to the main thread",
    ),
    (
        "/stop",
        "[#id|role]",
        "close a subagent and its children for good; alone closes the focused one; esc esc only interrupts",
    ),
    (
        "/reload",
        "",
        "restart all nc windows with the newest binary, continuing active turns and queued prompts",
    ),
    ("/quit", "", "exit nanocode"),
    ("/exit", "", "exit nanocode (alias of /quit)"),
];

pub const ALIASES: [(&str, &str); 11] = [
    ("/m", "/model"),
    ("/reasoning", "/thinking"),
    ("/tier", "/fast"),
    ("/defaults", "/default"),
    ("/focus", "/agent"),
    ("/stop-agent", "/stop"),
    ("/skill", "/skills"),
    ("/runner", "/hands"),
    ("/?", "/keys"),
    ("/q", "/quit"),
    ("/restart", "/reload"),
];

use std::borrow::Cow;

use nanocode_arguments::{Alias, Argument, Command, Group, Matches, Parser};
use nanocode_tui::fuzzy::{self, Field};

use crate::app::App;

static RUNNER: Command = Command::new("/hands")
    .about("Manage hand connections and listeners. Without a subcommand, list them")
    .without_help_subcommand()
    .subcommands(&[
        Command::new("list")
            .about("Show hand names, connection status and listeners")
            .aliases(&[Alias::hidden("status")]),
        Command::new("connect")
            .about("Dial a hand started with 'nanocode hand --listen ADDR'")
            .groups(&[Group::named(
                "Connect",
                &[
                    Argument::positional("url", "URL", Parser::Text).required(),
                    Argument::value("token", "TOKEN", Parser::Text).long("token"),
                    Argument::value("name", "NAME", Parser::Text).long("name"),
                    Argument::flag("replace").long("replace"),
                ],
            )]),
        Command::new("listen")
            .about("Open a loopback listener and print the URL and pairing instructions")
            .groups(&[Group::named(
                "Listen",
                &[
                    Argument::positional("address", "ADDRESS", Parser::SocketAddress).required(),
                    Argument::value("token", "TOKEN", Parser::Text).long("token"),
                ],
            )]),
        Command::new("select")
            .about(
                "Run this session's exec cells on hand NAME, or on this machine without a name; scripts reach other hands with a hand argument on each tool call",
            )
            .groups(&[Group::named(
                "Select",
                &[Argument::positional("name", "NAME", Parser::Text)],
            )]),
        Command::new("disconnect")
            .about("Disconnect a hand by name")
            .groups(&[Group::named(
                "Disconnect",
                &[Argument::positional("name", "NAME", Parser::Text).required()],
            )]),
        Command::new("stop-listening").about("Stop all listeners"),
    ]);

pub struct RunnerCommand {
    pub action: Option<RunnerAction>,
}

pub enum RunnerAction {
    List,
    Connect {
        url: String,
        token: Option<String>,
        name: Option<String>,
        replace: bool,
    },
    Listen {
        address: std::net::SocketAddr,
        token: Option<String>,
    },
    Select {
        name: Option<String>,
    },
    Disconnect {
        name: String,
    },
    StopListening,
}

impl RunnerCommand {
    pub fn try_parse_from<I, T>(arguments: I) -> Result<Self, nanocode_arguments::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString>,
    {
        let matches = RUNNER.parse_from(arguments)?;
        Ok(Self {
            action: matches
                .subcommand()
                .map(|(name, matches)| RunnerAction::from_matches(name, matches)),
        })
    }
}

impl RunnerAction {
    fn from_matches(name: &str, matches: &Matches) -> Self {
        match name {
            "list" => Self::List,
            "connect" => Self::Connect {
                url: matches.text("url").expect("url is required"),
                token: matches.text("token"),
                name: matches.text("name"),
                replace: matches.flag("replace"),
            },
            "listen" => Self::Listen {
                address: matches.address("address").expect("address is required"),
                token: matches.text("token"),
            },
            "select" => Self::Select {
                name: matches.text("name"),
            },
            "disconnect" => Self::Disconnect {
                name: matches.text("name").expect("name is required"),
            },
            "stop-listening" => Self::StopListening,
            other => unreachable!("{other} is not a /hands subcommand"),
        }
    }
}

pub struct Candidate {
    pub label: Cow<'static, str>,
    pub detail: Cow<'static, str>,
    pub completion: String,
}

pub struct Choice {
    text: String,
    label: Cow<'static, str>,
}

pub enum Popup {
    Choices {
        candidates: Vec<Candidate>,
        selected: Option<usize>,
    },
    Usage {
        command: &'static str,
        usage: &'static str,
        about: &'static str,
    },
}

fn listed(
    extra: Option<(&'static str, &'static str)>,
) -> impl Iterator<Item = (&'static str, &'static str, &'static str)> {
    COMMANDS
        .iter()
        .copied()
        .chain(extra.map(|(command, about)| (command, "", about)))
}

fn names(command: &'static str) -> impl Iterator<Item = &'static str> {
    std::iter::once(command).chain(
        ALIASES
            .iter()
            .filter(move |(_, target)| *target == command)
            .map(|(alias, _)| *alias),
    )
}

fn canonical(name: &str) -> &str {
    ALIASES
        .iter()
        .find(|(alias, _)| *alias == name)
        .map_or(name, |(_, command)| command)
}

fn ranked<'a, T>(query: &str, items: impl IntoIterator<Item = (Vec<Field<'a>>, T)>) -> Vec<T> {
    let mut ranked = items
        .into_iter()
        .filter_map(|(fields, item)| fuzzy::find(query, &fields).map(|found| (found.rank(), item)))
        .collect::<Vec<_>>();
    ranked.sort_by_key(|(rank, _)| *rank);
    ranked.into_iter().map(|(_, item)| item).collect()
}

fn matching(
    prefix: &str,
    extra: Option<(&'static str, &'static str)>,
) -> Vec<(&'static str, &'static str)> {
    ranked(
        prefix,
        listed(extra).map(|(command, _, about)| {
            (names(command).map(Field::Name).collect(), (command, about))
        }),
    )
}

fn literal_words(usage: &'static str) -> Vec<&'static str> {
    usage
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split('|')
        .filter_map(|alternative| alternative.split_whitespace().next())
        .filter(|word| !word.starts_with(['[', '<', '#']))
        .collect()
}

pub fn needs_argument(text: &str) -> bool {
    COMMANDS
        .iter()
        .any(|(command, usage, _)| *command == text && !usage.is_empty() && !usage.starts_with('['))
}

pub fn closest(name: &str, extra: Option<(&'static str, &'static str)>) -> Option<&'static str> {
    let typed = format!("/{name}");
    let close = fuzzy::nearest(
        &typed,
        listed(extra).flat_map(|(command, _, _)| names(command)),
    )?;
    Some(
        listed(extra)
            .map(|(command, _, _)| command)
            .find(|command| *command == canonical(close))
            .unwrap_or(close),
    )
}

impl App {
    pub(crate) fn command_popup(&self) -> Option<Popup> {
        let text = self.composer.text();
        if self.overlay.is_some() || !text.starts_with('/') || text.contains('\n') {
            return None;
        }
        let extra = self.host.config.clients.panel_command();
        let Some((name, _)) = text.split_once(' ') else {
            let candidates = matching(text, extra)
                .into_iter()
                .map(|(command, about)| Candidate {
                    label: command.into(),
                    detail: about.into(),
                    completion: format!("{command} "),
                })
                .collect::<Vec<_>>();
            return (!candidates.is_empty()).then(|| Popup::Choices {
                selected: Some(self.chosen(&candidates).unwrap_or(0)),
                candidates,
            });
        };
        match self
            .agent_argument_candidates(text)
            .or_else(|| self.argument_candidates(text, extra))
        {
            Some(candidates) => Some(Popup::Choices {
                selected: self.chosen(&candidates),
                candidates,
            }),
            None => listed(extra)
                .find(|(command, usage, _)| *command == canonical(name) && !usage.is_empty())
                .map(|(command, usage, about)| Popup::Usage {
                    command,
                    usage,
                    about,
                }),
        }
    }

    fn argument_words(
        &self,
        command: &str,
        extra: Option<(&'static str, &'static str)>,
    ) -> Vec<(String, String)> {
        let capabilities = self.model.capabilities(nanocode::ModelTransport::Native);
        match command {
            "/model" => crate::models::catalog(&self.host.config.clients)
                .into_iter()
                .flat_map(|group| group.models)
                .map(|(route, model, about)| {
                    let name = model.display_name();
                    let detail = if name == model.as_str() {
                        about.unwrap_or_default()
                    } else {
                        name.to_owned()
                    };
                    (route.label(&model), detail)
                })
                .collect(),
            "/thinking" | "/effort" => capabilities
                .thinking()
                .map(|thinking| {
                    let current = if thinking == self.thinking {
                        "current"
                    } else {
                        ""
                    };
                    (thinking.as_str().to_owned(), current.to_owned())
                })
                .collect(),
            "/fast" => capabilities
                .service_tiers()
                .map(|tier| {
                    let current = if tier == self.tier { "current" } else { "" };
                    (tier.as_str().to_owned(), current.to_owned())
                })
                .collect(),
            "/harness" | "/theme" | "/login" | "/provider" | "/agents" | "/hands" | "/default"
            | "/ultrafast" | "/images" | "/sound" | "/statusline" | "/mcp" => listed(extra)
                .find(|(listed, _, _)| *listed == command)
                .map(|(_, usage, _)| literal_words(usage))
                .unwrap_or_default()
                .into_iter()
                .map(|word| (word.to_owned(), String::new()))
                .collect(),
            _ => Vec::new(),
        }
    }

    fn argument_candidates(
        &self,
        text: &str,
        extra: Option<(&'static str, &'static str)>,
    ) -> Option<Vec<Candidate>> {
        let (name, partial) = text.split_once(' ')?;
        if partial.contains(' ') {
            return None;
        }
        let words = self.argument_words(canonical(name), extra);
        let candidates = ranked(
            partial,
            words.iter().map(|(word, detail)| {
                let short = word
                    .rsplit_once('/')
                    .map_or(word.as_str(), |(_, short)| short);
                (
                    vec![Field::Name(word), Field::Name(short)],
                    Candidate {
                        label: word.clone().into(),
                        detail: detail.clone().into(),
                        completion: format!("{name} {word}"),
                    },
                )
            }),
        );
        (!candidates.is_empty()).then_some(candidates)
    }

    pub(crate) fn choose_command(&mut self, candidate: &Candidate) {
        self.command_choice = Some(Choice {
            text: self.composer.text().to_owned(),
            label: candidate.label.clone(),
        });
    }

    fn chosen(&self, candidates: &[Candidate]) -> Option<usize> {
        let choice = self
            .command_choice
            .as_ref()
            .filter(|choice| choice.text == self.composer.text())?;
        candidates
            .iter()
            .position(|candidate| candidate.label == choice.label)
    }
}

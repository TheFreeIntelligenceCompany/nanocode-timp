use crate::app::{App, AppEvent};
use nanocode::{Agent, NanocodeError, SessionTitle};
use nanocode_sync::{mpsc::UnboundedSender, watch};
use nanocode_tui::transcript::NoticeLevel;

const RENAME_PROMPT: &str = "Name this session so the user can pick it out of a long list of sessions. Name what the session is about now, judged by its most recent messages: the work may have moved away from where it started, and the title follows it there. Write a short noun phrase of two to five words in sentence case, in the language the user writes in. Lead with the most specific component, feature, file, function, error or concept being worked on, kept verbatim, and leave out request verbs such as fix, add, implement or investigate. Reply with the title alone on one line: no quotes, punctuation around it, or explanation.";

fn unquote(text: &str) -> &str {
    text.trim()
        .trim_matches(|c| matches!(c, '"' | '\'' | '`' | '*' | '“' | '”'))
        .trim()
}

pub(crate) enum Naming {
    Chosen {
        title: String,
    },
    Reading {
        session: String,
        prompt: Option<String>,
    },
    Untitled {
        session: String,
    },
    Generating {
        session: String,
    },
    Titled {
        session: String,
        title: String,
    },
    Unsupported {
        session: String,
    },
}

pub(crate) enum TitleUpdate {
    Read(Result<Option<String>, NanocodeError>),
    Generated(Result<Option<String>, NanocodeError>),
    Renamed(Result<Option<String>, String>),
}

impl Naming {
    fn session(&self) -> Option<&str> {
        match self {
            Self::Chosen { .. } => None,
            Self::Reading { session, .. }
            | Self::Untitled { session }
            | Self::Generating { session }
            | Self::Titled { session, .. }
            | Self::Unsupported { session } => Some(session),
        }
    }
}

pub(crate) fn chosen_title(args: &crate::cli::SessionArgs) -> crate::host::Result<Option<String>> {
    match &args.name {
        Some(title) if title.trim().is_empty() || title.chars().any(char::is_control) => {
            Err("--name must be one non-empty line".into())
        }
        name => Ok(name.clone()),
    }
}

pub(crate) fn rex_tab_titles(tx: UnboundedSender<AppEvent>) -> Option<watch::Sender<String>> {
    let block = crate::rex::current_block()?;
    let (titles, mut pending) = watch::channel(String::new());
    nanocode_platform::spawn_task(async move {
        while pending.changed().await.is_ok() {
            let title = pending.borrow_and_update();
            if let Err(error) =
                crate::rex::run(&["window", "rename", "--session", &block, "--", &title]).await
            {
                drop(tx.send(AppEvent::Notice(
                    NoticeLevel::Warning,
                    format!("Conversation renamed, but the Rex tab rename failed: {error}"),
                )));
            }
        }
    });
    Some(titles)
}

impl App {
    pub(crate) fn title(&self) -> Option<&str> {
        match &self.naming {
            Some(Naming::Titled { title, .. }) => Some(title),
            _ => None,
        }
    }

    pub(crate) fn read_title(&mut self, agent: &Agent) {
        let session = agent.session_id().to_owned();
        let (naming, chosen) = match self.naming.take() {
            Some(Naming::Chosen { title }) => (
                Naming::Titled {
                    session: session.clone(),
                    title: title.clone(),
                },
                Some(title),
            ),
            Some(naming) if naming.session() == Some(session.as_str()) => {
                self.naming = Some(naming);
                return;
            }
            _ => (
                Naming::Reading {
                    session: session.clone(),
                    prompt: None,
                },
                None,
            ),
        };
        self.naming = Some(naming);
        let agent = agent.clone();
        let tx = self.tx.clone();
        nanocode_platform::spawn_task(async move {
            let result = match chosen {
                Some(title) => agent.set_title(SessionTitle::Chosen(title)).await,
                None => agent.title().await,
            };
            drop(tx.send(AppEvent::Title {
                session,
                update: TitleUpdate::Read(result),
            }));
        });
    }

    pub(crate) fn name_session(&mut self, agent: &Agent, prompt: &str) {
        let session = agent.session_id();
        match self.naming.as_mut() {
            Some(Naming::Reading {
                session: reading,
                prompt: pending,
            }) if reading == session => {
                pending.get_or_insert_with(|| prompt.to_owned());
            }
            Some(Naming::Untitled { session: untitled }) if untitled == session => {
                self.generate_title(agent.clone(), prompt.to_owned());
            }
            _ => {}
        }
    }

    fn generate_title(&mut self, agent: Agent, prompt: String) {
        let session = agent.session_id().to_owned();
        self.naming = Some(Naming::Generating {
            session: session.clone(),
        });
        let tx = self.tx.clone();
        nanocode_platform::spawn_task(async move {
            let result = match agent.generate_title(prompt).await {
                Ok(Some(title)) => agent.set_title(SessionTitle::Generated(title)).await,
                outcome => outcome,
            };
            drop(tx.send(AppEvent::Title {
                session,
                update: TitleUpdate::Generated(result),
            }));
        });
    }

    pub(crate) fn rename(&mut self, title: &str) {
        let Some(agent) = self.agent.clone() else {
            self.flash("the agent is still starting");
            return;
        };
        let title = title.trim().to_owned();
        if title.is_empty() && !self.session_started {
            self.flash("nothing to name yet: /rename <title>");
            return;
        }
        if title.is_empty() {
            self.flash("naming the session…");
        }
        let session = agent.session_id().to_owned();
        let tx = self.tx.clone();
        nanocode_platform::spawn_task(async move {
            let title = if title.is_empty() {
                agent
                    .side_question(RENAME_PROMPT)
                    .await
                    .map(|answer| unquote(answer.text()).to_owned())
            } else {
                Ok(title)
            };
            let result = match title {
                Ok(title) => agent.set_title(SessionTitle::Chosen(title)).await,
                Err(error) => Err(error),
            }
            .map_err(|error| error.to_string());
            drop(tx.send(AppEvent::Title {
                session,
                update: TitleUpdate::Renamed(result),
            }));
        });
    }

    pub(crate) fn title_update(&mut self, session: String, update: TitleUpdate) {
        if self
            .naming
            .as_ref()
            .is_none_or(|naming| naming.session() != Some(session.as_str()))
        {
            return;
        }
        let Some(previous) = self.naming.take() else {
            return;
        };
        let pending = match &previous {
            Naming::Reading { prompt, .. } => prompt.clone(),
            _ => None,
        };
        self.naming = Some(match update {
            TitleUpdate::Read(Ok(Some(title))) | TitleUpdate::Generated(Ok(Some(title))) => {
                Naming::Titled { session, title }
            }
            TitleUpdate::Renamed(Ok(Some(title))) => {
                if let Some(titles) = &self.rex_tab_titles
                    && titles.send(title.clone()).is_err()
                {
                    self.flash("Conversation renamed, but the Rex tab writer stopped");
                }
                Naming::Titled { session, title }
            }
            TitleUpdate::Read(Ok(None)) | TitleUpdate::Generated(Ok(None)) => {
                Naming::Untitled { session }
            }
            TitleUpdate::Renamed(Ok(None)) => {
                self.flash("the session was not renamed");
                previous
            }
            TitleUpdate::Read(Err(NanocodeError::UnsupportedCapability { .. }))
            | TitleUpdate::Generated(Err(NanocodeError::UnsupportedCapability { .. })) => {
                Naming::Unsupported { session }
            }
            TitleUpdate::Read(Err(error)) => {
                self.flash(format!("session title: {error}"));
                Naming::Unsupported { session }
            }
            TitleUpdate::Renamed(Err(error)) => {
                self.flash(format!("session title: {error}"));
                previous
            }
            TitleUpdate::Generated(Err(error)) => {
                nanocode_trace::warn!(target: "nanocode", %error, "session title generation failed");
                Naming::Untitled { session }
            }
        });
        if let (Some(prompt), Some(agent)) = (pending, self.agent.clone())
            && self.naming.as_ref().and_then(Naming::session) == Some(agent.session_id())
        {
            self.name_session(&agent, &prompt);
        }
    }
}

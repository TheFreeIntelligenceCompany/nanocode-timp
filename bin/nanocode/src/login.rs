use nanocode::{
    antigravity::{AuthMethod, DEFAULT_MODEL},
    claude::{ClaudeHomeLogin, subscription::ClaudeSubscriptionStatus},
    codex::auth::{ChatGptLogin, chatgpt_account_file, chatgpt_auth_file},
};
use nanocode_mpp::tempo_id::{self, DeviceLogin};
use nanocode_sync::mpsc::{Receiver, UnboundedSender, WeakSender, channel, unbounded_channel};
use nanocode_tui::transcript::NoticeLevel;

use crate::app::{App, AppEvent};

impl App {
    pub(crate) fn login(&mut self, argument: &str) {
        let _span = nanocode_trace::info_span!(target: "nanocode", "nc.action", action.name = "login", session.id = self.agent.as_ref().map(|agent| agent.session_id())).entered();
        let tx = self.tx.clone();
        let (provider, rest) = argument
            .trim()
            .split_once(char::is_whitespace)
            .unwrap_or((argument.trim(), ""));
        let (provider, account) = match provider.split_once('@') {
            Some((provider, account)) => (provider, Some(account.to_owned())),
            None => (provider, None),
        };
        match provider {
            "codex" | "chatgpt" | "openai" => {
                self.login_pasting(Pasting::Codex, account, rest.trim());
            }
            "claude" | "anthropic" => self.login_pasting(Pasting::Claude, account, rest.trim()),
            _ if account.is_some() => self.notice(
                NoticeLevel::Info,
                "named accounts work with /login claude@NAME and /login codex@NAME",
            ),
            "tempo" => {
                nanocode_platform::spawn_task(tempo(tx));
            }
            "opencode" | "opencode-go" => {
                nanocode_platform::spawn_task(opencode(tx));
            }
            "antigravity" => self.login_google(
                rest.trim(),
                Some(nanocode::antigravity::AuthMethod::Antigravity),
            ),
            "google-ai-plan" => self.login_google(
                rest.trim(),
                Some(nanocode::antigravity::AuthMethod::GoogleAiPlan),
            ),
            "vertex" => {
                self.login_google(rest.trim(), Some(nanocode::antigravity::AuthMethod::Vertex))
            }
            "google" | "gemini" => {
                let (method, callback) = rest
                    .trim()
                    .split_once(char::is_whitespace)
                    .unwrap_or((rest.trim(), ""));
                match method {
                    "antigravity" => self.login_google(
                        callback.trim(),
                        Some(nanocode::antigravity::AuthMethod::Antigravity),
                    ),
                    "plan" | "google-ai-plan" => self.login_google(
                        callback.trim(),
                        Some(nanocode::antigravity::AuthMethod::GoogleAiPlan),
                    ),
                    "vertex" => self.login_google(
                        callback.trim(),
                        Some(nanocode::antigravity::AuthMethod::Vertex),
                    ),
                    _ => self.login_google(rest.trim(), None),
                }
            }
            _ => self.notice(
                NoticeLevel::Info,
                "usage: /login codex[@NAME]|claude[@NAME]|google|antigravity|google-ai-plan|vertex|tempo|opencode",
            ),
        }
    }

    fn login_pasting(&mut self, login: Pasting, account: Option<String>, callback: &str) {
        let pending = match login {
            Pasting::Codex => &mut self.codex_callbacks,
            Pasting::Claude => &mut self.claude_callbacks,
        };
        let waiting = pending.as_ref().and_then(WeakSender::upgrade);
        let (name, command) = (login.name(), login.command(account.as_deref()));
        match (waiting, callback.is_empty()) {
            (Some(callbacks), false) => {
                if callbacks.try_send(callback.to_owned()).is_err() {
                    self.notice(
                        NoticeLevel::Info,
                        format!("{name} sign-in is processing a callback"),
                    );
                }
            }
            (Some(_), true) => self.notice(
                NoticeLevel::Info,
                format!(
                    "{name} sign-in is already running. Finish it in the browser or paste the \
                     authorization response with {command}."
                ),
            ),
            (None, false) => self.notice(
                NoticeLevel::Info,
                format!("Start a {name} sign-in with {command} before pasting a response."),
            ),
            (None, true) => {
                let (sender, receiver) = channel(1);
                *pending = Some(sender.downgrade());
                let tx = self.tx.clone();
                nanocode_platform::spawn_task(async move {
                    match login {
                        Pasting::Codex => codex(tx, receiver, account).await,
                        Pasting::Claude => claude(tx, receiver, account).await,
                    }
                    drop(sender);
                });
            }
        }
    }

    fn login_google(&mut self, code: &str, method: Option<nanocode::antigravity::AuthMethod>) {
        let waiting = self
            .google_codes
            .as_ref()
            .and_then(nanocode_sync::mpsc::WeakUnboundedSender::upgrade);
        match (waiting, code.is_empty()) {
            (Some(codes), false) => {
                drop(codes.send(code.to_owned()));
                self.notice(NoticeLevel::Info, "sent the authorization response to the pending Google sign-in");
            }
            (Some(_), true) => self.notice(
                NoticeLevel::Info,
                "a Google sign-in is already running: finish it in the browser, or use the paste instructions shown when it started",
            ),
            (None, false) => self.notice(
                NoticeLevel::Info,
                "no Google sign-in is waiting for an authorization response; /login google or /login antigravity starts one",
            ),
            (None, true) => {
                let (codes, waiting) = unbounded_channel();
                self.google_codes = Some(codes.downgrade());
                let antigravity = self.model.family().as_str() == nanocode::antigravity::FAMILY;
                let model = match antigravity {
                    true => self.model.as_str().to_owned(),
                    false => nanocode::antigravity::DEFAULT_MODEL.to_owned(),
                };
                let next = match (antigravity, self.agent.is_none()) {
                    (true, true) => "/new starts a session that uses it".to_owned(),
                    (true, false) => "restart nanocode to use it in a new session".to_owned(),
                    (false, _) => format!("restart with nanocode -m {model} to use it"),
                };
                nanocode_platform::spawn_task(google(
                    self.tx.clone(),
                    self.host.config.google.clone(),
                    method,
                    model,
                    next,
                    (codes, waiting),
                ));
            }
        }
    }

    pub(crate) fn fund(&mut self, argument: &str) {
        let _span = nanocode_trace::info_span!(target: "nanocode", "nc.action", action.name = "fund", session.id = self.agent.as_ref().map(|agent| agent.session_id())).entered();
        nanocode_platform::spawn_task(fund(
            self.tx.clone(),
            argument.trim().trim_start_matches('$').to_owned(),
        ));
    }

    pub(crate) fn pass(&mut self, argument: &str) {
        match self.host.config.clients.answering() {
            Some(answer) => {
                if let Some(reply) = answer(argument) {
                    self.notice(NoticeLevel::Info, format!("pass: {reply}"));
                }
            }
            None => self.notice(
                NoticeLevel::Info,
                "pass: no MPP service can ask for an email pass in this session",
            ),
        }
    }

    pub(crate) fn save_defaults(&mut self, argument: &str) {
        if argument.is_empty() && self.starting && self.pending_switch.is_none() {
            self.flash("wait for the session settings to finish applying, then run /default");
            return;
        }
        let selection = argument.is_empty().then(|| {
            self.pending_switch
                .clone()
                .unwrap_or_else(|| (self.model.clone(), self.thinking, self.tier, self.route))
        });
        let words = if argument.eq_ignore_ascii_case("show") {
            Vec::new()
        } else {
            argument.split_whitespace().map(str::to_owned).collect()
        };
        let clients = self.host.config.clients.clone();
        let home = self.home.clone();
        let tx = self.tx.clone();
        let task = async move {
            let report = match selection {
                Some((model, thinking, tier, route)) => {
                    crate::defaults::save_selection(&model, route, thinking, tier, &clients, &home)
                        .await
                }
                None => crate::defaults::run(&words, &clients, &home).await,
            };
            let notice = match report {
                Ok(report) => AppEvent::Notice(
                    NoticeLevel::Info,
                    format!("defaults for new sessions:\n{}", report.trim_end()),
                ),
                Err(error) => AppEvent::Notice(NoticeLevel::Error, format!("default: {error}")),
            };
            drop(tx.send(notice));
        };
        if argument.is_empty() {
            nanocode_platform::spawn_joined(&mut self.submissions, task);
        } else {
            nanocode_platform::spawn_task(task);
        }
    }

    pub(crate) fn account(&mut self) {
        let _span = nanocode_trace::info_span!(target: "nanocode", "nc.action", action.name = "account", session.id = self.agent.as_ref().map(|agent| agent.session_id())).entered();
        nanocode_platform::spawn_task(account(self.tx.clone()));
    }
}

#[derive(Clone, Copy)]
enum Pasting {
    Codex,
    Claude,
}

impl Pasting {
    const fn name(self) -> &'static str {
        match self {
            Self::Codex => "ChatGPT",
            Self::Claude => "Claude",
        }
    }

    fn command(self, account: Option<&str>) -> String {
        let provider = match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
        };
        match account {
            Some(account) => format!("/login {provider}@{account}"),
            None => format!("/login {provider}"),
        }
    }

    fn instructions(self, url: &str, account: Option<&str>) -> String {
        format!(
            "{}\nIf the browser cannot connect to localhost after sign-in, copy its address and \
             paste it here with {} URL.",
            browse(&format!("{} sign-in", self.name()), url),
            self.command(account)
        )
    }
}

async fn codex(
    tx: UnboundedSender<AppEvent>,
    mut callbacks: Receiver<String>,
    account: Option<String>,
) {
    let notice = |level, text| drop(tx.send(AppEvent::Notice(level, text)));
    let path = match &account {
        Some(account) => chatgpt_account_file(account).map_err(|error| error.to_string()),
        None => chatgpt_auth_file().map_err(|error| error.to_string()),
    };
    let path = match path {
        Ok(path) => path,
        Err(error) => return notice(NoticeLevel::Error, format!("login codex: {error}")),
    };
    let login = match ChatGptLogin::start_with_paste_fallback(path).await {
        Ok(login) => login,
        Err(error) => return notice(NoticeLevel::Error, format!("login codex: {error}")),
    };
    let instructions = if login.requires_paste() {
        format!(
            "{}\nLocal callback ports are unavailable. After sign-in, copy the localhost \
             address from the browser and paste it here with {} URL.",
            browser_notice("ChatGPT sign-in", login.authorization_url(), false),
            Pasting::Codex.command(account.as_deref()),
        )
    } else {
        Pasting::Codex.instructions(login.authorization_url(), account.as_deref())
    };
    notice(NoticeLevel::Info, instructions);
    match login
        .complete_with_paste(async move { callbacks.recv().await })
        .await
    {
        Ok(status) => notice(
            NoticeLevel::Info,
            format!(
                "signed in to ChatGPT as {}{}",
                status.email.unwrap_or(status.account_id),
                if account.is_some() {
                    "; restart nanocode to add it to the ChatGPT credential pool"
                } else {
                    ""
                }
            ),
        ),
        Err(error) => notice(NoticeLevel::Error, format!("login codex: {error}")),
    }
}

async fn claude(
    tx: UnboundedSender<AppEvent>,
    mut callbacks: Receiver<String>,
    account: Option<String>,
) {
    let notice = |level, text| drop(tx.send(AppEvent::Notice(level, text)));
    let started = match &account {
        Some(account) => ClaudeHomeLogin::start_account_with_paste_fallback(account).await,
        None => ClaudeHomeLogin::start_with_paste_fallback().await,
    };
    let login = match started {
        Ok(login) => login,
        Err(error) => return notice(NoticeLevel::Error, format!("login claude: {error}")),
    };
    let instructions = if login.requires_paste() {
        format!(
            "{}\nThe local callback listener is unavailable. After sign-in, paste the full \
             code shown in the browser with {} CODE.",
            browse("Claude sign-in", login.authorization_url()),
            Pasting::Claude.command(account.as_deref()),
        )
    } else {
        Pasting::Claude.instructions(login.authorization_url(), account.as_deref())
    };
    notice(NoticeLevel::Info, instructions);
    match login
        .complete_with_paste(async move { callbacks.recv().await })
        .await
    {
        Ok(ClaudeSubscriptionStatus::Authenticated { .. }) => notice(
            NoticeLevel::Info,
            match &account {
                Some(account) => {
                    format!("signed in to Claude as {account}; it joins the Claude credential pool")
                }
                None => "signed in to Claude".to_owned(),
            },
        ),
        Ok(status) => notice(
            NoticeLevel::Error,
            format!("login claude ended as {status:?}"),
        ),
        Err(error) => notice(NoticeLevel::Error, format!("login claude: {error}")),
    }
}

async fn google(
    tx: UnboundedSender<AppEvent>,
    args: crate::cli::GoogleArgs,
    method: Option<nanocode::antigravity::AuthMethod>,
    model: String,
    next: String,
    codes: (
        UnboundedSender<String>,
        nanocode_sync::mpsc::UnboundedReceiver<String>,
    ),
) {
    let mut report = crate::setup::Report::Notices {
        events: tx.clone(),
        codes: Some(codes),
    };
    let notice = |level, text| drop(tx.send(AppEvent::Notice(level, text)));
    let config = match method {
        Some(method) => {
            let mut config = args.config();
            config.method = Some(method);
            config
        }
        None => match args.resolved_config().await {
            Ok(config) => crate::setup::login_config(config),
            Err(error) => {
                notice(NoticeLevel::Error, format!("login google: {error}"));
                return;
            }
        },
    };
    match crate::setup::google(&config, &model, &mut report).await {
        Ok(account) => {
            let text = match config.method {
                Some(AuthMethod::GoogleAiPlan) => format!(
                    "signed in to the Google AI plan; restart with nanocode -m {model} \
                     --google-auth google-ai-plan to use it"
                ),
                Some(AuthMethod::Antigravity) => format!(
                    "signed in to Antigravity; choose {DEFAULT_MODEL} in /model for a new session; \
                     restart with --google-auth antigravity to override another Google route"
                ),
                _ => {
                    let next = if method == Some(AuthMethod::Vertex) {
                        format!("restart with nanocode -m {model} --google-auth vertex to use it")
                    } else {
                        next
                    };
                    format!(
                        "signed in to Google Cloud: Vertex AI project {account} serves {model}; {next}"
                    )
                }
            };
            notice(NoticeLevel::Info, text);
        }
        Err(error) => notice(NoticeLevel::Error, format!("login google: {error}")),
    }
}

const TEMPO_PAYS: &str = "it pays for the Tempo gateway's and Mercator's tools and the Tempo services shell commands reach, and --gateway tempo pays for models with it; /fund buys MACH by card";

async fn tempo(tx: UnboundedSender<AppEvent>) {
    let notice = |level, text| drop(tx.send(AppEvent::Notice(level, text)));
    let login = match DeviceLogin::start(nanocode_mpp::tx::CHAIN_ID).await {
        Ok(login) => login,
        Err(error) => return notice(NoticeLevel::Error, format!("login tempo: {error}")),
    };
    notice(
        NoticeLevel::Info,
        format!(
            "{}\nCheck that it shows {}",
            browse("Tempo ID sign-in", login.verification_url()),
            login.user_code()
        ),
    );
    match login.complete().await {
        Ok(account) => notice(
            NoticeLevel::Info,
            format!("signed in with Tempo ID as {account}; {TEMPO_PAYS}"),
        ),
        Err(error) => notice(NoticeLevel::Error, format!("login tempo: {error}")),
    }
}

async fn opencode(tx: UnboundedSender<AppEvent>) {
    let notice = |level, text| drop(tx.send(AppEvent::Notice(level, text)));
    let login = match crate::opencode_console::DeviceLogin::start().await {
        Ok(login) => login,
        Err(error) => return notice(NoticeLevel::Error, format!("login opencode: {error}")),
    };
    notice(
        NoticeLevel::Info,
        format!(
            "{}\nCheck that it shows {}",
            browse("OpenCode sign-in", login.url()),
            login.user_code()
        ),
    );
    match login.complete().await {
        Ok(_) => notice(
            NoticeLevel::Info,
            "signed in to OpenCode; restart nanocode to run opencode-go/<model> on your OpenCode Go subscription".to_owned(),
        ),
        Err(error) => notice(NoticeLevel::Error, format!("login opencode: {error}")),
    }
}

async fn fund(tx: UnboundedSender<AppEvent>, amount: String) {
    let notice = |level, text| drop(tx.send(AppEvent::Notice(level, text)));
    let account = match nanocode_mpp::accounts::default_active_account() {
        Ok(account) => account,
        Err(error) => return notice(NoticeLevel::Error, format!("fund: {error}")),
    };
    let url = tempo_id::deposit_url(account, nanocode_mpp::tx::CHAIN_ID, Some(&amount));
    notice(
        NoticeLevel::Info,
        format!(
            "{}\nMACH bought there goes to the Tempo account {account}, and nanocode pays with it once it arrives",
            browse("the Tempo ID deposit page", &url)
        ),
    );
}

async fn account(tx: UnboundedSender<AppEvent>) {
    let notice = |level, text| drop(tx.send(AppEvent::Notice(level, text)));
    let held = match nanocode_mpp::accounts::default_active_account() {
        Ok(account) => {
            format!("nanocode pays from the Tempo account {account}; /fund buys MACH for it")
        }
        Err(_) => "/login tempo signs nanocode in with Tempo ID".to_owned(),
    };
    notice(
        NoticeLevel::Info,
        format!("{}\n{held}", browse("Tempo ID", tempo_id::TEMPO_ID_URL)),
    );
}

pub(crate) fn opens_browser(no_browser: bool) -> bool {
    !no_browser && !crate::extras::over_ssh()
}

pub(crate) fn browse(page: &str, url: &str) -> String {
    browse_if(page, url, opens_browser(false))
}

pub(crate) fn browse_if(page: &str, url: &str, open: bool) -> String {
    browser_notice(page, url, open && crate::extras::open_url(url))
}

pub(crate) fn browser_notice(page: &str, url: &str, opened: bool) -> String {
    if opened {
        format!("Opened {page} in your browser. If it did not appear, visit\n{url}")
    } else {
        format!("Visit this URL for {page}\n{url}")
    }
}

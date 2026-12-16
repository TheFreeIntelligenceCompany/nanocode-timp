use std::path::{Path, PathBuf};

use nanocode::antigravity::{AntigravityHarness, DEFAULT_MODEL, FAMILY, GoogleBuilder};
use nanocode::pi::PiBuilder;
use nanocode::{
    ClaudeHarness, ClaudeModel, CodexHarness, Model, ModelSelection, Nanocode, OpenAi, Runner,
    RunnerServerConfig, ServiceTier, Thinking,
    agent::{Agent, AgentEvents},
    claude::ClaudeClient,
    durability::SessionStore,
};

use crate::{
    cli::{GatewayArg, GatewayArgs, RemoteArgs, RunnerModeArg},
    opencode_go::{Api, OpenCodeGo},
    tempo::Tempo,
};

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;

type WarmUp = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;
pub(crate) type Answer = std::sync::Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;
pub(crate) type Notices = std::pin::Pin<Box<dyn nanocode_sync::Stream<Item = String> + Send>>;
pub(crate) type Listing =
    std::sync::Arc<nanocode_sync::SetOnce<std::result::Result<Listed, String>>>;

pub(crate) struct Listed {
    pub(crate) models: Vec<Model>,
    pub(crate) windows: Vec<(Model, u64)>,
}

#[derive(Clone)]
enum Served {
    Fixed(std::sync::Arc<[Model]>),
    Listed(String, Listing),
}

#[derive(Clone, Default)]
pub struct ModelClients {
    openai: Option<std::sync::Arc<dyn Fn() -> nanocode::codex::OpenAiBuilder + Send + Sync>>,
    claude: Option<std::sync::Arc<dyn Fn() -> ClaudeClient + Send + Sync>>,
    warm_up: Option<std::sync::Arc<dyn Fn() -> WarmUp + Send + Sync>>,
    status: Option<std::sync::Arc<dyn Fn() -> Option<String> + Send + Sync>>,
    notices: Option<std::sync::Arc<dyn Fn() -> Notices + Send + Sync>>,
    answer: Option<Answer>,
    panel: Option<PanelSource>,
    tool_environment: Vec<(String, String)>,
    mcp_servers: Vec<(String, nanocode::tools::mcp::McpServer)>,
    models: Option<Served>,
    unlisted: Option<nanocode::HarnessFamily>,
    tempo: Option<Tempo>,
    opencode_go: Option<OpenCodeGo>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Route {
    #[default]
    Native,
    Tempo,
    Boundless,
    OpenCodeGo,
}

impl Route {
    pub const fn provider(self) -> Option<&'static str> {
        match self {
            Self::Native => None,
            Self::Tempo => Some(Tempo::NAME),
            Self::Boundless => Some(Tempo::BOUNDLESS),
            Self::OpenCodeGo => Some(OpenCodeGo::NAME),
        }
    }

    pub fn of(provider: Option<&str>) -> Result<Self> {
        match provider {
            None => Ok(Self::Native),
            Some(Tempo::NAME) => Ok(Self::Tempo),
            Some(Tempo::BOUNDLESS) => Ok(Self::Boundless),
            Some(OpenCodeGo::NAME) => Ok(Self::OpenCodeGo),
            Some(other) => Err(format!("this build does not route models through {other}").into()),
        }
    }

    pub fn label(self, model: &ModelSelection) -> String {
        match self {
            Self::Native => model.to_string(),
            Self::Tempo => format!("{}{model}", Tempo::PREFIX),
            Self::Boundless => format!("{}{}/{model}", Tempo::PREFIX, Tempo::BOUNDLESS),
            Self::OpenCodeGo => format!("{}{model}", OpenCodeGo::PREFIX),
        }
    }
}

pub fn follows_harness(
    route: Route,
    model: &ModelSelection,
    family: &nanocode::HarnessFamily,
) -> bool {
    match route {
        Route::Native if model.family().as_str() == FAMILY || family.as_str() == FAMILY => false,
        Route::Native if family.as_str() == nanocode::pi::FAMILY => true,
        Route::Native if *family == nanocode::HarnessFamily::Claude && model.is_openai_model() => {
            CrossProvider::openai().is_some()
        }
        Route::Native
            if *family == nanocode::HarnessFamily::Codex && model.is_anthropic_model() =>
        {
            CrossProvider::anthropic().is_some()
        }
        Route::Native => true,
        Route::Tempo => {
            model.as_claude().is_none()
                && model
                    .as_codex()
                    .is_none_or(|model| !Model::ALL.contains(&model))
        }
        Route::Boundless | Route::OpenCodeGo => false,
    }
}

fn native_model(model: &ModelSelection) -> bool {
    model.family().as_str() == FAMILY
        || model.as_str().parse::<ClaudeModel>().is_ok()
        || Model::known(model.as_str()).is_some_and(|known| Model::ALL.contains(&known))
}

pub fn on_harness(model: &ModelSelection, family: &nanocode::HarnessFamily) -> ModelSelection {
    let moved = ModelSelection::new(family.clone(), model.as_str());
    match (
        moved.as_codex().filter(|known| !known.is_custom()),
        moved.as_claude(),
    ) {
        (Some(model), _) => ModelSelection::Codex(model),
        (_, Some(model)) => ModelSelection::Claude(model),
        _ => moved,
    }
}

#[derive(Clone)]
struct PanelSource {
    command: &'static str,
    about: &'static str,
    panel: std::sync::Arc<dyn Fn() -> Option<Panel> + Send + Sync>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Panel {
    pub title: String,
    pub rows: Vec<Vec<String>>,
    pub accent: Vec<usize>,
    pub refresh: bool,
}

impl Panel {
    pub(crate) fn widths(&self) -> Vec<usize> {
        let mut widths = Vec::new();
        for row in &self.rows {
            widths.resize(widths.len().max(row.len()), 0);
            for (width, cell) in widths.iter_mut().zip(row) {
                *width = (*width).max(cell.chars().count());
            }
        }
        widths
    }

    pub(crate) fn aligned(&self) -> Vec<Vec<String>> {
        let widths = self.widths();
        let numeric: Vec<bool> = (0..widths.len())
            .map(|column| {
                self.rows
                    .iter()
                    .filter_map(|row| row.get(column))
                    .filter(|cell| !cell.is_empty())
                    .all(|cell| cell.starts_with(|first: char| first.is_ascii_digit()))
            })
            .collect();
        self.rows
            .iter()
            .map(|row| {
                row.iter()
                    .zip(widths.iter().zip(&numeric))
                    .map(|(cell, (width, numeric))| match numeric {
                        true => format!("{cell:>width$}"),
                        false => format!("{cell:<width$}"),
                    })
                    .collect()
            })
            .collect()
    }
}

impl ModelClients {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn openai(
        mut self,
        openai: impl Fn() -> nanocode::codex::OpenAiBuilder + Send + Sync + 'static,
    ) -> Self {
        self.openai = Some(std::sync::Arc::new(openai));
        self
    }

    #[must_use]
    pub fn claude(mut self, claude: impl Fn() -> ClaudeClient + Send + Sync + 'static) -> Self {
        self.claude = Some(std::sync::Arc::new(claude));
        self
    }

    #[must_use]
    pub fn openai_endpoint(
        self,
        base_url: impl Into<String>,
        layer: impl nanocode::http::Layer + Clone,
    ) -> Self {
        let base_url = base_url.into();
        self.openai(move || {
            OpenAi::builder(nanocode::codex::OpenAiAuth::gateway_managed())
                .api_base_url(base_url.clone())
                .transport(nanocode::codex::transport::ResponsesTransport::Https)
                .http_layer(layer.clone())
        })
    }

    #[must_use]
    pub fn claude_endpoint(
        self,
        messages_url: impl Into<String>,
        layer: impl nanocode::http::Layer + Clone,
    ) -> Self {
        let messages_url = messages_url.into();
        self.claude(move || {
            ClaudeClient::with_auth_headers(
                Default::default(),
                messages_url.clone(),
                Default::default(),
            )
            .with_http_layer(layer.clone())
        })
    }

    #[must_use]
    pub fn warm_up<F>(mut self, warm_up: impl Fn() -> F + Send + Sync + 'static) -> Self
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        self.warm_up = Some(std::sync::Arc::new(move || Box::pin(warm_up()) as WarmUp));
        self
    }

    #[must_use]
    pub fn status(mut self, status: impl Fn() -> Option<String> + Send + Sync + 'static) -> Self {
        self.status = Some(std::sync::Arc::new(status));
        self
    }

    #[must_use]
    pub fn notices<S>(mut self, notices: impl Fn() -> S + Send + Sync + 'static) -> Self
    where
        S: nanocode_sync::Stream<Item = String> + Send + 'static,
    {
        self.notices = Some(std::sync::Arc::new(move || Box::pin(notices()) as Notices));
        self
    }

    #[must_use]
    pub fn answer(
        mut self,
        answer: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        self.answer = Some(std::sync::Arc::new(answer));
        self
    }

    #[must_use]
    pub fn panel(
        mut self,
        command: &'static str,
        about: &'static str,
        panel: impl Fn() -> Option<Panel> + Send + Sync + 'static,
    ) -> Self {
        self.panel = Some(PanelSource {
            command,
            about,
            panel: std::sync::Arc::new(panel),
        });
        self
    }

    #[must_use]
    pub fn tool_environment(
        mut self,
        variables: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    ) -> Self {
        self.tool_environment.extend(
            variables
                .into_iter()
                .map(|(name, value)| (name.into(), value.into())),
        );
        self
    }

    pub fn mcp_server_names(&self) -> impl Iterator<Item = &str> {
        self.mcp_servers.iter().map(|(name, _)| name.as_str())
    }

    #[must_use]
    pub fn mcp_server(
        mut self,
        name: impl Into<String>,
        server: nanocode::tools::mcp::McpServer,
    ) -> Self {
        self.mcp_servers.push((name.into(), server));
        self
    }

    #[must_use]
    pub fn models(mut self, models: impl IntoIterator<Item = Model>) -> Self {
        self.models = Some(Served::Fixed(models.into_iter().collect()));
        self
    }

    #[must_use]
    pub(crate) fn listing(mut self, url: String, listing: Listing) -> Self {
        self.models = Some(Served::Listed(url, listing));
        self
    }

    pub(crate) async fn listed(&self) -> Result<()> {
        if let Some(go) = &self.opencode_go {
            go.load().await?;
        }
        match &self.models {
            Some(Served::Listed(_, listing)) => listing
                .wait()
                .await
                .as_ref()
                .map(drop)
                .map_err(|error| error.clone().into()),
            _ => Ok(()),
        }
    }

    #[must_use]
    pub(crate) fn unlisted_models(mut self, family: nanocode::HarnessFamily) -> Self {
        self.unlisted = Some(family);
        self
    }

    pub(crate) fn codex_models(&self) -> Option<std::result::Result<&[Model], String>> {
        Some(match self.models.as_ref()? {
            Served::Fixed(models) => Ok(models),
            Served::Listed(url, listing) => match listing.get() {
                None => Err(format!("listing models from {url}…")),
                Some(Err(error)) => Err(error.clone()),
                Some(Ok(listed)) => Ok(&listed.models),
            },
        })
    }

    fn listing_windows(&self) -> Option<Listing> {
        match &self.models {
            Some(Served::Listed(_, listing)) => Some(std::sync::Arc::clone(listing)),
            _ => None,
        }
    }

    pub(crate) fn default_model(
        &self,
        family: &nanocode::HarnessFamily,
    ) -> std::result::Result<ModelSelection, String> {
        Ok(
            match self
                .codex_models()
                .filter(|_| *family == nanocode::HarnessFamily::Codex)
                .transpose()?
                .and_then(<[_]>::first)
            {
                Some(model) => ModelSelection::Codex(*model),
                None => family.default_model(),
            },
        )
    }

    #[must_use]
    pub(crate) fn tempo(mut self, tempo: Tempo) -> Self {
        self.tempo = Some(tempo);
        self
    }

    pub(crate) const fn tempo_models(&self) -> Option<&Tempo> {
        self.tempo.as_ref()
    }

    #[must_use]
    pub(crate) fn opencode_go(mut self, opencode_go: OpenCodeGo) -> Self {
        self.opencode_go = Some(opencode_go);
        self
    }

    pub(crate) const fn opencode_go_models(&self) -> Option<&OpenCodeGo> {
        self.opencode_go.as_ref()
    }

    pub(crate) fn serves_route(&self, route: Route) -> bool {
        match route {
            Route::Native => true,
            Route::Tempo | Route::Boundless => self.tempo.is_some(),
            Route::OpenCodeGo => self.opencode_go.is_some(),
        }
    }

    pub(crate) fn resolve(&self, value: &str) -> Result<(Route, ModelSelection)> {
        let value = value.trim();
        if let Some(id) = value.strip_prefix(OpenCodeGo::PREFIX) {
            let go = self.opencode_go.as_ref().ok_or_else(|| {
                format!(
                    "{value} runs on OpenCode Go; set OPENCODE_API_KEY to your OpenCode Go API key"
                )
            })?;
            return Ok((Route::OpenCodeGo, go.model(id.trim())?));
        }
        let Some(id) = value.strip_prefix(Tempo::PREFIX) else {
            return Ok((Route::Native, self.parse_model(value)?));
        };
        if self.tempo.is_none() {
            return Err(format!(
                "{value} runs on the Tempo gateway, which this build does not offer"
            )
            .into());
        }
        let id = id.trim();
        if id.is_empty() {
            return Err(format!(
                "name a model after {}, such as {}claude-opus-5-5",
                Tempo::PREFIX,
                Tempo::PREFIX
            )
            .into());
        }
        if let Some(id) = id
            .strip_prefix(Tempo::BOUNDLESS)
            .and_then(|id| id.strip_prefix('/'))
        {
            if id.trim().is_empty() {
                return Err(format!(
                    "name a model after {}{}/, such as {}{}/z-ai/glm-5.3-flash",
                    Tempo::PREFIX,
                    Tempo::BOUNDLESS,
                    Tempo::PREFIX,
                    Tempo::BOUNDLESS
                )
                .into());
            }
            return Ok((Route::Boundless, Tempo::boundless_model(id.trim())));
        }
        Ok((Route::Tempo, Tempo::model(id)))
    }

    pub fn parse_model(&self, value: &str) -> Result<ModelSelection> {
        if value.trim().eq_ignore_ascii_case(DEFAULT_MODEL) {
            return Ok(AntigravityHarness::selection(DEFAULT_MODEL));
        }
        let listed = self.listed_model(value);
        let decided = self.codex_models().is_none_or(|served| served.is_ok())
            || (self.unlisted == Some(nanocode::HarnessFamily::Codex)
                && value.trim().parse::<ClaudeModel>().is_err());
        match &self.unlisted {
            Some(family) if listed.is_err() && decided && !value.trim().is_empty() => {
                Ok(ModelSelection::new(family.clone(), value.trim()))
            }
            _ => listed,
        }
    }

    fn listed_model(&self, value: &str) -> Result<ModelSelection> {
        let served = match self.codex_models() {
            None => return parse_model(value),
            Some(served) => served?,
        };
        let value = value.trim();
        if let Some(model) = served
            .iter()
            .find(|model| model.as_str() == value || Model::known(value) == Some(**model))
        {
            return Ok(ModelSelection::Codex(*model));
        }
        if let Some(model) = claude_model(value) {
            return Ok(ModelSelection::Claude(model));
        }
        Err(unknown_model(value, self))
    }

    pub(crate) fn panel_command(&self) -> Option<(&'static str, &'static str)> {
        self.panel
            .as_ref()
            .map(|source| (source.command, source.about))
    }

    pub(crate) fn render_panel(&self) -> Option<Panel> {
        self.panel.as_ref().and_then(|source| (source.panel)())
    }

    pub(crate) fn answering(&self) -> Option<Answer> {
        self.answer.clone()
    }

    pub(crate) fn notifying(&self) -> Option<Notices> {
        self.notices.as_ref().map(|notices| notices())
    }

    pub(crate) fn describe(&self) -> Option<String> {
        self.status.as_ref()?()
    }

    pub(crate) fn warming(&self) -> Option<WarmUp> {
        self.warm_up.as_ref().map(|warm_up| warm_up())
    }

    pub(crate) const fn supplies_openai(&self) -> bool {
        self.openai.is_some()
    }

    pub(crate) const fn supplies_claude(&self) -> bool {
        self.claude.is_some()
    }

    pub(crate) const fn reports_spend(&self) -> bool {
        self.panel.is_some() || self.status.is_some() || self.notices.is_some()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Subagents {
    Off,
    NativeModels,
    AllModels,
}

#[derive(Clone)]
pub struct HostConfig {
    pub workspace: PathBuf,
    pub store: Option<SessionStore>,
    pub gates: Option<nanocode_agent_host::GateLogs>,
    pub subagents: Subagents,
    pub runners: Vec<Runner>,
    pub runner_servers: Vec<RunnerServerConfig>,
    pub gateway: Option<Gateway>,
    pub google: crate::cli::GoogleArgs,
    pub clients: ModelClients,
    pub headless: bool,
    pub cyber_access_program: Option<nanocode::codex::CyberAccessProgram>,
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u32>,
    pub compact_instructions: bool,
    pub codex_direct: bool,
    pub direct_tools: Vec<String>,
    pub codesign: bool,
    pub no_reasoning_replay: bool,
    pub tool_output_token_limit: Option<usize>,
    pub lean_tool_arguments: bool,
    pub working_state: Option<nanocode::oai::session::working_state::WorkingStatePolicy>,
    pub hedge: nanocode::hedge::HedgePolicy,
}

#[derive(Clone)]
pub struct Gateway {
    route: nanocode::codex::transport::ResponsesGateway,
    auth: nanocode::codex::OpenAiAuth,
    credential: &'static str,
    base_url: String,
}

impl Gateway {
    pub fn serves(&self, model: &ModelSelection) -> bool {
        model
            .as_codex()
            .is_none_or(|model| self.route.serves(model))
    }

    pub fn check(&self, model: &ModelSelection) -> Result<()> {
        if self.serves(model) {
            return Ok(());
        }
        let served = ModelSelection::for_family(nanocode::HarnessFamily::Codex)
            .filter(|candidate| self.serves(candidate))
            .map(|candidate| candidate.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        Err(format!(
            "{model} is not available through the {} gateway; choose one of {served} or a Claude model",
            self.route.name()
        )
        .into())
    }

    pub const fn name(&self) -> &'static str {
        self.route.name()
    }

    pub fn compacts(&self, model: &ModelSelection) -> bool {
        model.as_codex().is_none() || self.route.supports_inline_compaction()
    }

    pub fn describe(&self) -> String {
        format!(
            "Codex via {} {} · credential {}",
            self.route.name(),
            self.base_url,
            self.credential
        )
    }
}

fn env_secret(name: &'static str) -> Option<(&'static str, String)> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .map(|value| (name, value))
}

enum CrossProvider {
    ApiKey(String),
    Endpoint,
}

impl CrossProvider {
    fn from_env(keys: [&'static str; 2], bases: [&'static str; 2]) -> Option<Self> {
        match keys.into_iter().find_map(env_secret) {
            Some((_, key)) => Some(Self::ApiKey(key.trim().to_owned())),
            None => bases
                .into_iter()
                .find_map(env_secret)
                .map(|_| Self::Endpoint),
        }
    }

    fn openai() -> Option<Self> {
        Self::from_env(
            ["OPENAI_API_KEY", "NANOCODE_OPENAI_API_KEY"],
            ["OPENAI_BASE_URL", "NANOCODE_OPENAI_BASE_URL"],
        )
    }

    fn anthropic() -> Option<Self> {
        Self::from_env(
            ["ANTHROPIC_API_KEY", "NANOCODE_ANTHROPIC_API_KEY"],
            ["ANTHROPIC_BASE_URL", "NANOCODE_ANTHROPIC_BASE_URL"],
        )
    }
}

fn native_openai_responses_endpoint() -> String {
    match env_secret("OPENAI_BASE_URL").or_else(|| env_secret("NANOCODE_OPENAI_BASE_URL")) {
        Some((_, base)) => {
            let trimmed = base.trim().trim_end_matches('/');
            if trimmed.ends_with("/responses") {
                trimmed.to_owned()
            } else {
                format!("{trimmed}/responses")
            }
        }
        None => "https://api.openai.com/v1/responses".to_owned(),
    }
}

fn native_anthropic_base_url() -> String {
    match env_secret("ANTHROPIC_BASE_URL").or_else(|| env_secret("NANOCODE_ANTHROPIC_BASE_URL")) {
        Some((_, base)) => {
            let trimmed = base.trim().trim_end_matches('/');
            if let Some(stripped) = trimmed.strip_suffix("/messages") {
                stripped.to_owned()
            } else {
                trimmed.to_owned()
            }
        }
        None => "https://api.anthropic.com/v1".to_owned(),
    }
}

pub fn gateway(args: &GatewayArgs) -> Result<Option<Gateway>> {
    use nanocode::codex::{OpenAiAuth, transport::ResponsesGateway};
    let Some(kind) = args.gateway else {
        return Ok(None);
    };
    let account = || {
        args.cloudflare_account
            .clone()
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                format!(
                    "--gateway {} needs --cloudflare-account or CLOUDFLARE_ACCOUNT_ID",
                    kind_name(kind)
                )
            })
    };
    let missing = |names: &str| -> Error {
        format!(
            "--gateway {} needs {names} in the environment",
            kind_name(kind)
        )
        .into()
    };
    let (mut route, auth, credential) = match kind {
        GatewayArg::Openrouter => {
            let (name, key) =
                env_secret("OPENROUTER_API_KEY").ok_or_else(|| missing("OPENROUTER_API_KEY"))?;
            (
                ResponsesGateway::openrouter(),
                OpenAiAuth::api_key(key),
                name,
            )
        }
        GatewayArg::Vercel => {
            let (name, key) = env_secret("AI_GATEWAY_API_KEY")
                .or_else(|| env_secret("VERCEL_OIDC_TOKEN"))
                .ok_or_else(|| missing("AI_GATEWAY_API_KEY or VERCEL_OIDC_TOKEN"))?;
            (ResponsesGateway::vercel(), OpenAiAuth::api_key(key), name)
        }
        GatewayArg::Cloudflare => {
            let (name, key) = env_secret("CLOUDFLARE_API_TOKEN")
                .ok_or_else(|| missing("CLOUDFLARE_API_TOKEN"))?;
            let mut route = ResponsesGateway::cloudflare(account()?);
            if let Some(gateway) = args
                .cloudflare_gateway
                .clone()
                .filter(|value| !value.trim().is_empty())
            {
                route = route.gateway_id(gateway);
            }
            (route, OpenAiAuth::api_key(key), name)
        }
        GatewayArg::CloudflareGateway => {
            let gateway = args
                .cloudflare_gateway
                .clone()
                .filter(|value| !value.trim().is_empty())
                .ok_or("--gateway cloudflare-gateway needs --cloudflare-gateway or CLOUDFLARE_GATEWAY_ID")?;
            let mut route = ResponsesGateway::cloudflare_gateway(account()?, gateway);
            let gateway_token = env_secret("CF_AIG_TOKEN");
            if let Some((_, token)) = &gateway_token {
                route = route.gateway_token(token.clone());
            }
            match (
                env_secret("OPENAI_API_KEY"),
                gateway_token,
                env_secret("CLOUDFLARE_API_TOKEN"),
            ) {
                (Some((name, key)), _, _) => (route, OpenAiAuth::api_key(key), name),
                (None, Some(_), _) => (route, OpenAiAuth::gateway_managed(), "CF_AIG_TOKEN"),
                (None, None, Some((name, key))) => (route, OpenAiAuth::api_key(key), name),
                (None, None, None) => {
                    return Err(missing(
                        "OPENAI_API_KEY, CF_AIG_TOKEN or CLOUDFLARE_API_TOKEN",
                    ));
                }
            }
        }
    };
    if let Some(url) = &args.gateway_base_url {
        route = route.base_url(url.clone());
    }
    let base_url = route.api_base_url().to_owned();
    Ok(Some(Gateway {
        route,
        auth,
        credential,
        base_url,
    }))
}

const fn kind_name(kind: GatewayArg) -> &'static str {
    match kind {
        GatewayArg::Openrouter => "openrouter",
        GatewayArg::Vercel => "vercel",
        GatewayArg::Cloudflare => "cloudflare",
        GatewayArg::CloudflareGateway => "cloudflare-gateway",
    }
}

#[derive(Clone)]
pub struct Host {
    pub config: HostConfig,
    pub runtime: Nanocode,
    hand: std::sync::Arc<nanocode_sync::Atom<Option<nanocode::HandDescription>>>,
}

pub fn listener_notice(server: &nanocode::RunnerServer) -> String {
    let endpoint = server.endpoint();
    if server.token_supplied() {
        return format!(
            "listening {endpoint} · token from NANOCODE_RUNNER_TOKEN or --runner-token\nStart a hand: NANOCODE_RUNNER_TOKEN=… nc hand {endpoint}"
        );
    }
    let token = server.token();
    format!(
        "listening {endpoint} · token {token}\nStart a hand: NANOCODE_RUNNER_TOKEN={token} nc hand {endpoint}"
    )
}

fn claude_environment(hand: &nanocode::HandDescription) -> nanocode::claude::ClaudeEnvironment {
    let mut environment = nanocode::claude::ClaudeEnvironment::new();
    if let Some(directory) = &hand.workspace {
        environment = environment.working_directory(directory.as_str());
    }
    if let Some(described) = &hand.environment {
        if let Some(platform) = &described.platform {
            environment = environment.platform(platform.as_str());
        }
        if let Some(shell) = &described.shell {
            environment = environment.shell(shell.as_str());
        }
        if let Some(version) = &described.os_version {
            environment = environment.os_version(version.as_str());
        }
    }
    environment
}

fn codex_environment(hand: &nanocode::HandDescription) -> nanocode::agent::ExecutionEnvironment {
    let mut environment = nanocode::agent::ExecutionEnvironment::local();
    if let Some(directory) = &hand.workspace {
        environment = environment.working_directory(directory.as_str());
    }
    if let Some(shell) = hand
        .environment
        .as_ref()
        .and_then(|described| described.shell.as_deref())
    {
        environment = environment.shell(shell);
    }
    environment
}

impl Host {
    pub async fn build(
        config: HostConfig,
        model: &ModelSelection,
        thinking: Thinking,
    ) -> Result<Self> {
        let hedging = std::sync::Arc::new(nanocode::hedge::Hedging::new(config.hedge));
        let openai = match (&config.clients.openai, &config.gateway) {
            (Some(openai), _) => openai(),
            (None, Some(gateway)) => {
                gateway.check(model)?;
                OpenAi::builder(gateway.auth.clone()).responses_gateway(gateway.route.clone())
            }
            (None, None) => OpenAi::builder(nanocode::codex::OpenAiAuth::chatgpt()),
        }
        .raw_api_events(false)
        .cyber_access_program(config.cyber_access_program)
        .hedging(std::sync::Arc::clone(&hedging))
        .build()?;
        let install = install_id(!config.headless);
        let identified = |client: ClaudeClient| {
            if client.uses_subscription() {
                client
            } else {
                client.with_install_id(install.clone())
            }
        };
        let (tempo_openai, tempo_claude, boundless) = match &config.clients.tempo {
            Some(tempo) => (
                Some(
                    tempo
                        .openai()
                        .raw_api_events(false)
                        .hedging(std::sync::Arc::clone(&hedging))
                        .build()?,
                ),
                Some(identified(tempo.claude())),
                Some(
                    tempo
                        .boundless()
                        .raw_api_events(false)
                        .hedging(std::sync::Arc::clone(&hedging))
                        .build()?,
                ),
            ),
            None => (None, None, None),
        };
        let (go_chat, go_responses, go_claude) = match &config.clients.opencode_go {
            Some(go) => (
                Some(
                    go.chat()
                        .raw_api_events(false)
                        .hedging(std::sync::Arc::clone(&hedging))
                        .build()?,
                ),
                Some(
                    go.responses()
                        .raw_api_events(false)
                        .hedging(std::sync::Arc::clone(&hedging))
                        .build()?,
                ),
                Some(identified(go.claude()?)),
            ),
            None => (None, None, None),
        };
        let go_api = config.clients.opencode_go.clone();
        let route = |request: &nanocode::HarnessRequest| {
            Route::of(request.options.selected_provider()).ok()
        };
        let context_window = config.context_window;
        let listed = config.clients.listing_windows();
        let max_output = config.max_output_tokens;
        let compact_instructions = config.compact_instructions;
        let working_state = config.working_state;
        if let (Some(tokens), Some(maximum)) = (
            context_window,
            model
                .as_codex()
                .and_then(|model| model.context_window_limit()),
        ) && tokens > maximum
        {
            return Err(format!(
                "--context-window {tokens} is over {}'s window of {maximum} tokens",
                model.as_str()
            )
            .into());
        }
        let hand = std::sync::Arc::new(nanocode_sync::Atom::new(None::<nanocode::HandDescription>));
        let described = std::sync::Arc::clone(&hand);
        let codex_direct = config.codex_direct;
        let no_reasoning_replay = config.no_reasoning_replay;
        let tool_output_token_limit = config.tool_output_token_limit;
        let lean_tool_arguments = config.lean_tool_arguments;
        let go_windows = config.clients.opencode_go.clone();
        let claude_go_windows = config.clients.opencode_go.clone();
        let codex_anthropic = CrossProvider::anthropic()
            .map(|credential| {
                OpenAi::builder(match credential {
                    CrossProvider::ApiKey(key) => nanocode::codex::OpenAiAuth::api_key(key),
                    CrossProvider::Endpoint => nanocode::codex::OpenAiAuth::gateway_managed(),
                })
                .api_base_url(native_anthropic_base_url())
                .transport(nanocode::codex::transport::ResponsesTransport::Https)
                .history(nanocode::codex::transport::ResponsesHistory::FullReplay)
                .store(false)
                .raw_api_events(false)
                .hedging(std::sync::Arc::clone(&hedging))
                .build()
            })
            .transpose()?;
        let claude_openai = CrossProvider::openai().map(|credential| match credential {
            CrossProvider::ApiKey(key) => {
                ClaudeClient::with_api_key(native_openai_responses_endpoint(), key)
            }
            CrossProvider::Endpoint => ClaudeClient::with_auth_headers(
                ClaudeClient::http_client(),
                native_openai_responses_endpoint(),
                Default::default(),
            ),
        });
        let codex = CodexHarness::new(openai)
            .client_for(move |request| match route(request) {
                Some(Route::Tempo) => tempo_openai.clone(),
                Some(Route::Boundless) => boundless.clone(),
                Some(Route::OpenCodeGo) => match go_api
                    .as_ref()
                    .and_then(|go| go.api(request.model.as_str()))
                {
                    Some(Api::Responses) => go_responses.clone(),
                    _ => go_chat.clone(),
                },
                Some(Route::Native) | None if request.model.is_anthropic_model() => {
                    codex_anthropic.clone()
                }
                _ => None,
            })
            .direct_tools_for(move |_| codex_direct)
            .direct_subagents(config.subagents == Subagents::AllModels)
            .headless(config.headless)
            .codesign(config.codesign)
            .configure(move |builder| {
                let window = context_window
                    .or_else(|| listed_window(listed.as_ref(), builder.selected_model().as_str()))
                    .or_else(|| {
                        go_windows
                            .as_ref()
                            .and_then(|go| go.window(builder.selected_model().as_str()))
                    });
                let builder = match window {
                    Some(tokens) => builder.context_window_tokens(tokens),
                    None => builder,
                };
                let builder = match max_output {
                    Some(tokens) if !Model::ALL.contains(&builder.selected_model()) => {
                        builder.max_output_tokens(u64::from(tokens))
                    }
                    _ => builder,
                };
                let builder =
                    if compact_instructions && !Model::ALL.contains(&builder.selected_model()) {
                        builder.compact_instructions()
                    } else {
                        builder
                    };
                let builder = match working_state {
                    Some(policy) => builder.working_state(policy),
                    None => builder,
                };
                let builder = builder
                    .omit_custom_model_reasoning(no_reasoning_replay)
                    .lean_custom_tool_arguments(lean_tool_arguments);
                let builder = match tool_output_token_limit {
                    Some(tokens) => builder.custom_tool_output_tokens(tokens),
                    None => builder,
                };
                Ok(match &*described.get() {
                    Some(hand) => builder.execution_environment(codex_environment(hand)),
                    None => builder,
                })
            });
        let described = std::sync::Arc::clone(&hand);
        let listed = config.clients.listing_windows();
        let claude = ClaudeHarness::new(identified(
            config
                .clients
                .claude
                .as_ref()
                .map_or_else(ClaudeClient::default, |claude| claude()),
        ))
        .client_for(move |request| match route(request) {
            Some(Route::Tempo) => tempo_claude.clone(),
            Some(Route::OpenCodeGo) => go_claude.clone(),
            Some(Route::Native) | None if request.model.is_openai_model() => claude_openai.clone(),
            _ => None,
        })
        .direct_subagents(config.subagents == Subagents::AllModels)
        .headless(config.headless)
        .codesign(config.codesign)
        .configure(move |builder| {
            let builder = builder
                .hedging(std::sync::Arc::clone(&hedging))
                .omit_custom_model_thinking(no_reasoning_replay);
            let builder = match max_output {
                Some(tokens) => builder.max_tokens(tokens),
                None if builder.knows_max_tokens() => builder,
                None => builder.max_tokens(Tempo::OUTPUT_TOKENS),
            };
            let window = context_window
                .or_else(|| listed_window(listed.as_ref(), builder.selected_model()))
                .or_else(|| {
                    claude_go_windows
                        .as_ref()
                        .and_then(|go| go.window(builder.selected_model()))
                });
            let builder = match window {
                Some(tokens) => builder.context_window_tokens(tokens),
                None => builder,
            };
            Ok(match &*described.get() {
                Some(hand) => builder.environment(claude_environment(hand)),
                None => builder,
            })
        });
        let mut pi = nanocode::pi::PiHarness::new().headless(config.headless);
        if let Some(tokens) = config.max_output_tokens {
            pi = pi.max_output_tokens(tokens);
        }
        if let Some(tokens) = config.context_window {
            pi = pi.context_window_tokens(tokens);
        }
        let google_args = config.google.clone();
        let google = AntigravityHarness::new()
            .resolve_google(move || {
                let args = google_args.clone();
                Box::pin(async move {
                    args.resolved_config()
                        .await
                        .map_err(nanocode::NanocodeError::InvalidRequest)
                })
            })
            .direct_subagents(config.subagents == Subagents::AllModels);
        let mut builder = Nanocode::builder()
            .openai(codex)
            .claude(claude)
            .google(google)
            .pi(pi)
            .workspace(config.workspace.clone())
            .tool_environment(config.clients.tool_environment.clone())
            .direct_code_tools(config.direct_tools.clone());
        if !config.clients.mcp_servers.is_empty() {
            let mcp = config
                .clients
                .mcp_servers
                .iter()
                .fold(
                    match config.headless {
                        true => nanocode::tools::mcp::Mcp::builder().on_demand(),
                        false => nanocode::tools::mcp::Mcp::builder(),
                    },
                    |mcp, (name, server)| mcp.server(name, server.clone()),
                )
                .build()?;
            builder = builder.tool_provider(mcp);
        }
        for runner in &config.runners {
            builder = builder.runner(runner.clone());
        }
        for server in &config.runner_servers {
            builder = builder.runner_server(server.clone());
        }
        builder = match &config.store {
            Some(store) => builder.durability(store.clone()),
            None => builder.durability(nanocode::durability::MemoryStore::new()?),
        };
        if let Some(gates) = &config.gates {
            builder = builder.gate_turns(std::sync::Arc::clone(gates.facts()));
        }
        if config.subagents == Subagents::Off {
            builder = builder.without_subagents();
        }
        let builder = builder.harness_model(model.clone()).thinking(thinking);
        let runtime = builder.build()?;
        if let (Some(subagents), Some(tempo)) = (runtime.subagents(), &config.clients.tempo) {
            tempo.offer(subagents, !config.headless);
        }
        Ok(Self {
            config,
            runtime,
            hand,
        })
    }

    pub async fn replacement_hand(&self) {
        if let Some((_, description)) = self.runtime.runner_pool().replacement_hand().await {
            self.hand
                .set(description.filter(|description| !description.tools_only));
        }
    }

    pub async fn start(
        &self,
        model: &ModelSelection,
        thinking: Thinking,
        route: Route,
    ) -> Result<(Agent, AgentEvents)> {
        self.window_listed(model).await?;
        self.replacement_hand().await;
        let spawn = match route.provider() {
            Some(provider) => self.runtime.spawn().provider(provider),
            None => self.runtime.spawn(),
        };
        Ok(spawn
            .harness_model(model.clone())
            .thinking(thinking)
            .build()
            .await?)
    }

    pub async fn reopen_gates(
        &self,
        session_id: &str,
        model: &ModelSelection,
        thinking: Thinking,
        route: Route,
    ) -> Result<(Agent, AgentEvents)> {
        self.window_listed(model).await?;
        self.replacement_hand().await;
        let spawn = match route.provider() {
            Some(provider) => self.runtime.spawn().provider(provider),
            None => self.runtime.spawn(),
        };
        Ok(spawn
            .session_id(session_id)
            .harness_model(model.clone())
            .thinking(thinking)
            .build()
            .await?)
    }

    pub async fn open(
        &self,
        store: &SessionStore,
        stored: nanocode::durability::StoredSession,
    ) -> Result<(Agent, AgentEvents)> {
        self.window_listed(&stored.summary.record.model).await?;
        self.replacement_hand().await;
        Ok(self.runtime.open_loaded_owned(store, stored).await?)
    }

    async fn window_listed(&self, model: &ModelSelection) -> Result<()> {
        if self.config.context_window.is_none() && !native_model(model) {
            self.config.clients.listed().await?;
        }
        Ok(())
    }
}

fn listed_window(listing: Option<&Listing>, model: &str) -> Option<u64> {
    listing?
        .get()?
        .as_ref()
        .ok()?
        .windows
        .iter()
        .find(|(listed, _)| listed.as_str() == model)
        .map(|(_, tokens)| *tokens)
}

pub fn parse_model(value: &str) -> Result<ModelSelection> {
    let value = value.trim();
    if let Some(model) = Model::known(value) {
        return Ok(ModelSelection::Codex(model));
    }
    if let Some(model) = claude_model(value) {
        return Ok(ModelSelection::Claude(model));
    }
    Err(unknown_model(value, &ModelClients::default()))
}

fn claude_model(value: &str) -> Option<ClaudeModel> {
    let lower = value.to_ascii_lowercase();
    lower.parse().ok().or_else(|| {
        let name = lower.strip_prefix("claude-").unwrap_or(&lower);
        format!("claude-{}", name.replace('.', "-")).parse().ok()
    })
}

fn unknown_model(value: &str, clients: &ModelClients) -> Error {
    let known = crate::models::catalog(clients)
        .into_iter()
        .flat_map(|group| group.models)
        .filter(|(route, _, _)| *route == Route::Native)
        .map(|(_, model, _)| model.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    format!("unknown model {value:?}; known models: {known}; models the Tempo gateway serves are named {}<model> ('nanocode models' lists them)", Tempo::PREFIX).into()
}

pub fn parse_thinking(value: &str) -> Result<Thinking> {
    Thinking::ALL
        .into_iter()
        .find(|thinking| thinking.as_str().eq_ignore_ascii_case(value.trim()))
        .ok_or_else(|| {
            let known = Thinking::ALL.map(Thinking::as_str).join(", ");
            format!("unknown thinking level {value:?}; expected one of {known}").into()
        })
}

pub fn parse_tier(value: &str) -> Result<ServiceTier> {
    match value {
        "standard" => Ok(ServiceTier::Standard),
        "fast" => Ok(ServiceTier::Fast),
        "ultrafast" => Ok(ServiceTier::Ultrafast),
        other => Err(format!("unknown service tier {other:?}").into()),
    }
}

fn install_id(drawn: bool) -> String {
    let path = home_dir(None).map(|home| home.join("install_id"));
    if let Ok(path) = &path
        && let Ok(id) = std::fs::read_to_string(path)
        && nanocode_platform::Uuid::parse_str(&id).is_ok()
    {
        return id;
    }
    let id = nanocode_platform::uuid_v4().to_string();
    if let Ok(path) = path {
        let saved = id.clone();
        let save = move || {
            let _ = path
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| std::fs::write(&path, &saved));
        };
        if drawn {
            nanocode_platform::spawn_task(async move {
                crate::app::FIRST_FRAME.wait().await;
                drop(nanocode_platform::spawn_blocking(save).await);
            });
        } else {
            save();
        }
    }
    id
}

pub fn home_dir(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(home) = explicit {
        return Ok(home.to_path_buf());
    }
    let home = nanocode_home::AgentHome::from_env()?;
    Ok(home.nanocode_home().to_path_buf())
}

async fn home_gates(home: &Path) -> Result<nanocode::gates::SharedGates> {
    Ok(nanocode_store_sqlite::home_gates(home).await?)
}

pub async fn open_gate_listing(
    home: &Path,
    model: Option<&ModelSelection>,
) -> Result<SessionStore> {
    let extract: std::sync::Arc<dyn nanocode::gates::Extract> = match model {
        Some(model) => gate_extract(model)?,
        None => std::sync::Arc::new(nanocode::gates::ClaudeExtract::new(Vec::new())),
    };
    let (store, _) = nanocode_agent_host::gate_sessions(home_gates(home).await?, extract);
    Ok(nanocode::session_store(store)?)
}

fn gate_extract(model: &ModelSelection) -> Result<std::sync::Arc<dyn nanocode::gates::Extract>> {
    let family = model.family();
    family_extract(&family).ok_or_else(|| {
        format!(
            "sessions keep a gate log for Codex, Claude and Antigravity, and {} runs on {family}",
            model.as_str()
        )
        .into()
    })
}

pub async fn open_gate_store(
    home: &Path,
    model: &ModelSelection,
    headless: bool,
) -> Result<(SessionStore, nanocode_agent_host::GateLogs)> {
    let extract = gate_extract(model)?;
    let (store, gates) = nanocode_agent_host::gate_sessions(home_gates(home).await?, extract);
    let store = nanocode::session_store(store)?;
    let store = if headless {
        store.with_deferred_start()
    } else {
        store
    };
    Ok((store, gates))
}

fn family_extract(
    family: &nanocode::HarnessFamily,
) -> Option<std::sync::Arc<dyn nanocode::gates::Extract>> {
    match family {
        family if *family == nanocode::HarnessFamily::Codex => Some(std::sync::Arc::new(
            nanocode::gates::CodexExtract::new(false, Vec::new()),
        )),
        family if *family == nanocode::HarnessFamily::Claude => Some(std::sync::Arc::new(
            nanocode::gates::ClaudeExtract::new(Vec::new()),
        )),
        family if family.as_str() == FAMILY => Some(std::sync::Arc::new(
            nanocode::gates::AntigravityExtract::new(Vec::new()),
        )),
        _ => None,
    }
}

const HAND_RELAY: &str = "wss://nanocode.xyz/api/hands";
const HAND_PAGE: &str = "https://nanocode.xyz/hand";

pub fn tab_notice(link: &str) -> String {
    format!(
        "Make a browser tab this session's hand. Open the link and click Attach. \
         The session starts once the tab attaches.\n{link}"
    )
}

pub struct RunnerConfigs {
    pub runners: Vec<Runner>,
    pub servers: Vec<RunnerServerConfig>,
    pub tab: Option<String>,
}

pub fn runner_configs(args: &RemoteArgs) -> Result<RunnerConfigs> {
    let mut runners = Vec::new();
    let mut servers = Vec::new();
    if args.tab {
        let mut bytes = [0u8; 32];
        nanocode_platform::fill_random(&mut bytes)?;
        let token = bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let mut runner = Runner::connect(format!("{HAND_RELAY}?role=brain&wait"))
            .token(&token)
            .replace();
        if let Some(name) = &args.runner_name {
            runner = runner.name(name);
        }
        if let Some(ms) = args.runner_call_timeout_ms {
            runner = runner.call_timeout(std::time::Duration::from_millis(ms));
        }
        runners.push(runner);
        return Ok(RunnerConfigs {
            runners,
            servers,
            tab: Some(format!("{HAND_PAGE}#url={HAND_RELAY}&token={token}")),
        });
    }
    match (&args.runner_connect, args.runner_host) {
        (Some(url), _) => {
            let token = args
                .runner_token
                .as_ref()
                .ok_or("--runner-connect requires --runner-token or NANOCODE_RUNNER_TOKEN")?;
            let mut runner = Runner::connect(url).token(token);
            if let Some(name) = &args.runner_name {
                runner = runner.name(name);
            }
            runner = match args.runner_mode {
                RunnerModeArg::Alongside => runner.alongside(),
                RunnerModeArg::Replace => runner.replace(),
            };
            if let Some(workspace) = &args.runner_workspace {
                runner = runner.workspace(workspace.clone());
            }
            if let Some(ms) = args.runner_call_timeout_ms {
                runner = runner.call_timeout(std::time::Duration::from_millis(ms));
            }
            if let Some(ms) = args.runner_connect_timeout_ms {
                runner = runner.connect_within(std::time::Duration::from_millis(ms));
            }
            runners.push(runner);
        }
        (None, Some(address)) => {
            let mut server = RunnerServerConfig::listen(address.to_string());
            if let Some(token) = &args.runner_token {
                server = server.token(token);
            }
            server = match args.runner_mode {
                RunnerModeArg::Alongside => server.alongside(),
                RunnerModeArg::Replace => server.replace(),
            };
            if let Some(workspace) = &args.runner_workspace {
                server = server.workspace(workspace.clone());
            }
            if let Some(ms) = args.runner_call_timeout_ms {
                server = server.call_timeout(std::time::Duration::from_millis(ms));
            }
            servers.push(server);
        }
        (None, None) if matches!(args.runner_mode, RunnerModeArg::Replace) => {
            return Err("replace mode requires --runner-connect or --runner-host".into());
        }
        (None, None) => {}
    }
    Ok(RunnerConfigs {
        runners,
        servers,
        tab: None,
    })
}

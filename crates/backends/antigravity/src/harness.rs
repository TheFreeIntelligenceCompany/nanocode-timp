use nanocode_agent_config::{
    HarnessRequest,
    configuration::{AgentResult, RuntimeBackend, RuntimeRequest},
};
use nanocode_agent_core::{
    BackendId, HarnessFamily, Lineage, ModelSelection, NanocodeError, Result, Thinking,
    backend::BackendFuture,
};
use nanocode_backend_antigravity_client::{Endpoint, GoogleConfig, RetryPolicy, Sender};
use nanocode_durability::CheckpointFormat;
use nanocode_process_contracts::ShellExecutor;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const FAMILY: &str = "antigravity";
pub const DEFAULT_MODEL: &str = "gemini-4-neon";

type Direct = Arc<dyn Fn(&HarnessRequest) -> bool + Send + Sync>;
type ResolveGoogle = Arc<dyn Fn() -> BackendFuture<Result<GoogleConfig>> + Send + Sync>;

#[derive(Clone)]
enum Google {
    Fixed(GoogleConfig),
    Deferred(ResolveGoogle),
}

impl Default for Google {
    fn default() -> Self {
        Self::Fixed(GoogleConfig::default())
    }
}

impl Google {
    async fn resolve(&self) -> Result<GoogleConfig> {
        match self {
            Self::Fixed(config) => Ok(config.clone()),
            Self::Deferred(resolve) => resolve().await,
        }
    }
}

#[derive(Clone, Default)]
pub struct AntigravityHarness {
    endpoint: Option<Endpoint>,
    google: Google,
    retry: Option<RetryPolicy>,
    model: Option<String>,
    workspace: Option<Arc<Path>>,
    app_data: Option<std::path::PathBuf>,
    sender: Option<Arc<dyn Sender>>,
    direct_tools_for: Option<Direct>,
    direct_subagents: bool,
    host_reinvokes_root: bool,
    steer_preempts_model: bool,
    tool_result_clearing: Option<(u32, u64)>,
    connection: Arc<nanocode_sync::OnceCell<Connection>>,
}

#[derive(Clone)]
struct Connection {
    sender: Arc<dyn Sender>,
    endpoint: Endpoint,
}

impl From<GoogleConfig> for AntigravityHarness {
    fn from(google: GoogleConfig) -> Self {
        Self::new().google(google)
    }
}

impl AntigravityHarness {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn endpoint(mut self, endpoint: Endpoint) -> Self {
        self.endpoint = Some(endpoint);
        self
    }

    #[must_use]
    pub fn google(mut self, google: GoogleConfig) -> Self {
        self.google = Google::Fixed(google);
        self
    }

    #[must_use]
    pub fn resolve_google(
        mut self,
        resolve: impl Fn() -> BackendFuture<Result<GoogleConfig>> + Send + Sync + 'static,
    ) -> Self {
        self.google = Google::Deferred(Arc::new(resolve));
        self
    }

    #[must_use]
    pub const fn retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = Some(retry);
        self
    }

    #[must_use]
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    #[must_use]
    pub fn workspace(mut self, workspace: impl Into<PathBuf>) -> Self {
        self.workspace = Some(workspace.into().into());
        self
    }

    #[must_use]
    pub fn app_data(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.app_data = Some(path.into());
        self
    }

    #[must_use]
    pub fn sender(mut self, sender: Arc<dyn Sender>) -> Self {
        self.sender = Some(sender);
        self
    }

    #[must_use]
    pub fn direct_tools_for<F>(mut self, direct_tools_for: F) -> Self
    where
        F: Fn(&HarnessRequest) -> bool + Send + Sync + 'static,
    {
        self.direct_tools_for = Some(Arc::new(direct_tools_for));
        self
    }

    #[must_use]
    pub const fn direct_subagents(mut self, enabled: bool) -> Self {
        self.direct_subagents = enabled;
        self
    }

    #[must_use]
    pub const fn host_reinvokes_root(mut self, reinvokes: bool) -> Self {
        self.host_reinvokes_root = reinvokes;
        self
    }

    #[must_use]
    pub const fn steer_preempts_model(mut self, preempts: bool) -> Self {
        self.steer_preempts_model = preempts;
        self
    }

    #[must_use]
    pub const fn tool_result_clearing(mut self, keep: u32, at_least_tokens: u64) -> Self {
        self.tool_result_clearing = Some((keep, at_least_tokens));
        self
    }

    pub fn selection(model: impl Into<String>) -> ModelSelection {
        ModelSelection::new(HarnessFamily::new(FAMILY), model)
    }
}

pub fn level(model: &ModelSelection, thinking: Thinking) -> Option<&'static str> {
    match thinking {
        Thinking::None => Some("MINIMAL"),
        Thinking::Low => Some("LOW"),
        Thinking::Medium => Some("MEDIUM"),
        Thinking::Xhigh
            if model.supports_thinking(Thinking::Xhigh)
                && !crate::sim::mutated(crate::sim::Mutation::XhighAsHigh) =>
        {
            Some("XHIGH")
        }
        _ => Some("HIGH"),
    }
}

impl nanocode_agent_config::configuration::BuiltinFormats for AntigravityHarness {
    fn builtin_formats() -> Vec<Arc<dyn CheckpointFormat>> {
        vec![Arc::new(crate::durability::AntigravityCheckpointFormat)]
    }

    fn gate_extracts() -> Vec<(BackendId, Arc<dyn nanocode_gates::Extract>)> {
        vec![(
            BackendId::new(FAMILY),
            Arc::new(crate::AntigravityExtract::new(Vec::new())),
        )]
    }
}

impl RuntimeBackend for AntigravityHarness {
    fn id(&self) -> BackendId {
        BackendId::new(FAMILY)
    }

    fn is_harness(&self) -> bool {
        true
    }

    fn default_model(&self) -> ModelSelection {
        Self::selection(
            self.model
                .clone()
                .unwrap_or_else(|| DEFAULT_MODEL.to_owned()),
        )
    }

    fn default_thinking(&self) -> Option<Thinking> {
        crate::sim::mutated(crate::sim::Mutation::HarnessDefaultsHigh).then_some(Thinking::High)
    }

    fn validate_model(&self, model: &str) -> Result<()> {
        let lower = model.to_ascii_lowercase();
        match lower.starts_with("gemini") || lower.starts_with("claude") {
            true => Ok(()),
            false => Err(NanocodeError::InvalidRequest(format!(
                "the antigravity harness runs gemini-* models (or claude-* through an Antigravity gateway), not {model:?}"
            ))),
        }
    }

    fn checkpoint_format(&self) -> Option<Arc<dyn CheckpointFormat>> {
        Some(Arc::new(crate::durability::AntigravityCheckpointFormat))
    }

    fn gate_extract(&self, tools: Vec<String>) -> Option<Arc<dyn nanocode_gates::Extract>> {
        Some(Arc::new(crate::AntigravityExtract::new(tools)))
    }

    fn build(&self, request: RuntimeRequest) -> BackendFuture<AgentResult> {
        let harness = self.clone();
        Box::pin(async move { harness.assemble(request).await })
    }
}

impl AntigravityHarness {
    async fn assemble(&self, request: RuntimeRequest) -> AgentResult {
        self.assemble_child(request, None, None).await
    }

    pub(crate) async fn assemble_child(
        &self,
        request: RuntimeRequest,
        explicit: Option<Lineage>,
        parent_template: Option<crate::fold::PinnedTemplate>,
    ) -> AgentResult {
        use crate::driver::{Config, Driver};
        use crate::nanotools::NanoTools;
        use crate::profile::Profile;
        use crate::request::{Ids, Prefix};
        use nanocode_agent_config::configuration::{AgentTools, DelegationAuthority};
        use nanocode_agent_core::{AgentHandle, backend::BackendRuntime};
        use nanocode_backend_antigravity_client::Client;
        use nanocode_tool_contracts::ToolCollection as _;
        use nanocode_tool_host::{ToolExposure, runtime::ToolRuntime};
        let invalid = |error: String| NanocodeError::InvalidRequest(error);
        let RuntimeRequest {
            request: mut spec,
            settings,
            defaults,
            workspace,
            subagents,
            services,
        } = request;
        let workspace = match &self.workspace {
            Some(path) if !crate::sim::mutated(crate::sim::Mutation::IgnoreWorkspaceOverride) => {
                Arc::clone(path)
            }
            _ => workspace,
        };
        let recipe_settings = settings.clone();
        let recipe_defaults = defaults.clone();
        let recipe_subagents = subagents.clone();
        let settings = settings.or(&defaults);
        let direct = !crate::sim::mutated(crate::sim::Mutation::DirectToolsIgnored)
            && self
                .direct_tools_for
                .as_ref()
                .is_some_and(|direct_tools_for| direct_tools_for(&spec));
        let remote = settings
            .tools
            .as_ref()
            .is_some_and(AgentTools::has_code_mode_host);
        let subagents = subagents
            .filter(|_| !direct || remote || self.direct_subagents || spec.parent.is_some());
        let model = spec.model.clone();
        let session = spec
            .durable_state
            .as_ref()
            .map(|state| state.state_id().to_owned())
            .or_else(|| spec.options.session_id.clone())
            .or_else(|| {
                spec.checkpoint
                    .as_ref()
                    .map(|checkpoint| checkpoint.session_id().to_owned())
            })
            .unwrap_or_else(|| {
                new_id(&format!(
                    "{}{:?}",
                    model.as_str(),
                    nanocode_platform::system_time()
                ))
            });
        let recipe_workspace = Arc::clone(&workspace);
        let workspace = spec
            .spawn_factory
            .working_directory(&session)?
            .map_or(workspace, Arc::from);
        let mut fresh = false;
        let connection = self
            .connection
            .get_or_try_init(|| async {
                fresh = true;
                let sender = match self.sender.clone() {
                    Some(sender) => sender,
                    None => native_sender()?,
                };
                let endpoint = match self.endpoint.clone() {
                    Some(endpoint) => endpoint,
                    None => Endpoint::discover(
                        &self.google.resolve().await?,
                        &|name: &str| std::env::var(name).ok(),
                        Arc::clone(&sender),
                        model.as_str(),
                    )
                    .await
                    .map_err(invalid)?,
                };
                Ok::<_, NanocodeError>(Connection { sender, endpoint })
            })
            .await?
            .clone();
        let notice = connection.endpoint.notice.clone().filter(|_| fresh);
        let Connection { sender, endpoint } = connection;
        if endpoint.route.is_vertex() && model.as_str().to_ascii_lowercase().starts_with("claude") {
            return Err(invalid(format!(
                "{model} on Vertex AI is served by Anthropic's Model Garden publisher (streamRawPredict with the Messages API), not the Gemini generateContent API the antigravity harness speaks; run it with --harness claude and CLAUDE_CODE_USE_VERTEX=1 (ANTHROPIC_VERTEX_PROJECT_ID, CLOUD_ML_REGION), which uses the same Application Default Credentials",
                model = model.as_str()
            )));
        }
        let mut client = Client::new(endpoint, sender);
        if let Some(retry) = self.retry {
            client = client.with_retry(retry);
        }
        let initial_notice = self.initial_notice(&spec, &settings, services.as_ref());
        let mut durable = match spec.durable_state.take() {
            Some(state) if state.facts_only() && state.facts().is_some() => {
                Some(acquire_facts(state).await?)
            }
            Some(state) => Some(acquire(state, spec.thinking).await?),
            None => None,
        };
        let stored = durable.as_ref().and_then(|durable| durable.stored.clone());
        let pages = durable.as_mut().and_then(|durable| durable.pages.take());
        let imported = match (&stored, &spec.checkpoint) {
            (None, Some(checkpoint)) => Some(
                checkpoint
                    .payload()
                    .decode::<serde_json::Value>()
                    .map_err(|error| NanocodeError::InvalidCheckpoint(error.to_string()))?,
            ),
            _ => None,
        };
        let only = durable.as_ref().is_some_and(|durable| durable.only);
        let forked = only
            && explicit.is_some()
            && stored.is_none()
            && !crate::sim::mutated(crate::sim::Mutation::FactsForkBased);
        let facts = match durable.as_ref().and_then(|durable| durable.log.clone()) {
            Some(log) => {
                let facts = crate::facts::AntigravityFacts::open(log, only).await?;
                if let Some(payload) = stored.as_ref().or(imported.as_ref()).filter(|_| !forked) {
                    crate::record::import_base(&facts, &session, payload).await?;
                }
                Some(facts)
            }
            None => None,
        };
        let folded = match facts.as_ref().filter(|_| only) {
            Some(facts) => Some(facts.read(Folded::of).await?),
            None => None,
        };
        let folded_template = match (&folded, &facts) {
            (Some(folded), _) => folded.template.clone(),
            (None, Some(facts)) => facts.read(|fold| fold.template().cloned()).await?,
            (None, None) => None,
        };
        let child = explicit.is_some()
            && !crate::sim::mutated(crate::sim::Mutation::FactsChildModelUnrestored);
        let folded_settings = folded.as_ref().filter(|_| explicit.is_none() || child);
        let model = stored
            .as_ref()
            .or(imported.as_ref())
            .and_then(crate::driver::payload_model)
            .or_else(|| folded_settings.and_then(|folded| folded.model.clone()))
            .filter(|stored| stored.family() == model.family())
            .unwrap_or(model);
        let thinking = durable
            .as_ref()
            .and_then(|durable| durable.initial)
            .or_else(|| {
                let thinking = folded_settings?.thinking?;
                let explicit = !child
                    && spec.thinking != model.default_thinking()
                    && !crate::sim::mutated(crate::sim::Mutation::FoldedSettingsOverride);
                (!explicit).then_some(thinking)
            })
            .unwrap_or(spec.thinking);
        let fresh = folded
            .as_ref()
            .is_none_or(|folded| folded.resumed.contents.is_empty());
        refuse_held_fork(explicit.as_ref(), forked && imported.is_some() && !fresh)?;
        let initial_notice =
            initial_notice.filter(|_| stored.is_none() && imported.is_none() && fresh);
        let committed = stored.is_some() || imported.is_some() || !fresh;
        let lineage = explicit
            .or_else(|| {
                durable
                    .as_ref()
                    .and_then(|durable| durable.record.as_ref())
                    .map(|record| record.lineage.clone())
            })
            .or_else(|| {
                spec.checkpoint
                    .as_ref()
                    .map(|checkpoint| checkpoint.lineage().clone())
            })
            .or_else(|| {
                spec.parent.as_ref().map(|parent| {
                    Lineage::new(
                        parent.root_session_id(),
                        Some(parent.session_id().to_owned()),
                        nanocode_agent_core::Origin::Subagent,
                        1,
                    )
                })
            })
            .unwrap_or_else(|| Lineage::root(session.clone()));
        let profile = Profile::for_model(model.as_str()).with_level(level(&model, thinking));
        let root = spec.parent.as_ref().map_or_else(
            || session.clone(),
            |parent| parent.root_session_id().to_owned(),
        );
        let factory = Arc::new(crate::factory::AntigravityFactory::new(
            crate::factory::Recipe {
                harness: self.clone(),
                settings: recipe_settings,
                defaults: recipe_defaults,
                workspace: recipe_workspace,
                subagents: recipe_subagents,
                services: Arc::clone(&services),
                routed: spec.spawn_factory.clone(),
                branches: durable.as_ref().and_then(|durable| {
                    durable
                        .record
                        .clone()
                        .map(|record| (durable.store.clone(), record))
                }),
                facts: durable
                    .as_ref()
                    .filter(|durable| durable.only)
                    .map(|durable| durable.store.clone())
                    .filter(|_| {
                        initial_notice.is_none()
                            || !crate::sim::mutated(
                                crate::sim::Mutation::FactsDeferredChildInMemory,
                            )
                    }),
            },
        ));
        let handle = AgentHandle::new(
            session.clone(),
            model.clone(),
            Arc::clone(&factory) as Arc<dyn nanocode_agent_core::backend::AgentFactory>,
        )
        .with_root_session_id(root)
        .with_origin(lineage.origin)
        .with_spawn_factory(spec.spawn_factory.clone())
        .with_child_journal(durable.as_ref().map(|durable| durable.journal.clone()));
        let app_data = self
            .app_data
            .clone()
            .unwrap_or_else(|| home(&workspace).join(".nanocode").join("antigravity"));
        let brain = app_data.join("brain").join(&session);
        let selected = match &settings.tools {
            Some(tools) => tools.materialize(handle.clone()),
            None if crate::sim::mutated(crate::sim::Mutation::DefaultToolsMissing) => {
                nanocode_tool_host::Tools::builder()
                    .without_defaults()
                    .build()
            }
            None => crate::tools::default_tools(
                workspace.to_path_buf(),
                app_data.clone(),
                default_shell(services.as_ref())?,
                Arc::new(crate::search::GoogleSearch {
                    client: client.clone(),
                    model: profile.model.clone(),
                }),
            ),
        }
        .map_err(|error| invalid(error.to_string()))?;
        let selected = services
            .prepare_tools(
                &handle,
                selected,
                durable.as_ref().map(|durable| durable.store.clone()),
            )
            .map_err(|error| invalid(error.to_string()))?;
        let mut additive = services.shared_tools(remote).await?;
        if let Some(subagents) = &subagents {
            additive.extend(match direct {
                true => subagents.direct_tools(handle.clone(), DelegationAuthority::Turn),
                false => subagents.tools(handle.clone(), DelegationAuthority::Turn),
            });
        }
        let selected = match direct {
            true => selected
                .into_builder()
                .exposure(ToolExposure::DirectOnly)
                .build()
                .map_err(|error| invalid(error.to_string()))?,
            false => selected,
        };
        let selected = selected
            .add_shared_tools(additive)?
            .for_session(&handle.session_environment())
            .for_backend(handle.session_id(), FAMILY);
        let runtime = ToolRuntime::new_with_tools(workspace.to_path_buf(), Vec::new(), &selected);
        let nano = NanoTools::new(runtime, &selected, &session, profile.claude_read_file);
        let skills = skills(&workspace);
        let mut system = crate::prompts::system(&crate::prompts::Environment {
            os: OS,
            workspace: &workspace,
            skills: &skills,
        });
        let local_paths = durable.is_none() || settings.tools.is_none();
        let extra = settings
            .instructions
            .as_deref()
            .filter(|extra| !extra.trim().is_empty());
        let before_instructions = crate::sim::mutated(crate::sim::Mutation::SessionPrefixUnique)
            || (local_paths
                && crate::sim::mutated(crate::sim::Mutation::SessionPathsBeforeInstructions));
        if before_instructions {
            system.push('\n');
            system.push_str(&crate::prompts::session_information(&app_data, &session));
        }
        if let Some(extra) = extra {
            system.push('\n');
            system.push_str(extra);
        }
        if local_paths && !before_instructions {
            system.push('\n');
            system.push_str(&crate::prompts::session_information(&app_data, &session));
        }
        let is_fork = matches!(
            lineage.origin,
            nanocode_agent_core::Origin::Fork | nanocode_agent_core::Origin::SideConversation
        );
        let resumed_pinned = folded_template
            .filter(|_| !crate::sim::mutated(crate::sim::Mutation::ResumeRebuildsPrefix));
        let fork_pinned = parent_template
            .filter(|_| is_fork && !crate::sim::mutated(crate::sim::Mutation::ForkPrefixDiverges));
        let (pinned_template, tool_result_clearing, pending_system_notice) =
            if let Some(pinned) = resumed_pinned.or(fork_pinned) {
                let notice = (system != pinned.system)
                    .then(|| template_drift_notice(&pinned.system, &system));
                let clearing = pinned.clearing;
                (pinned, clearing, notice)
            } else {
                let pinned = crate::fold::PinnedTemplate {
                    system,
                    declarations: nano.declarations.clone(),
                    clearing: self.tool_result_clearing,
                };
                (pinned, self.tool_result_clearing, None)
            };
        let prefix = Prefix::new(&pinned_template.system, &pinned_template.declarations);
        let ids = Ids {
            cascade: session.clone(),
            trajectory: new_id(&format!("trajectory{session}")),
        };
        let (runtime, events) = BackendRuntime::new(session.clone());
        let runtime = runtime.with_lineage(lineage.clone());
        let logs = durable
            .is_none()
            .then(|| brain.join(".system_generated").join("logs"));
        let (owner, keep) = match durable {
            Some(durable) => (Some(durable.owner), Some(durable.session)),
            None => (None, None),
        };
        let mut images = settings.images.unwrap_or_default();
        if facts
            .as_ref()
            .is_some_and(crate::facts::AntigravityFacts::keeps_only_facts)
        {
            images = images.inlined();
        }
        let driver = Driver::new(Config {
            client,
            profile,
            prefix,
            ids,
            nano,
            model,
            thinking,
            session,
            host_context: spec.host_context,
            logs,
            notice,
            durable: owner,
            lineage,
            workspace: workspace.to_string_lossy().into_owned(),
            events: runtime.events(),
            keep,
            handle,
            committed,
            facts,
            host_reinvokes_root: self.host_reinvokes_root,
            steer_preempts_model: self.steer_preempts_model,
            tool_result_clearing,
            images,
            pinned_template,
            pending_system_notice,
        });
        factory.bind(&driver.inner);
        let driver = match folded {
            Some(folded) => driver.restore_facts(folded.resumed),
            None => driver,
        };
        let driver = match (stored, imported) {
            (Some(stored), _) => {
                let driver = driver.restore_payload(&stored)?;
                driver.inner.keep_pages(pages);
                driver
            }
            (None, Some(imported)) => {
                let driver = driver.restore_payload(&imported)?;
                driver.import().await?;
                driver
            }
            (None, None) => driver,
        };
        let Some(text) = initial_notice else {
            return Ok((runtime.bind(driver), events));
        };
        driver.seed_notice(&text);
        let built =
            nanocode_agent_core::Agent::persist_created(Ok((runtime.bind(driver), events))).await?;
        services.initial_notice_committed(&built.0, text);
        Ok(built)
    }

    fn initial_notice(
        &self,
        spec: &nanocode_agent_config::HarnessRequest,
        settings: &nanocode_agent_config::configuration::Settings,
        services: &dyn nanocode_agent_config::configuration::HostServices,
    ) -> Option<String> {
        use nanocode_agent_config::configuration::AgentTools;
        let remote = settings
            .tools
            .as_ref()
            .is_some_and(AgentTools::has_code_mode_host);
        let folds = !remote
            && spec.checkpoint.is_none()
            && !matches!(settings.tools, Some(AgentTools::PerAgent(_)));
        let state = spec.durable_state.as_ref().filter(|_| folds)?;
        state
            .described_record()
            .filter(|record| record.initial.is_none())?;
        services.initial_notice(
            state.state_id(),
            spec.parent
                .as_ref()
                .map(nanocode_agent_core::AgentHandle::session_id),
        )
    }
}

const MAINTENANCE_KINDS: &[&str] = &["compact"];

struct Folded {
    model: Option<ModelSelection>,
    thinking: Option<Thinking>,
    resumed: crate::fold::Resumed,
    template: Option<crate::fold::PinnedTemplate>,
}

impl Folded {
    fn of(fold: &crate::fold::AntigravityFold) -> Self {
        let settings = fold.settings().cloned();
        Self {
            model: settings.as_ref().map(|(model, _)| model.clone()),
            thinking: settings.map(|(_, thinking)| thinking),
            resumed: fold.resumed(),
            template: fold.template().cloned(),
        }
    }
}

fn template_drift_notice(pinned: &str, live: &str) -> String {
    let pinned_lines: Vec<&str> = pinned.lines().collect();
    let live_lines: Vec<&str> = live.lines().collect();
    let common = pinned_lines
        .iter()
        .zip(live_lines.iter())
        .take_while(|(left, right)| left == right)
        .count();
    let delta = live_lines[common..].join("\n");
    let trimmed = delta.trim();
    if trimmed.is_empty() {
        "Session context updated; preserving original cached system prefix.".to_owned()
    } else {
        format!("Updated session context (preserving cached system prefix):\n{trimmed}")
    }
}

struct Acquired {
    log: Option<Arc<dyn nanocode_durability::FactLog>>,
    only: bool,
    owner: nanocode_durability::DurableOwner,
    session: nanocode_durability::DurableSession,
    journal: nanocode_agent_core::backend::ChildJournal,
    store: nanocode_durability::SharedStore,
    stored: Option<serde_json::Value>,
    pages: Option<crate::pages::Pages>,
    initial: Option<Thinking>,
    record: Option<nanocode_durability::SessionRecord>,
}

async fn acquire(
    state: nanocode_durability::DurableSession,
    thinking: Thinking,
) -> Result<Acquired> {
    use nanocode_durability::agent_error;
    let journal = state.child_journal();
    let store = state.shared_store();
    let (owner, stored) = state
        .acquire_agent_with_initial(nanocode_durability::InitialSettings {
            thinking,
            service_tier: nanocode_agent_core::ServiceTier::Standard,
        })
        .await
        .map_err(agent_error)?;
    owner
        .abandon_stale_kinds(MAINTENANCE_KINDS)
        .await
        .map_err(agent_error)?;
    let record = state.record().await.map_err(agent_error)?;
    let (stored, pages) = match stored {
        Some(payload) => {
            let stored = owner
                .load_payload(payload)
                .await
                .map_err(agent_error)?
                .decode::<serde_json::Value>()
                .map_err(agent_error)?;
            let (stored, pages) = crate::pages::hydrate(
                nanocode_durability::PayloadReader::from(&owner),
                stored,
                &mut std::collections::HashSet::new(),
            )
            .await
            .map_err(agent_error)?;
            (Some(stored), pages)
        }
        None => (None, None),
    };
    let initial = match &stored {
        Some(_) => None,
        None => record
            .as_ref()
            .and_then(|record| record.initial)
            .map(|initial| initial.thinking),
    };
    Ok(Acquired {
        log: state.facts(),
        only: false,
        owner,
        session: state,
        journal,
        store,
        stored,
        pages,
        initial,
        record,
    })
}

fn refuse_held_fork(lineage: Option<&Lineage>, held: bool) -> Result<()> {
    use nanocode_agent_core::Origin;
    let fork = lineage
        .is_some_and(|lineage| matches!(lineage.origin, Origin::Fork | Origin::SideConversation));
    if fork && held && !crate::sim::mutated(crate::sim::Mutation::FactsForkOverHistory) {
        return Err(NanocodeError::InvalidCheckpoint(
            "a fork opened on a session that already holds history".into(),
        ));
    }
    Ok(())
}

async fn acquire_facts(state: nanocode_durability::DurableSession) -> Result<Acquired> {
    use nanocode_durability::agent_error;
    let scratch = nanocode_durability::DurableSession::open_scratch(
        nanocode_durability::MemoryStore::owned().map_err(agent_error)?,
        state.state_id().to_owned(),
        None,
    )
    .await
    .map_err(agent_error)?;
    let journal = match crate::sim::mutated(crate::sim::Mutation::FactsJournalOnStore) {
        true => &state,
        false => &scratch,
    };
    let (owner, _) = journal.acquire_agent().await.map_err(agent_error)?;
    Ok(Acquired {
        log: state.facts(),
        only: true,
        owner,
        journal: state.child_journal(),
        store: state.shared_store(),
        session: scratch,
        stored: None,
        pages: None,
        initial: None,
        record: None,
    })
}

#[cfg(not(target_family = "wasm"))]
const OS: &str = std::env::consts::OS;

#[cfg(target_family = "wasm")]
const OS: &str = "linux";

#[cfg(not(target_family = "wasm"))]
fn native_sender() -> Result<Arc<dyn Sender>> {
    nanocode_backend_antigravity_client::Client::native_sender()
        .map_err(|error| NanocodeError::InvalidRequest(error.to_string()))
}

#[cfg(target_family = "wasm")]
fn native_sender() -> Result<Arc<dyn Sender>> {
    Err(NanocodeError::InvalidRequest(
        "the antigravity harness on wasm needs a host sender: AntigravityHarness::sender".into(),
    ))
}

#[cfg(not(target_family = "wasm"))]
fn home(_workspace: &std::path::Path) -> std::path::PathBuf {
    std::env::var_os("HOME").map_or_else(std::env::temp_dir, std::path::PathBuf::from)
}

#[cfg(not(target_family = "wasm"))]
fn default_shell(
    services: &dyn nanocode_agent_config::configuration::HostServices,
) -> Result<Arc<dyn ShellExecutor>> {
    Ok(services.process_executors().shell(Vec::new()))
}

#[cfg(target_family = "wasm")]
fn default_shell(
    _services: &dyn nanocode_agent_config::configuration::HostServices,
) -> Result<Arc<dyn ShellExecutor>> {
    Err(NanocodeError::InvalidRequest(
        "the antigravity harness on wasm needs its tools from the host: antigravity::host_tools"
            .into(),
    ))
}

#[cfg(target_family = "wasm")]
fn home(workspace: &std::path::Path) -> std::path::PathBuf {
    workspace.to_path_buf()
}

#[cfg(target_family = "wasm")]
const fn skills(_workspace: &std::path::Path) -> Vec<(String, String, String)> {
    Vec::new()
}

#[cfg(not(target_family = "wasm"))]
fn skills(workspace: &std::path::Path) -> Vec<(String, String, String)> {
    let Ok(home) = nanocode_home::AgentHome::from_env() else {
        return Vec::new();
    };
    let project = nanocode_home::ProjectHome::discover(workspace);
    home.skills_for(&project)
        .skills
        .into_iter()
        .map(|skill| {
            let text = std::fs::read_to_string(&skill.skill_md).unwrap_or_default();
            let description = text
                .strip_prefix("---")
                .and_then(|rest| {
                    rest.split_once(
                        "
---",
                    )
                })
                .and_then(|(front, _)| {
                    front
                        .lines()
                        .find_map(|line| line.strip_prefix("description:"))
                        .map(|value| value.trim().trim_matches('"').to_owned())
                })
                .unwrap_or_default();
            (
                skill.name,
                skill.skill_md.display().to_string(),
                description,
            )
        })
        .collect()
}

pub(crate) fn new_id(seed: &str) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut first = DefaultHasher::new();
    (seed, 1_u8).hash(&mut first);
    let mut second = DefaultHasher::new();
    (seed, 2_u8).hash(&mut second);
    let hex = format!("{:016x}{:016x}", first.finish(), second.finish());
    format!(
        "{}-{}-4{}-a{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[13..16],
        &hex[17..20],
        &hex[20..32]
    )
}

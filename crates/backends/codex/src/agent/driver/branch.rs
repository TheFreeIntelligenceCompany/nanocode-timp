use super::*;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(in crate::agent) enum PromptCacheKeyMode {
    Prefix,
    PerSession,
    Explicit,
}

pub(in crate::agent) struct BranchSpawner {
    pub(in crate::agent) instant_tool_steering: bool,
    pub(in crate::agent) config: Arc<ModelConfig>,
    pub(in crate::agent) tools: ToolsConfiguration,
    pub(in crate::agent) spawn_factory: Option<Arc<dyn backend::AgentFactory>>,
    pub(in crate::agent) child_journal: Option<backend::ChildJournal>,
    pub(in crate::agent) lineage_id: Arc<str>,
    pub(in crate::agent) provider_session_id: Arc<str>,
    pub(in crate::agent) prompt_cache_key: Option<Arc<str>>,
    pub(in crate::agent) prompt_cache_key_mode: PromptCacheKeyMode,
    pub(in crate::agent) shared_prompt_cache: Option<SharedPromptCache>,
    pub(in crate::agent) before_compaction: Option<Arc<dyn execution::BeforeCompaction>>,
    pub(in crate::agent) before_tool_call: Option<Arc<dyn execution::BeforeToolCall>>,
    pub(in crate::agent) deadline: Option<crate::Deadline>,
    pub(in crate::agent) images: ImageHistory,
    pub(in crate::agent) context_config: ContextSourceConfig,
    pub(in crate::agent) context_source: ContextSource,

    pub(in crate::agent) lineage: Lineage,
    pub(in crate::agent) execution: ExecutionConfig,
    pub(in crate::agent) restored_snapshot: Option<SessionSnapshot>,
    pub(in crate::agent) host_context: Option<Arc<str>>,
    pub(in crate::agent) service_factory: ServiceFactory,
    pub(in crate::agent) initial_developer_messages: Vec<String>,
}

#[derive(Clone)]
pub(in crate::agent) struct AgentOrigin {
    pub(in crate::agent) start: crate::session::SessionStart,
    pub(in crate::agent) lineage: Lineage,
}

impl AgentOrigin {
    pub(in crate::agent) const fn kind(&self) -> &'static str {
        self.start.kind()
    }

    pub(in crate::agent) const fn depth(&self) -> u32 {
        self.lineage.depth
    }

    pub(in crate::agent) fn parent_session_id(&self) -> Option<&str> {
        self.lineage.parent_session_id.as_deref()
    }

    pub(in crate::agent) fn recorded_parent(&self) -> Option<&str> {
        match self.start {
            crate::session::SessionStart::New(crate::Origin::Root) => None,
            _ => self.parent_session_id(),
        }
    }
}

impl BranchSpawner {
    fn for_new_thread(
        &self,
        operation: &'static str,
        branch_policy: Option<Arc<dyn execution::ExecutionPolicy>>,
    ) -> Result<Self> {
        Ok(self.with_execution(self.execution.for_new_thread(
            operation,
            branch_policy,
            self.child_journal.is_some(),
        )?))
    }

    fn with_execution(&self, execution: ExecutionConfig) -> Self {
        Self {
            instant_tool_steering: self.instant_tool_steering,
            config: Arc::clone(&self.config),
            tools: self.tools.clone(),
            spawn_factory: self.spawn_factory.clone(),

            child_journal: None,
            lineage_id: Arc::clone(&self.lineage_id),
            provider_session_id: Arc::clone(&self.provider_session_id),
            prompt_cache_key: self.prompt_cache_key.as_ref().map(Arc::clone),
            prompt_cache_key_mode: self.prompt_cache_key_mode,
            shared_prompt_cache: self.shared_prompt_cache.clone(),

            before_compaction: None,
            before_tool_call: None,
            deadline: self.deadline,
            images: self.images.clone(),
            context_config: self.context_config.clone(),
            context_source: self.context_source.clone(),
            lineage: self.lineage.clone(),
            execution,
            restored_snapshot: None,
            host_context: self.host_context.as_ref().map(Arc::clone),
            service_factory: Arc::clone(&self.service_factory),
            initial_developer_messages: Vec::new(),
        }
    }
}

impl BranchSpawner {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_fork(
        &self,
        point: ForkFrom,
        latest: Option<&Arc<CommittedSession>>,
        parent_session_id: &str,
        model: Model,
        thinking: Thinking,
        service_tier: ServiceTier,
        host_context: Option<Arc<str>>,
        origin: crate::Origin,
        session_id: SessionId,
        branch_policy: Option<Arc<dyn execution::ExecutionPolicy>>,
    ) -> Result<(Agent, AgentEvents)> {
        let execution =
            self.execution
                .for_new_thread("fork", branch_policy, self.child_journal.is_some())?;
        let (spawner, workspace, initial) = self.fork_parts(
            point,
            latest,
            parent_session_id,
            model,
            thinking,
            service_tier,
            host_context,
            origin,
            execution,
        )?;
        let service = (spawner.service_factory)(Arc::clone(&spawner.config));
        spawn_agent_driver(
            spawner,
            session_id,
            Some(workspace),
            service,
            Some(initial),
            crate::session::SessionStart::New(origin),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn facts_fork(
        &self,
        point: ForkFrom,
        latest: Option<&Arc<CommittedSession>>,
        parent_session_id: &str,
        model: Model,
        thinking: Thinking,
        service_tier: ServiceTier,
        host_context: Option<Arc<str>>,
        origin: crate::Origin,
    ) -> Result<(Self, Arc<str>, InitialResume)> {
        self.fork_parts(
            point,
            latest,
            parent_session_id,
            model,
            thinking,
            service_tier,
            host_context,
            origin,
            self.execution.for_facts_child(),
        )
    }

    fn facts_record(
        &self,
        session_id: &SessionId,
        workspace: Option<&str>,
    ) -> Option<nanocode_durability::SessionRecord> {
        if crate::sim::mutated(crate::sim::Mutation::FactsChildUnrecorded) {
            return None;
        }
        Some(
            nanocode_durability::SessionRecord::root(
                session_id.to_string(),
                crate::ModelSelection::Codex(self.config.model),
                workspace
                    .filter(|workspace| !workspace.is_empty())
                    .map(std::path::PathBuf::from),
            )
            .with_lineage(self.lineage.clone()),
        )
    }

    pub(super) async fn spawn_facts_fork(
        mut self,
        store: nanocode_durability::SharedStore,
        session_id: SessionId,
        workspace: Arc<str>,
        initial: InitialResume,
        origin: crate::Origin,
    ) -> Result<(Agent, AgentEvents)> {
        if !crate::sim::mutated(crate::sim::Mutation::FactsForkInMemory) {
            let record = self.facts_record(&session_id, Some(&workspace));
            let explicit_prompt_cache_key = (self.prompt_cache_key_mode
                == PromptCacheKeyMode::Explicit)
                .then_some(self.prompt_cache_key.as_deref())
                .flatten()
                .map(str::to_owned);
            let (opened, journal) = crate::durability::open_child(
                store,
                session_id.to_string(),
                record,
                explicit_prompt_cache_key,
            )
            .await?;
            if opened.snapshot.is_some()
                && !crate::sim::mutated(crate::sim::Mutation::FactsForkOverHistory)
            {
                return Err(NanocodeError::InvalidCheckpoint(
                    "a fork opened on a session that already holds history".into(),
                ));
            }
            self.child_journal = Some(journal);
            self.execution.set_policy(opened.policy);
        }
        let service = (self.service_factory)(Arc::clone(&self.config));
        spawn_agent_driver(
            self,
            session_id,
            Some(workspace),
            service,
            Some(initial),
            crate::session::SessionStart::New(origin),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn fork_parts(
        &self,
        point: ForkFrom,
        latest: Option<&Arc<CommittedSession>>,
        parent_session_id: &str,
        model: Model,
        thinking: Thinking,
        service_tier: ServiceTier,
        host_context: Option<Arc<str>>,
        origin: crate::Origin,
        execution: ExecutionConfig,
    ) -> Result<(Self, Arc<str>, InitialResume)> {
        let mut spawner = self.with_execution(execution);
        spawner.context_source = spawner.context_config.build();
        let (workspace, initial) = match point {
            ForkFrom::Latest => {
                let checkpoint = latest.ok_or(NanocodeError::ForkBeforeCompletedTurn)?;
                (
                    Arc::<str>::from(checkpoint.model().workspace()),
                    InitialResume::Exact(Box::new(checkpoint.model().clone())),
                )
            }
            ForkFrom::Live(checkpoint) => (
                Arc::<str>::from(checkpoint.model().workspace()),
                InitialResume::Exact(Box::new(checkpoint.model().clone())),
            ),
            ForkFrom::Snapshot(snapshot) => {
                spawner.restored_snapshot = Some((*snapshot).clone());
                let resume = snapshot.into_resume()?;
                let resolved = spawner
                    .context_source
                    .resolve_workspace(Some(&resume.workspace))?;
                if resolved != resume.workspace {
                    return Err(NanocodeError::InvalidCheckpoint(
                        "fork workspace no longer resolves to the stored location".into(),
                    ));
                }
                spawner.prompt_cache_key = Some(Arc::clone(&resume.prompt_cache_key));
                (
                    Arc::<str>::from(resume.workspace.as_str()),
                    InitialResume::from_resume(resume),
                )
            }
        };
        spawner.host_context = host_context;
        let mut config = (*spawner.config).clone();
        config.retarget(model);
        config.thinking = thinking;
        config.service_tier = service_tier;
        spawner.config = Arc::new(config);
        spawner.lineage = Lineage::child_of(&self.lineage, parent_session_id, origin);
        Ok((spawner, workspace, initial))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_clean(
        &self,
        workspace: Option<Arc<str>>,
        parent_session_id: &str,
        model: Model,
        thinking: Thinking,
        reasoning_mode: ReasoningMode,
        service_tier: ServiceTier,
        stateless_http: bool,
        host_context: Option<Arc<str>>,
        parent: &execution::Execution,
        child: Option<&str>,
    ) -> Result<(Agent, AgentEvents)> {
        let (spawner, session_id) = self.clean_child(
            parent_session_id,
            model,
            thinking,
            reasoning_mode,
            service_tier,
            stateless_http,
            host_context,
            parent,
            child,
        )?;
        let service = (spawner.service_factory)(Arc::clone(&spawner.config));
        spawn_agent_driver(
            spawner,
            session_id,
            workspace,
            service,
            None,
            crate::session::SessionStart::New(crate::Origin::Subagent),
        )
    }

    pub(super) async fn spawn_facts(
        mut self,
        store: nanocode_durability::SharedStore,
        session_id: SessionId,
        workspace: Option<Arc<str>>,
    ) -> Result<(Agent, AgentEvents)> {
        let record = self.facts_record(&session_id, workspace.as_deref());
        let explicit_prompt_cache_key = (self.prompt_cache_key_mode
            == PromptCacheKeyMode::Explicit)
            .then_some(self.prompt_cache_key.as_deref())
            .flatten()
            .map(str::to_owned);
        let (opened, journal) = crate::durability::open_child(
            store,
            session_id.to_string(),
            record,
            explicit_prompt_cache_key,
        )
        .await?;
        self.child_journal = Some(journal);
        self.execution.set_policy(opened.policy);
        let Some(snapshot) = opened.snapshot else {
            let service = (self.service_factory)(Arc::clone(&self.config));
            return spawn_agent_driver(
                self,
                session_id,
                workspace,
                service,
                None,
                crate::session::SessionStart::New(crate::Origin::Subagent),
            );
        };
        let mut config = (*self.config).clone();
        let model = snapshot.model()?;
        if model != config.model && !crate::sim::mutated(crate::sim::Mutation::FactsModelUnrestored)
        {
            config.retarget(model);
            if let Some((_, instructions)) = config
                .model_system_prompts
                .iter()
                .find(|(configured, _)| *configured == model)
            {
                config.system_prompt = Some(Arc::clone(instructions));
            }
        }
        if let Some(thinking) = snapshot.thinking() {
            config.thinking = thinking;
        }
        if let Some(service_tier) = snapshot.service_tier() {
            config.service_tier = service_tier;
        }
        if let Some(reasoning_mode) = snapshot.reasoning_mode() {
            config.reasoning_mode = reasoning_mode;
        }
        if let Some(settings) = opened.settings {
            config.thinking = settings.thinking;
            config.service_tier = settings.service_tier;
            config.reasoning_mode = settings.reasoning_mode;
        }
        if config.prompt_cache_retention.is_none()
            && let Some(retention) = opened.prompt_cache_retention
        {
            config.prompt_cache_retention = Some(retention);
        }
        if config.prompt_cache_ttl.is_none()
            && let Some(ttl) = opened.prompt_cache_ttl
        {
            config.prompt_cache_ttl = Some(ttl);
        }
        validate_model_thinking(config.model, config.thinking)?;
        validate_model_reasoning_mode(config.model, config.reasoning_mode)?;
        self.config = Arc::new(config);
        self.restored_snapshot = Some(snapshot.clone());
        let resume = snapshot.into_resume()?;
        let resolved = self
            .context_source
            .resolve_workspace(Some(&resume.workspace))?;
        if resolved != resume.workspace {
            return Err(NanocodeError::InvalidCheckpoint(
                "child workspace no longer resolves to the stored location".into(),
            ));
        }
        self.lineage_id = Arc::clone(&resume.lineage_id);
        self.prompt_cache_key = Some(Arc::clone(&resume.prompt_cache_key));
        let workspace = Some(Arc::<str>::from(resume.workspace.as_str()));
        let initial =
            InitialResume::from_resume(resume).provided_by(Arc::clone(&self.provider_session_id));
        let service = (self.service_factory)(Arc::clone(&self.config));
        spawn_agent_driver(
            self,
            session_id,
            workspace,
            service,
            Some(initial),
            crate::session::SessionStart::Restore,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn clean_child(
        &self,
        parent_session_id: &str,
        model: Model,
        thinking: Thinking,
        reasoning_mode: ReasoningMode,
        service_tier: ServiceTier,
        stateless_http: bool,
        host_context: Option<Arc<str>>,
        parent: &execution::Execution,
        child: Option<&str>,
    ) -> Result<(Self, SessionId)> {
        let session_id = match child {
            Some(child) => child.parse::<SessionId>().map_err(|error| {
                NanocodeError::InvalidRequest(format!("child session id {child}: {error}"))
            })?,
            None => SessionId::new(),
        };
        let session_id_text = session_id.to_string();
        let lineage = Lineage::child_of(&self.lineage, parent_session_id, crate::Origin::Subagent);

        let branch_policy = parent.branch_policy(&crate::SessionInfo::new(
            session_id_text.as_str(),
            crate::HarnessFamily::Codex,
            lineage.clone(),
        ))?;
        let mut config = (*self.config).clone();
        config.retarget(model);
        if let Some((_, instructions)) = config
            .model_system_prompts
            .iter()
            .find(|(configured, _)| *configured == model)
        {
            config.system_prompt = Some(Arc::clone(instructions));
        }
        config.thinking = thinking;
        config.reasoning_mode = reasoning_mode;
        config.service_tier = service_tier;
        if stateless_http {
            config.responses_transport = ResponsesTransport::Https;
            config.responses_history = ResponsesHistory::FullReplay;
            config.store_responses = false;
            config.websocket_warmup = false;
        }
        let prompt_cache_key =
            if crate::sim::mutated(crate::sim::Mutation::ChildInheritsParentSessionCacheKey) {
                self.prompt_cache_key
                    .as_ref()
                    .filter(|key| !crate::prompt_cache::is_prefix_key(key))
                    .map(Arc::clone)
            } else {
                match self.prompt_cache_key_mode {
                    PromptCacheKeyMode::Explicit => self.prompt_cache_key.as_ref().map(Arc::clone),
                    PromptCacheKeyMode::PerSession => Some(Arc::from(session_id_text.as_str())),
                    PromptCacheKeyMode::Prefix => None,
                }
            };
        let spawner = Self {
            config: Arc::new(config),
            instant_tool_steering: self.instant_tool_steering,
            tools: self.tools.clone(),
            spawn_factory: self.spawn_factory.clone(),

            child_journal: None,
            lineage_id: Arc::from(session_id_text.as_str()),
            provider_session_id: Arc::clone(&self.provider_session_id),
            prompt_cache_key,
            prompt_cache_key_mode: self.prompt_cache_key_mode,
            shared_prompt_cache: self.shared_prompt_cache.clone(),

            before_compaction: None,
            before_tool_call: None,
            deadline: self.deadline,
            images: self.images.clone(),
            context_config: self.context_config.clone(),
            context_source: self.context_config.build(),
            lineage,
            execution: self.execution.for_new_thread(
                "spawn",
                branch_policy,
                self.child_journal.is_some(),
            )?,
            restored_snapshot: None,
            host_context,
            service_factory: Arc::clone(&self.service_factory),
            initial_developer_messages: Vec::new(),
        };
        Ok((spawner, session_id))
    }

    pub(super) fn restore_child(
        &self,
        snapshot: ChildState,
        workspace: Option<Arc<str>>,
        parent_session_id: &str,
        host_context: Option<Arc<str>>,
        parent: &execution::Execution,
    ) -> Result<(Agent, AgentEvents)> {
        snapshot.validate()?;
        let session_id = snapshot.session_id.parse::<SessionId>().map_err(|error| {
            NanocodeError::InvalidCheckpoint(format!("invalid child session ID: {error}"))
        })?;

        let origin = match snapshot.lineage.origin {
            crate::Origin::Root => crate::Origin::Subagent,
            origin => origin,
        };
        let lineage = Lineage::child_of(&self.lineage, parent_session_id, origin);

        let branch_policy = parent.branch_policy(&crate::SessionInfo::new(
            snapshot.session_id.as_str(),
            crate::HarnessFamily::Codex,
            lineage.clone(),
        ))?;
        let mut spawner = self.for_new_thread("restore", branch_policy)?;
        spawner.restored_snapshot = snapshot.conversation.clone();
        spawner.lineage = lineage;
        spawner.context_source = spawner.context_config.build();
        spawner.host_context = host_context;
        spawner.lineage_id = Arc::clone(&snapshot.conversation_id);
        let mut config = (*spawner.config).clone();
        config.retarget(snapshot.model);
        config.thinking = snapshot.thinking;
        config.reasoning_mode = snapshot.reasoning_mode;
        config.service_tier = snapshot.service_tier;
        if snapshot.stateless_http {
            config.responses_transport = ResponsesTransport::Https;
            config.responses_history = ResponsesHistory::FullReplay;
            config.store_responses = false;
            config.websocket_warmup = false;
        }
        validate_model_thinking(config.model, config.thinking)?;
        validate_model_reasoning_mode(config.model, config.reasoning_mode)?;
        if let Some(maximum) = config.model.context_window_limit() {
            config.context_window_tokens = config.context_window_tokens.min(maximum);
        }
        spawner.config = Arc::new(config);
        let workspace = snapshot
            .conversation
            .as_ref()
            .map(|conversation| Arc::<str>::from(conversation.workspace()))
            .or(workspace);
        if let Some(workspace) = &workspace {
            let resolved = spawner.context_source.resolve_workspace(Some(workspace))?;
            if resolved != workspace.as_ref() {
                return Err(NanocodeError::InvalidCheckpoint(
                    "child workspace no longer resolves to the stored location".into(),
                ));
            }
        }
        let initial = snapshot
            .conversation
            .map(|conversation| -> Result<InitialResume> {
                let resume = conversation.into_resume()?;
                spawner.lineage_id = Arc::clone(&resume.lineage_id);
                spawner.prompt_cache_key = Some(Arc::clone(&resume.prompt_cache_key));
                Ok(InitialResume::from_resume(resume))
            })
            .transpose()?;
        let service = (spawner.service_factory)(Arc::clone(&spawner.config));
        spawn_agent_driver(
            spawner,
            session_id,
            workspace,
            service,
            initial,
            crate::session::SessionStart::Restore,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_clean_many(
        &self,
        workspace: Option<Arc<str>>,
        parent_session_id: &str,
        defaults: TurnDefaults,
        count: usize,
        observer: Option<&SpawnObserver>,
        host_context: Option<Arc<str>>,
        parent: &execution::Execution,
    ) -> Result<Vec<(Agent, AgentEvents)>> {
        let mut children = Vec::with_capacity(count);
        for _ in 0..count {
            let child = self.spawn_clean(
                workspace.clone(),
                parent_session_id,
                defaults.model,
                defaults.thinking,
                ReasoningMode::Standard,
                defaults.service_tier,
                false,
                host_context
                    .as_ref()
                    .or(self.host_context.as_ref())
                    .map(Arc::clone),
                parent,
                None,
            )?;
            children.push(child);
        }

        if let Some(observer) = observer {
            for (child, _) in &children {
                observer(child.session_id());
            }
        }
        Ok(children)
    }
}

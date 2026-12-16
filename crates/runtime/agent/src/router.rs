pub use nanocode_agent_config::HarnessRequest;
use std::{collections::HashMap, future::Future, sync::Arc};

use crate::{
    Agent, AgentEvents, HarnessFamily, ModelSelection, NanocodeError, Thinking,
    runtime::catalog_error,
};
use nanocode_agent_core::{
    AgentHandle, ForkRequest, SessionCheckpoint, SpawnOptions,
    backend::{AgentFactory, BackendFuture},
};

pub(crate) type AgentResult = nanocode_agent_core::Result<(Agent, AgentEvents)>;

pub mod sim {
    use std::sync::atomic::{AtomicU8, Ordering};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[repr(u8)]
    pub enum Mutation {
        None,
        CrossFamilyStaysNative,
        RoutedSessionIdDropped,
    }

    static MUTATION: AtomicU8 = AtomicU8::new(Mutation::None as u8);

    pub fn mutate(mutation: Mutation) {
        MUTATION.store(mutation as u8, Ordering::SeqCst);
    }

    #[must_use]
    pub fn mutated(mutation: Mutation) -> bool {
        MUTATION.load(Ordering::Relaxed) == mutation as u8
    }
}
pub(crate) type WorkingDirectoryResolver =
    Arc<dyn Fn(&str) -> nanocode_agent_core::Result<Option<std::path::PathBuf>> + Send + Sync>;
type Recipe = Arc<dyn Fn(HarnessRequest) -> BackendFuture<AgentResult> + Send + Sync>;

#[derive(Clone)]
pub struct Harness<D = NoFormats> {
    formats: std::marker::PhantomData<fn() -> D>,
    inner: Arc<Router>,
}

#[derive(Default)]
pub struct HarnessBuilder<D = NoFormats> {
    formats: std::marker::PhantomData<fn() -> D>,
    recipes: HashMap<HarnessFamily, Recipe>,
    defaults: HashMap<HarnessFamily, ModelSelection>,
    thinking_defaults: HashMap<HarnessFamily, Thinking>,

    #[cfg(not(nanocode_gates_only))]
    recovery_store: Option<crate::durability::SessionStore>,
    remote: Option<Arc<dyn AgentFactory>>,
    working_directory: Option<WorkingDirectoryResolver>,
}

impl<D: CheckpointFormats> HarnessBuilder<D> {
    #[cfg(feature = "full")]
    pub(crate) fn remote_children(mut self, remote: Arc<dyn AgentFactory>) -> Self {
        self.remote = Some(remote);
        self
    }

    pub(crate) fn working_directory_resolver(
        mut self,
        resolver: Option<WorkingDirectoryResolver>,
    ) -> Self {
        self.working_directory = resolver;
        self
    }

    #[cfg(not(nanocode_gates_only))]
    pub(crate) fn recovery_store(mut self, store: crate::durability::SessionStore) -> Self {
        self.recovery_store = Some(store);
        self
    }

    pub fn register<F, Fut>(mut self, family: HarnessFamily, recipe: F) -> Self
    where
        F: Fn(HarnessRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = AgentResult> + nanocode_platform::MaybeSend + 'static,
    {
        self.defaults
            .entry(family.clone())
            .or_insert_with(|| family.default_model());
        self.recipes
            .insert(family, Arc::new(move |request| Box::pin(recipe(request))));
        self
    }

    pub fn default_model(mut self, model: ModelSelection) -> Self {
        self.defaults.insert(model.family(), model);
        self
    }

    pub fn default_settings(mut self, model: ModelSelection, thinking: Thinking) -> Self {
        self.thinking_defaults.insert(model.family(), thinking);
        self.defaults.insert(model.family(), model);
        self
    }

    pub fn build(self) -> Harness<D> {
        Harness {
            formats: std::marker::PhantomData,
            inner: Arc::new(Router {
                recipes: self.recipes,
                defaults: self.defaults,
                thinking_defaults: self.thinking_defaults,

                #[cfg(not(nanocode_gates_only))]
                recovery_store: self.recovery_store,
                remote: self.remote,
                working_directory: self.working_directory,
                children: None,
            }),
        }
    }

    pub(crate) fn build_tracked(
        self,
        children: std::sync::Weak<crate::runtime::Ownership>,
    ) -> Harness<D> {
        Harness {
            formats: std::marker::PhantomData,
            inner: Arc::new(Router {
                recipes: self.recipes,
                defaults: self.defaults,
                thinking_defaults: self.thinking_defaults,

                #[cfg(not(nanocode_gates_only))]
                recovery_store: self.recovery_store,
                remote: self.remote,
                working_directory: self.working_directory,
                children: Some(children),
            }),
        }
    }
}

impl<D: CheckpointFormats> Harness<D> {
    pub(crate) fn resolve_options(
        &self,
        options: SpawnOptions,
        parent: ModelSelection,
        thinking: Thinking,
    ) -> nanocode_agent_core::Result<SpawnOptions> {
        self.inner.resolve(options, parent, thinking)
    }

    pub fn builder() -> HarnessBuilder<D> {
        HarnessBuilder::default()
    }

    pub async fn start(&self, model: ModelSelection) -> AgentResult {
        self.start_with(
            SpawnOptions::new()
                .harness(model.family())
                .harness_model(model),
        )
        .await
    }

    pub async fn start_with(&self, options: SpawnOptions) -> AgentResult {
        options.validate_harness()?;
        let family = options
            .selected_family()
            .unwrap_or_else(|| self.inner.default_family());
        let model = options
            .selected_harness_model()
            .unwrap_or_else(|| self.inner.default_model(&family));
        let thinking = self.inner.default_thinking(&model);
        let options = options.resolve(model.clone(), thinking)?;
        self.inner
            .clone()
            .construct(None, options, None, Reopen::default())
            .await
    }

    pub async fn resume(&self, checkpoint: SessionCheckpoint) -> AgentResult {
        checkpoint.validate()?;
        let model = checkpoint.model();
        let options = SpawnOptions::new()
            .harness(model.family())
            .harness_model(model)
            .thinking(checkpoint.thinking())
            .reasoning_mode(checkpoint.reasoning_mode());
        options.validate_harness()?;
        self.inner
            .clone()
            .construct(None, options, None, Reopen::checkpoint(checkpoint))
            .await
    }

    #[cfg(not(nanocode_gates_only))]
    pub async fn open(
        &self,
        store: &crate::durability::SessionStore,
        session_id: &str,
    ) -> AgentResult {
        D::register_formats(store).map_err(catalog_error)?;
        let stored = store.load(session_id).await.map_err(catalog_error)?;
        let model = stored.summary.record.model.clone();
        let thinking = stored
            .checkpoint_thinking()
            .map_err(catalog_error)?
            .unwrap_or_else(|| {
                stored
                    .summary
                    .record
                    .initial
                    .map_or_else(|| model.default_thinking(), |initial| initial.thinking)
            });
        let options = SpawnOptions::new()
            .harness(model.family())
            .harness_model(model)
            .thinking(thinking);
        options.validate_harness()?;
        let durable_state = store
            .prepare_resume(session_id)
            .await
            .map_err(catalog_error)?;
        self.inner
            .clone()
            .construct(
                None,
                options,
                None,
                Reopen {
                    checkpoint: None,
                    durable_state: Some(durable_state),
                },
            )
            .await
    }

    #[cfg(nanocode_gates_only)]
    pub async fn open(
        &self,
        store: &crate::durability::SessionStore,
        session_id: &str,
    ) -> AgentResult {
        D::register_formats(store).map_err(catalog_error)?;
        let summary = store
            .summary(session_id)
            .await
            .map_err(catalog_error)?
            .ok_or_else(|| {
                catalog_error(crate::durability::Error::SessionNotFound {
                    session_id: session_id.to_owned(),
                })
            })?;
        let model = summary.record.model.clone();
        let thinking = summary
            .record
            .initial
            .map_or_else(|| model.default_thinking(), |initial| initial.thinking);
        let options = SpawnOptions::new()
            .harness(model.family())
            .harness_model(model)
            .thinking(thinking);
        options.validate_harness()?;
        let durable_state = store.open_durable(session_id, Some(summary.record));
        self.inner
            .clone()
            .construct(
                None,
                options,
                None,
                Reopen {
                    checkpoint: None,
                    durable_state: Some(durable_state),
                },
            )
            .await
    }

    pub fn spawn_factory(&self) -> Arc<dyn AgentFactory> {
        Arc::new(RoutedFactory {
            inner: Arc::clone(&self.inner),
        })
    }
}

#[derive(Default)]
struct Reopen {
    checkpoint: Option<SessionCheckpoint>,
    durable_state: Option<crate::durability::DurableSession>,
}
impl Reopen {
    const fn checkpoint(checkpoint: SessionCheckpoint) -> Self {
        Self {
            checkpoint: Some(checkpoint),
            durable_state: None,
        }
    }
}

struct Router {
    recipes: HashMap<HarnessFamily, Recipe>,
    defaults: HashMap<HarnessFamily, ModelSelection>,
    thinking_defaults: HashMap<HarnessFamily, Thinking>,

    #[cfg(not(nanocode_gates_only))]
    recovery_store: Option<crate::durability::SessionStore>,
    remote: Option<Arc<dyn AgentFactory>>,
    working_directory: Option<WorkingDirectoryResolver>,

    children: Option<std::sync::Weak<crate::runtime::Ownership>>,
}
impl Router {
    fn default_model(&self, family: &HarnessFamily) -> ModelSelection {
        self.defaults
            .get(family)
            .cloned()
            .unwrap_or_else(|| family.default_model())
    }

    fn default_thinking(&self, model: &ModelSelection) -> Thinking {
        if self.defaults.get(&model.family()) == Some(model) {
            self.thinking_defaults
                .get(&model.family())
                .copied()
                .unwrap_or_else(|| model.default_thinking())
        } else {
            model.default_thinking()
        }
    }

    fn resolve(
        &self,
        options: SpawnOptions,
        parent: ModelSelection,
        thinking: Thinking,
    ) -> nanocode_agent_core::Result<SpawnOptions> {
        let family = options.selected_family().unwrap_or_else(|| parent.family());
        let options = if family != parent.family() && options.selected_harness_model().is_none() {
            options.harness_model(self.default_model(&family))
        } else {
            options
        };
        let options = if options.selected_thinking().is_none() {
            match options.selected_harness_model() {
                Some(model) if model != parent => options.thinking(self.default_thinking(&model)),
                _ => options,
            }
        } else {
            options
        };
        let thinking = match (thinking, parent.as_codex()) {
            (Thinking::Ultra, Some(model)) => model.multi_agent_thinking().unwrap_or(thinking),
            _ => thinking,
        };
        options.resolve(parent, thinking)
    }

    fn default_family(&self) -> HarnessFamily {
        if self.recipes.contains_key(&HarnessFamily::Codex) || self.recipes.len() != 1 {
            HarnessFamily::Codex
        } else {
            self.recipes
                .keys()
                .next()
                .expect("one registered family")
                .clone()
        }
    }

    async fn tracked<F>(
        &self,
        construct: F,
    ) -> nanocode_agent_core::Result<Vec<(Agent, AgentEvents)>>
    where
        F: Future<Output = nanocode_agent_core::Result<Vec<(Agent, AgentEvents)>>>,
    {
        if let Some(owner) = self.children.as_ref().and_then(std::sync::Weak::upgrade) {
            return owner.track_children(construct).await;
        }
        construct.await
    }

    async fn tracked_one<F>(&self, construct: F) -> AgentResult
    where
        F: Future<Output = AgentResult>,
    {
        let mut created = self
            .tracked(async { construct.await.map(|child| vec![child]) })
            .await?;
        Ok(created.remove(0))
    }

    async fn construct(
        self: Arc<Self>,
        parent: Option<AgentHandle>,
        options: SpawnOptions,
        host_context: Option<Arc<str>>,
        reopen: Reopen,
    ) -> AgentResult {
        let model = options.selected_harness_model().ok_or_else(|| {
            NanocodeError::InvalidRequest("harness construction requires a resolved model".into())
        })?;
        let thinking = options.selected_thinking().ok_or_else(|| {
            NanocodeError::InvalidRequest("harness construction requires a resolved effort".into())
        })?;
        let recipe = self
            .recipes
            .get(&model.family())
            .ok_or_else(|| {
                NanocodeError::InvalidRequest(format!(
                    "{} harness is not configured for this host",
                    model.family()
                ))
            })?
            .clone();
        let spawn_factory: Arc<dyn AgentFactory> = Arc::new(RoutedFactory { inner: self });
        recipe(HarnessRequest {
            model,
            thinking,
            options,
            parent,
            host_context,
            checkpoint: reopen.checkpoint,
            durable_state: reopen.durable_state,
            spawn_factory,
        })
        .await
    }
}

async fn parent_settings(
    parent: &AgentHandle,
) -> nanocode_agent_core::Result<(ModelSelection, Thinking)> {
    match parent.settings().await {
        Ok(settings) => Ok(settings),
        Err(NanocodeError::UnsupportedCapability { .. }) => {
            let model = parent.harness_model();
            let thinking = model.default_thinking();
            Ok((model, thinking))
        }
        Err(error) => Err(error),
    }
}

struct RoutedFactory {
    inner: Arc<Router>,
}
impl AgentFactory for RoutedFactory {
    fn working_directory(
        &self,
        session_id: &str,
    ) -> nanocode_agent_core::Result<Option<std::path::PathBuf>> {
        let directory = self
            .inner
            .working_directory
            .as_ref()
            .map(|resolve| resolve(session_id))
            .transpose()?
            .flatten();
        if let Some(directory) = &directory {
            if !directory.is_absolute() {
                return Err(NanocodeError::InvalidRequest(
                    "a placed working directory must be absolute".into(),
                ));
            }
            if directory.to_str().is_none() {
                return Err(NanocodeError::WorkspaceNotUtf8 {
                    path: directory.clone(),
                });
            }
        }
        Ok(directory)
    }

    fn ensure_available(
        &self,
        parent: AgentHandle,
    ) -> BackendFuture<nanocode_agent_core::Result<()>> {
        Box::pin(async move { parent.ensure_available().await })
    }

    fn settings(
        &self,
        parent: AgentHandle,
    ) -> BackendFuture<nanocode_agent_core::Result<(ModelSelection, Thinking)>> {
        Box::pin(async move { parent.settings().await })
    }

    fn fork(&self, parent: AgentHandle, request: ForkRequest) -> BackendFuture<AgentResult> {
        Box::pin(async move { parent.fork(request).await })
    }

    fn spawn(
        &self,
        parent: AgentHandle,
        options: SpawnOptions,
        host_context: Option<Arc<str>>,
    ) -> BackendFuture<AgentResult> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            let router = Arc::clone(&inner);
            router
                .tracked_one(async move {
                    parent.ensure_available().await?;
                    options.validate_harness()?;
                    let same_family = resolve_family(&parent, &options) == parent.harness_family();
                    let remote = inner.remote.as_ref().filter(|_| {
                        same_family || !sim::mutated(sim::Mutation::CrossFamilyStaysNative)
                    });
                    if options.selected_provider().is_none() {
                        match remote {
                            Some(remote) if same_family => {
                                return remote.spawn(parent, options, host_context).await;
                            }
                            Some(remote) => {
                                let (parent_model, parent_thinking) =
                                    parent_settings(&parent).await?;
                                let options =
                                    inner.resolve(options, parent_model, parent_thinking)?;
                                return remote.spawn(parent, options, host_context).await;
                            }
                            None if same_family => {
                                return parent
                                    .spawn_native_with_host_context(options, host_context)
                                    .await;
                            }
                            None => {}
                        }
                    }

                    let (parent_model, parent_thinking) = parent_settings(&parent).await?;
                    let options = inner.resolve(options, parent_model, parent_thinking)?;
                    inner
                        .construct(Some(parent), options, host_context, Reopen::default())
                        .await
                })
                .await
        })
    }

    fn respawn(
        &self,
        parent: AgentHandle,
        options: SpawnOptions,
        host_context: Option<Arc<str>>,
    ) -> Option<BackendFuture<AgentResult>> {
        let remote = self
            .inner
            .remote
            .clone()
            .filter(|_| options.selected_provider().is_none())?;
        let respawn = remote.respawn(parent.clone(), options.clone(), host_context)?;
        let inner = Arc::clone(&self.inner);
        Some(Box::pin(async move {
            inner
                .tracked_one(async move {
                    parent.ensure_available().await?;
                    options.validate_harness()?;
                    respawn.await
                })
                .await
        }))
    }

    fn spawn_many(
        &self,
        parent: AgentHandle,
        count: usize,
        observer: Arc<dyn Fn(&str) + Send + Sync>,
        host_context: Option<Arc<str>>,
    ) -> BackendFuture<nanocode_agent_core::Result<Vec<(Agent, AgentEvents)>>> {
        let inner = Arc::clone(&self.inner);
        let remote = inner.remote.clone();
        Box::pin(async move {
            inner
                .tracked(async move {
                    parent.ensure_available().await?;
                    debug_assert_eq!(
                        resolve_family(&parent, &SpawnOptions::new()),
                        parent.harness_family()
                    );
                    if let Some(remote) = &remote {
                        let spawned = nanocode_sync::join_in_order((0..count).map(|_| {
                            remote.spawn(parent.clone(), SpawnOptions::new(), host_context.clone())
                        }))
                        .await;
                        let mut children = Vec::with_capacity(count);
                        let mut failed = None;
                        for child in spawned {
                            match child {
                                Ok(child) => children.push(child),
                                Err(error) => failed = failed.or(Some(error)),
                            }
                        }
                        if let Some(error) = failed {
                            for (child, _) in &children {
                                let _ = child.shutdown().await;
                            }
                            return Err(error);
                        }
                        for (child, _) in &children {
                            observer(child.session_id());
                        }
                        return Ok(children);
                    }
                    parent
                        .spawn_many_native_with_host_context(
                            count,
                            move |id| observer(id),
                            host_context,
                        )
                        .await
                })
                .await
        })
    }

    fn restore(
        &self,
        parent: AgentHandle,
        checkpoint: SessionCheckpoint,
        host_context: Option<Arc<str>>,
    ) -> BackendFuture<AgentResult> {
        let inner = Arc::clone(&self.inner);
        Box::pin(async move {
            let router = Arc::clone(&inner);
            router
                .tracked_one(async move {
                    parent.ensure_available().await?;
                    checkpoint.validate()?;
                    #[cfg(feature = "full")]
                    if let Some(remote) = &inner.remote
                        && crate::RemoteChildren::is_remote(&checkpoint)
                    {
                        return remote.restore(parent, checkpoint, host_context).await;
                    }

                    #[cfg(not(nanocode_gates_only))]
                    let (checkpoint, provider) = match &inner.recovery_store {
                        Some(store) => store
                            .recovery(checkpoint)
                            .await
                            .map_err(|error| NanocodeError::InvalidCheckpoint(error.to_string()))?,
                        None => (checkpoint, None),
                    };
                    #[cfg(nanocode_gates_only)]
                    let (checkpoint, provider): (SessionCheckpoint, Option<String>) =
                        (checkpoint, None);
                    if provider.is_none() && checkpoint.family() == parent.harness_family() {
                        return parent
                            .restore_native_runtime(checkpoint, host_context)
                            .await;
                    }
                    let model = checkpoint.model();
                    let mut options = SpawnOptions::new()
                        .harness(model.family())
                        .harness_model(model)
                        .thinking(checkpoint.thinking())
                        .reasoning_mode(checkpoint.reasoning_mode());
                    options.provider = provider;
                    options.validate_harness()?;
                    inner
                        .construct(
                            Some(parent),
                            options,
                            host_context,
                            Reopen::checkpoint(checkpoint),
                        )
                        .await
                })
                .await
        })
    }
}

fn resolve_family(parent: &AgentHandle, options: &SpawnOptions) -> HarnessFamily {
    options.selected_family().unwrap_or(parent.harness_family())
}

pub trait CheckpointFormats: Clone + Default {
    fn register_formats(store: &crate::durability::SessionStore) -> crate::durability::Result<()>;
}

#[derive(Clone, Default)]
pub struct NoFormats;
impl CheckpointFormats for NoFormats {
    fn register_formats(_store: &crate::durability::SessionStore) -> crate::durability::Result<()> {
        Ok(())
    }
}

pub fn session_store<D: CheckpointFormats, S: crate::durability::StateStore + 'static>(
    store: S,
) -> crate::durability::Result<crate::durability::SessionStore> {
    let store = crate::durability::SessionStore::new(store)?;
    D::register_formats(&store)?;
    Ok(store)
}

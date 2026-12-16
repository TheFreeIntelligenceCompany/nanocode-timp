use super::*;

pub(super) fn spawn(
    this: &ClaudeNativeFactory,
    parent: AgentHandle,
    options: SpawnOptions,
    host_context: Option<Arc<str>>,
) -> BackendFuture<Result<(Agent, AgentEvents)>> {
    let state = this.owner();
    let recipe = this.recipe();
    let journal_backed = parent.child_journal().is_some();
    Box::pin(async move {
        let state = state?;
        let native_model = state.model();
        let host_context = host_context.or_else(|| state.host_context.clone());
        let lineage =
            Lineage::child_of(&state.lineage, state.session_id.as_str(), Origin::Subagent);
        let child_id = options
            .session_id
            .clone()
            .unwrap_or_else(|| nanocode_platform::uuid_v7().to_string());
        let mut recipe = match state.facts_child(recipe, &child_id, &lineage).await? {
            Ok(recipe) => recipe,
            Err(mut recipe) => {
                state.durable_child(&mut recipe, &child_id, &lineage, "spawn", journal_backed)?;
                recipe
            }
        };
        recipe.session_id = Some(child_id);
        recipe.lineage = Some(lineage);
        let (folded_model, folded_effort) = match recipe
            .folded_route
            .take()
            .filter(|_| !crate::sim::mutated(crate::sim::Mutation::FactsModelUnrestored))
        {
            Some((model, effort)) => (Some(model), Some(effort)),
            None => (None, None),
        };

        if options.selected_harness_model().is_none()
            && options
                .selected_family()
                .is_none_or(|family| family == HarnessFamily::Claude)
        {
            let mut recipe = recipe;
            recipe.claude.model = folded_model.unwrap_or(native_model);
            recipe.effort = state.effort();
            recipe.thinking_mode = state.thinking_mode.get();
            recipe.fast_mode = state.fast_mode.load(Ordering::SeqCst);
            let mut recipe = recipe.subagent_defaults();
            if let Some(thinking) = options.selected_thinking() {
                recipe = recipe.thinking(thinking)?;
            }
            if let Some(effort) = folded_effort {
                recipe.effort = effort;
            }
            state.initialize_child_workspace(&mut recipe)?;
            state.share_system_context(&mut recipe);
            return Agent::persist_created(recipe.host_context(host_context).build()).await;
        }

        let model = claude_selection(&state.model());
        let thinking = state.selected_thinking(&model);
        let options = options.resolve(model, thinking)?;
        let selected = options.selected_harness_model().expect("resolved model");
        if selected.family() != HarnessFamily::Claude {
            return Err(NanocodeError::UnsupportedCapability {
                capability: "cross_family_spawn",
            });
        }
        let mut recipe = recipe;
        recipe.claude.model = folded_model.unwrap_or_else(|| selected.as_str().into());
        if let Some(system) = recipe
            .model_systems
            .iter()
            .find(|(model, _)| *model == recipe.claude.model)
            .map(|(_, instructions)| instructions.to_string())
        {
            recipe = recipe.system(system);
        }

        recipe.fast_mode = state.fast_mode.load(Ordering::SeqCst) && selected.supports_fast_mode();
        let mut recipe = recipe.subagent_defaults();
        state.initialize_child_workspace(&mut recipe)?;
        state.share_system_context(&mut recipe);
        let mut recipe =
            recipe.thinking(options.selected_thinking().expect("resolved thinking"))?;
        if let Some(effort) = folded_effort {
            recipe.effort = effort;
        }
        let child = recipe.host_context(host_context).build();
        Agent::persist_created(child).await
    })
}

pub(super) fn fork(
    this: &ClaudeNativeFactory,
    _parent: AgentHandle,
    request: ForkRequest,
) -> BackendFuture<Result<(Agent, AgentEvents)>> {
    let state = this.owner();
    let mut recipe = this.recipe();
    Box::pin(async move {
        let state = state?;
        let requested = request.requested_session_id().map(str::to_owned);
        let (point, origin) = request.into_parts();
        if !matches!(origin, Origin::Fork | Origin::SideConversation) {
            return Err(NanocodeError::InvalidRequest(
                "a fork must be a fork or a side conversation".into(),
            ));
        }
        let mut snapshot = state.fork_point(point).await?;
        if !snapshot.has_conversation() {
            return Err(NanocodeError::ForkBeforeCompletedTurn);
        }
        #[cfg(not(nanocode_gates_only))]
        {
            if let Some(sequence) = snapshot.conversation.compacted_pages.clone() {
                let parent = state.policy.as_ref().ok_or_else(|| {
                    NanocodeError::InvalidRequest(
                        "a paged compacted history needs its parent's execution policy".into(),
                    )
                })?;
                let persisted = parent.load_sequence(sequence).await?;
                durable::prepend_compacted(&mut snapshot.conversation, persisted)?;
            }
            if let Some(parent) = &state.policy {
                durable::unpage(&mut snapshot.conversation, parent.as_ref()).await?;
            }
            durable::materialize_code_calls(state.policy.as_deref(), &mut snapshot.conversation)
                .await?;
        }

        snapshot.tasks = None;
        snapshot.conversation.pending_continuation = false;
        snapshot.conversation.previous_message_id = None;
        snapshot.conversation.container = None;
        snapshot.conversation.lifecycle_started = false;
        snapshot.conversation.fallback_latch = FallbackLatch::Main;
        if origin == Origin::SideConversation {
            snapshot.conversation.auto_compaction_suppressed = true;
        }
        recipe.claude.model = state.model();
        recipe.effort = state.effort();
        recipe.thinking_mode = state.thinking_mode.get();
        recipe.fast_mode = state.fast_mode.load(Ordering::SeqCst);
        if crate::sim::mutated(crate::sim::Mutation::ForkDropsOneHourCache) {
            recipe.cache_one_hour = false;
            recipe.cache_one_hour_explicit = true;
        } else {
            recipe.cache_one_hour = state.cache_one_hour.load(Ordering::SeqCst);
            recipe.cache_one_hour_explicit = state.cache_one_hour_explicit;
        }
        let child_id = requested.unwrap_or_else(|| nanocode_platform::uuid_v7().to_string());
        let lineage = Lineage::child_of(&state.lineage, state.session_id.as_str(), origin);
        snapshot.lineage = Some(lineage.clone());
        snapshot.conversation_id = Some(state.conversation_id.clone());

        let (mut recipe, folded) = match state.facts_fork(recipe, &child_id, &lineage).await? {
            Ok(folded) => (folded, true),
            Err(unfolded) => (unfolded, false),
        };
        if let Some(parent) = state.policy.as_ref().filter(|_| !folded) {
            let child = nanocode_agent_core::SessionInfo::new(
                child_id.clone(),
                HarnessFamily::Claude,
                lineage.clone(),
            );

            let policy = parent
                .branch(&child)?
                .ok_or(NanocodeError::ExecutionPolicyBranchUnsupported { operation: "fork" })?;
            {
                if policy.state_id() != child_id {
                    return Err(NanocodeError::InvalidRequest(
                        "durable branch state ID must equal the child session ID".into(),
                    ));
                }
                policy
                    .checkpoint(serde_json::to_value(&snapshot).map_err(provider_error)?)
                    .await?;
                recipe.policy = Some(policy);
            }
        }
        recipe.session_id = Some(child_id);
        recipe.restored = Some(Box::new(snapshot));
        recipe.lineage = Some(lineage);
        recipe.conversation_id = Some(state.conversation_id.clone());
        state.initialize_child_workspace(&mut recipe)?;
        state.share_system_context(&mut recipe);
        Agent::persist_created(recipe.build()).await
    })
}

pub(super) fn restore(
    this: &ClaudeNativeFactory,
    parent: AgentHandle,
    checkpoint: SessionCheckpoint,
    host_context: Option<Arc<str>>,
) -> BackendFuture<Result<(Agent, AgentEvents)>> {
    let available = this.owner();
    let recipe = this.recipe();
    let journal_backed = parent.child_journal().is_some();
    Box::pin(async move {
        let state = available?;
        let mut recipe = recipe.resume(checkpoint)?;
        if recipe
            .lineage
            .as_ref()
            .is_none_or(|lineage| lineage.origin == Origin::Subagent)
        {
            recipe = recipe.subagent_defaults();
        }
        if let Some(kept) = recipe
            .restored
            .as_mut()
            .and_then(|restored| restored.context.as_mut())
        {
            state.lend_instructions(kept);
        }

        if let (Some(child_id), Some(lineage)) = (recipe.session_id.clone(), recipe.lineage.clone())
        {
            state.durable_child(&mut recipe, &child_id, &lineage, "restore", journal_backed)?;
        }
        state.initialize_child_workspace(&mut recipe)?;
        state.share_system_context(&mut recipe);
        Agent::persist_created(recipe.host_context(host_context).build()).await
    })
}

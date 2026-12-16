use super::*;
use serde_json::json;

pub(super) fn call_tool<'a>(
    state: &'a State,
    id: &'a str,
    name: &'a str,
    input: (Value, Option<nanocode_sync::SharedStr>),
    handler: &'a Handler,
    events: &'a AgentEventPublisher,
    control: (&'a Cursor, &'a Cancellation, Option<ClaudeToolReply>, bool),
) -> AgentFuture<'a, Result<ContentBlock>> {
    Box::pin(async move {
        let (cursor, cancel, recovered, cell) = control;
        let index = cursor.index;
        let (input, recorded) = input;
        let call = |arguments| event::ToolCall {
            call_id: id,
            tool: name,
            arguments,
            model_call_index: index,
            parent_call_id: None,
            truncated: None,
            original_bytes: None,
        };
        // A recorded input's bytes already lie in the response record, so the event shares them
        // rather than encoding a second copy of a large call's arguments.
        let shared = recorded.as_ref().is_some_and(|recorded| {
            state.emit_shared(
                events,
                AgentEventKind::ToolCall,
                call(std::borrow::Cow::Owned(event::spliced_arguments())),
                recorded,
            )
        });
        if !shared {
            state.emit(
                events,
                AgentEventKind::ToolCall,
                call(std::borrow::Cow::Borrowed(&input)),
            );
        }
        let began = nanocode_platform::now();
        let mut started = StartedToolCall {
            state,
            events,
            id,
            name,
            began,
            open: true,
        };
        let mut invocation = state.invocation(id, events, cursor);
        invocation.recorded_input = recorded;

        let mut live = LiveNestedCalls {
            state,
            events,
            model_call_index: index,
            fallback_parent: id,
            open: Vec::new(),
            completed: HashSet::new(),
            unknown: Vec::new(),
        };
        let mut stopped = false;
        if recovered.is_none() {
            state
                .fact_intent(cursor.operation.as_deref(), id, cell)
                .await?;
        }
        let outcome = if let Some(reply) = recovered {
            Ok(reply)
        } else if matches!(name, "exec" | "wait") {
            let (sender, mut updates) = nanocode_sync::mpsc::unbounded_channel();
            let stopper = sender.clone();
            let mut invocation = invocation;
            invocation.progress = Some(ClaudeToolProgress(sender));
            let mut call = handler(input, invocation);
            let outcome = loop {
                nanocode_sync::select! {
                    Some(update) = updates.recv() => live.publish(update),
                    outcome = &mut call => break Some(outcome),
                    () = cancel.cancelled() => {
                        if cancel.stopped() {
                            return Ok(ContentBlock::tool_result_content(
                                id,
                                ToolResultContent::Text(StartedToolCall::session_stopped(nanocode_platform::elapsed(began))),
                                true,
                            ));
                        }
                        break None;
                    }
                }
            };
            while let Ok(update) = updates.try_recv() {
                live.publish(update);
            }
            match outcome {
                Some(outcome) => outcome,
                None => {
                    drop(call);
                    stopped = true;
                    let mut stopped_unknown = false;
                    let stop = state.stop_code_cells(&stopper);
                    drop(stopper);
                    let mut stop = std::pin::pin!(stop);
                    let mut partial = Vec::new();
                    let mut collect = |update: &ClaudeNestedToolUpdate| {
                        if let ClaudeNestedToolUpdate::Terminated { call_id, output } = update {
                            partial.push((call_id.clone(), output.clone()));
                        }
                    };
                    loop {
                        nanocode_sync::select! {
                            Some(update) = updates.recv() => {
                                stopped_unknown |= update.outcome_unknown();
                                collect(&update);
                                live.publish(update);
                            }
                            () = &mut stop => break,
                        }
                    }
                    while let Ok(update) = updates.try_recv() {
                        stopped_unknown |= update.outcome_unknown();
                        collect(&update);
                        live.publish(update);
                    }
                    stopped_unknown |= !live.open.is_empty();
                    let mut text = String::from(if stopped_unknown {
                        StartedToolCall::STOPPED_UNKNOWN
                    } else {
                        StartedToolCall::STOPPED
                    });
                    let own = partial
                        .iter()
                        .position(|(origin, _)| origin == id)
                        .or_else(|| (name == "wait" && !partial.is_empty()).then_some(0));
                    if let Some(index) = own {
                        text.push_str(" Output before it stopped:\n");
                        text.push_str(&partial[index].1);
                    }
                    Ok(ClaudeToolReply::success(ToolResultContent::Text(text)))
                }
            }
        } else {
            handler(input, invocation).await
        };
        let (mut content, mut is_error, metadata, structured_result) = match outcome {
            Ok(reply) => (
                reply.content,
                reply.is_error,
                reply.metadata,
                reply.structured_result,
            ),
            Err(reason) if reason == ClaudeTools::HOST_INTERRUPTED => {
                live.settle_unknown();
                return Err(durable::recovery_error(
                    "Claude tool host execution interrupted",
                ));
            }
            Err(reason) => {
                live.settle_unknown();
                (ToolResultContent::Text(reason), true, None, None)
            }
        };
        if stopped
            && let Some(ContentBlock::ToolResult {
                content: settled,
                is_error: settled_error,
                ..
            }) = state.abandoned(id).await?
        {
            content = settled;
            is_error = settled_error.unwrap_or(false);
        }
        let tool_duration_ns = u64::try_from(nanocode_platform::elapsed(began).as_nanos()).ok();
        images::prepare_tool_images_tracking(
            &mut content,
            crate::prompt::ImageResolution::of(&cursor.template.model),
            &state.images,
            Some(&state.blob_sizes),
        )
        .await?;
        let structured_result = structured_result.filter(|value| {
            !matches!((&content, value), (ToolResultContent::Text(text), Value::String(value)) if text == value)
        });
        state
            .fact_result(
                id,
                &content,
                is_error,
                metadata.as_ref(),
                Some(name),
                tool_duration_ns,
                structured_result.as_ref(),
            )
            .await?;

        started.open = false;
        let is_error = is_error || stopped;

        if matches!(name, "exec" | "wait")
            && let Some(code) = metadata
                .as_ref()
                .and_then(|value| value.get("_nanocode_code"))
            && let Some(calls) = code.get("calls").and_then(Value::as_array)
        {
            let parent = json!(code.get("origin_call_id"));
            for call in calls {
                if call
                    .get("call_id")
                    .and_then(Value::as_str)
                    .is_some_and(|call_id| live.completed.contains(call_id))
                {
                    continue;
                }
                state.publish_nested_receipt(events, index, call, &parent);
            }
        }

        if metadata
            .as_ref()
            .and_then(|value| value.get("_nanocode_code"))
            .is_some_and(|code| code.get("running").and_then(Value::as_bool) != Some(false))
        {
            live.release_running();
        }
        live.settle_unknown();
        if matches!(name, "exec" | "wait") {
            let mut calls = metadata
                .as_ref()
                .and_then(|value| value.get("_nanocode_code"))
                .and_then(|code| code.get("calls"))
                .and_then(Value::as_array)
                .map(|calls| {
                    calls
                        .iter()
                        .filter_map(nested_call_summary)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            calls.append(&mut live.unknown);
            if !calls.is_empty() {
                state.code_call_summaries.update(|summaries| {
                    summaries.insert(id.to_owned(), calls.clone());
                });
            }
        }
        let (content, original_bytes) = match name {
            "Read" => (content, None),
            "exec" | "wait" => bound_tool_result(
                content,
                state
                    .tool_result_tokens
                    .map_or(TOOL_RESULT_TOKEN_LIMIT, std::num::NonZeroU64::get),
            ),
            _ => bound_tool_result(content, DIRECT_TOOL_RESULT_TOKEN_LIMIT),
        };
        let code_truncated = metadata
            .as_ref()
            .and_then(|value| value.get("_nanocode_code"))
            .and_then(|code| code.get("truncated"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        state.emit(
            events,
            AgentEventKind::ToolResult,
            event::ToolResult::new(
                event::Call {
                    call_id: id,
                    tool: name,
                    status: if stopped {
                        "cancelled"
                    } else if is_error {
                        "failed"
                    } else {
                        "completed"
                    },
                    duration_ns: nanocode_platform::elapsed(began)
                        .as_nanos()
                        .min(u128::from(u64::MAX)) as u64,
                },
                &content,
                original_bytes,
                code_truncated,
                structured_result.as_ref(),
                metadata.as_ref(),
            ),
        );
        let content = match super::async_tools::result(
            state,
            (events, cursor),
            id,
            name,
            content,
            is_error,
            metadata.as_ref(),
        ) {
            Ok(block) => return Ok(block),
            Err(content) => content,
        };
        Ok(ContentBlock::ToolResult {
            tool_use_id: id.to_owned(),
            content,
            is_error: (is_error || name == "Bash").then_some(is_error),
            extra: std::collections::BTreeMap::new(),
        })
    })
}

#[derive(Serialize)]
struct Packed<'a> {
    messages: &'a [HistoryMessage],
    system: Option<&'a Arc<Value>>,
    tools: &'a [ClaudeToolSpec],
}

struct Utf16Counter(u64);

impl std::io::Write for Utf16Counter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += utf16_units(buf) as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) fn packed_tokens(
    system: Option<&Arc<Value>>,
    tools: &[ClaudeToolSpec],
    messages: &[HistoryMessage],
) -> u64 {
    let mut counter = Utf16Counter(0);
    serde_json::to_writer(
        &mut counter,
        &Packed {
            messages,
            system,
            tools,
        },
    )
    .expect("a packed context encodes");
    counter.0.div_ceil(4)
}

const AUTO_COMPACT_KEEP_RECENT_TOKENS: u64 = 20_000;
const AUTO_COMPACT_MIN_SUMMARIZED_MESSAGES: usize = 4;

pub(super) fn auto_compact_retain_start(messages: &[HistoryMessage]) -> Option<usize> {
    if messages.len() <= AUTO_COMPACT_MIN_SUMMARIZED_MESSAGES {
        return None;
    }
    let mut kept_tokens = 0_u64;
    let mut assistant_best = None;
    for index in (AUTO_COMPACT_MIN_SUMMARIZED_MESSAGES..messages.len()).rev() {
        let message = &messages[index];
        kept_tokens = kept_tokens.saturating_add((message.json_len() as u64).div_ceil(4));
        if kept_tokens > AUTO_COMPACT_KEEP_RECENT_TOKENS {
            return assistant_best;
        }
        if message.user_turn_start() {
            return Some(index);
        }
        if message.role() == Role::Assistant && messages[index - 1].role() != Role::Assistant {
            assistant_best = Some(index);
        }
    }
    assistant_best
}

pub(super) fn summarize_locked<'a>(
    state: &'a State,
    context: &'a mut Conversation,
    cancel: &'a Cancellation,
    mode: CompactionMode,
    cursor: &'a Cursor,
    step: &'a str,
) -> AgentFuture<'a, Result<Usage>> {
    Box::pin(async move {
        let summarized_notices = context.recovery_notices.len();
        state.load_all(&[&context.messages]).await?;
        let mut messages = context.packed_messages();
        if messages.is_empty() {
            return Err(unsupported("Claude cannot compact empty history"));
        }
        if !crate::sim::mutated(crate::sim::Mutation::CompactionUnrendered) {
            state
                .render_round(cursor.operation.as_deref().unwrap_or_default(), &messages)
                .await?;
        }
        let trigger = match mode {
            CompactionMode::Manual => "manual",
            _ => "auto",
        };
        let outcome = state
            .lifecycle(
                cursor,
                cancel,
                &format!("{step}-pre"),
                crate::ClaudeLifecycleEvent::PreCompact {
                    trigger: trigger.into(),
                    custom_instructions: String::new(),
                },
            )
            .await?;
        State::hook_context(context, &outcome);
        match outcome.decision {
            crate::ClaudeLifecycleDecision::Block(reason)
            | crate::ClaudeLifecycleDecision::Stop(reason) => {
                return Err(unsupported(&format!(
                    "PreCompact hook blocked compaction: {reason}"
                )));
            }
            crate::ClaudeLifecycleDecision::Continue => {}
        }

        let mut retained = if context.pending_continuation {
            let start = unfinished_server_turn_start(&messages)
                .or_else(|| current_server_turn_start(&messages))
                .or_else(|| {
                    messages
                        .iter()
                        .rposition(|message| message.role() == Role::Assistant)
                })
                .unwrap_or(messages.len());
            messages.vec_mut().split_off(start)
        } else if matches!(mode, CompactionMode::Automatic) {
            auto_compact_retain_start(&messages)
                .map(|start| messages[start..].to_vec())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let retained_count = retained.len();
        let tools = cursor.template.tools.clone();
        let mut template = cursor.template.clone();
        let mut inline_effort_low = false;
        if matches!(mode, CompactionMode::ContextRecovery) {
            template.effort_updates = false;
            match recovery_thinking(&template.model) {
                RecoveryThinking::Disabled => {
                    template.thinking = Some(json!({"type":"disabled"}));
                    template.output_config = None;
                }
                RecoveryThinking::AdaptiveLow => {
                    template.thinking = Some(json!({
                        "type":"adaptive",
                        "block_binding":{"prefix_mismatch_behavior":"drop_block"},
                    }));
                    template.output_config = Some(crate::OutputConfig {
                        effort: Some(crate::Effort::Low),
                        format: None,
                    });
                }
                RecoveryThinking::BetweenTools => {
                    template.thinking = Some(json!({"type":"between_tools"}));
                    template.output_config = Some(crate::OutputConfig {
                        effort: Some(crate::Effort::Low),
                        format: None,
                    });
                }
            }
        } else if matches!(mode, CompactionMode::Automatic) {
            if template.effort_updates
                && !crate::sim::mutated(crate::sim::Mutation::CompactionDropsEffortUpdates)
            {
                inline_effort_low = true;
            } else {
                template.effort_updates = false;
                if let Some(output_config) = &mut template.output_config {
                    output_config.effort = Some(crate::Effort::Low);
                } else if !matches!(
                    recovery_thinking(&template.model),
                    RecoveryThinking::Disabled
                ) {
                    template.output_config = Some(crate::OutputConfig {
                        effort: Some(crate::Effort::Low),
                        format: None,
                    });
                }
            }
        }
        let served = if matches!(mode, CompactionMode::ContextRecovery)
            || state.summary_refused.load(Ordering::SeqCst)
            || state.holds_back_formats()
            || template
                .model
                .parse::<ModelSelection>()
                .ok()
                .and_then(|model| model.as_claude())
                .is_none()
        {
            None
        } else {
            state
                .summarized_by_server(context, &messages, &tools, cancel, cursor, step, &template)
                .await?
        };
        if state.summary_refused.load(Ordering::SeqCst) {
            plain_summaries(&mut messages);
            plain_summaries(&mut retained);
            plain_summaries(&mut context.messages);
        }
        let (response, kept, continued, summary) = match served {
            Some((response, block)) => {
                let summary = match &block {
                    ContentBlock::Compaction { content, .. } => content.clone(),
                    _ => String::new(),
                };
                let mut content = vec![block];
                if !matches!(mode, CompactionMode::Manual) {
                    content.push(ContentBlock::text(COMPACT_RESUME));
                }
                if !retained.is_empty() {
                    content.push(ContentBlock::text(COMPACT_KEPT));
                }
                let mut kept = vec![HistoryMessage::from(Message {
                    role: Role::User,
                    content,
                    output_config: None,
                })];
                kept.append(&mut retained);
                (response, kept, String::new(), summary)
            }
            None => {
                if matches!(mode, CompactionMode::ContextRecovery)
                    || crate::sim::mutated(crate::sim::Mutation::CompactionRewritesCachedMedia)
                {
                    history::media_placeholders(&mut messages);
                }
                if inline_effort_low {
                    messages.push(Message::effort(crate::Effort::Low).into());
                }
                messages.push(Message::text(Role::User, COMPACTION_INSTRUCTIONS).into());
                let forced = format!("{step}-text");
                let mut response = None;
                let mut stripped_thinking = false;
                let mut stripped_binding = false;
                for (force_text, step) in [(false, step), (true, forced.as_str())] {
                    let outcome = loop {
                        let effect = cursor.effect(state, step);
                        let outcome = state
                            .response(
                                &messages,
                                Some(tools.clone()),
                                cancel,
                                None,
                                0,
                                ResponseContext {
                                    origin: cursor.host_context(state),
                                    disable_tools: true,
                                    force_text,
                                    container: context.container.as_deref(),
                                    previous_message_id: context.previous_message_id.as_deref(),
                                    template: Some(&template),
                                    wire_profile: cursor.wire_profile.as_ref(),
                                    effect: match (stripped_thinking, stripped_binding) {
                                        (true, true) => effect.map(|effect| {
                                            effect.scoped("unsigned-thinking-no-thinking-binding")
                                        }),
                                        (true, false) => {
                                            effect.map(|effect| effect.scoped("unsigned-thinking"))
                                        }
                                        (false, true) => effect
                                            .map(|effect| effect.scoped("no-thinking-binding")),
                                        (false, false) => effect,
                                    },
                                    journal: None,
                                    threaded: false,
                                    preempt: None,
                                    stamp: None,
                                },
                            )
                            .await;
                        match outcome {
                            Err(failure)
                                if !stripped_thinking && unsigned_thinking(&failure.error) =>
                            {
                                history::strip_thinking(&mut messages);
                                let mut held =
                                    history::History::from(std::mem::take(&mut retained));
                                history::strip_thinking(&mut held);
                                retained = held.into_vec();
                                history::strip_thinking(&mut context.messages);
                                stripped_thinking = true;
                            }
                            Err(failure)
                                if !stripped_binding
                                    && refused_thinking_binding(&failure.error)
                                    && strip_thinking_binding(&mut template.thinking) =>
                            {
                                stripped_binding = true;
                            }
                            outcome => break outcome.map_err(|failure| failure.error)?,
                        }
                    };
                    if let Some(upgrade) = outcome.upgrade {
                        context.recovery_notices.push(upgrade.notice);
                    }
                    let calls_tools = outcome
                        .message
                        .content
                        .iter()
                        .any(|block| matches!(block, ContentBlock::ToolUse { .. }));
                    response = Some(outcome.message);
                    if !calls_tools {
                        break;
                    }
                }
                let response =
                    response.ok_or_else(|| provider_error("compaction made no request"))?;
                if response.stop_reason != Some(StopReason::EndTurn)
                    || response.role != Role::Assistant
                {
                    return Err(provider_error("compaction summary did not end normally"));
                }
                let summary = response
                    .content
                    .iter()
                    .map(|block| match block {
                        ContentBlock::Text { text, .. } => Ok(Some(text.as_str())),
                        ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. } => {
                            Ok(None)
                        }
                        _ => Err(provider_error("compaction returned a tool block")),
                    })
                    .collect::<Result<Vec<_>>>()?
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join("");
                if summary.trim().is_empty() {
                    return Err(provider_error("compaction returned empty summary"));
                }
                state
                    .fact_compaction(
                        cursor.operation.as_deref().unwrap_or_default(),
                        retained.len(),
                        &response,
                    )
                    .await?;
                let mut continued = format!(
                    "{COMPACT_TOOLS_OPEN}{}{COMPACT_TOOLS_CLOSE}\n{}",
                    tools_used(&messages),
                    compact_summary(&summary)
                );
                if !matches!(mode, CompactionMode::Manual) {
                    continued.push('\n');
                    continued.push_str(COMPACT_RESUME);
                }
                if !retained.is_empty() {
                    continued.push_str("\n\n");
                    continued.push_str(COMPACT_KEPT);
                }
                (response, retained, continued, summary)
            }
        };

        if cursor.tool_search {
            let references = client_discovered_tools(&kept);
            state
                .discovered
                .update(|discovered| discovered.retain(|name| references.contains(name.as_str())));
        }

        state.kept.set(None);
        state.kept_changed.notify_waiters();
        let replaced = std::mem::replace(&mut context.messages, kept.into());
        if state.archives_compacted() {
            let dropped = replaced.len().saturating_sub(retained_count);
            context.compacted.extend(
                replaced
                    .into_iter()
                    .take(dropped)
                    .filter(|message| !summary_message(message)),
            );
        } else {
            context.admitted_tool_ids = context.admitted_tool_ids.listed(&context.messages);
        }
        context.previous_message_id = Some(response.id.clone());
        context.summary = continued;
        context.recovery_notices.drain(..summarized_notices);
        context.rapid_compactions = match mode {
            CompactionMode::Automatic if context.rounds_since_compaction < 3 => {
                context.rapid_compactions.saturating_add(1)
            }
            CompactionMode::Automatic | CompactionMode::ContextRecovery => 1,
            CompactionMode::Manual => 0,
        };
        context.rounds_since_compaction = 0;
        state
            .fact_compacted(
                cursor.operation.as_deref().unwrap_or_default(),
                &response,
                &context.packed_messages(),
                (
                    context.container.as_deref(),
                    context.rapid_compactions,
                    state.course(context),
                ),
            )
            .await?;

        context.active_context_tokens = packed_tokens(
            cursor.template.system.as_ref(),
            &tools,
            &context.packed_messages(),
        );
        context.auto_compaction_suppressed = true;
        let outcome = state
            .lifecycle(
                cursor,
                cancel,
                &format!("{step}-post"),
                crate::ClaudeLifecycleEvent::PostCompact {
                    trigger: trigger.into(),
                    compact_summary: summary,
                },
            )
            .await?;
        State::hook_context(context, &outcome);
        Ok(response.usage)
    })
}

pub(super) fn carry_steers<'a>(
    state: &'a State,
    turn: &'a mut TurnSteering,
    policy: &'a dyn ClaudeExecutionPolicy,
    operation: &'a str,
    carried: &'a [(String, Prompt)],
) -> AgentFuture<'a, Result<()>> {
    Box::pin(async move {
        if carried.is_empty() {
            return Ok(());
        }
        let mut frozen = Vec::with_capacity(carried.len());
        let mut steers = Vec::with_capacity(carried.len());
        for (id, prompt) in carried {
            let input_json = serde_json::to_string(prompt).map_err(provider_error)?;
            let prompt = crate::prompt::freeze(prompt.clone(), turn.images, &state.images).await?;
            let journaled = serde_json::to_string(&prompt).map_err(provider_error)?;
            steers.push((id.clone(), input_json, journaled));
            frozen.push(prompt);
        }
        let accepted = policy
            .carry_steers(operation.to_owned(), steers.clone())
            .await?;
        assert_eq!(
            accepted.len(),
            carried.len(),
            "the store answers every carried steer"
        );
        let turn_id = turn
            .events
            .turn_id()
            .unwrap_or(turn.events.request_id())
            .to_owned();
        for (((id, input_json, _), prompt), accepted) in
            steers.into_iter().zip(frozen).zip(accepted)
        {
            let Some((index, after)) = accepted else {
                continue;
            };
            turn.next_index = turn.next_index.max(index);
            turn.receipts.insert(id.clone(), (input_json, false));
            State::publish(
                &turn.events,
                AgentEventKind::InputAccepted,
                &event::InputAccepted {
                    session_id: &state.session_id,
                    turn_id: &turn_id,
                    item_id: format!("{turn_id}:steer:{id}"),
                    kind: "steer",
                    request_id: Some(&id),
                    input: &prompt.instruction,
                },
            );
            turn.pending.push_back(PendingSteer {
                prompt,
                message_id: Some(id),
                index,
                after,
                boundary: None,
                durable: true,
            });
        }
        Ok(())
    })
}

pub(super) fn accept_steer<'a>(
    state: &'a State,
    turn: &'a mut TurnSteering,
    id: Option<String>,
    prompt: Prompt,
) -> AgentFuture<'a, Result<bool>> {
    Box::pin(async move {
        if id.as_ref().is_some_and(|id| id.is_empty()) {
            return Err(NanocodeError::InvalidRequest(
                "steer identity must not be empty".into(),
            ));
        }
        let input_json = serde_json::to_string(&prompt).map_err(provider_error)?;
        if state.policy.is_none()
            && let Some(id) = &id
            && let Some((input, withdrawn)) = turn.receipts.get(id)
        {
            if input != &input_json {
                return Err(NanocodeError::InvalidRequest(format!(
                    "steering message `{id}` already has different input"
                )));
            }
            if *withdrawn {
                return Err(NanocodeError::InvalidRequest(format!(
                    "steering message `{id}` was withdrawn"
                )));
            }
            return Ok(false);
        }
        if !turn.accepting {
            return Err(NanocodeError::TurnNotSteerable);
        }
        let frozen = crate::prompt::freeze(prompt, turn.images, &state.images).await?;
        let local_index = || {
            turn.next_index
                .checked_add(1)
                .ok_or_else(|| unsupported("Claude steer counter exhausted"))
        };
        let (index, durable) = if let (Some(policy), Some(operation)) =
            (&state.policy, &turn.operation)
            && policy.supports_steering()
        {
            let journaled = serde_json::to_string(&frozen).map_err(provider_error)?;
            let Some(index) = policy
                .accept_steer(
                    operation.clone(),
                    id.clone(),
                    turn.model_call_index,
                    input_json.clone(),
                    journaled,
                )
                .await?
            else {
                return Ok(false);
            };
            (index, true)
        } else {
            if state.policy.is_some() && id.is_some() {
                return Err(NanocodeError::InvalidRequest(
                    "Claude execution policy does not support identified steering receipts".into(),
                ));
            }
            (local_index()?, false)
        };
        turn.next_index = index;
        if let Some(id) = &id {
            turn.receipts.insert(id.clone(), (input_json, false));
        }
        let turn_id = turn
            .events
            .turn_id()
            .unwrap_or(turn.events.request_id())
            .to_owned();
        let item = id
            .clone()
            .unwrap_or_else(|| nanocode_platform::uuid_v7().to_string());
        State::publish(
            &turn.events,
            AgentEventKind::InputAccepted,
            &event::InputAccepted {
                session_id: &state.session_id,
                turn_id: &turn_id,
                item_id: format!("{turn_id}:steer:{item}"),
                kind: "steer",
                request_id: id.as_deref(),
                input: &frozen.instruction,
            },
        );
        turn.pending.push_back(PendingSteer {
            prompt: frozen,
            message_id: id,
            index,
            after: turn.model_call_index,
            boundary: None,
            durable,
        });
        turn.preempt
            .send_modify(|generation| *generation = generation.wrapping_add(1));
        Ok(true)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user_msg(text: &str) -> HistoryMessage {
        Message::text(Role::User, text).into()
    }

    fn asst_msg(text: &str) -> HistoryMessage {
        Message::text(Role::Assistant, text).into()
    }

    fn tool_result_msg(id: &str, text: &str) -> HistoryMessage {
        Message::tool_results(vec![ContentBlock::tool_result_content(
            id,
            ToolResultContent::Text(text.to_owned()),
            false,
        )])
        .into()
    }

    #[test]
    fn auto_compact_retain_start_keeps_recent_user_boundary_and_min_four_prefix() {
        let short = vec![
            user_msg("u0"),
            asst_msg("a1"),
            user_msg("u2"),
            asst_msg("a3"),
        ];
        assert_eq!(auto_compact_retain_start(&short), None);

        let msgs = vec![
            user_msg("u0"),
            asst_msg("a1"),
            user_msg("u2"),
            asst_msg("a3"),
            user_msg("u4"),
            asst_msg("a5"),
            tool_result_msg("t1", "ok"),
            asst_msg("a7"),
        ];
        assert_eq!(auto_compact_retain_start(&msgs), Some(4));
    }

    #[test]
    fn auto_compact_retain_start_never_splits_on_tool_result_and_respects_budget() {
        let only_tool_results = vec![
            user_msg("u0"),
            asst_msg("a1"),
            tool_result_msg("t1", "r1"),
            asst_msg("a3"),
            tool_result_msg("t2", "r2"),
            asst_msg("a5"),
        ];
        assert_eq!(auto_compact_retain_start(&only_tool_results[..5]), None);
        assert_eq!(auto_compact_retain_start(&only_tool_results), Some(5));
        let single_turn_mid = vec![
            user_msg("u0"),
            asst_msg("a1"),
            tool_result_msg("t1", "r1"),
            asst_msg("a3"),
            tool_result_msg("t2", "r2"),
            asst_msg("a5"),
            tool_result_msg("t3", "r3"),
        ];
        assert_eq!(auto_compact_retain_start(&single_turn_mid), Some(5));

        let big = "x".repeat(25_000 * 4);
        let over_budget = vec![
            user_msg("u0"),
            asst_msg("a1"),
            user_msg("u2"),
            asst_msg("a3"),
            user_msg(&big),
            asst_msg("a5"),
            user_msg("recent"),
            asst_msg("done"),
        ];
        assert_eq!(auto_compact_retain_start(&over_budget), Some(6));
    }
}

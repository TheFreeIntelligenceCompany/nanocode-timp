use super::*;

use std::borrow::Cow;

#[derive(Deserialize)]
pub(super) struct RecordedModelResult {
    response: TurnResult,
    attempt: u32,
    connection_generation: u32,
    server_reasoning_included: bool,
    duration_ns: u64,
    #[serde(default)]
    preparation_ns: Option<u64>,
}

impl Serialize for RecordedModelResult {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct RecordedResponse<'a> {
            id: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            reported_model: Option<&'a str>,
            status: &'a str,
            end_turn: Option<bool>,
            output_items: &'a [ResponseItem],
            usage: Option<&'a Usage>,
            time_to_first_event_ns: u64,
            time_to_first_output_ns: Option<u64>,
        }

        #[derive(Serialize)]
        struct Record<'a> {
            response: RecordedResponse<'a>,
            attempt: u32,
            connection_generation: u32,
            server_reasoning_included: bool,
            duration_ns: u64,
            preparation_ns: Option<u64>,
        }

        let response = &self.response;
        Record {
            response: RecordedResponse {
                id: &response.id,
                reported_model: response.reported_model.as_deref(),
                status: &response.status,
                end_turn: response.end_turn,
                output_items: &response.output_items,
                usage: response.usage.as_ref(),
                time_to_first_event_ns: response.time_to_first_event_ns,
                time_to_first_output_ns: response.time_to_first_output_ns,
            },
            attempt: self.attempt,
            connection_generation: self.connection_generation,
            server_reasoning_included: self.server_reasoning_included,
            duration_ns: self.duration_ns,
            preparation_ns: self.preparation_ns,
        }
        .serialize(serializer)
    }
}

pub(super) struct ModelCallOutcome {
    pub(super) request: RequestHistory,
    pub(super) response: TurnResult,
    pub(super) transport_continuation_valid: bool,
    pub(super) server_reasoning_included: bool,
    pub(super) images_omitted: bool,
}

impl ModelRun {
    pub(super) async fn perform_model_call(
        &mut self,
        call_index: u32,
        workspace: &str,
        conversation: &ConversationState,
        factory: &ResponsesAttemptFactory,
        admitted: Option<crate::agent::ExecutionStep<RecordedModelResult>>,
        refusal_nudged: &mut bool,
    ) -> Result<ModelCallOutcome> {
        let step_id = model_step_id(call_index);
        let model = self.model;
        let thinking = self.thinking;
        let reasoning_mode = self.config.reasoning_mode;
        let service_tier = self.service_tier;
        let request_history = conversation.managed.generation_request();
        let sent = sent_history(&request_history, model, &self.config);
        let previous_response_id = sent.previous_response_id();
        let started_at = Instant::now();
        self.stats.model_calls += 1;
        self.prompt_cache.publish_request(thinking, service_tier);
        self.events.emit(
            AgentEventKind::ModelCallStarted,
            ModelCallStarted {
                call_index,
                model: model.as_str(),
                reasoning_mode: reasoning_mode.as_str(),
                effort: thinking.as_str(),
                previous_response_id,
                prompt_cache_key: self
                    .config
                    .chat_gateway
                    .is_none()
                    .then(|| factory.profile().prompt_cache_key()),
            },
        )?;
        let effort = conversation.reasoning.request_effort(
            model,
            thinking,
            self.config.supports_reasoning_effort_updates(model),
        );
        let build = |history: &RequestHistory| {
            factory
                .generation(call_index, history, model, effort, service_tier)
                .with_model_call_started_at(started_at)
        };
        let span = model_call_span(
            &self.provider_session_id,
            call_index,
            model.as_str(),
            reasoning_mode.as_str(),
            thinking.as_str(),
            previous_response_id.is_some(),
            build(&sent).input_item_count(),
        );
        let trace = trace_content_enabled().then(|| span.clone());
        let execution_steps = self.execution_steps.clone();
        let facts = execution_steps.as_ref().and_then(ExecutionSteps::facts);
        let history_tokens = history_tool_output_tokens(
            model,
            tool_output_tokens(model, self.config.custom_tool_output_tokens),
        );
        if let Some(facts) = facts.filter(|facts| !facts.replays()) {
            let mut template = serde_json::Map::new();
            template.insert("model".into(), Value::from(model.as_str()));
            template.insert("service_tier".into(), Value::from(service_tier.as_str()));
            super::facts::sync_facts(
                facts,
                super::facts::FactRequest {
                    template,
                    tool_output_tokens: history_tokens,
                    prefix: factory.profile().shared_prefix(),
                    sent: sent.full().clone(),
                    turn: execution_steps
                        .as_ref()
                        .map(|steps| steps.operation_id().to_owned())
                        .unwrap_or_default(),
                    render: facts
                        .keeps_only_facts()
                        .then(|| {
                            RenderTemplate::resolve(
                                &self.config,
                                model,
                                effort,
                                service_tier,
                                factory.profile(),
                            )
                            .map(|template| (template, factory.profile().logical_turn()))
                        })
                        .transpose()
                        .map_err(|error| {
                            NanocodeError::InvalidExecutionPolicy(format!(
                                "a Codex render template does not encode: {error}"
                            ))
                        })?,
                    context: facts.keeps_only_facts().then(|| {
                        (
                            workspace.to_owned(),
                            (*conversation.canonical_context).clone(),
                        )
                    }),
                    settings: self.defaults.filter(|_| facts.keeps_only_facts()),
                    continued: (facts.keeps_only_facts() && self.config.store_responses).then(
                        || {
                            sent.previous_response_id().map(|id| {
                                (
                                    id.to_owned(),
                                    sent.incremental_start()
                                        + factory.profile().shared_prefix().len(),
                                )
                            })
                        },
                    ),
                    reasoning: facts
                        .keeps_only_facts()
                        .then(|| conversation.reasoning.clone()),
                },
            )
            .await?;
        }
        let recovered = if let Some(steps) = &execution_steps {
            let admitted = match admitted {
                Some(admitted) => admitted,
                None => {
                    steps
                        .begin::<_, RecordedModelResult>(&step_id, "model_call", &())
                        .await?
                }
            };
            match admitted {
                crate::agent::ExecutionStep::Interrupted => {
                    return Err(NanocodeError::InvalidExecutionPolicy(
                        "non-tool step was admitted with an interrupted tool outcome".into(),
                    ));
                }
                crate::agent::ExecutionStep::Execute => None,
                crate::agent::ExecutionStep::Replay(mut output) => {
                    output.response.restore_derived_fields();
                    Some(output)
                }
            }
        } else {
            None
        };
        let replayed = recovered.is_some();
        let mut images_omitted = false;
        let (recorded_result, transport_continuation_valid, carried_results) = if let Some(output) =
            recovered
        {
            let continues = self.config.store_responses
                && facts.is_some_and(crate::durability::CodexFacts::keeps_only_facts);
            (output, continues, intact_tool_results(&sent))
        } else {
            let mut current = sent.clone();
            let request = build(&inline_images(&self.images, current.clone()).await?)
                .with_input_trace(trace.clone());
            let preparation_ns = elapsed_ns(started_at);
            let mut outcome = self.client.execute(request).instrument(span.clone()).await;
            let mut empty_retries = 0_u32;
            let max_empty_retries = STREAM_MAX_RETRIES.min(2);
            while let Err(error) = &outcome
                && error
                    .responses_error()
                    .is_some_and(ResponsesError::is_empty_incomplete)
                && advance_empty_incomplete_retry(
                    &mut current,
                    &mut empty_retries,
                    max_empty_retries,
                    &mut images_omitted,
                )
            {
                let request = build(&inline_images(&self.images, current.clone()).await?)
                    .with_input_trace(trace.clone());
                outcome = self.client.execute(request).instrument(span.clone()).await;
            }
            let mut cut = Vec::new();
            let mut cuts = 0;
            while cuts < STREAM_MAX_RETRIES
                && let Err(error) = &outcome
                && let Some(items) = error.responses_error().and_then(ResponsesError::cut_output)
            {
                cuts += 1;
                append_cut_output(&mut current, &mut cut, items);
                let request = build(&inline_images(&self.images, current.clone()).await?)
                    .with_input_trace(trace.clone());
                outcome = self.client.execute(request).instrument(span.clone()).await;
            }
            if self.config.headless_tuning()
                && !*refusal_nudged
                && outcome.as_ref().is_err_and(|error| {
                    error
                        .responses_error()
                        .is_some_and(ResponsesError::is_content_filter)
                })
            {
                *refusal_nudged = true;
                nanocode_trace::info!(
                    target: "nanocode",
                    model_call_index = call_index,
                    "headless model call ended with content_filter in an authorized sandbox; continuing once"
                );
                current.clear_continuation();
                current.push(ResponseItem::message(
                    crate::client::responses::MessageRole::User,
                    [crate::client::responses::ContentItem::input_text(
                        nanocode_tool_host::deadline::REFUSAL_RECOVERY_NUDGE,
                    )],
                ));
                let request = build(&inline_images(&self.images, current.clone()).await?)
                    .with_input_trace(trace.clone());
                outcome = self.client.execute(request).instrument(span.clone()).await;
            }
            images_omitted &= outcome.is_ok();
            let success = match outcome {
                Ok(success) => success,
                Err(error) => {
                    span.record("status", "failed");
                    span.record("otel.status_code", "ERROR");
                    span.record("duration_ns", elapsed_ns(started_at));
                    return self.model_call_failed(
                        call_index,
                        started_at,
                        NanocodeError::from(error),
                    );
                }
            };
            let attempt = success.attempt();
            let connection_generation = success.connection_generation();
            let server_reasoning_included = success.server_reasoning_included();
            let ResponsesOutput::Generation(mut response) = success.into_output() else {
                span.record("status", "failed");
                span.record("otel.status_code", "ERROR");
                return Err(NanocodeError::InvalidAttemptState {
                    detail: "generation returned a non-generation response",
                });
            };
            if !cut.is_empty() {
                response.output_items.splice(0..0, cut);
                response.restore_derived_fields();
            }
            let output = RecordedModelResult {
                response,
                attempt,
                connection_generation,
                server_reasoning_included,
                duration_ns: elapsed_ns(started_at),
                preparation_ns: Some(preparation_ns),
            };
            validate_provider_response_id(&output.response.id)?;
            if let Some(steps) = &execution_steps {
                steps.complete_model(&step_id, &output).await?;
            }
            let carried = intact_tool_results(&current);
            (output, true, carried)
        };
        let RecordedModelResult {
            response,
            attempt,
            connection_generation,
            server_reasoning_included,
            duration_ns,
            preparation_ns,
        } = recorded_result;
        validate_provider_response_id(&response.id)?;
        if let (Some(facts), Some(steps)) = (facts, &execution_steps) {
            super::facts::fact_model(
                facts,
                steps.operation_id(),
                &response.id,
                Some(model.as_str()),
                Some(response.status.as_str()),
                &response.output_items,
                response.usage.as_ref(),
                replayed,
                Some(duration_ns),
                Some(attempt),
                Some(response.time_to_first_event_ns),
                response.time_to_first_output_ns,
            )
            .await?;
        }
        record_model_response(&span, &response);
        span.record("status", "completed");
        span.record("otel.status_code", "OK");
        span.record("duration_ns", duration_ns);
        if let Some(usage) = &response.usage {
            record_usage(&span, usage, model, service_tier);
        }
        self.stats.model_duration_ns += duration_ns;
        if let Some(usage) = &response.usage {
            self.stats.usage.add(usage, model, service_tier);
            if response.hedge.dispatched() {
                let duplicate = Usage {
                    input_tokens: usage.input_tokens,
                    input_tokens_details: usage.input_tokens_details.clone(),
                    total_tokens: usage.input_tokens,
                    ..Usage::default()
                };
                self.stats.usage.add(&duplicate, model, service_tier);
                self.stats.hedge_input_tokens = self
                    .stats
                    .hedge_input_tokens
                    .saturating_add(usage.input_tokens);
            }
        }
        self.stats.last_response_id = transport_continuation_valid.then(|| response.id.clone());
        self.events.emit(
            AgentEventKind::ModelCallCompleted,
            ModelCallCompleted {
                call_index,
                model: model.as_str(),
                response_id: &response.id,
                attempt,
                connection_generation,
                status: &response.status,
                duration_ns,
                time_to_first_event_ns: response.time_to_first_event_ns,
                time_to_first_output_ns: response.time_to_first_output_ns,
                tool_calls: response.code_calls.len(),
                usage: response.usage.as_ref(),
                hedge: response.hedge,
                speed: service_tier.as_str(),
                timing: ModelCallTiming::new(
                    replayed,
                    preparation_ns,
                    duration_ns,
                    &response.timing,
                    &response.pipeline_stats,
                ),
                tool_results: &carried_results,
            },
        )?;
        Ok(ModelCallOutcome {
            request: request_history,
            response,
            transport_continuation_valid,
            server_reasoning_included,
            images_omitted,
        })
    }

    pub(super) fn model_call_failed<T>(
        &mut self,
        call_index: u32,
        started_at: Instant,
        error: crate::NanocodeError,
    ) -> Result<T> {
        let duration_ns = elapsed_ns(started_at);
        self.stats.model_duration_ns += duration_ns;
        let message = error.to_string();
        self.events.emit(
            AgentEventKind::ModelCallFailed,
            ModelCallFailed {
                call_index,
                model: self.model.as_str(),
                duration_ns,
                error: &message,
            },
        )?;
        Err(error)
    }
}

pub(super) fn model_step_id(call_index: u32) -> String {
    format!("model-{call_index}")
}

pub(super) fn validate_provider_response_id(response_id: &str) -> Result<()> {
    if response_id.trim().is_empty() {
        return Err(NanocodeError::MalformedResponse {
            detail: "completed turn did not have a response ID",
        });
    }
    Ok(())
}

pub(super) fn unsupported_tool_message(tools: &ToolRuntime, call: &CodeCall) -> Option<String> {
    let qualified_name = qualified_tool_name(call);
    if (call.namespace.is_none() && matches!(call.name.as_str(), "exec" | "wait"))
        || tools.contains(&qualified_name)
    {
        return None;
    }
    Some(match &call.kind {
        CodeCallKind::Custom => format!("unsupported custom tool call: {qualified_name}"),
        CodeCallKind::Function => format!("unsupported call: {qualified_name}"),
        CodeCallKind::ToolSearch => return None,
    })
}

pub(super) fn qualified_tool_name(call: &CodeCall) -> String {
    crate::client::tower::qualified_tool_name(&call.name, call.namespace.as_deref())
}

pub(super) fn trace_content_enabled() -> bool {
    nanocode_trace::enabled!(target: "nanocode", nanocode_trace::Level::INFO)
}

pub(super) fn serialize_trace_content<T: Serialize + ?Sized>(value: &T) -> Option<String> {
    trace_content_enabled()
        .then(|| serde_json::to_string(value).ok())
        .flatten()
}

pub(super) fn record_tool_span_terminal(
    span: &nanocode_trace::Span,
    status: &'static str,
    otel_status: &'static str,
    duration_ns: u64,
    output: &ToolOutputBody,
) {
    if let Some(content) = serialize_trace_content(output) {
        record_span_content(span, "tool.output", &content);
    }
    span.record("status", status);
    span.record("otel.status_code", otel_status);
    span.record("duration_ns", duration_ns);
}

pub(super) fn model_tool_span(
    session_id: &str,
    call: &CodeCall,
    call_index: u32,
) -> nanocode_trace::Span {
    let qualified_name = qualified_tool_name(call);
    info_span!(
        target: "nanocode",
        "tool.call",
        otel.kind = "internal",
        otel.status_code = nanocode_trace::field::Empty,
        session.id = session_id,
        tool.name = %qualified_name,
        tool.call_id = %call.call_id,
        tool.arguments.bytes = call.input.len(),
        model.call_index = call_index,
        status = nanocode_trace::field::Empty,
        duration_ns = nanocode_trace::field::Empty,
    )
}

pub(super) fn owned_code_context(
    call: &CodeCall,
    history: Option<Arc<SharedHistory>>,
    session_id: &str,
    turn_id: &str,
    model: Model,
    host_context: Option<&str>,
    instruction_revision: Option<u64>,
) -> Result<Option<OwnedToolContext>> {
    if call.name != "exec" {
        return Ok(None);
    }
    let history = history.ok_or(NanocodeError::MalformedResponse {
        detail: "exec call did not have an owned history snapshot",
    })?;
    Ok(Some(
        OwnedToolContext::new(
            model.as_str(),
            session_id,
            &call.call_id,
            Arc::default(),
            DEFAULT_TOOL_OUTPUT_TOKENS,
        )
        .with_history(history)
        .with_instruction_revision(instruction_revision)
        .with_host_context(host_context.map(Arc::from))
        .with_turn_id(Some(Arc::from(turn_id))),
    ))
}

pub(super) fn record_span_content(span: &nanocode_trace::Span, kind: &'static str, content: &str) {
    span.in_scope(|| {
        info!(
            target: "nanocode",
            content_kind = kind,
            content,
            "trace content"
        );
    });
}

pub(super) fn record_indexed_span_content(
    span: &nanocode_trace::Span,
    kind: &'static str,
    index: usize,
    content: &str,
) {
    span.in_scope(|| {
        info!(
            target: "nanocode",
            content_kind = kind,
            output.index = index,
            content,
            "trace content"
        );
    });
}

#[allow(clippy::too_many_arguments)]
pub(super) fn model_call_span(
    session_id: &str,
    call_index: u32,
    model: &str,
    reasoning_mode: &str,
    reasoning_effort: &str,
    previous_response: bool,
    input_item_count: usize,
) -> nanocode_trace::Span {
    info_span!(
        target: "nanocode",
        "model.call",
        otel.kind = "internal",
        otel.status_code = nanocode_trace::field::Empty,
        session.id = session_id,
        model,
        reasoning.mode = reasoning_mode,
        reasoning.effort = reasoning_effort,
        model.call_index = call_index,
        previous_response,
        model.input.item_count = input_item_count,
        model.input.bytes = nanocode_trace::field::Empty,
        model.response.id = nanocode_trace::field::Empty,
        model.response.status = nanocode_trace::field::Empty,
        model.response.end_turn = nanocode_trace::field::Empty,
        model.output.item_count = nanocode_trace::field::Empty,
        model.output.bytes = nanocode_trace::field::Empty,
        model.tool_call_count = nanocode_trace::field::Empty,
        assistant.output.bytes = nanocode_trace::field::Empty,
        status = nanocode_trace::field::Empty,
        duration_ns = nanocode_trace::field::Empty,
        input_tokens = nanocode_trace::field::Empty,
        cached_input_tokens = nanocode_trace::field::Empty,
        cache_write_input_tokens = nanocode_trace::field::Empty,
        output_tokens = nanocode_trace::field::Empty,
        reasoning_output_tokens = nanocode_trace::field::Empty,
        total_tokens = nanocode_trace::field::Empty,
        cost.usd = nanocode_trace::field::Empty,
        cost.service_tier = nanocode_trace::field::Empty,
        reasoning.summary_count = nanocode_trace::field::Empty,
        time_to_first_event_ns = nanocode_trace::field::Empty,
        time_to_first_output_ns = nanocode_trace::field::Empty,
        stream.display_delta.count = nanocode_trace::field::Empty,
        stream.display_delta.bytes = nanocode_trace::field::Empty,
        stream.inter_delta_gap.max_ns = nanocode_trace::field::Empty,
        stream.inter_delta_stall_100ms.count = nanocode_trace::field::Empty,
    )
}

pub(super) fn warmup_span(config: &ModelConfig, model: Model) -> nanocode_trace::Span {
    info_span!(
        target: "nanocode",
        "model.warmup",
        otel.kind = "internal",
        otel.status_code = nanocode_trace::field::Empty,
        model = model.as_str(),
        system_prompt.bytes = config.system_prompt().len(),
        warmup.source = nanocode_trace::field::Empty,
        status = nanocode_trace::field::Empty,
        duration_ns = nanocode_trace::field::Empty,
        input_tokens = nanocode_trace::field::Empty,
        cached_input_tokens = nanocode_trace::field::Empty,
        cache_write_input_tokens = nanocode_trace::field::Empty,
        output_tokens = nanocode_trace::field::Empty,
        reasoning_output_tokens = nanocode_trace::field::Empty,
        total_tokens = nanocode_trace::field::Empty,
        cost.usd = nanocode_trace::field::Empty,
        cost.service_tier = nanocode_trace::field::Empty,
    )
}

pub(super) fn compaction_span(
    after_model_call_index: u32,
    input_item_count: usize,
    effort: Thinking,
) -> nanocode_trace::Span {
    info_span!(
        target: "nanocode",
        "model.compaction",
        otel.kind = "internal",
        otel.status_code = nanocode_trace::field::Empty,
        after_model_call_index,
        reasoning.effort = effort.as_str(),
        model.input.item_count = input_item_count,
        model.input.bytes = nanocode_trace::field::Empty,
        model.response.id = nanocode_trace::field::Empty,
        status = nanocode_trace::field::Empty,
        duration_ns = nanocode_trace::field::Empty,
        input_tokens = nanocode_trace::field::Empty,
        cached_input_tokens = nanocode_trace::field::Empty,
        cache_write_input_tokens = nanocode_trace::field::Empty,
        output_tokens = nanocode_trace::field::Empty,
        reasoning_output_tokens = nanocode_trace::field::Empty,
        total_tokens = nanocode_trace::field::Empty,
        cost.usd = nanocode_trace::field::Empty,
        cost.service_tier = nanocode_trace::field::Empty,
    )
}

pub(super) fn record_usage(
    span: &nanocode_trace::Span,
    usage: &Usage,
    model: Model,
    service_tier: ServiceTier,
) {
    let cached_input_tokens = usage
        .input_tokens_details
        .as_ref()
        .map_or(0, |details| details.cached_tokens);
    let cache_write_input_tokens = usage
        .input_tokens_details
        .as_ref()
        .map_or(0, |details| details.cache_write_tokens);
    let reasoning_output_tokens = usage
        .output_tokens_details
        .as_ref()
        .map_or(0, |details| details.reasoning_tokens);
    span.record("input_tokens", usage.input_tokens);
    span.record("cached_input_tokens", cached_input_tokens);
    span.record("cache_write_input_tokens", cache_write_input_tokens);
    span.record("output_tokens", usage.output_tokens);
    span.record("reasoning_output_tokens", reasoning_output_tokens);
    span.record("total_tokens", usage.total_tokens);
    if let Some(estimate) = try_estimate_for_model(usage, model, service_tier) {
        let amount = estimate.amount().decimal();
        span.record("cost.usd", amount.as_str());
        span.record("cost.service_tier", estimate.service_tier().as_str());
    }
}

pub(super) fn record_turn_usage(span: &nanocode_trace::Span, usage: &TurnUsage) {
    span.record("usage.input_tokens", usage.input_tokens());
    span.record("usage.cached_input_tokens", usage.cached_input_tokens());
    span.record(
        "usage.cache_write_input_tokens",
        usage.cache_write_input_tokens(),
    );
    span.record("usage.output_tokens", usage.output_tokens());
    span.record(
        "usage.reasoning_output_tokens",
        usage.reasoning_output_tokens(),
    );
    span.record("usage.total_tokens", usage.total_tokens());
    span.record("cost.status", usage.cost_status().as_str());
    if let Some(cost) = usage.estimated_cost() {
        let amount = cost.amount().decimal();
        span.record("cost.usd", amount.as_str());
        span.record("cost.service_tier", cost.service_tier().as_str());
    }
}

pub(super) fn record_model_response(span: &nanocode_trace::Span, response: &TurnResult) {
    span.record("model.response.id", response.id.as_str());
    span.record("model.response.status", response.status.as_str());
    if let Some(end_turn) = response.end_turn {
        span.record("model.response.end_turn", end_turn);
    }
    span.record("model.output.item_count", response.output_items.len());
    span.record("model.tool_call_count", response.code_calls.len());
    let trace_content = trace_content_enabled();
    let mut output_bytes = usize::from(trace_content).saturating_mul(2);
    let mut serialized_items = 0_usize;
    let mut summary_count = 0_usize;
    for (index, item) in response.output_items.iter().enumerate() {
        let kind = if let ResponseItem::Reasoning { summary, .. } = item {
            summary_count = summary_count.saturating_add(summary.len());
            "reasoning"
        } else {
            "model.output_item"
        };
        if trace_content && let Ok(content) = serde_json::to_string(item) {
            output_bytes = output_bytes
                .saturating_add(usize::from(serialized_items != 0))
                .saturating_add(content.len());
            serialized_items = serialized_items.saturating_add(1);
            record_indexed_span_content(span, kind, index, &content);
        }
    }
    span.record("model.output.bytes", output_bytes);
    if let Some(message) = &response.final_message {
        span.record("assistant.output.bytes", message.len());
    }
    span.record("reasoning.summary_count", summary_count);
    span.record("time_to_first_event_ns", response.time_to_first_event_ns);
    if let Some(time_to_first_output_ns) = response.time_to_first_output_ns {
        span.record("time_to_first_output_ns", time_to_first_output_ns);
    }
    span.record(
        "stream.display_delta.count",
        response.pipeline_stats.display_delta_count,
    );
    span.record(
        "stream.display_delta.bytes",
        response.pipeline_stats.display_delta_bytes,
    );
    span.record(
        "stream.inter_delta_gap.max_ns",
        response.pipeline_stats.inter_delta_gap_max_ns,
    );
    span.record(
        "stream.inter_delta_stall_100ms.count",
        response.pipeline_stats.inter_delta_stall_100ms_count,
    );
}

pub(super) fn sent_history(
    history: &RequestHistory,
    model: Model,
    config: &ModelConfig,
) -> RequestHistory {
    let sent = evict_images(history, model);
    if config.omit_custom_model_reasoning && matches!(model, Model::Custom(_)) {
        omit_reasoning(&sent)
    } else {
        sent
    }
}

fn omit_reasoning(history: &RequestHistory) -> RequestHistory {
    let full = history.full();
    if !full
        .iter_from(0)
        .any(|item| matches!(item, ResponseItem::Reasoning { .. }))
    {
        return history.clone();
    }
    let kept = full
        .iter_from(0)
        .filter(|item| !matches!(item, ResponseItem::Reasoning { .. }))
        .cloned()
        .collect();
    let mut sent = history.clone();
    sent.replace_from(0, kept, false);
    sent
}

pub(super) fn model_tools(
    tools: &ToolRuntime,
    config: &ModelConfig,
    model: Model,
    session_id: &str,
) -> Vec<ToolDefinition> {
    let (mut tool_specs, _) = model_tool_contract(tools, session_id);
    append_web_search(tools, config, model, &mut tool_specs);
    tool_specs
}

pub(super) fn try_model_tools(
    tools: &ToolRuntime,
    config: &ModelConfig,
    model: Model,
    session_id: &str,
) -> Result<Vec<ToolDefinition>> {
    let (mut tool_specs, _) =
        try_model_tool_contract(tools, session_id).map_err(NanocodeError::InvalidRequest)?;
    append_web_search(tools, config, model, &mut tool_specs);
    Ok(tool_specs)
}

fn append_web_search(
    tools: &ToolRuntime,
    config: &ModelConfig,
    model: Model,
    tool_specs: &mut Vec<ToolDefinition>,
) {
    if tools.web_search_enabled()
        && !model.uses_responses_lite()
        && config.responses_gateway.is_none()
        && config.chat_gateway.is_none()
    {
        tool_specs.push(ToolDefinition::web_search(true));
    }
}

#[doc(hidden)]
pub fn prefix_key_for_sim(
    model: Model,
    tool_specs: Vec<ToolDefinition>,
    system_prompt: &str,
    lean_arguments: bool,
    headless: bool,
) -> Result<(String, Vec<ResponseItem>)> {
    let (tool_specs, system_prompt) =
        transformed_prefix(tool_specs, system_prompt, model, lean_arguments, headless);
    let cache = ModelPromptCache::new(None, Arc::from("sim-seed"), None);
    let key = cache.key(model, &tool_specs, &system_prompt)?;
    let prefix = shared_request_prefix(&key, tool_specs, &system_prompt)
        .map_err(NanocodeError::SerializePromptPrefix)?;
    Ok((key.to_string(), prefix.to_vec()))
}

fn transformed_prefix<'a>(
    tool_specs: Vec<ToolDefinition>,
    system_prompt: &'a str,
    _model: Model,
    _lean_arguments: bool,
    _headless: bool,
) -> (Vec<ToolDefinition>, Cow<'a, str>) {
    (tool_specs, Cow::Borrowed(system_prompt))
}

pub(super) fn request_profile(
    session_id: &str,
    prompt_cache_key: &str,
    tool_specs: Vec<ToolDefinition>,
    system_prompt: &str,
    model: Model,
    lean_arguments: bool,
    headless: bool,
) -> Result<RequestProfile> {
    let (tool_specs, system_prompt) =
        transformed_prefix(tool_specs, system_prompt, model, lean_arguments, headless);
    let prefix = shared_request_prefix(prompt_cache_key, tool_specs, &system_prompt)
        .map_err(NanocodeError::SerializePromptPrefix)?;
    Ok(RequestProfile::new(session_id, prompt_cache_key, prefix))
}

pub(super) fn attempt_factory(
    events: &EventSink,
    transport_stats: &Arc<TransportStats>,
    provider_session_id: &str,
    prompt_cache: &ModelPromptCache,
    model: Model,
    tools: &ToolRuntime,
    config: &ModelConfig,
) -> Result<ResponsesAttemptFactory> {
    let system_prompt = config.base_system_prompt();
    let tool_specs = try_model_tools(tools, config, model, events.request_id())?;
    let (tool_specs, system_prompt) = transformed_prefix(
        tool_specs,
        &system_prompt,
        model,
        config.lean_custom_tool_arguments,
        config.headless_tuning(),
    );
    let prompt_cache_key = prompt_cache.key(model, &tool_specs, &system_prompt)?;
    let prefix = shared_request_prefix(&prompt_cache_key, tool_specs, &system_prompt)
        .map_err(NanocodeError::SerializePromptPrefix)?;
    Ok(ResponsesAttemptFactory::new(
        RequestProfile::new(provider_session_id, &*prompt_cache_key, prefix)
            .with_thread_id(events.request_id()),
        events.clone(),
        Arc::clone(transport_stats),
    ))
}

pub(super) const fn status(success: bool) -> &'static str {
    if success { "completed" } else { "failed" }
}

pub(super) const fn otel_status(success: bool) -> &'static str {
    if success { "OK" } else { "ERROR" }
}

fn intact_tool_results(history: &RequestHistory) -> Vec<String> {
    let mut ids = Vec::new();
    let start = history.incremental_start();
    if start > 0 {
        for item in history.full().iter_from(start) {
            if let Some(id) = intact_output_call_id(item) {
                ids.push(id.to_owned());
            }
        }
        return ids;
    }
    let items = history.full().iter().collect::<Vec<_>>();
    for item in items.into_iter().rev() {
        match item {
            ResponseItem::Message { role, .. }
                if *role == nanocode_backend_codex_client::MessageRole::Assistant =>
            {
                break;
            }
            ResponseItem::FunctionCall { .. }
            | ResponseItem::CustomToolCall { .. }
            | ResponseItem::Compaction { .. } => break,
            other => {
                if let Some(id) = intact_output_call_id(other) {
                    ids.push(id.to_owned());
                }
            }
        }
    }
    ids
}

fn intact_output_call_id(item: &ResponseItem) -> Option<&str> {
    let trimmed = nanocode_backend_codex_client::session::CONTEXT_WINDOW_TRUNCATED_OUTPUT_MESSAGE;
    match item {
        ResponseItem::FunctionCallOutput {
            call_id, output, ..
        }
        | ResponseItem::CustomToolCallOutput {
            call_id, output, ..
        } => {
            if matches!(output, nanocode_backend_codex_client::FunctionOutputBody::Text(text) if text.as_ref() == trimmed)
            {
                None
            } else {
                Some(call_id.as_ref())
            }
        }
        _ => None,
    }
}

fn advance_empty_incomplete_retry(
    current: &mut RequestHistory,
    empty_retries: &mut u32,
    max_empty_retries: u32,
    images_omitted: &mut bool,
) -> bool {
    if *empty_retries == 0 && *empty_retries < max_empty_retries {
        *empty_retries += 1;
        current.clear_continuation();
        return true;
    }
    if !*images_omitted && let Some(omitted) = omit_images(current) {
        *current = omitted;
        *images_omitted = true;
        return true;
    }
    if *empty_retries < max_empty_retries {
        *empty_retries += 1;
        current.clear_continuation();
        return true;
    }
    false
}

fn append_cut_output(
    current: &mut RequestHistory,
    cut: &mut Vec<ResponseItem>,
    items: Vec<ResponseItem>,
) {
    current.clear_continuation();
    let answered = items
        .iter()
        .any(|item| !matches!(item, ResponseItem::Reasoning { .. }));
    for item in items {
        if answered {
            cut.push(item.clone());
        }
        current.push(item);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::responses::{ContentItem, MessageRole};

    fn continued_request_history(user_content: Vec<ContentItem>) -> RequestHistory {
        let mut managed =
            ManagedSessionState::new(vec![ResponseItem::message(MessageRole::User, user_content)]);
        let first = managed.generation_request();
        managed
            .complete_generation(
                first,
                Some("resp_prev".to_owned()),
                vec![ResponseItem::message(
                    MessageRole::Assistant,
                    [ContentItem::output_text("ok")],
                )],
                None,
                true,
            )
            .expect("complete first");
        managed.commit().expect("commit first");
        managed.append([ResponseItem::message(
            MessageRole::User,
            [ContentItem::input_text("follow up")],
        )]);
        managed.generation_request()
    }

    #[test]
    fn text_only_empty_incomplete_clears_continuation_and_caps_at_two_retries() {
        let mut current = continued_request_history(vec![ContentItem::input_text("hello")]);
        assert_eq!(current.previous_response_id(), Some("resp_prev"));
        assert!(current.incremental_start() > 0);

        let mut retries = 0;
        let mut images_omitted = false;
        let max_retries = STREAM_MAX_RETRIES.min(2);

        assert!(advance_empty_incomplete_retry(
            &mut current,
            &mut retries,
            max_retries,
            &mut images_omitted,
        ));
        assert_eq!(retries, 1);
        assert!(!images_omitted);
        assert_eq!(current.previous_response_id(), None);
        assert_eq!(current.incremental_start(), 0);

        assert!(advance_empty_incomplete_retry(
            &mut current,
            &mut retries,
            max_retries,
            &mut images_omitted,
        ));
        assert_eq!(retries, 2);

        assert!(!advance_empty_incomplete_retry(
            &mut current,
            &mut retries,
            max_retries,
            &mut images_omitted,
        ));
        assert_eq!(retries, 2);
    }

    #[test]
    fn image_prompt_empty_incomplete_retries_with_images_before_omitting() {
        let mut current = continued_request_history(vec![
            ContentItem::input_text("describe"),
            ContentItem::input_image("data:image/png;base64,AAAA"),
        ]);
        let mut retries = 0;
        let mut images_omitted = false;
        let max_retries = STREAM_MAX_RETRIES.min(2);

        assert!(advance_empty_incomplete_retry(
            &mut current,
            &mut retries,
            max_retries,
            &mut images_omitted,
        ));
        assert!(!images_omitted);
        assert_eq!(retries, 1);
        assert_eq!(current.previous_response_id(), None);
        assert_eq!(current.incremental_start(), 0);

        assert!(advance_empty_incomplete_retry(
            &mut current,
            &mut retries,
            max_retries,
            &mut images_omitted,
        ));
        assert!(images_omitted);
        assert_eq!(retries, 1);
    }

    #[test]
    fn append_cut_output_clears_continuation_before_pushing_items() {
        let mut current = continued_request_history(vec![ContentItem::input_text("hello")]);
        assert_eq!(current.previous_response_id(), Some("resp_prev"));
        assert!(current.incremental_start() > 0);

        let mut cut = Vec::new();
        let partial = ResponseItem::message(
            MessageRole::Assistant,
            [ContentItem::output_text("partial")],
        );
        let initial_len = current.full().len();
        append_cut_output(&mut current, &mut cut, vec![partial.clone()]);

        assert_eq!(current.previous_response_id(), None);
        assert_eq!(current.incremental_start(), 0);
        assert_eq!(current.full().len(), initial_len + 1);
        assert_eq!(
            serde_json::to_value(&cut).expect("serializes"),
            serde_json::to_value(&[partial]).expect("serializes")
        );
    }

    #[test]
    fn append_cut_output_preserves_encrypted_reasoning_without_polluting_cut() {
        let mut current = continued_request_history(vec![ContentItem::input_text("solve")]);
        let before = current.full().len();
        let mut cut = Vec::new();
        let reasoning = ResponseItem::Reasoning {
            id: Some("rs_cut".into()),
            summary: Vec::new(),
            content: None,
            encrypted_content: Some("gAAAA_blob".into()),
            status: None,
            internal_chat_message_metadata_passthrough: None,
        };
        append_cut_output(&mut current, &mut cut, vec![reasoning]);
        assert_eq!(current.previous_response_id(), None);
        assert_eq!(current.incremental_start(), 0);
        assert!(cut.is_empty());
        assert_eq!(current.full().len(), before + 1);
        assert!(matches!(
            current.full().into_iter().last(),
            Some(ResponseItem::Reasoning {
                encrypted_content: Some(blob),
                ..
            }) if blob.as_ref() == "gAAAA_blob"
        ));
    }
}

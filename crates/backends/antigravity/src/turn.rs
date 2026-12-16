use crate::driver::{Inner, Progress, State, Turn, emit, response, response_with_parts};
use crate::fold::Wrap;
use crate::profile::{Profile, SKIP_SIGNATURE, Thinking as ProfileThinking};
use crate::prompts;
use crate::request::Request;
use nanocode_agent_core::{
    BackendError, BackendFailure, CostStatus, GeminiTokens, NanocodeError, ReportedTurnUsage,
    Result, SideAnswer, TurnResult, TurnUsage, estimate_gemini_cost,
    events::{AgentEventKind, AgentEventPublisher},
    input::{Prompt, PromptMessageRole},
};
use nanocode_backend_antigravity_client::{
    ClientError, Content, FunctionCall, Part, Reply, StreamEvent,
};
use nanocode_backend_antigravity_tools::{
    REMINDER, local_timestamp, system_message, truncate, with_header,
};
use nanocode_durability::{BeginStep, EncodedPayload, OwnerWrite, StepRecovery, agent_error};
use nanocode_http::layer::origin::Origin;
use nanocode_tool_host::ToolContext;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::Ordering;

pub(crate) fn transcript_prefix(
    mut old: impl std::io::BufRead,
    body: &[u8],
) -> std::io::Result<usize> {
    if crate::sim::mutated(crate::sim::Mutation::TranscriptRewritten) {
        return Ok(0);
    }
    let mut matched = 0;
    while matched < body.len() {
        let block = old.fill_buf()?;
        let same = block
            .iter()
            .zip(&body[matched..])
            .take_while(|(a, b)| a == b)
            .count();
        matched += same;
        if same < block.len() || same == 0 {
            break;
        }
        old.consume(same);
    }
    Ok(matched)
}

fn sync_transcript(path: &std::path::Path, body: &[u8]) -> std::io::Result<()> {
    use std::io::{BufReader, Seek as _, SeekFrom, Write as _};
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    let previous = file.metadata()?.len();
    let offset = transcript_prefix(BufReader::new(&mut file), body)?;
    if offset < body.len() {
        file.seek(SeekFrom::Start(offset as u64))?;
        file.write_all(&body[offset..])?;
    }
    if previous > body.len() as u64 {
        file.set_len(body.len() as u64)?;
    }
    Ok(())
}

const MODEL_STEP: &str = "model_call";
pub(crate) const MOVED: &str = "The session moved to another server while this call ran, so its outcome is unknown. Check what it changed before you run it again.";
const RUNNING: &str =
    "This tool call is still running in the main conversation; its result is not available yet.";
pub(crate) const INTERRUPTED: &str =
    "Tool execution interrupted; outcome unknown. Check what it changed before you run it again.";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Output {
    Published,
    Withheld,
}

struct ModelStream<'a> {
    call: u64,
    model: &'a str,
    output: Output,
    events: &'a AgentEventPublisher,
    started: nanocode_platform::Instant,
    attempt_started_ns: Option<u64>,
    send_ns: Option<u64>,
    response_headers_ns: Option<u64>,
    first_event: Option<u64>,
    first_output: Option<u64>,
}

fn elapsed_ns(started: nanocode_platform::Instant) -> u64 {
    u64::try_from(nanocode_platform::elapsed(started).as_nanos()).unwrap_or(u64::MAX)
}

impl ModelStream<'_> {
    fn observe(&mut self, event: StreamEvent<'_>) {
        match event {
            StreamEvent::AttemptStarted { .. } => {
                self.attempt_started_ns = Some(elapsed_ns(self.started));
                self.send_ns = None;
                self.response_headers_ns = None;
                self.first_event = None;
                self.first_output = None;
            }
            StreamEvent::ResponseHeaders { send_ns, .. } => {
                self.send_ns = Some(send_ns);
                self.response_headers_ns = Some(elapsed_ns(self.started));
            }
            StreamEvent::Part(part) => self.part(part),
            StreamEvent::Retrying {
                attempt,
                next_attempt,
                max_attempts,
                delay,
                error,
                error_class,
            } => {
                self.first_event = None;
                self.first_output = None;
                if !crate::sim::mutated(crate::sim::Mutation::RetryEventMissing) {
                    emit(
                        self.events,
                        AgentEventKind::ModelAttemptRetrying,
                        json!({
                            "model_call_index": self.call,
                            "model": self.model,
                            "error_class": error_class,
                            "attempt": attempt,
                            "next_attempt": next_attempt,
                            "max_attempts": max_attempts,
                            "delay_ns": u64::try_from(delay.as_nanos()).unwrap_or(u64::MAX),
                            "error": error.to_string(),
                        }),
                    );
                }
            }
            _ => {}
        }
    }

    fn part(&mut self, part: &Part) {
        self.first_event
            .get_or_insert_with(|| elapsed_ns(self.started));
        let Some(text) = part.text.as_deref().filter(|text| !text.is_empty()) else {
            return;
        };
        self.first_output
            .get_or_insert_with(|| elapsed_ns(self.started));
        if self.output == Output::Withheld {
            return;
        }
        let call = self.call;
        if part.is_thought() {
            emit(
                self.events,
                AgentEventKind::ReasoningSummaryDelta,
                json!({"model_call_index": call, "text": text}),
            );
        } else {
            emit(
                self.events,
                AgentEventKind::AssistantDelta,
                json!({"model_call_index": call, "item_id": format!("call-{call}"), "text": text}),
            );
        }
    }

    fn timing(&self, duration_ns: u64, first_event_ns: u64) -> Value {
        json!({
            "replayed": false,
            "attempt_started_ns": self.attempt_started_ns,
            "send_ns": self.send_ns,
            "response_headers_ns": self.response_headers_ns,
            "first_event_ns": first_event_ns,
            "first_output_ns": self.first_output,
            "response_completed_ns": duration_ns,
            "total_ns": duration_ns,
        })
    }
}

#[derive(Debug)]
pub(crate) struct ModelFailure {
    message: String,
    retryable: bool,
    overflow: bool,
}

impl std::fmt::Display for ModelFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ModelFailure {}

impl BackendFailure for ModelFailure {
    fn retryable(&self) -> bool {
        self.retryable
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn model_error(error: &ClientError) -> NanocodeError {
    if matches!(error, ClientError::Interrupted(_)) {
        return NanocodeError::TurnStopped;
    }
    let overflow = error.is_context_overflow();
    let retryable = error.retryable();
    assert!(!(overflow && retryable));
    assert!(!matches!(error, ClientError::Interrupted(_)));
    NanocodeError::Response(BackendError(Box::new(ModelFailure {
        message: error.to_string(),
        retryable,
        overflow,
    })))
}

fn is_context_overflow(error: &NanocodeError) -> bool {
    let NanocodeError::Response(backend) = error else {
        return false;
    };
    let overflow = backend
        .0
        .as_any()
        .downcast_ref::<ModelFailure>()
        .is_some_and(|failure| failure.overflow);
    assert!(!overflow || !backend.0.retryable());
    assert!(matches!(error, NanocodeError::Response(_)));
    overflow
}

pub(crate) fn normalize(parts: Vec<Part>, skip: bool) -> Vec<Part> {
    let echo_raw_thoughts = crate::sim::mutated(crate::sim::Mutation::RawThoughtsEchoed);
    let has_signed_non_call = parts.iter().any(|part| {
        !part.is_thought() && part.function_call.is_none() && part.thought_signature.is_some()
    });
    let mut carry = None;
    let mut first_non_thought = true;
    let mut first_call = true;
    let mut out = Vec::with_capacity(parts.len());
    for mut part in parts {
        if part.is_thought() {
            let had_signature = part.thought_signature.is_some();
            if had_signature {
                carry = part.thought_signature.take();
            }
            if echo_raw_thoughts || had_signature || has_signed_non_call {
                out.push(part);
            }
            continue;
        }
        if first_non_thought {
            let carried = carry.take();
            if part.thought_signature.is_none() {
                part.thought_signature = carried;
            }
            first_non_thought = false;
        }
        if part.function_call.is_some() {
            if first_call && skip && part.thought_signature.is_none() {
                part.thought_signature = Some(SKIP_SIGNATURE.to_owned());
            }
            first_call = false;
        }
        out.push(part);
    }
    if let Some(sig) = carry {
        if let Some(last) = out.last_mut()
            && last.thought_signature.is_none()
        {
            last.thought_signature = Some(sig);
        } else {
            out.push(Part {
                thought: Some(true),
                thought_signature: Some(sig),
                ..Part::default()
            });
        }
    }
    out
}

pub(crate) fn visible(parts: &[Part]) -> String {
    parts
        .iter()
        .filter(|part| !part.is_thought())
        .filter_map(|part| part.text.as_deref())
        .collect::<Vec<_>>()
        .join("\n")
}

struct Ran {
    key: &'static str,
    body: String,
    parts: Vec<Part>,
    wrapped: Option<(String, Wrap)>,
    truncated: bool,
}

fn finish_reason_error(reason: Option<&str>, called: bool) -> Option<NanocodeError> {
    let reason = reason?;
    match reason.to_ascii_uppercase().as_str() {
        "SAFETY" | "RECITATION" | "PROHIBITED_CONTENT" | "BLOCKLIST" | "SPII" => Some(model_error(
            &ClientError::Blocked(format!("response stopped with finish_reason={reason}")),
        )),
        "MALFORMED_FUNCTION_CALL" | "UNEXPECTED_TOOL_CALL" => Some(model_error(
            &ClientError::Decode(format!("response stopped with finish_reason={reason}")),
        )),
        "MAX_TOKENS" if !called => Some(model_error(&ClientError::Decode(
            "response truncated by MAX_TOKENS without tool calls".to_owned(),
        ))),
        _ => None,
    }
}

pub(crate) enum RequestKind<'a> {
    Reply { turn_id: &'a str },
    Extra(&'a Content),
}

pub(crate) fn append(part: &mut Part, text: &str) {
    if let Some(response) = part.function_response.as_mut()
        && let Some(map) = response.response.as_object_mut()
        && let Some((_, Value::String(body))) = map.iter_mut().next()
    {
        body.push_str("\n\n");
        body.push_str(text);
    }
}

fn passive(call: &FunctionCall) -> bool {
    match call.name.as_str() {
        "schedule" => true,
        "manage_task" => call.args.get("Action").and_then(Value::as_str) != Some("list"),
        _ => false,
    }
}

pub(crate) fn effort(profile: &Profile) -> String {
    match profile.thinking {
        ProfileThinking::Level(level) => level.to_ascii_lowercase(),
        ProfileThinking::Budget(budget) => budget.to_string(),
    }
}

pub(crate) fn reported(model: &str, usage: crate::driver::Usage) -> TurnUsage {
    let has_usage = usage.input > 0 || usage.output > 0 || usage.total > 0;
    let estimated_cost = (has_usage && !crate::sim::mutated(crate::sim::Mutation::CostDropped))
        .then(|| {
            estimate_gemini_cost(
                model,
                GeminiTokens {
                    input_tokens: usage.input,
                    cached_input_tokens: usage.cached,
                    output_tokens: usage.output,
                },
            )
        })
        .flatten();
    let cost_status = match (has_usage, estimated_cost.is_some()) {
        (false, _) => CostStatus::UsageNotReported,
        (true, true) => CostStatus::EstimatedFromUsage,
        (true, false) => CostStatus::Other,
    };
    TurnUsage::from_reported(ReportedTurnUsage {
        input_tokens: usage.input,
        cached_input_tokens: usage.cached,
        cache_write_input_tokens: 0,
        output_tokens: usage.output,
        reasoning_output_tokens: usage.reasoning,
        total_tokens: usage.total,
        estimated_cost,
        cost_status,
    })
}

enum Phase {
    Calls,
    Answered,
    Request,
}

enum Replayed {
    None,
    Reply(Reply),
    Preempted,
}

pub(crate) struct ModelTiming {
    pub duration_ns: u64,
    pub time_to_first_event_ns: Option<u64>,
    pub time_to_first_output_ns: Option<u64>,
}

pub(crate) enum RequestOutcome {
    Reply(Reply, ModelTiming),
    Preempted,
}

enum ReplyOutcome {
    Answered,
    Called,
    Preempted,
}

async fn steered(preempt: Option<&mut nanocode_sync::watch::Receiver<u64>>) {
    if let Some(receiver) = preempt
        && receiver.changed().await.is_ok()
    {
        return;
    }
    std::future::pending::<()>().await;
}

impl State {
    fn phase(&self) -> Phase {
        match self.contents.last() {
            Some(content) if content.role == "model" && content.calls().next().is_some() => {
                Phase::Calls
            }
            Some(content) if content.role == "model" => Phase::Answered,
            _ => Phase::Request,
        }
    }

    pub(crate) fn open_ids(&self, turn: &str) -> Vec<String> {
        if !matches!(self.phase(), Phase::Calls) {
            return Vec::new();
        }
        let Some(last) = self.contents.last() else {
            return Vec::new();
        };
        let mut ids = crate::record::call_ids(turn, self.calls.saturating_sub(1), &last.parts);
        ids.drain(..self.progress.responses.len().min(ids.len()));
        ids
    }

    pub(crate) fn close_calls(&mut self, answer: &str) {
        if !matches!(self.phase(), Phase::Calls) {
            return;
        }
        let Some(last) = self.contents.last() else {
            return;
        };
        let calls = last.calls().cloned().collect::<Vec<_>>();
        let mut responses = std::mem::take(&mut self.progress.responses);
        for call in calls.iter().skip(responses.len()) {
            responses.push(response(call, "error", answer.to_owned()));
        }
        self.push(Content::user(responses));
    }
}

impl Inner {
    pub(crate) fn origin(&self, context: Option<Arc<str>>) -> Origin {
        if crate::sim::mutated(crate::sim::Mutation::OriginMissing) {
            return Origin::default();
        }
        Origin {
            context: self.config.host_context.clone().or(context),
            session: Some(Arc::from(self.config.session.as_str())),
        }
    }

    pub(crate) fn compaction_origin(&self, context: Option<Arc<str>>) -> Origin {
        if crate::sim::mutated(crate::sim::Mutation::CompactionOriginMissing) {
            return Origin::default();
        }
        self.origin(context)
    }

    fn rendered_contents(&self, state: &State) -> Arc<Vec<Content>> {
        let profile = self.profile.get();
        let contents = match profile.gemini {
            true => {
                crate::clearing::clear_contents(&state.contents, self.config.tool_result_clearing)
            }
            false => Arc::clone(&state.contents),
        };
        assert!(contents.len() == state.contents.len());
        assert!(profile.gemini || Arc::ptr_eq(&contents, &state.contents));
        contents
    }

    pub(crate) async fn request(
        &self,
        state: &State,
        kind: RequestKind<'_>,
        max_output_tokens: u32,
        call: u64,
        output: Output,
        events: &AgentEventPublisher,
        preempt: Option<&mut nanocode_sync::watch::Receiver<u64>>,
    ) -> Result<RequestOutcome> {
        let contents = self.rendered_contents(state);
        self.request_contents(
            contents,
            state,
            kind,
            max_output_tokens,
            call,
            output,
            events,
            preempt,
        )
        .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "shared wire call helper for reply, side question, and compaction retries"
    )]
    async fn request_contents(
        &self,
        contents: Arc<Vec<Content>>,
        state: &State,
        kind: RequestKind<'_>,
        max_output_tokens: u32,
        call: u64,
        output: Output,
        events: &AgentEventPublisher,
        preempt: Option<&mut nanocode_sync::watch::Receiver<u64>>,
    ) -> Result<RequestOutcome> {
        let config = &self.config;
        let profile = self.profile.get();
        let contents = crate::images::inline_contents(&config.images, contents).await?;
        let extra = match kind {
            RequestKind::Reply { .. } => None,
            RequestKind::Extra(content) => {
                Some(crate::images::inline_content(&config.images, content).await?)
            }
        };
        let carried_results = match kind {
            RequestKind::Reply { turn_id } => {
                intact_tool_results(&contents, turn_id, call.saturating_sub(1))
            }
            RequestKind::Extra(_) => Vec::new(),
        };
        let request = Request {
            contents: &contents,
            extra: extra.as_ref(),
            prefix: &config.prefix,
            profile: &profile,
            ids: &config.ids,
            step: state.step,
            call,
            max_output_tokens,
            execution: state.last_execution.as_deref(),
            labels: crate::request::LabelsMode::for_route(&config.client.endpoint().route),
        };
        let body = request.body();
        let facts = request.facts();
        emit(
            events,
            AgentEventKind::ModelCallStarted,
            json!({
                "call_index": call,
                "model_call_index": call,
                "model": profile.model,
                "reasoning_mode": "standard",
                "effort": effort(&profile),
            }),
        );
        let started = nanocode_platform::now();
        let mut stream = ModelStream {
            call,
            model: &profile.model,
            output,
            events,
            started,
            attempt_started_ns: None,
            send_ns: None,
            response_headers_ns: None,
            first_event: None,
            first_output: None,
        };
        let mut on_event = |event: StreamEvent<'_>| stream.observe(event);
        let reply = nanocode_sync::select! {
            () = steered(preempt) => {
                emit(
                    events,
                    AgentEventKind::ModelCallFailed,
                    json!({
                        "call_index": call,
                        "model_call_index": call,
                        "model": profile.model,
                        "duration_ns": elapsed_ns(started),
                        "error": "a steer preempted this model call",
                    }),
                );
                return Ok(RequestOutcome::Preempted);
            }
            reply = config.client.stream_contents_events(
                &profile.model,
                body,
                &facts,
                &mut on_event,
            ) => reply,
        };
        drop(on_event);
        let (reply, attempt) = match reply {
            Ok(reply) => reply,
            Err(error) => {
                emit(
                    events,
                    AgentEventKind::ModelCallFailed,
                    json!({
                        "call_index": call,
                        "model_call_index": call,
                        "model": profile.model,
                        "duration_ns": elapsed_ns(started),
                        "error": error.to_string(),
                    }),
                );
                return Err(model_error(&error));
            }
        };
        let usage = reply.usage;
        let output_tokens = usage.candidates_token_count + usage.thoughts_token_count;
        let duration_ns = elapsed_ns(started);
        let first_event_ns = stream.first_event.unwrap_or(duration_ns);
        let reported_attempt = if crate::sim::mutated(crate::sim::Mutation::RetryAttemptLost) {
            1
        } else {
            attempt
        };
        let mut completed = json!({
            "call_index": call,
            "model_call_index": call,
            "model": profile.model,
            "attempt": reported_attempt,
            "connection_generation": 0,
            "status": reply
                .finish_reason
                .as_deref()
                .unwrap_or("unknown")
                .to_ascii_lowercase(),
            "duration_ns": duration_ns,
            "time_to_first_event_ns": first_event_ns,
            "time_to_first_output_ns": stream.first_output,
            "tool_calls": reply.parts.iter().filter(|part| part.function_call.is_some()).count(),
            "usage": {
                "input_tokens": usage.prompt_token_count,
                "input_tokens_details": {
                    "cached_tokens": usage.cached_content_token_count,
                    "cache_write_tokens": 0,
                },
                "output_tokens": output_tokens,
                "output_tokens_details": {"reasoning_tokens": usage.thoughts_token_count},
                "total_tokens": usage.total_token_count.max(usage.prompt_token_count + output_tokens),
            },
        });
        if let Some(object) = completed.as_object_mut() {
            if !crate::sim::mutated(crate::sim::Mutation::TimingDropped) {
                object.insert(
                    "timing".to_owned(),
                    stream.timing(duration_ns, first_event_ns),
                );
            }
            if !carried_results.is_empty() {
                object.insert("tool_results".to_owned(), json!(carried_results));
            }
        }
        emit(events, AgentEventKind::ModelCallCompleted, completed);
        self.log_usage(call, &profile.model, usage);
        Ok(RequestOutcome::Reply(
            reply,
            ModelTiming {
                duration_ns,
                time_to_first_event_ns: stream.first_event,
                time_to_first_output_ns: stream.first_output,
            },
        ))
    }

    fn log_usage(&self, call: u64, model: &str, usage: nanocode_backend_antigravity_client::Usage) {
        use std::io::Write as _;
        let Some(logs) = &self.config.logs else {
            return;
        };
        let line = json!({
            "call_index": call,
            "model": model,
            "prompt_tokens": usage.prompt_token_count,
            "cache_read_tokens": usage.cached_content_token_count,
            "output_tokens": usage.candidates_token_count,
            "thoughts_tokens": usage.thoughts_token_count,
            "total_tokens": usage.total_token_count,
        });
        let _ = std::fs::create_dir_all(logs);
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(logs.join(crate::driver::USAGE_LOG))
        {
            let _ = writeln!(file, "{line}");
        }
    }

    async fn write_transcript(&self, state: &State) {
        let Some(logs) = &self.config.logs else {
            return;
        };
        let logs = logs.clone();
        let mut full = String::new();
        let mut compact = String::new();
        for (index, content) in state.transcript.iter().flatten().enumerate() {
            let line = content.to_json().encode();
            full.push_str(&line);
            full.push('\n');
            let mut truncated = Vec::new();
            let mut short = content.clone();
            for part in short.parts_mut() {
                if let Some(text) = part.text.as_mut()
                    && text.len() > 2_000
                {
                    let mut cut = 2_000;
                    while !text.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    text.truncate(cut);
                    truncated.push("text");
                }
                if let Some(response) = part.function_response.as_mut()
                    && let Some(map) = response.response.as_object_mut()
                {
                    for (key, value) in map.iter_mut() {
                        if let Value::String(body) = value
                            && body.len() > 2_000
                        {
                            let mut cut = 2_000;
                            while !body.is_char_boundary(cut) {
                                cut -= 1;
                            }
                            body.truncate(cut);
                            truncated.push(if key == "error" { "error" } else { "output" });
                        }
                    }
                }
            }
            let mut value: Value =
                serde_json::from_str(&short.to_json().encode()).unwrap_or(Value::Null);
            if let Some(map) = value.as_object_mut() {
                map.insert("step".into(), json!(index));
                if !truncated.is_empty() {
                    map.insert("truncated_fields".into(), json!(truncated));
                }
            }
            compact.push_str(&value.to_string());
            compact.push('\n');
        }
        let save = move || {
            std::fs::create_dir_all(&logs)?;
            let first = sync_transcript(&logs.join("transcript_full.jsonl"), full.as_bytes());
            let second = sync_transcript(&logs.join("transcript.jsonl"), compact.as_bytes());
            first.and(second)
        };
        #[cfg(not(target_family = "wasm"))]
        let result = nanocode_platform::spawn_blocking(save)
            .await
            .map_err(std::io::Error::other)
            .and_then(|r| r);
        #[cfg(target_family = "wasm")]
        let result = save();
        if let Err(error) = result {
            nanocode_trace::warn!(%error, "could not save the transcript");
        }
    }

    async fn compact_reply(
        &self,
        state: &State,
        extra: &Content,
        events: &AgentEventPublisher,
    ) -> Result<(Reply, u64)> {
        let output_tokens = self.profile.get().compaction_output_tokens;
        let output = match crate::sim::mutated(crate::sim::Mutation::CompactionStreamed) {
            true => Output::Published,
            false => Output::Withheld,
        };
        let mut contents = self.rendered_contents(state);
        let mut call = state.calls;
        let mut cleared_all = false;
        loop {
            let reply = self
                .request_contents(
                    Arc::clone(&contents),
                    state,
                    RequestKind::Extra(extra),
                    output_tokens,
                    call,
                    output,
                    events,
                    None,
                )
                .await;
            match reply {
                Ok(RequestOutcome::Reply(reply, _timing)) => {
                    assert!(call >= state.calls);
                    assert!(call < u64::MAX || state.calls == u64::MAX);
                    return Ok((reply, call.saturating_add(1)));
                }
                Ok(RequestOutcome::Preempted) => return Err(NanocodeError::TurnCancelled),
                Err(error)
                    if is_context_overflow(&error)
                        && !crate::sim::mutated(
                            crate::sim::Mutation::CompactionOverflowNotRecovered,
                        ) =>
                {
                    if !cleared_all {
                        cleared_all = true;
                        if let Some(cleared) = crate::clearing::clear_all_responses(&contents) {
                            contents = cleared;
                            call = call.saturating_add(1);
                            continue;
                        }
                    }
                    if let Some(shorter) = crate::clearing::shrink_for_compaction(&contents) {
                        contents = shorter;
                        call = call.saturating_add(1);
                        continue;
                    }
                    return Err(error);
                }
                Err(error) => return Err(error),
            }
        }
    }

    pub(crate) async fn compact(
        &self,
        state: &mut State,
        events: &AgentEventPublisher,
    ) -> Result<()> {
        emit(events, AgentEventKind::ModelCompactionStarted, json!({}));
        self.write_transcript(state).await;
        let extra = Content::user(vec![Part::text(prompts::COMPACTION)]);
        let (reply, next_calls) = match self.compact_reply(state, &extra, events).await {
            Ok(outcome) => outcome,
            Err(NanocodeError::TurnCancelled) => return Err(NanocodeError::TurnCancelled),
            Err(error) => {
                emit(
                    events,
                    AgentEventKind::ModelCompactionFailed,
                    json!({"error": error.to_string()}),
                );
                return Err(error);
            }
        };
        if let Some(error) = finish_reason_error(reply.finish_reason.as_deref(), false) {
            emit(
                events,
                AgentEventKind::ModelCompactionFailed,
                json!({"error": error.to_string()}),
            );
            return Err(error);
        }
        state.calls = next_calls;
        let has_tool_call = reply.parts.iter().any(|part| part.function_call.is_some());
        let summary = visible(&reply.parts);
        if has_tool_call || summary.trim().is_empty() {
            let error = NanocodeError::InvalidRequest(
                "Antigravity compaction returned an empty or tool-calling reply".into(),
            );
            emit(
                events,
                AgentEventKind::ModelCompactionFailed,
                json!({"error": error.to_string()}),
            );
            return Err(error);
        }
        let keep = self.profile.get().max_user_requests;
        let requests = state.requests[state.requests.len().saturating_sub(keep)..].to_vec();
        let text = prompts::context_summary(
            &local_timestamp(Self::now()),
            &requests,
            summary.trim(),
            self.config.logs.is_some(),
        );
        state.contents = Arc::new(vec![Content::user(vec![Part::text(text.clone())])]);
        if let Some(transcript) = state.transcript.as_mut() {
            transcript.push(Content::user(vec![Part::text(text)]));
        }
        state.step += 1;
        state.prompt_tokens = 0;
        state.streak = 0;
        emit(events, AgentEventKind::ModelCompactionCompleted, json!({}));
        Ok(())
    }

    fn context<'a>(
        &'a self,
        call_id: &'a str,
        turn: &'a Turn,
        instruction_revision: Option<u64>,
    ) -> ToolContext<'a> {
        let revision = instruction_revision
            .filter(|_| !crate::sim::mutated(crate::sim::Mutation::RevisionMissing));
        let host_context = (!crate::sim::mutated(crate::sim::Mutation::HostContextMissing))
            .then_some(&*turn.host_context);
        ToolContext::new(
            self.config.model.as_str(),
            &self.config.session,
            call_id,
            &[],
            usize::MAX,
        )
        .with_root_session_id(Some(self.config.lineage.root_session_id.as_str()))
        .with_turn_id(Some(&turn.id))
        .with_instruction_revision(revision)
        .with_host_context(host_context)
    }

    async fn execute(
        &self,
        name: &str,
        args: &Value,
        context: ToolContext<'_>,
        events: &AgentEventPublisher,
        model_call_index: u64,
    ) -> Ran {
        let created = Self::now();
        let nano = &self.config.nano;
        if !nano.handles(name) {
            return Ran {
                key: "error",
                body: format!("Encountered error in tool validation: tool {name:?} not found"),
                parts: Vec::new(),
                wrapped: None,
                truncated: false,
            };
        }
        let own_format = nano.is_code_mode(name) || nano.is_builtin(name);
        let (key, output, wrap) = match nano
            .call(name, args, context, events, model_call_index)
            .await
        {
            Ok(output) if own_format => {
                return Ran {
                    key: "output",
                    body: output.text,
                    parts: output.parts,
                    wrapped: None,
                    truncated: output.truncated,
                };
            }
            Err(output) if own_format => {
                return Ran {
                    key: "error",
                    body: output.text,
                    parts: output.parts,
                    wrapped: None,
                    truncated: false,
                };
            }
            Ok(output) => (
                "output",
                output,
                Wrap::new(with_header(created, Self::now(), ""), true),
            ),
            Err(output) => (
                "error",
                output,
                Wrap::new("Encountered error in tool execution: ".to_owned(), false),
            ),
        };
        let (rendered, cut_by_wrap) = wrap.render_checked(&output.text);
        Ran {
            key,
            body: rendered,
            parts: output.parts,
            wrapped: Some((output.text, wrap)),
            truncated: output.truncated || cut_by_wrap,
        }
    }

    pub(crate) fn formatted(
        &self,
        name: &str,
        key: &'static str,
        body: String,
    ) -> (&'static str, String, bool) {
        let nano = &self.config.nano;
        if nano.is_code_mode(name) || nano.is_builtin(name) {
            return (key, body, false);
        }
        match key {
            "error" => (
                "error",
                format!("Encountered error in tool execution: {body}"),
                false,
            ),
            _ => {
                let truncated = body.len() > nanocode_backend_antigravity_tools::TRUNCATE_LIMIT;
                ("output", truncate(&body, None), truncated)
            }
        }
    }

    async fn recover(&self, name: &str, context: ToolContext<'_>) -> Ran {
        let nano = &self.config.nano;
        if nano.handles(name)
            && let Some(recovered) = nano.recover(name, context).await
        {
            return match recovered {
                Ok(output) => Ran {
                    key: "output",
                    body: output.text,
                    parts: output.parts,
                    wrapped: None,
                    truncated: output.truncated,
                },
                Err(output) if nano.is_code_mode(name) || nano.is_builtin(name) => Ran {
                    key: "error",
                    body: output.text,
                    parts: output.parts,
                    wrapped: None,
                    truncated: false,
                },
                Err(output) => Ran {
                    key: "error",
                    body: format!("Encountered error in tool execution: {}", output.text),
                    parts: output.parts,
                    wrapped: None,
                    truncated: false,
                },
            };
        }
        Ran {
            key: "error",
            body: MOVED.to_owned(),
            parts: Vec::new(),
            wrapped: None,
            truncated: false,
        }
    }

    fn finish_execution(&self, state: &mut State) {
        state.executions += 1;
        state.last_execution = Some(crate::harness::new_id(&format!(
            "{}-execution-{}-{:?}",
            self.config.session,
            state.executions,
            Self::now()
        )));
    }

    fn deliver_idle(state: &mut State, notices: Vec<String>) -> bool {
        let delivered = !notices.is_empty();
        for notice in notices {
            state.step += 1;
            state.push(Content::user(vec![Part::text(notice)]));
        }
        delivered
    }

    fn notice(&self, events: &AgentEventPublisher) {
        if let Some(notice) = &self.config.notice
            && !self.noticed.swap(true, Ordering::SeqCst)
        {
            emit(
                events,
                AgentEventKind::RunError,
                json!({"error": notice, "source": "antigravity", "observational": true}),
            );
        }
    }

    async fn open(&self, state: &mut State, prompt: &Prompt, id: &str) -> Result<()> {
        if state.contents.is_empty() {
            for message in prompt.transcript() {
                let model = message.role() == PromptMessageRole::Assistant;
                state.push(match model {
                    true => Content::model(vec![Part::text(message.content().to_owned())]),
                    false => Content::user(vec![Part::text(message.content().to_owned())]),
                });
            }
        }
        let (text, attachments) =
            crate::images::store_prompt_parts(&self.config.images, &prompt.instruction).await?;
        if !state.contents.is_empty() {
            state.step += 1;
        }
        let profile = self.profile.get();
        let settings = (!state.settings_sent).then(|| profile.display.clone());
        state.settings_sent = true;
        state.requests.push(text.clone());
        let mut parts = vec![Part::text(prompts::user_request(
            &text,
            &local_timestamp(Self::now()),
            settings.as_deref(),
        ))];
        parts.extend(attachments);
        if let Some(notice) = self.pending_system_notice.update(Option::take) {
            parts.push(Part::text(system_message(&notice)));
        }
        state.push(Content::user(parts));
        state.progress = Progress {
            instruction_revision: prompt.instruction_revision(),
            ..Progress::default()
        };
        state.operation = self.config.durable.as_ref().map(|_| id.to_owned());
        Ok(())
    }

    pub(crate) async fn turn(
        &self,
        mut state: State,
        prompt: &Prompt,
        turn: &Turn,
        id: &str,
    ) -> Result<TurnResult> {
        let events = &turn.events;
        self.notice(events);
        let mut recovering = state.operation.as_deref() == Some(id);
        if !recovering {
            self.open(&mut state, prompt, id).await?;
            self.persist(&state).await?;
        } else if crate::sim::mutated(crate::sim::Mutation::RevisionForgotten) {
            state.progress.instruction_revision = None;
        }
        if !crate::sim::mutated(crate::sim::Mutation::SteerBoundaryPerProcess) {
            turn.calls.fetch_max(state.progress.calls, Ordering::SeqCst);
        }
        self.retain_steers(&mut state, turn).await?;
        loop {
            self.rounds(&mut state, turn, recovering).await?;
            recovering = false;
            turn.accepting.store(false, Ordering::SeqCst);
            std::sync::atomic::fence(Ordering::SeqCst);
            if turn.steers.get().is_empty() {
                break;
            }
            turn.accepting.store(true, Ordering::SeqCst);
        }
        self.finish_execution(&mut state);
        self.save(&state);
        self.write_transcript(&state).await;
        let model = self.profile.get().model.clone();
        Ok(TurnResult {
            request_id: Some(id.to_owned()),
            turn_id: Some(id.to_owned()),
            final_message: state.progress.message.clone(),
            usage: Some(reported(&model, state.progress.usage)),
            boundary: None,
        })
    }

    async fn run_compaction(&self, state: &mut State, turn: &Turn, advance: bool) -> Result<()> {
        self.compact(state, &turn.events).await?;
        self.fact_compacted(&turn.id, state, true).await?;
        assert!(state.prompt_tokens == 0);
        assert!(state.contents.len() == 1);
        if advance || crate::sim::mutated(crate::sim::Mutation::CompactionAdvancesOnResume) {
            self.persist(state).await?;
        } else {
            self.save(state);
        }
        Ok(())
    }

    async fn rounds(&self, state: &mut State, turn: &Turn, mut recovering: bool) -> Result<()> {
        let mut resumed = recovering;
        let subagent = self.config.lineage.origin == nanocode_agent_core::Origin::Subagent;
        let releases = self.config.host_reinvokes_root && !subagent;
        let holds = self.config.host_reinvokes_root && subagent;
        loop {
            let answered = recovering
                && matches!(state.phase(), Phase::Answered)
                && turn.steers.get().is_empty();
            match state.phase() {
                Phase::Calls => self.calls(state, turn, recovering).await?,
                Phase::Answered if answered && !holds => return Ok(()),
                Phase::Answered | Phase::Request => {}
            }
            recovering = false;
            let advance = !resumed;
            resumed = false;
            if !answered {
                if state.prompt_tokens >= self.compaction_limit() {
                    self.run_compaction(state, turn, advance).await?;
                }
                let outcome = match self.reply(state, turn, advance).await {
                    Ok(outcome) => outcome,
                    Err(error)
                        if is_context_overflow(&error)
                            && !state.contents.is_empty()
                            && !crate::sim::mutated(
                                crate::sim::Mutation::OverflowCompactionSkipped,
                            ) =>
                    {
                        self.run_compaction(state, turn, false).await?;
                        self.reply(state, turn, false).await?
                    }
                    Err(error) => return Err(error),
                };
                if crate::sim::mutated(crate::sim::Mutation::SteerBoundaryPerProcess) {
                    turn.calls.store(state.progress.calls, Ordering::SeqCst);
                }
                assert!(turn.calls.load(Ordering::SeqCst) >= state.progress.calls);
                if matches!(outcome, ReplyOutcome::Called | ReplyOutcome::Preempted)
                    || !turn.steers.get().is_empty()
                {
                    continue;
                }
            }
            let waits = |pending: &crate::nanotools::Notices| {
                !releases && (pending.busy || (holds && pending.unavailable))
            };
            let mut pending = self.config.nano.notices(false).await;
            if pending.notices.is_empty() && !waits(&pending) {
                return Ok(());
            }
            while pending.notices.is_empty() && waits(&pending) && turn.steers.get().is_empty() {
                pending = self.config.nano.notices(true).await;
            }
            self.finish_execution(state);
            if !Self::deliver_idle(state, pending.notices) {
                if turn.steers.get().is_empty() {
                    return Ok(());
                }
                continue;
            }
            if self.reminds() && state.streak >= 2 {
                state.streak = 0;
                state.step += 1;
                state.push(Content::user(vec![Part::text(system_message(REMINDER))]));
            }
            self.persist(state).await?;
        }
    }

    async fn begin_model(
        &self,
        state: &State,
        step: &str,
        index: u32,
        advance: bool,
    ) -> Result<Replayed> {
        self.save(state);
        let (Some(owner), Some(operation)) = (&self.config.durable, &state.operation) else {
            return Ok(Replayed::None);
        };
        let input = EncodedPayload::encode(&json!({"call": index})).map_err(agent_error)?;
        let admit = |writes| {
            owner.admit_step(
                operation.clone(),
                writes,
                step.to_owned(),
                MODEL_STEP.to_owned(),
                input,
                StepRecovery::Rerun,
            )
        };
        let begun = match advance {
            true => {
                self.write(state, |continuation| {
                    admit(vec![OwnerWrite::Advance { continuation }])
                })
                .await?
            }
            false => admit(Vec::new()).await,
        }
        .map_err(agent_error)?;
        let BeginStep::Replay(output) = begun else {
            return Ok(Replayed::None);
        };
        let output: Value = owner
            .load_payload(output)
            .await
            .map_err(agent_error)?
            .decode()
            .map_err(agent_error)?;
        if output.get("refused").is_some() {
            return Ok(Replayed::Preempted);
        }
        let parts = serde_json::from_value(output["parts"].clone())
            .map_err(|error| NanocodeError::InvalidCheckpoint(error.to_string()))?;
        let usage = serde_json::from_value(output["usage"].clone())
            .map_err(|error| NanocodeError::InvalidCheckpoint(error.to_string()))?;
        Ok(Replayed::Reply(Reply {
            parts,
            usage,
            ..Reply::default()
        }))
    }

    async fn finish_model(&self, state: &State, step: &str, output: &Value) -> Result<()> {
        self.save(state);
        let (Some(owner), Some(operation)) = (&self.config.durable, &state.operation) else {
            return Ok(());
        };
        let output = EncodedPayload::encode(output).map_err(agent_error)?;
        self.write(state, |continuation| {
            owner.commit_writes(
                operation.clone(),
                vec![
                    OwnerWrite::CompleteStep {
                        step_id: step.to_owned(),
                        output,
                    },
                    OwnerWrite::Advance { continuation },
                ],
            )
        })
        .await?
        .map(drop)
        .map_err(agent_error)
    }

    async fn reply(&self, state: &mut State, turn: &Turn, advance: bool) -> Result<ReplyOutcome> {
        let events = &turn.events;
        let index = state.progress.calls + 1;
        let step = format!("model-{index}");
        let started = turn.calls.load(Ordering::SeqCst);
        let (replayed, binds) = if started >= index {
            let replayed = self.begin_model(state, &step, index, advance).await?;
            let only_bound = !matches!(replayed, Replayed::None);
            let binds = self.inject_steers(state, turn, index, only_bound).await?;
            if !binds.is_empty() && !only_bound && !self.facts_only() {
                self.persist(state).await?;
            }
            (replayed, binds)
        } else {
            let binds = self.inject_steers(state, turn, index, false).await?;
            if !crate::sim::mutated(crate::sim::Mutation::SteerBoundaryPerProcess) {
                turn.calls.fetch_max(index, Ordering::SeqCst);
            }
            let replayed = self
                .begin_model(state, &step, index, advance || !binds.is_empty())
                .await?;
            (replayed, binds)
        };
        self.bind_steers(turn, &binds, index).await?;
        let call_index = state.calls;
        let recorded =
            !matches!(replayed, Replayed::None) && self.recorded(&turn.id, index).await?;
        if !recorded {
            self.sync_inherited(&turn.id, state).await?;
            self.sync_facts(&turn.id, &state.contents).await?;
            self.pin_facts().await?;
        }
        let (reply, model_timing) = match replayed {
            Replayed::Preempted => {
                state.calls += 1;
                state.progress.calls = index;
                return Ok(ReplyOutcome::Preempted);
            }
            Replayed::Reply(reply) => (reply, None),
            Replayed::None => {
                let max_output_tokens = self.profile.get().max_output_tokens;
                let mut preempt = (self.config.steer_preempts_model
                    && !crate::sim::mutated(crate::sim::Mutation::ModelSteerWaits))
                .then(|| {
                    let mut receiver = turn.preempt.subscribe();
                    if !turn.steers.get().is_empty() {
                        receiver.mark_changed();
                    }
                    receiver
                });
                match self
                    .request(
                        state,
                        RequestKind::Reply { turn_id: &turn.id },
                        max_output_tokens,
                        call_index,
                        Output::Published,
                        events,
                        preempt.as_mut(),
                    )
                    .await?
                {
                    RequestOutcome::Reply(reply, timing) => (reply, Some(timing)),
                    RequestOutcome::Preempted => {
                        state.calls += 1;
                        state.progress.calls = index;
                        let output = json!({"refused": "a steer preempted this model call"});
                        self.finish_model(state, &step, &output).await?;
                        return Ok(ReplyOutcome::Preempted);
                    }
                }
            }
        };
        state.calls += 1;
        state.progress.calls = index;
        let output_tokens = reply.usage.candidates_token_count + reply.usage.thoughts_token_count;
        let usage = &mut state.progress.usage;
        usage.input += reply.usage.prompt_token_count;
        usage.cached += reply.usage.cached_content_token_count;
        usage.output += reply.usage.candidates_token_count + reply.usage.thoughts_token_count;
        usage.reasoning += reply.usage.thoughts_token_count;
        usage.total += reply.usage.total_token_count;
        state.prompt_tokens = reply.usage.prompt_token_count;
        state.step += 1;
        let parts = normalize(reply.parts, self.profile.get().skip_signature);
        let called = parts.iter().any(|part| part.function_call.is_some());
        if let Some(error) = finish_reason_error(reply.finish_reason.as_deref(), called) {
            return Err(error);
        }
        let message = visible(&parts);
        if !message.is_empty() {
            state.progress.message = message.clone();
            emit(
                events,
                AgentEventKind::AssistantMessage,
                json!({"model_call_index": call_index, "item_id": format!("call-{call_index}"), "text": message}),
            );
        }
        if !called && self.reminds() {
            state.streak += 1;
        }
        if !recorded {
            let ids = crate::record::call_ids(&turn.id, call_index, &parts);
            let counters = crate::fold::Counters {
                step: state.step,
                calls: state.calls,
                executions: state.executions,
                streak: state.streak,
                prompt_tokens: state.prompt_tokens,
                settings_sent: state.settings_sent,
                usage: state.progress.usage,
                instruction_revision: state.progress.instruction_revision,
            };
            self.fact_model(
                &turn.id,
                index,
                &parts,
                &ids,
                (counters, output_tokens),
                model_timing.as_ref().map(|t| t.duration_ns),
                model_timing.as_ref().and_then(|t| t.time_to_first_event_ns),
                model_timing
                    .as_ref()
                    .and_then(|t| t.time_to_first_output_ns),
            )
            .await?;
        }
        let output = json!({"parts": parts, "usage": reply.usage});
        if !parts.is_empty() && (called || !message.trim().is_empty()) {
            state.push(Content::model(parts));
        }
        self.finish_model(state, &step, &output).await?;
        Ok(match called {
            true => ReplyOutcome::Called,
            false => ReplyOutcome::Answered,
        })
    }

    async fn calls(&self, state: &mut State, turn: &Turn, recovering: bool) -> Result<()> {
        let events = &turn.events;
        let id = &turn.id;
        let calls = state
            .contents
            .last()
            .map(|content| content.calls().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        let call_index = state.calls.saturating_sub(1);
        let start = state.progress.responses.len();
        let ids = state
            .contents
            .last()
            .map(|content| crate::record::call_ids(id, call_index, &content.parts))
            .unwrap_or_default();
        let mut preempt = turn.preempt.subscribe();
        preempt.mark_unchanged();
        for (index, call) in calls.iter().enumerate().skip(start) {
            state.step += 1;
            let call_id = ids[index].clone();
            let recover = recovering && (index == start || self.facts_only());
            let settled = match recover {
                true => self.settled_result(&call_id).await?,
                false => None,
            };
            let replayed = self.config.nano.is_code_mode(&call.name)
                && nanocode_gates::cells::replayed(&call.name);
            let unstarted =
                recover && settled.is_none() && self.undispatched(&call_id, replayed).await?;
            let context = self.context(&call_id, turn, state.progress.instruction_revision);
            let mut ran = match settled {
                Some(settled) if settled.raw && self.facts_only() => {
                    let (key, body, truncated) =
                        self.formatted(&call.name, settled.key, settled.body);
                    Ran {
                        key,
                        body,
                        parts: settled.parts,
                        wrapped: None,
                        truncated,
                    }
                }
                Some(settled) => Ran {
                    key: settled.key,
                    body: settled.body,
                    parts: settled.parts,
                    wrapped: None,
                    truncated: false,
                },
                None if recover && !unstarted => self.recover(&call.name, context).await,
                None => {
                    emit(
                        events,
                        AgentEventKind::ToolCall,
                        json!({"call_id": call_id, "tool": call.name, "arguments": call.args, "model_call_index": call_index}),
                    );
                    self.fact_intent(id, &call_id, &call.name).await?;
                    self.pin_facts().await?;
                    let execution =
                        self.execute(&call.name, &call.args, context, events, call_index);
                    let mut execution = std::pin::pin!(execution);
                    loop {
                        nanocode_sync::select! {
                            ran = &mut execution => break ran,
                            changed = preempt.changed() => {
                                if changed.is_err() {
                                    break execution.await;
                                }
                                if !turn.steers.get().is_empty()
                                    && !crate::sim::mutated(crate::sim::Mutation::ToolSteerWaits)
                                {
                                    self.config.nano.preempt_turn().await;
                                }
                            }
                        }
                    }
                }
            };
            crate::images::offload_parts(&self.config.images, &mut ran.parts).await?;
            self.fact_result(
                &call_id,
                (ran.key, &ran.body),
                &ran.parts,
                ran.wrapped.as_ref(),
                Some(&call.name),
                None,
            )
            .await?;
            let mut event = json!({"call_id": call_id, "tool": call.name, "result": ran.body, "status": if ran.key == "error" { "failed" } else { "completed" }});
            if ran.truncated
                && let Some(object) = event.as_object_mut()
            {
                object.insert("truncated".to_owned(), Value::Bool(true));
            }
            emit(events, AgentEventKind::ToolResult, event);
            state
                .progress
                .responses
                .push(response_with_parts(call, ran.key, ran.body, ran.parts));
            if index + 1 < calls.len()
                && !crate::sim::mutated(crate::sim::Mutation::MovedForgetsResults)
            {
                self.persist(state).await?;
            }
        }
        let mut responses = std::mem::take(&mut state.progress.responses);
        for notice in self.config.nano.notices(false).await.notices {
            state.step += 1;
            if let Some(last) = responses.last_mut() {
                append(last, &notice);
            }
        }
        self.remind(state, &calls, &mut responses);
        state.push(Content::user(responses));
        self.persist(state).await
    }

    fn reminds(&self) -> bool {
        !self.config.nano.has_code_mode()
    }

    fn remind(&self, state: &mut State, calls: &[FunctionCall], responses: &mut [Part]) {
        if !self.reminds() {
            return;
        }
        state.streak = match calls.iter().filter(|call| !passive(call)).count() {
            0 => state.streak,
            1 => state.streak + 1,
            _ => 0,
        };
        if state.streak >= 2 {
            state.streak = 0;
            state.step += 1;
            if let Some(last) = responses.last_mut() {
                append(last, &system_message(REMINDER));
            }
        }
    }

    pub(crate) async fn side_question(&self, question: String) -> Result<SideAnswer> {
        let state = self.load();
        if state.contents.is_empty() {
            return Err(NanocodeError::InvalidRequest(
                "a side question requires a completed turn".into(),
            ));
        }
        let mut parts = state
            .contents
            .last()
            .filter(|content| content.role == "model")
            .map(|content| {
                content
                    .calls()
                    .map(|call| response(call, "output", RUNNING.to_owned()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        parts.push(Part::text(
            nanocode_agent_core::backend::side_question_prompt(&question),
        ));
        let extra = Content::user(parts);
        let (runtime, _events) =
            nanocode_agent_core::backend::BackendRuntime::new(self.config.session.clone());
        let max_output_tokens = self.profile.get().max_output_tokens;
        let reply = self
            .origin(None)
            .scope(self.request(
                &state,
                RequestKind::Extra(&extra),
                max_output_tokens,
                state.calls,
                Output::Withheld,
                &runtime.events(),
                None,
            ))
            .await?;
        let RequestOutcome::Reply(reply, _timing) = reply else {
            return Err(NanocodeError::TurnCancelled);
        };
        if let Some(error) = finish_reason_error(reply.finish_reason.as_deref(), false) {
            return Err(error);
        }
        let text = visible(&reply.parts);
        if text.trim().is_empty() {
            return Err(NanocodeError::InvalidRequest(
                match reply.parts.iter().any(|part| part.function_call.is_some()) {
                    true => {
                        "the side question response called a tool instead of answering directly"
                    }
                    false => "the side question response contained no text",
                }
                .into(),
            ));
        }
        let model = self.profile.get().model.clone();
        Ok(SideAnswer::new(
            text,
            Some(reported(
                &model,
                crate::driver::Usage {
                    input: reply.usage.prompt_token_count,
                    cached: reply.usage.cached_content_token_count,
                    output: reply.usage.candidates_token_count + reply.usage.thoughts_token_count,
                    reasoning: reply.usage.thoughts_token_count,
                    total: reply.usage.total_token_count,
                },
            )),
        ))
    }
}

fn intact_tool_results(contents: &[Content], turn_id: &str, prev_call: u64) -> Vec<String> {
    let tail_start = contents
        .iter()
        .rposition(|content| content.role == "model")
        .map_or(0, |idx| idx + 1);
    let fallback = tail_start
        .checked_sub(1)
        .and_then(|idx| contents.get(idx))
        .filter(|content| content.role == "model")
        .map(|content| crate::record::call_ids(turn_id, prev_call, &content.parts))
        .unwrap_or_default();
    let mut ids = Vec::new();
    let mut pos = 0usize;
    for content in &contents[tail_start..] {
        if content.role != "user" {
            continue;
        }
        for resp in content
            .parts
            .iter()
            .filter_map(|part| part.function_response.as_ref())
        {
            let index = pos;
            pos += 1;
            if resp.response.get("error").is_some()
                || resp.response.as_str() == Some(crate::clearing::CLEARED)
                || resp.response.get("output").and_then(Value::as_str)
                    == Some(crate::clearing::CLEARED)
            {
                continue;
            }
            if let Some(id) = resp
                .id
                .as_deref()
                .or_else(|| fallback.get(index).map(String::as_str))
            {
                ids.push(id.to_owned());
            }
        }
    }
    ids
}

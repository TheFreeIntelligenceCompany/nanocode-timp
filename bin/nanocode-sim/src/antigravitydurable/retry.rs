use super::*;
use nanocode_agent_core::events::{
    AgentEvent, AgentEventData, AgentEventKind, EventPayload, ModelCallFailed, ModelCallStarted,
    ModelCallTiming, ModelEvent, ModelRetries, Retry, TransportEvent,
};
use nanocode_backend_antigravity_client::{
    BodyFacts, Client, ClientError, ContentsBody, Endpoint, RetryPolicy, StreamEvent,
};
use nanocode_http::Method;
use nanocode_http::layer::{self, Response};
use nanocode_http::types::{HeaderMap, StatusCode};
use nanocode_sync::future::{Either, select};
use std::pin::pin;

#[derive(Clone, Copy)]
struct Fault {
    status: StatusCode,
    body: &'static str,
    error: &'static str,
}

#[derive(Clone, Copy)]
struct RetryExpect {
    class: &'static str,
    cause: &'static str,
    error: &'static str,
    delay_ns: u64,
}

const SEND_MS: u64 = 50;
const RATE_LIMIT: Fault = Fault {
    status: StatusCode::TOO_MANY_REQUESTS,
    body: r#"{"error":{"message":"rate limit"}}"#,
    error: "Gemini API returned 429: rate limit",
};
const SERVER_503: Fault = Fault {
    status: StatusCode::SERVICE_UNAVAILABLE,
    body: r#"{"error":{"message":"unavailable"}}"#,
    error: "Gemini API returned 503: unavailable",
};
const SERVICE_DISABLED: Fault = Fault {
    status: StatusCode::FORBIDDEN,
    body: r#"{"error":{"message":"service disabled","details":[{"reason":"SERVICE_DISABLED"}]}}"#,
    error: "Gemini API returned 403: service disabled",
};
const RATE_LIMIT_SERVICE_DISABLED: Fault = Fault {
    status: StatusCode::TOO_MANY_REQUESTS,
    body: SERVICE_DISABLED.body,
    error: "Gemini API returned 429: service disabled",
};
const RATE_LIMIT_HINT: &str = "after nanocode's retries";
const SERVICE_DISABLED_HINT: &str = "generativelanguage.googleapis.com";
const RETRY_DELAYS_NS: [u64; 2] = [1_000_000_000, 2_000_000_000];
const RECOVER_EXPECT: [RetryExpect; 2] = [
    RetryExpect {
        class: "http_rate_limit",
        cause: "rate_limit",
        error: RATE_LIMIT.error,
        delay_ns: RETRY_DELAYS_NS[0],
    },
    RetryExpect {
        class: "http_server",
        cause: "server",
        error: SERVER_503.error,
        delay_ns: RETRY_DELAYS_NS[1],
    },
];
const RECOVER_SETTLED: Retry<'static> = Retry::Settled {
    model: MODEL,
    cause: "server",
    retries: 2,
    recovered: true,
};

struct RetrySender {
    faults: Vec<Fault>,
    clock: Arc<Clock>,
    sends: Atom<Vec<u64>>,
}

impl RetrySender {
    fn new(faults: impl Into<Vec<Fault>>, clock: &Arc<Clock>) -> Arc<Self> {
        Arc::new(Self {
            faults: faults.into(),
            clock: Arc::clone(clock),
            sends: Atom::new(Vec::new()),
        })
    }

    fn count(&self) -> usize {
        self.sends.read(Vec::len)
    }
}

impl layer::Sender for RetrySender {
    fn send(
        &self,
        _request: layer::Request,
    ) -> layer::BoxFuture<'_, Result<Response, layer::Error>> {
        Box::pin(async move {
            let index = self.sends.update(|sends| {
                let index = sends.len();
                sends.push(self.clock.now_ns());
                index
            });
            nanocode_platform::sleep(Duration::from_millis(SEND_MS)).await;
            match self.faults.get(index).copied() {
                Some(fault) => Ok(Response::new(
                    fault.status,
                    HeaderMap::new(),
                    Box::pin(nanocode_sync::stream::once(async move {
                        Ok(fault.body.as_bytes().to_vec())
                    })),
                )),
                None => Ok(model_response(vec![json!({"text": DONE})], true)),
            }
        })
    }
}

fn check_retry_event(
    index: usize,
    observed: &(AgentEvent, u64),
    cause: &str,
    expect: RetryExpect,
    next_send: u64,
) -> Result<(), String> {
    let (event, observed_ns) = observed;
    if cause != expect.cause {
        return Err(format!(
            "retry {index}: expected cause {}, got {cause}",
            expect.cause
        ));
    }
    if *observed_ns >= next_send {
        return Err(format!(
            "retry {index}: arrived at {observed_ns}ns, not before next send {next_send}ns"
        ));
    }
    let value: Value = serde_json::from_str(event.payload.get())
        .map_err(|error| format!("retry {index}: parse payload: {error}"))?;
    if value["error_class"].as_str() != Some(expect.class) {
        return Err(format!("retry {index}: wrong error_class {value}"));
    }
    if value["delay_ns"].as_u64() != Some(expect.delay_ns) {
        return Err(format!("retry {index}: wrong delay_ns {value}"));
    }
    if value["error"].as_str() != Some(expect.error) {
        return Err(format!(
            "retry {index}: expected error {:?}, got {:?}",
            expect.error, value["error"]
        ));
    }
    Ok(())
}

fn check_recover_timing(
    timing: Option<&ModelCallTiming>,
    total_delay_ns: u64,
) -> Result<(), String> {
    let timing =
        timing.ok_or("antigravity_timing_dropped: missing timing on model.call.completed")?;
    let attempt_started = timing
        .attempt_started_ns
        .ok_or("missing attempt_started_ns")?;
    let send_ns = timing.send_ns.ok_or("missing send_ns")?;
    let headers_ns = timing
        .response_headers_ns
        .ok_or("missing response_headers_ns")?;
    let completed_ns = timing
        .response_completed_ns
        .ok_or("missing response_completed_ns")?;
    if attempt_started < total_delay_ns {
        return Err(format!(
            "attempt_started_ns too small after retries: {attempt_started}"
        ));
    }
    if send_ns == 0 || headers_ns < attempt_started + send_ns || completed_ns < headers_ns {
        return Err(format!(
            "inconsistent timing: attempt_started={attempt_started} send={send_ns} \
             headers={headers_ns} completed={completed_ns}"
        ));
    }
    Ok(())
}

fn check_recover(sends: &[u64], events: &[(AgentEvent, u64)]) -> Result<(), String> {
    let [_, next_1, next_2] = sends else {
        return Err(format!("expected 3 recovery sends, got {}", sends.len()));
    };
    let next_sends = [*next_1, *next_2];
    let mut retries = ModelRetries::default();
    let mut retry_count = 0usize;
    let mut settled = false;
    let mut completed_attempt = None;
    let mut timing = None;
    for observed in events {
        let data = observed
            .0
            .data()
            .map_err(|error| format!("decode {:?}: {error}", observed.0.kind))?;
        match retries.observe(&data) {
            Some(Retry::Attempt { cause }) => {
                let Some(&expect) = RECOVER_EXPECT.get(retry_count) else {
                    return Err(format!("unexpected extra retry event {retry_count}"));
                };
                check_retry_event(
                    retry_count,
                    observed,
                    cause,
                    expect,
                    next_sends[retry_count],
                )?;
                retry_count += 1;
            }
            Some(actual @ Retry::Settled { .. }) if !settled && actual == RECOVER_SETTLED => {
                settled = true;
            }
            Some(actual @ Retry::Settled { .. }) => {
                return Err(format!("unexpected recovery settlement={actual:?}"));
            }
            None => {}
        }
        if let AgentEventData::Model(ModelEvent::CallCompleted(call)) = data {
            if completed_attempt.replace(call.attempt).is_some() {
                return Err("duplicate model.call.completed event".to_owned());
            }
            timing = observed
                .0
                .model_call_timing()
                .map_err(|error| format!("decode timing: {error}"))?;
        }
    }
    if retry_count != RECOVER_EXPECT.len() {
        return Err(format!(
            "antigravity_retry_event_missing: expected {} retry events, got {retry_count}",
            RECOVER_EXPECT.len()
        ));
    }
    if completed_attempt != Some(3) {
        return Err(format!(
            "antigravity_retry_attempt_lost: expected attempt 3, got {completed_attempt:?}"
        ));
    }
    if !settled || retries.exhausted().is_some() {
        return Err(format!(
            "unexpected recovery settled={settled} exhausted={:?}",
            retries.exhausted()
        ));
    }
    check_recover_timing(timing.as_ref(), RETRY_DELAYS_NS.iter().sum())
}

async fn run_recover(clock: &Arc<Clock>, media: &Media) -> Result<u64, String> {
    let sender = RetrySender::new([RATE_LIMIT, SERVER_503], clock);
    let (store, _facts) = media.open(Store::Kv).await?;
    let tools = Tools::builder()
        .without_defaults()
        .build()
        .map_err(|error| error.to_string())?;
    let runtime = runtime(
        Arc::clone(&sender) as Arc<dyn layer::Sender>,
        store,
        None,
        tools,
        false,
    )?;
    let (agent, mut events) = runtime
        .spawn()
        .session_id(SESSION)
        .build()
        .await
        .map_err(|error| format!("open: {error}"))?;
    let handle = agent
        .prompt(PromptRequest::new(PROMPT).request_id("antigravity-retry"))
        .await
        .map_err(|error| format!("admit: {error}"))?;
    let mut captured = Vec::new();
    let mut capture = |event: AgentEvent| {
        if matches!(
            event.kind,
            AgentEventKind::ModelCallStarted
                | AgentEventKind::ModelCallCompleted
                | AgentEventKind::ModelCallFailed
                | AgentEventKind::ModelAttemptRetrying
        ) {
            captured.push((event, clock.now_ns()));
        }
    };
    let mut result_fut = pin!(handle.result());
    let outcome = loop {
        let mut recv_fut = pin!(events.recv());
        match select(result_fut.as_mut(), recv_fut.as_mut()).await {
            Either::Left((done, _)) => break done,
            Either::Right((Some(event), _)) => capture(event),
            Either::Right((None, _)) => break result_fut.await,
        }
    };
    while let Some(event) = events.try_recv() {
        capture(event);
    }
    agent
        .shutdown()
        .await
        .map_err(|error| format!("shutdown: {error}"))?;
    let done = outcome.map_err(|error| format!("result: {error}"))?;
    if done.final_message != DONE {
        return Err(format!("expected {DONE:?}, got {:?}", done.final_message));
    }
    let sends = sender.sends.read(Clone::clone);
    check_recover(&sends, &captured)?;
    Ok(3)
}

fn check_terminal_hint<T: std::fmt::Debug>(
    label: &str,
    outcome: Result<T, ClientError>,
    expected_hint: &str,
) -> Result<(), String> {
    match outcome {
        Err(ClientError::Status {
            hint: Some(hint), ..
        }) if hint.contains(expected_hint) => Ok(()),
        other => Err(format!(
            "terminal {label} error lost hint {expected_hint:?}: {other:?}"
        )),
    }
}

struct HintCase {
    fault: Fault,
    sends: usize,
    class: &'static str,
    hint: &'static str,
}

const HINT_CASES: [HintCase; 3] = [
    HintCase {
        fault: RATE_LIMIT,
        sends: 2,
        class: "http_rate_limit",
        hint: RATE_LIMIT_HINT,
    },
    HintCase {
        fault: SERVICE_DISABLED,
        sends: 3,
        class: "http",
        hint: SERVICE_DISABLED_HINT,
    },
    HintCase {
        fault: RATE_LIMIT_SERVICE_DISABLED,
        sends: 2,
        class: "http_rate_limit",
        hint: SERVICE_DISABLED_HINT,
    },
];

async fn check_client_hints(clock: &Arc<Clock>) -> Result<u64, String> {
    let endpoint = Endpoint::from_env(|name| (name == "GEMINI_API_KEY").then(|| "sim".to_owned()))
        .ok_or("missing Gemini API endpoint")?;
    let policy = RetryPolicy {
        max_retries: 1,
        initial: Duration::ZERO,
        multiplier: 1,
        service_disabled: &[Duration::ZERO, Duration::ZERO],
    };
    for case in HINT_CASES {
        let sender = RetrySender::new([case.fault; 3], clock);
        let client = Client::new(
            endpoint.clone(),
            Arc::clone(&sender) as Arc<dyn layer::Sender>,
        )
        .with_retry(policy);
        let body = ContentsBody::new(Arc::new(Vec::new()), None, "]}".to_owned());
        let mut retrying = Vec::new();
        let outcome = client
            .stream_contents_events(MODEL, body, &BodyFacts::default(), &mut |event| {
                if let StreamEvent::Retrying {
                    error, error_class, ..
                } = event
                {
                    retrying.push((
                        matches!(error, ClientError::Status { hint: None, .. }),
                        error_class,
                    ));
                }
            })
            .await;
        let expected_retrying = vec![(true, case.class); case.sends - 1];
        if sender.count() != case.sends || retrying != expected_retrying {
            return Err(format!(
                "antigravity_retry_hint_kept: {} sends={} retrying={retrying:?}",
                case.fault.status,
                sender.count()
            ));
        }
        check_terminal_hint(&case.fault.status.to_string(), outcome, case.hint)?;
    }
    let sender = RetrySender::new([RATE_LIMIT; 2], clock);
    let client = Client::new(
        endpoint.clone(),
        Arc::clone(&sender) as Arc<dyn layer::Sender>,
    )
    .with_retry(policy);
    let outcome = client
        .json(
            Method::POST,
            &endpoint.model_path(MODEL, "generateContent"),
            "{}",
        )
        .await;
    if sender.count() != 2 {
        return Err(format!("json 429 expected 2 sends, got {}", sender.count()));
    }
    check_terminal_hint("json 429", outcome, RATE_LIMIT_HINT)?;
    Ok(9)
}

fn started_event(call_index: u32) -> AgentEventData {
    AgentEventData::Model(ModelEvent::CallStarted(ModelCallStarted {
        call_index,
        model: MODEL.to_owned(),
        reasoning_mode: "standard".to_owned(),
        effort: "medium".to_owned(),
        previous_response_id: None,
        prompt_cache_key: None,
        cache_ttl: None,
    }))
}

fn failed_event(call_index: u32) -> AgentEventData {
    AgentEventData::Model(ModelEvent::CallFailed(ModelCallFailed {
        call_index,
        model: MODEL.to_owned(),
        duration_ns: 1,
        error: "Gemini API returned 400: bad request".to_owned(),
    }))
}

fn retrying_event(call_index: u32, error_class: &str) -> Result<AgentEventData, String> {
    let payload = EventPayload::encode(&json!({
        "model_call_index": call_index,
        "error_class": error_class,
    }))
    .map_err(|error| format!("encode retry payload: {error}"))?;
    Ok(AgentEventData::Transport(TransportEvent::new(
        AgentEventKind::ModelAttemptRetrying,
        payload,
    )))
}

fn check_model_retries() -> Result<(), String> {
    let mut retries = ModelRetries::default();
    let retry_1 = retrying_event(1, "http_rate_limit")?;
    let retry_2 = retrying_event(2, "http_server")?;
    if retries.observe(&retry_1)
        != Some(Retry::Attempt {
            cause: "rate_limit",
        })
        || retries.observe(&retry_2) != Some(Retry::Attempt { cause: "server" })
    {
        return Err("ModelRetries failed to record pending retry attempts".to_owned());
    }
    if retries.observe(&started_event(1)).is_some() {
        return Err("CallStarted(1) unexpectedly settled a retry".to_owned());
    }
    let failed_1 = failed_event(1);
    if let Some(settled) = retries.observe(&failed_1) {
        return Err(format!(
            "antigravity_model_retries_keeps_stale: CallFailed(1) settled {settled:?}"
        ));
    }
    if retries.exhausted().is_some() {
        return Err(format!(
            "antigravity_model_retries_keeps_stale: CallFailed(1) latched {:?}",
            retries.exhausted()
        ));
    }
    let failed_2 = failed_event(2);
    let expected = Some(Retry::Settled {
        model: MODEL,
        cause: "server",
        retries: 1,
        recovered: false,
    });
    let actual = retries.observe(&failed_2);
    if actual != expected || retries.exhausted() != Some("server") {
        return Err(format!(
            "CallStarted(1) disturbed sibling index 2: settled={actual:?} exhausted={:?}",
            retries.exhausted()
        ));
    }
    if retries.observe(&started_event(2)).is_some() || retries.exhausted() != Some("server") {
        return Err(format!(
            "CallStarted(2) cleared exhausted latch: {:?}",
            retries.exhausted()
        ));
    }
    Ok(())
}

async fn run(clock: Arc<Clock>, media: &Media) -> Result<u64, String> {
    let recover_calls = run_recover(&clock, media).await?;
    let client_calls = check_client_hints(&clock).await?;
    Ok(recover_calls + client_calls)
}

pub(super) fn simulate(seed: u64) -> (u64, Vec<String>) {
    let mut wrong = Vec::new();
    if let Err(error) = check_model_retries() {
        wrong.push(error);
    }
    let clock = Clock::new();
    crate::host::enter(seed, &clock);
    let media = media(seed, &clock);
    match epoch(
        seed,
        &clock,
        "antigravity retry",
        run(Arc::clone(&clock), &media),
    ) {
        (Ended::Finished, Some(Ok(calls))) => (calls, wrong),
        (Ended::Finished, Some(Err(error))) => {
            wrong.push(error);
            (0, wrong)
        }
        (ended, _) => {
            wrong.push(format!(
                "antigravity retry ended {ended:?} without a result"
            ));
            (0, wrong)
        }
    }
}

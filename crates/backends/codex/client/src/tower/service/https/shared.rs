use std::collections::VecDeque;
use std::sync::Arc;

use nanocode_hedge::HedgeOutcome;
use nanocode_platform::Instant;

use crate::client::{
    AgentEventKind, OpenAiAuthSnapshot, ResponsesError, ResponsesTransport,
    http::{HttpMetadata, ResponsesHttpStream},
    socket::ReceivedText,
    telemetry::{ApiEvent, ApiEventData, elapsed_ns},
    tower::{
        ResponsesAttempt, ResponsesAttemptKind, ResponsesOutput, ResponsesServiceError,
        ResponsesServiceResponse,
        service_error::FailurePhase,
        stream::{self, ResponseEventSource},
    },
    transport::{OutgoingRequest, error::Credentials},
};

use super::super::{
    AttemptGuard, ResponsesService, record_hedge, record_pipeline_stats, required_call_index,
};

pub(crate) async fn run(
    service: &ResponsesService,
    connection: &mut AttemptGuard<'_>,
    request: &ResponsesAttempt,
    started_at: Instant,
) -> Result<ResponsesServiceResponse, ResponsesServiceError> {
    let mut throttled = Vec::new();
    loop {
        match run_once(service, connection, request, started_at).await {
            Err((error, Some(auth))) => {
                let Some(wait) = error.throttled_on_first_event() else {
                    return Err(error);
                };
                if throttled.contains(auth.shared_bearer()) {
                    return Err(error);
                }
                let rotated = match service.config.auth.recover_throttled(&auth, wait).await {
                    Ok(rotated) => rotated,
                    Err(auth_error) => {
                        nanocode_trace::warn!(
                            target: "nanocode_codex",
                            error = %auth_error,
                            "credential rotation after a throttled HTTPS first event failed"
                        );
                        false
                    }
                };
                if !rotated {
                    return Err(error);
                }
                throttled.push(Arc::clone(auth.shared_bearer()));
                connection.turn_state = None;
                nanocode_trace::info!(
                    target: "nanocode_codex",
                    reason = "credential_throttled",
                    "rotating to the next pooled credential after HTTPS throttled first event"
                );
            }
            Err((error, None)) => return Err(error),
            Ok(response) => return Ok(response),
        }
    }
}

async fn run_once(
    service: &ResponsesService,
    connection: &mut AttemptGuard<'_>,
    request: &ResponsesAttempt,
    started_at: Instant,
) -> Result<ResponsesServiceResponse, (ResponsesServiceError, Option<OpenAiAuthSnapshot>)> {
    if matches!(
        request.kind,
        ResponsesAttemptKind::Warmup | ResponsesAttemptKind::Connect
    ) {
        return Err((
            ResponsesServiceError::invalid_attempt_state(
                "HTTPS Responses transport does not perform a warmup or connect request",
                FailurePhase::Protocol,
                0,
            ),
            None,
        ));
    }
    let encode_started_at = Instant::now();
    let encoded = service
        .plan_request(
            connection.turn_state.as_deref(),
            connection.generation,
            request,
            false,
        )
        .map_err(|error| (error, None))?;
    let encode_duration_ns = elapsed_ns(encode_started_at);
    let request_bytes = usize::try_from(encoded.bytes()).unwrap_or(usize::MAX);
    let transport = ResponsesTransport::Https.as_str();
    let span = nanocode_trace::Span::current();
    span.record("request.bytes", request_bytes);
    span.record("request.encode.duration_ns", encode_duration_ns);
    nanocode_trace::trace!(
        target: "nanocode_codex",
        direction = "outbound",
        transport,
        phase = request.kind.phase(),
        model.call_index = request.call_index,
        api.request = %encoded,
        "OpenAI Responses API request"
    );
    if request.traces_input() {
        let input = encoded.input_text().map_err(|error| {
            (
                ResponsesServiceError::responses(error, FailurePhase::Encode, 0),
                None,
            )
        })?;
        request.trace_input(input.as_deref());
    }
    request
        .observer
        .emit(
            AgentEventKind::ApiEvent,
            ApiEvent {
                direction: "outbound",
                transport,
                phase: request.kind.phase(),
                model_call_index: request.call_index,
                event: ApiEventData::Outgoing(&encoded),
            },
        )
        .map_err(|error| (ResponsesServiceError::from(error), None))?;
    let send_started_at = Instant::now();
    let turn_state = connection.turn_state.clone();
    let (hedge, opened) = match (request.kind, service.config.hedging.as_deref()) {
        (ResponsesAttemptKind::Generation, Some(hedging)) => {
            let mut hedge_credentials = Credentials::new();
            let generation = connection.generation;
            let hedged = hedging
                .race_when(
                    request.model().as_str(),
                    Box::pin(open(
                        service,
                        request,
                        &encoded,
                        &mut connection.credentials,
                        turn_state.as_deref(),
                        true,
                    )),
                    || {
                        Some(Box::pin(async {
                            let encoded = service.plan_request(None, generation, request, true)?;
                            open(
                                service,
                                request,
                                &encoded,
                                &mut hedge_credentials,
                                None,
                                true,
                            )
                            .await
                        }))
                    },
                )
                .await;
            connection.credentials.extend(&hedge_credentials);
            (
                hedged.outcome,
                hedged.result.map_err(|error| (error, None))?,
            )
        }
        _ => (
            HedgeOutcome::Unneeded,
            Box::pin(open(
                service,
                request,
                &encoded,
                &mut connection.credentials,
                turn_state.as_deref(),
                false,
            ))
            .await
            .map_err(|error| (error, None))?,
        ),
    };
    let Opened {
        auth,
        buffered,
        metadata,
        response_headers_ns,
        mut response,
    } = opened;
    record_hedge(&span, hedge);
    connection.observe_turn_state(metadata.turn_state.as_deref());
    let send_duration_ns = elapsed_ns(send_started_at);
    span.record("request.send.duration_ns", send_duration_ns);
    let output = match request.kind {
        ResponsesAttemptKind::Generation => {
            let call_index = required_call_index(request).map_err(|error| (error, None))?;
            let mut output = stream::receive(
                &mut stream::Primed::new(buffered, &mut response),
                request.freeform_calls(service.config.responses_gateway.as_deref()),
                transport,
                &request.observer,
                &connection.credentials,
                call_index,
                started_at,
                request.model_call_started_at,
            )
            .await
            .map_err(|error| (error, Some(auth.clone())))?;
            output.timing.encode_ns = Some(encode_duration_ns);
            output.timing.send_ns = Some(send_duration_ns);
            output.timing.response_headers_ns = response_headers_ns;
            output.hedge = hedge;
            ResponsesOutput::Generation(output)
        }
        ResponsesAttemptKind::Compaction => {
            let call_index = required_call_index(request).map_err(|error| (error, None))?;
            ResponsesOutput::Compaction(
                stream::receive_compaction(
                    &mut stream::Primed::new(buffered, &mut response),
                    request.is_local_compaction(),
                    transport,
                    &request.observer,
                    &connection.credentials,
                    call_index,
                    started_at,
                )
                .await
                .map_err(|error| (error, Some(auth.clone())))?,
            )
        }
        ResponsesAttemptKind::Warmup | ResponsesAttemptKind::Connect => {
            unreachable!("warmup and connect rejected above")
        }
    };
    let pipeline_stats = match &output {
        ResponsesOutput::Generation(result) => result.pipeline_stats,
        ResponsesOutput::Compaction(result) => result.pipeline_stats,
        ResponsesOutput::Warmup(_) | ResponsesOutput::Connected => {
            unreachable!("warmup and connect rejected above")
        }
    };
    record_pipeline_stats(
        &span,
        request_bytes,
        encode_duration_ns,
        send_duration_ns,
        pipeline_stats,
    );
    Ok(ResponsesServiceResponse {
        output,
        attempt: request.attempt,
        connection_generation: 0,
        server_reasoning_included: metadata.reasoning_included,
    })
}

impl ResponseEventSource for ResponsesHttpStream {
    async fn next_text(&mut self) -> Result<crate::client::socket::ReceivedText, ResponsesError> {
        Self::next_text(self).await
    }

    fn try_next_text(
        &mut self,
    ) -> Result<Option<crate::client::socket::ReceivedText>, ResponsesError> {
        Self::try_next_text(self)
    }
}

struct Opened {
    auth: OpenAiAuthSnapshot,
    buffered: VecDeque<ReceivedText>,
    metadata: HttpMetadata,
    response_headers_ns: Option<u64>,
    response: ResponsesHttpStream,
}

async fn open(
    service: &ResponsesService,
    request: &ResponsesAttempt,
    encoded: &OutgoingRequest,
    credentials: &mut Credentials,
    turn_state: Option<&str>,
    primed: bool,
) -> Result<Opened, ResponsesServiceError> {
    let (mut response, metadata, auth) = send_with_auth_recovery(
        service,
        request.profile.session_id(),
        request.profile.thread_id(),
        encoded,
        credentials,
        turn_state,
    )
    .await
    .map_err(|error| ResponsesServiceError::responses(error, FailurePhase::Send, 0))?;
    let response_headers_ns = request.model_call_started_at.map(elapsed_ns);
    let buffered = if primed {
        stream::first_output(&mut response)
            .await
            .map_err(|error| ResponsesServiceError::responses(error, FailurePhase::Receive, 0))?
    } else {
        VecDeque::new()
    };
    Ok(Opened {
        auth,
        buffered,
        metadata,
        response_headers_ns,
        response,
    })
}

async fn send_with_auth_recovery(
    service: &ResponsesService,
    session_id: &str,
    thread_id: &str,
    request: &OutgoingRequest,
    credentials: &mut Credentials,
    turn_state: Option<&str>,
) -> Result<(ResponsesHttpStream, HttpMetadata, OpenAiAuthSnapshot), ResponsesError> {
    let (auth, result) = service
        .send_rotating(credentials, |auth, rotated| async move {
            service
                .platform
                .http()
                .send(
                    &service.config.api_base_url,
                    &auth,
                    session_id,
                    thread_id,
                    if rotated { None } else { turn_state },
                    request,
                )
                .await
        })
        .await?;
    result.map(|(stream, metadata)| (stream, metadata, auth))
}

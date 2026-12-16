use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};

use nanocode_mcp::{
    CallToolOutcome, CallToolParams, DeliveryMode, DetailedTask, EventStreamMessage, InputResponse,
    PollEventsParams, RpcError, StreamEventsParams, SubscribeEventsParams, TaskTracker,
    UnsubscribeDeliveryTarget, UnsubscribeEventsParams, UpdateTaskParams, WebhookBody,
    WebhookDeliveryConfig, WebhookHeaders,
    events::{
        DEFAULT_HEARTBEAT_MS, DEFAULT_MIN_POLL_MS, HEARTBEAT_LIVENESS_MULTIPLIER,
        WEBHOOK_TIMESTAMP_TOLERANCE_SECS, subscription_key, verify_webhook,
    },
    protocol::{FORBIDDEN, NOT_FOUND, UNSUPPORTED},
    tasks::DEFAULT_POLL_INTERVAL_MS,
};
use nanocode_platform::{sleep, unix_millis};
use serde_json::{Value, json};

use crate::{
    sim::{Mutation, mutated},
    traits::{McpEventSink, McpStateStore, McpTransport, WebhookSecretResolver},
    types::{
        DriverError, EventInsertOutcome, EventKind, IncomingEvent, McpDelivery, McpStoreError,
        McpTransportError, SubscriptionRecord, SubscriptionSpec, SubscriptionStatus,
        TaskCallResult, TaskRecord, WebhookAck,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TaskDriverConfig {
    pub inline_wait_ms: u64,
    pub min_poll_ms: u64,
    pub max_inline_polls: u32,
}

impl Default for TaskDriverConfig {
    fn default() -> Self {
        Self {
            inline_wait_ms: 0,
            min_poll_ms: DEFAULT_POLL_INTERVAL_MS,
            max_inline_polls: 32,
        }
    }
}

pub struct McpTaskDriver {
    store: Arc<dyn McpStateStore>,
    sink: Arc<dyn McpEventSink>,
    config: TaskDriverConfig,
}

impl McpTaskDriver {
    #[must_use]
    pub fn new(
        store: Arc<dyn McpStateStore>,
        sink: Arc<dyn McpEventSink>,
        config: TaskDriverConfig,
    ) -> Self {
        assert!(config.min_poll_ms > 0);
        assert!(config.max_inline_polls > 0);
        Self {
            store,
            sink,
            config,
        }
    }

    pub async fn start_or_await_tool_call(
        &self,
        transport: &dyn McpTransport,
        server: &str,
        scope: &str,
        call_id: &str,
        params: &CallToolParams,
    ) -> Result<TaskCallResult, DriverError> {
        assert!(!server.is_empty());
        assert!(!scope.is_empty());
        let outcome = transport.call_tool(params).await?;
        let initial = match outcome {
            CallToolOutcome::Complete(result) => return Ok(TaskCallResult::Completed(result)),
            CallToolOutcome::Task(task) => task,
        };
        let started_ms = unix_millis();
        let mut tracker = TaskTracker::new(initial, started_ms, self.config.min_poll_ms);
        let mut record = TaskRecord {
            task_id: tracker.task().task_id().to_owned(),
            scope: scope.to_owned(),
            call_id: call_id.to_owned(),
            server: server.to_owned(),
            tool_name: params.name.clone(),
            task: tracker.task().clone(),
            answered_keys: BTreeSet::new(),
            next_poll_ms: tracker.next_poll_at_ms(),
            ttl_deadline_ms: tracker.ttl_deadline_ms(),
            updated_at_ms: started_ms,
        };
        self.store.upsert_task(&record).await?;
        self.emit_task_update(&record, started_ms).await?;
        if let Some(done) = to_call_result(&tracker) {
            return Ok(done);
        }
        let deadline_ms = started_ms.saturating_add(self.config.inline_wait_ms);
        let mut polls = 0_u32;
        while self.config.inline_wait_ms > 0 && polls < self.config.max_inline_polls {
            let now_ms = unix_millis();
            if now_ms >= deadline_ms {
                break;
            }
            let wait_until = tracker
                .next_poll_at_ms()
                .unwrap_or(deadline_ms)
                .min(deadline_ms);
            if wait_until > now_ms {
                sleep(Duration::from_millis(wait_until - now_ms)).await;
            }
            let poll_now = unix_millis();
            if poll_now > deadline_ms {
                break;
            }
            let updated = transport.get_task(&record.task_id).await?;
            let transition = self
                .apply_task_update(&mut tracker, &mut record, updated, poll_now)
                .await?;
            if transition {
                self.emit_task_update(&record, poll_now).await?;
            }
            if let Some(done) = to_call_result(&tracker) {
                return Ok(done);
            }
            polls = polls.saturating_add(1);
        }
        Ok(TaskCallResult::Pending(record.task))
    }

    pub async fn poll_task(
        &self,
        transport: &dyn McpTransport,
        task_id: &str,
        now_ms: u64,
    ) -> Result<Option<TaskRecord>, DriverError> {
        let Some(mut record) = self.store.get_task(task_id).await? else {
            return Ok(None);
        };
        let mut tracker = tracker_from_record(&record, self.config.min_poll_ms);
        if record.task.is_terminal() && !mutated(Mutation::TerminalTaskOverwritten) {
            return Ok(Some(record));
        }
        if tracker.is_expired(now_ms) {
            let expired = DetailedTask::Failed {
                meta: record.task.meta().clone(),
                error: RpcError::new(-32000, "MCP task TTL expired"),
            };
            let _ = self
                .apply_task_update(&mut tracker, &mut record, expired, now_ms)
                .await?;
            self.emit_task_update(&record, now_ms).await?;
            return Ok(Some(record));
        }
        let updated = transport.get_task(task_id).await?;
        let changed = self
            .apply_task_update(&mut tracker, &mut record, updated, now_ms)
            .await?;
        if changed {
            self.emit_task_update(&record, now_ms).await?;
        }
        Ok(Some(record))
    }

    pub async fn poll_due_tasks(
        &self,
        transport: &dyn McpTransport,
        server: &str,
        now_ms: u64,
    ) -> Result<u32, DriverError> {
        let active = self.store.list_active_tasks(Some(now_ms)).await?;
        let mut polled = 0_u32;
        for record in active {
            if record.server != server {
                continue;
            }
            let _ = self.poll_task(transport, &record.task_id, now_ms).await?;
            polled = polled.saturating_add(1);
        }
        Ok(polled)
    }

    pub async fn submit_task_input(
        &self,
        transport: &dyn McpTransport,
        task_id: &str,
        input_responses: BTreeMap<String, InputResponse>,
        now_ms: u64,
    ) -> Result<TaskRecord, DriverError> {
        let Some(mut record) = self.store.get_task(task_id).await? else {
            return Err(DriverError::Store(McpStoreError::NotFound(
                task_id.to_owned(),
            )));
        };
        let keys: Vec<String> = input_responses.keys().cloned().collect();
        let params = UpdateTaskParams {
            task_id: task_id.to_owned(),
            input_responses,
            meta: None,
        };
        transport.update_task(&params).await?;
        if !mutated(Mutation::SkipTaskInputDedupe) {
            for key in keys {
                record.answered_keys.insert(key);
            }
        }
        record.updated_at_ms = now_ms;
        self.store.upsert_task(&record).await?;
        Ok(record)
    }

    pub async fn cancel_task(
        &self,
        transport: &dyn McpTransport,
        task_id: &str,
        now_ms: u64,
    ) -> Result<Option<TaskRecord>, DriverError> {
        let Some(mut record) = self.store.get_task(task_id).await? else {
            return Ok(None);
        };
        transport.cancel_task(task_id).await?;
        if !record.task.is_terminal() {
            record.task = DetailedTask::Cancelled {
                meta: record.task.meta().clone(),
            };
            record.next_poll_ms = None;
            record.updated_at_ms = now_ms;
            self.store.upsert_task(&record).await?;
            self.emit_task_update(&record, now_ms).await?;
        }
        Ok(Some(record))
    }

    pub async fn observe_task_update(
        &self,
        task_id: &str,
        update: DetailedTask,
        now_ms: u64,
    ) -> Result<Option<TaskRecord>, DriverError> {
        let Some(mut record) = self.store.get_task(task_id).await? else {
            return Ok(None);
        };
        let mut tracker = tracker_from_record(&record, self.config.min_poll_ms);
        let changed = self
            .apply_task_update(&mut tracker, &mut record, update, now_ms)
            .await?;
        if changed {
            self.emit_task_update(&record, now_ms).await?;
        }
        Ok(Some(record))
    }

    async fn apply_task_update(
        &self,
        tracker: &mut TaskTracker,
        record: &mut TaskRecord,
        update: DetailedTask,
        now_ms: u64,
    ) -> Result<bool, DriverError> {
        if mutated(Mutation::TerminalTaskOverwritten) {
            record.task = update;
            record.next_poll_ms = Some(now_ms.saturating_add(self.config.min_poll_ms));
            record.updated_at_ms = now_ms;
            self.store.upsert_task(record).await?;
            return Ok(true);
        }
        let transition = tracker.observe(update, now_ms)?;
        record.task = tracker.task().clone();
        record.next_poll_ms = transition.next_poll_at_ms;
        record.updated_at_ms = now_ms;
        self.store.upsert_task(record).await?;
        Ok(transition.changed)
    }

    async fn emit_task_update(&self, record: &TaskRecord, now_ms: u64) -> Result<(), DriverError> {
        let event_id = format!(
            "task:{}:{}:{}",
            record.task_id,
            record.task.status().as_str(),
            record.task.meta().last_updated_at
        );
        let payload = task_event_payload(record);
        let incoming = IncomingEvent {
            kind: EventKind::TaskUpdated,
            subscription_key: format!("task:{}", record.task_id),
            event_id,
            server: record.server.clone(),
            name: record.tool_name.clone(),
            occurred_at_ms: now_ms,
            received_at_ms: now_ms,
            payload,
            cursor: None,
        };
        let seq = match self.store.record_event_if_new(&incoming).await? {
            EventInsertOutcome::Inserted { seq } => Some(seq),
            EventInsertOutcome::Duplicate => return Ok(()),
        };
        self.sink
            .emit(McpDelivery::TaskUpdated {
                seq,
                scope: record.scope.clone(),
                call_id: record.call_id.clone(),
                server: record.server.clone(),
                task: record.task.clone(),
            })
            .await?;
        Ok(())
    }
}

fn tracker_from_record(record: &TaskRecord, min_poll_ms: u64) -> TaskTracker {
    let answered = if mutated(Mutation::SkipTaskInputDedupe) {
        BTreeSet::new()
    } else {
        record.answered_keys.clone()
    };
    TaskTracker::restore(
        record.task.clone(),
        answered,
        min_poll_ms,
        record.next_poll_ms,
        record.ttl_deadline_ms,
    )
}

fn to_call_result(tracker: &TaskTracker) -> Option<TaskCallResult> {
    match tracker.task() {
        DetailedTask::Working { .. } => None,
        DetailedTask::InputRequired { .. } => Some(TaskCallResult::InputRequired {
            task: tracker.task().clone(),
            pending_requests: tracker.pending_input_requests(),
        }),
        DetailedTask::Completed { .. } => match tracker.task().call_tool_result() {
            Ok(Some(result)) => Some(TaskCallResult::Completed(result)),
            Ok(None) | Err(_) => Some(TaskCallResult::Pending(tracker.task().clone())),
        },
        DetailedTask::Failed { error, .. } => Some(TaskCallResult::Failed {
            task: tracker.task().clone(),
            error: error.clone(),
        }),
        DetailedTask::Cancelled { .. } => Some(TaskCallResult::Cancelled(tracker.task().clone())),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EventDriverConfig {
    pub min_poll_ms: u64,
    pub max_drain_batches: u32,
    pub webhook_timestamp_tolerance_secs: u64,
    pub default_heartbeat_ms: u64,
    pub lease_ms: u64,
}

impl Default for EventDriverConfig {
    fn default() -> Self {
        Self {
            min_poll_ms: DEFAULT_MIN_POLL_MS,
            max_drain_batches: 16,
            webhook_timestamp_tolerance_secs: WEBHOOK_TIMESTAMP_TOLERANCE_SECS,
            default_heartbeat_ms: DEFAULT_HEARTBEAT_MS,
            lease_ms: 30_000,
        }
    }
}

pub struct McpEventDriver {
    store: Arc<dyn McpStateStore>,
    sink: Arc<dyn McpEventSink>,
    secrets: Option<Arc<dyn WebhookSecretResolver>>,
    config: EventDriverConfig,
}

impl McpEventDriver {
    #[must_use]
    pub fn new(
        store: Arc<dyn McpStateStore>,
        sink: Arc<dyn McpEventSink>,
        config: EventDriverConfig,
    ) -> Self {
        assert!(config.min_poll_ms > 0);
        assert!(config.max_drain_batches > 0);
        Self {
            store,
            sink,
            secrets: None,
            config,
        }
    }

    #[must_use]
    pub fn with_secret_resolver(mut self, resolver: Arc<dyn WebhookSecretResolver>) -> Self {
        self.secrets = Some(resolver);
        self
    }

    pub async fn subscribe(
        &self,
        transport: &dyn McpTransport,
        spec: &SubscriptionSpec,
        now_ms: u64,
    ) -> Result<SubscriptionRecord, DriverError> {
        if spec.server.trim().is_empty() || spec.event_name.trim().is_empty() {
            return Err(DriverError::InvalidSpec(
                "subscription server and event_name must not be empty".to_owned(),
            ));
        }
        let sub_key = subscription_key(
            &spec.server,
            &spec.principal,
            &spec.event_name,
            &spec.arguments,
        );
        let existing = self.store.get_subscription(&sub_key).await?;
        let prior_cursor = existing.as_ref().and_then(|sub| sub.cursor.clone());
        let mut record = SubscriptionRecord {
            sub_key,
            server: spec.server.clone(),
            principal: spec.principal.clone(),
            event_name: spec.event_name.clone(),
            arguments: spec.arguments.clone(),
            mode: spec.mode,
            webhook_id: existing.and_then(|sub| sub.webhook_id),
            webhook_url: spec.webhook_url.clone(),
            secret_ref: spec.secret_ref.clone(),
            cursor: prior_cursor,
            status: SubscriptionStatus::Active,
            next_poll_ms: now_ms,
            refresh_before_ms: None,
            heartbeat_ms: spec.heartbeat_ms,
            lease_holder: None,
            lease_until_ms: 0,
            updated_at_ms: now_ms,
        };
        if spec.mode == DeliveryMode::Webhook {
            self.activate_webhook(transport, spec, &mut record, now_ms)
                .await?;
        } else {
            self.store.upsert_subscription(&record).await?;
        }
        Ok(record)
    }

    async fn activate_webhook(
        &self,
        transport: &dyn McpTransport,
        spec: &SubscriptionSpec,
        record: &mut SubscriptionRecord,
        now_ms: u64,
    ) -> Result<(), DriverError> {
        let url = spec.webhook_url.clone().ok_or_else(|| {
            DriverError::InvalidSpec("webhook subscription requires webhook_url".to_owned())
        })?;
        let secret_ref = spec.secret_ref.as_deref().ok_or_else(|| {
            DriverError::InvalidSpec("webhook subscription requires secret_ref".to_owned())
        })?;
        let resolver = self.secrets.as_ref().ok_or_else(|| {
            DriverError::InvalidSpec(
                "webhook subscription requires WebhookSecretResolver".to_owned(),
            )
        })?;
        let secrets = resolver.secrets_for(secret_ref).await?;
        let secret = secrets.first().cloned().ok_or_else(|| {
            DriverError::InvalidSpec(format!("no webhook secret found for ref {secret_ref}"))
        })?;
        let params = SubscribeEventsParams {
            name: spec.event_name.clone(),
            arguments: spec.arguments.clone(),
            delivery: WebhookDeliveryConfig::new(url, secret),
            cursor: record.cursor.clone(),
            max_age_ms: spec.max_age_ms,
            ttl_ms: spec.ttl_ms,
        };
        let result = transport.subscribe_events(&params).await?;
        record.webhook_id = Some(result.id);
        if let Some(cursor) = result.cursor.clone() {
            record.cursor = Some(cursor);
        }
        record.refresh_before_ms = result
            .refresh_before
            .as_deref()
            .and_then(parse_iso8601_millis);
        record.updated_at_ms = now_ms;
        self.store.upsert_subscription(record).await?;
        if result.truncated {
            self.emit_gap(record, result.cursor, now_ms).await?;
        }
        Ok(())
    }

    pub async fn poll_once(
        &self,
        transport: &dyn McpTransport,
        sub_key: &str,
        max_age_ms: Option<u64>,
        max_events: Option<u32>,
        now_ms: u64,
    ) -> Result<u32, DriverError> {
        let Some(mut record) = self.store.get_subscription(sub_key).await? else {
            return Err(DriverError::Store(McpStoreError::NotFound(
                sub_key.to_owned(),
            )));
        };
        if record.status != SubscriptionStatus::Active {
            return Ok(0);
        }
        let mut delivered = 0_u32;
        let mut batches = 0_u32;
        loop {
            let params = PollEventsParams {
                name: record.event_name.clone(),
                arguments: record.arguments.clone(),
                cursor: record.cursor.clone(),
                max_age_ms,
                max_events,
            };
            let result = match transport.poll_events(&params).await {
                Ok(result) => result,
                Err(McpTransportError::Rpc(rpc)) if is_terminal_subscription_error(&rpc) => {
                    self.terminate_subscription(&record, rpc, now_ms).await?;
                    return Ok(delivered);
                }
                Err(error) => return Err(DriverError::Transport(error)),
            };
            if result.truncated {
                self.emit_gap(&record, result.cursor.clone(), now_ms)
                    .await?;
            }
            for occurrence in result.events {
                if self
                    .record_and_emit_event(&record, occurrence, now_ms)
                    .await?
                {
                    delivered = delivered.saturating_add(1);
                }
            }
            if let Some(cursor) = result.cursor {
                record.cursor = Some(cursor);
            }
            let wait_ms = result
                .next_poll_ms
                .unwrap_or(self.config.min_poll_ms)
                .max(self.config.min_poll_ms);
            let next_poll_ms = if result.has_more {
                now_ms
            } else {
                now_ms.saturating_add(wait_ms)
            };
            if !mutated(Mutation::SkipCursorAdvanceOnHeartbeat) || delivered > 0 {
                self.store
                    .advance_subscription_cursor(
                        &record.sub_key,
                        record.cursor.as_deref(),
                        next_poll_ms,
                        None,
                        now_ms,
                    )
                    .await?;
            }
            batches = batches.saturating_add(1);
            if !result.has_more || batches >= self.config.max_drain_batches {
                break;
            }
        }
        Ok(delivered)
    }

    pub async fn drive_stream_once(
        &self,
        transport: &dyn McpTransport,
        sub_key: &str,
        max_age_ms: Option<u64>,
    ) -> Result<u32, DriverError> {
        let Some(mut record) = self.store.get_subscription(sub_key).await? else {
            return Err(DriverError::Store(McpStoreError::NotFound(
                sub_key.to_owned(),
            )));
        };
        if record.status != SubscriptionStatus::Active {
            return Ok(0);
        }
        let params = StreamEventsParams {
            name: record.event_name.clone(),
            arguments: record.arguments.clone(),
            cursor: record.cursor.clone(),
            max_age_ms,
            heartbeat_ms: record.heartbeat_ms,
        };
        let mut stream = match transport.open_event_stream(&params).await {
            Ok(stream) => stream,
            Err(McpTransportError::Rpc(rpc)) if is_terminal_subscription_error(&rpc) => {
                self.terminate_subscription(&record, rpc, unix_millis())
                    .await?;
                return Ok(0);
            }
            Err(error) => return Err(DriverError::Transport(error)),
        };
        let mut delivered = 0_u32;
        let mut idle_limit = Duration::from_millis(
            record
                .heartbeat_ms
                .unwrap_or(self.config.default_heartbeat_ms)
                .saturating_mul(HEARTBEAT_LIVENESS_MULTIPLIER),
        );
        let mut activated = false;
        while let Some(message) = stream.next(Some(idle_limit)).await? {
            let now_ms = unix_millis();
            match message {
                EventStreamMessage::Active(active) => {
                    activated = true;
                    let granted_ms = active
                        .heartbeat_ms
                        .unwrap_or(self.config.default_heartbeat_ms)
                        .max(1);
                    idle_limit = Duration::from_millis(
                        granted_ms.saturating_mul(HEARTBEAT_LIVENESS_MULTIPLIER),
                    );
                    if let Some(cursor) = active.cursor.clone() {
                        record.cursor = Some(cursor);
                    }
                    self.store
                        .advance_subscription_cursor(
                            &record.sub_key,
                            record.cursor.as_deref(),
                            record.next_poll_ms,
                            None,
                            now_ms,
                        )
                        .await?;
                    if active.truncated {
                        self.emit_gap(&record, active.cursor, now_ms).await?;
                    }
                }
                EventStreamMessage::Event(occurrence) => {
                    if !activated {
                        return Err(DriverError::Transport(McpTransportError::Protocol(
                            "received event before notifications/events/active".to_owned(),
                        )));
                    }
                    let cursor = occurrence.cursor.clone();
                    if self
                        .record_and_emit_event(&record, occurrence, now_ms)
                        .await?
                    {
                        delivered = delivered.saturating_add(1);
                    }
                    if let Some(cursor) = cursor {
                        record.cursor = Some(cursor);
                        self.store
                            .advance_subscription_cursor(
                                &record.sub_key,
                                record.cursor.as_deref(),
                                record.next_poll_ms,
                                None,
                                now_ms,
                            )
                            .await?;
                    }
                }
                EventStreamMessage::Heartbeat(heartbeat) => {
                    if let Some(cursor) = heartbeat.cursor {
                        record.cursor = Some(cursor);
                        if !mutated(Mutation::SkipCursorAdvanceOnHeartbeat) {
                            self.store
                                .advance_subscription_cursor(
                                    &record.sub_key,
                                    record.cursor.as_deref(),
                                    record.next_poll_ms,
                                    None,
                                    now_ms,
                                )
                                .await?;
                        }
                    }
                }
                EventStreamMessage::Error(error) => {
                    nanocode_trace::warn!(
                        subscription = %record.sub_key,
                        error = %error.error,
                        "transient MCP event stream error"
                    );
                }
                EventStreamMessage::Terminated(terminated) => {
                    self.terminate_subscription(&record, terminated.error, now_ms)
                        .await?;
                    break;
                }
                EventStreamMessage::Closed => break,
            }
        }
        Ok(delivered)
    }

    pub async fn unsubscribe_webhook(
        &self,
        transport: &dyn McpTransport,
        sub_key: &str,
    ) -> Result<(), DriverError> {
        let Some(record) = self.store.get_subscription(sub_key).await? else {
            return Ok(());
        };
        if record.mode == DeliveryMode::Webhook
            && let Some(url) = record.webhook_url
        {
            let params = UnsubscribeEventsParams {
                name: record.event_name,
                arguments: record.arguments,
                delivery: UnsubscribeDeliveryTarget { url },
            };
            transport.unsubscribe_events(&params).await?;
        }
        self.store.delete_subscription(sub_key).await?;
        Ok(())
    }

    pub async fn ingest_webhook(
        &self,
        headers: &WebhookHeaders<'_>,
        body: &[u8],
        now_secs: i64,
    ) -> Result<WebhookAck, DriverError> {
        self.ingest_webhook_for_server(None, headers, body, now_secs)
            .await
    }

    pub async fn ingest_webhook_for_server(
        &self,
        expected_server: Option<&str>,
        headers: &WebhookHeaders<'_>,
        body: &[u8],
        now_secs: i64,
    ) -> Result<WebhookAck, DriverError> {
        let resolver = self.secrets.as_ref().ok_or_else(|| {
            DriverError::InvalidSpec("webhook ingestion requires WebhookSecretResolver".to_owned())
        })?;
        let subscription = self
            .store
            .get_subscription_by_webhook_id(headers.subscription_id)
            .await?;
        if let (Some(expected), Some(sub)) = (expected_server, subscription.as_ref())
            && sub.server != expected
        {
            return Ok(WebhookAck::UnknownSubscription);
        }
        let secret_values = match &subscription {
            Some(sub) => match sub.secret_ref.as_deref() {
                Some(secret_ref) => resolver.secrets_for(secret_ref).await?,
                None => Vec::new(),
            },
            None => resolver.pending_secrets().await?,
        };
        let verified = if mutated(Mutation::SkipWebhookSigCheck) {
            parse_unverified_for_sim(body)?
        } else {
            if secret_values.is_empty() {
                return Ok(WebhookAck::UnknownSubscription);
            }
            let secret_refs: Vec<&str> = secret_values.iter().map(String::as_str).collect();
            verify_webhook(
                &secret_refs,
                headers,
                body,
                now_secs,
                self.config.webhook_timestamp_tolerance_secs,
            )?
        };
        let now_ms = u64::try_from(now_secs.max(0))
            .unwrap_or(0)
            .saturating_mul(1_000);
        match verified {
            WebhookBody::Verification { challenge } => Ok(WebhookAck::Challenge(challenge)),
            WebhookBody::Event(occurrence) => {
                let Some(record) = subscription else {
                    return Ok(WebhookAck::UnknownSubscription);
                };
                let cursor = occurrence.cursor.clone();
                let incoming = IncomingEvent {
                    kind: EventKind::Event,
                    subscription_key: record.sub_key.clone(),
                    event_id: occurrence.event_id.clone(),
                    server: record.server.clone(),
                    name: occurrence.name.clone(),
                    occurred_at_ms: parse_iso8601_millis(&occurrence.timestamp).unwrap_or(now_ms),
                    received_at_ms: now_ms,
                    payload: occurrence.data.clone(),
                    cursor: cursor.clone(),
                };
                let outcome = self.store.record_event_if_new(&incoming).await?;
                if let Some(cursor) = cursor.as_deref() {
                    self.store
                        .advance_subscription_cursor(
                            &record.sub_key,
                            Some(cursor),
                            record.next_poll_ms,
                            None,
                            now_ms,
                        )
                        .await?;
                }
                match outcome {
                    EventInsertOutcome::Inserted { seq } => {
                        self.sink
                            .emit(McpDelivery::Event {
                                seq: Some(seq),
                                subscription_key: record.sub_key,
                                server: record.server,
                                occurrence,
                            })
                            .await?;
                        Ok(WebhookAck::Accepted { seq })
                    }
                    EventInsertOutcome::Duplicate => Ok(WebhookAck::Duplicate),
                }
            }
            WebhookBody::Gap { cursor } => {
                let Some(record) = subscription else {
                    return Ok(WebhookAck::UnknownSubscription);
                };
                if let Some(cursor_str) = cursor.as_deref() {
                    self.store
                        .advance_subscription_cursor(
                            &record.sub_key,
                            Some(cursor_str),
                            record.next_poll_ms,
                            None,
                            now_ms,
                        )
                        .await?;
                }
                let seq = self.emit_gap(&record, cursor, now_ms).await?;
                Ok(WebhookAck::Accepted { seq })
            }
            WebhookBody::Terminated { error } => {
                let Some(record) = subscription else {
                    return Ok(WebhookAck::UnknownSubscription);
                };
                let seq = self.terminate_subscription(&record, error, now_ms).await?;
                Ok(WebhookAck::Accepted { seq })
            }
        }
    }

    async fn record_and_emit_event(
        &self,
        record: &SubscriptionRecord,
        occurrence: nanocode_mcp::EventOccurrence,
        now_ms: u64,
    ) -> Result<bool, DriverError> {
        let incoming = IncomingEvent {
            kind: EventKind::Event,
            subscription_key: record.sub_key.clone(),
            event_id: occurrence.event_id.clone(),
            server: record.server.clone(),
            name: occurrence.name.clone(),
            occurred_at_ms: parse_iso8601_millis(&occurrence.timestamp).unwrap_or(now_ms),
            received_at_ms: now_ms,
            payload: occurrence.data.clone(),
            cursor: occurrence.cursor.clone(),
        };
        let EventInsertOutcome::Inserted { seq } =
            self.store.record_event_if_new(&incoming).await?
        else {
            return Ok(false);
        };
        self.sink
            .emit(McpDelivery::Event {
                seq: Some(seq),
                subscription_key: record.sub_key.clone(),
                server: record.server.clone(),
                occurrence,
            })
            .await?;
        Ok(true)
    }

    async fn emit_gap(
        &self,
        record: &SubscriptionRecord,
        cursor: Option<String>,
        now_ms: u64,
    ) -> Result<u64, DriverError> {
        let event_id = format!("gap:{}:{}", now_ms, cursor.as_deref().unwrap_or("none"));
        let incoming = IncomingEvent {
            kind: EventKind::Gap,
            subscription_key: record.sub_key.clone(),
            event_id,
            server: record.server.clone(),
            name: record.event_name.clone(),
            occurred_at_ms: now_ms,
            received_at_ms: now_ms,
            payload: json!({ "cursor": cursor }),
            cursor: cursor.clone(),
        };
        let seq = match self.store.record_event_if_new(&incoming).await? {
            EventInsertOutcome::Inserted { seq } => seq,
            EventInsertOutcome::Duplicate => 0,
        };
        self.sink
            .emit(McpDelivery::Gap {
                seq: (seq > 0).then_some(seq),
                subscription_key: record.sub_key.clone(),
                server: record.server.clone(),
                name: record.event_name.clone(),
                cursor,
            })
            .await?;
        Ok(seq)
    }

    async fn terminate_subscription(
        &self,
        record: &SubscriptionRecord,
        error: RpcError,
        now_ms: u64,
    ) -> Result<u64, DriverError> {
        self.store
            .set_subscription_terminated(&record.sub_key, now_ms)
            .await?;
        let event_id = format!("terminated:{}:{}", error.code, now_ms);
        let incoming = IncomingEvent {
            kind: EventKind::Terminated,
            subscription_key: record.sub_key.clone(),
            event_id,
            server: record.server.clone(),
            name: record.event_name.clone(),
            occurred_at_ms: now_ms,
            received_at_ms: now_ms,
            payload: serde_json::to_value(&error).unwrap_or(Value::Null),
            cursor: record.cursor.clone(),
        };
        let seq = match self.store.record_event_if_new(&incoming).await? {
            EventInsertOutcome::Inserted { seq } => seq,
            EventInsertOutcome::Duplicate => 0,
        };
        self.sink
            .emit(McpDelivery::Terminated {
                seq: (seq > 0).then_some(seq),
                subscription_key: record.sub_key.clone(),
                server: record.server.clone(),
                name: record.event_name.clone(),
                error,
            })
            .await?;
        Ok(seq)
    }
}

const fn is_terminal_subscription_error(error: &RpcError) -> bool {
    matches!(error.code, NOT_FOUND | FORBIDDEN | UNSUPPORTED)
}

fn parse_unverified_for_sim(body: &[u8]) -> Result<WebhookBody, DriverError> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|error| DriverError::InvalidSpec(error.to_string()))?;
    let Some(object) = value.as_object() else {
        return Err(DriverError::InvalidSpec("expected JSON object".to_owned()));
    };
    match object.get("type").and_then(Value::as_str) {
        None => serde_json::from_value(value)
            .map(WebhookBody::Event)
            .map_err(|error| DriverError::InvalidSpec(error.to_string())),
        Some("gap") => Ok(WebhookBody::Gap {
            cursor: object
                .get("cursor")
                .and_then(Value::as_str)
                .map(str::to_owned),
        }),
        Some("terminated") => {
            let error = serde_json::from_value(object.get("error").cloned().unwrap_or(Value::Null))
                .map_err(|error| DriverError::InvalidSpec(error.to_string()))?;
            Ok(WebhookBody::Terminated { error })
        }
        Some("verification") => Ok(WebhookBody::Verification {
            challenge: object
                .get("challenge")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        }),
        Some(other) => Err(DriverError::InvalidSpec(format!("unknown type {other}"))),
    }
}

pub fn task_event_payload(record: &TaskRecord) -> Value {
    let mut payload = serde_json::to_value(&record.task).unwrap_or(Value::Null);
    if let Some(object) = payload.as_object_mut() {
        object
            .entry("scope".to_owned())
            .or_insert_with(|| Value::String(record.scope.clone()));
        object
            .entry("callId".to_owned())
            .or_insert_with(|| Value::String(record.call_id.clone()));
        object
            .entry("toolName".to_owned())
            .or_insert_with(|| Value::String(record.tool_name.clone()));
    }
    payload
}

pub fn parse_iso8601_millis(text: &str) -> Option<u64> {
    let trimmed = text.strip_suffix('Z')?;
    let (date, time) = trimmed.split_once('T')?;
    let mut date_parts = date.split('-');
    let year: i32 = date_parts.next()?.parse().ok()?;
    let month: u32 = date_parts.next()?.parse().ok()?;
    let day: u32 = date_parts.next()?.parse().ok()?;
    let (hms, frac) = match time.split_once('.') {
        Some((hms, frac)) => (hms, Some(frac)),
        None => (time, None),
    };
    let mut time_parts = hms.split(':');
    let hour: u64 = time_parts.next()?.parse().ok()?;
    let minute: u64 = time_parts.next()?.parse().ok()?;
    let second: u64 = time_parts.next()?.parse().ok()?;
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let days =
        nanocode_platform::days_from_civil(i64::from(year), i64::from(month), i64::from(day));
    if days < 0 {
        return None;
    }
    let millis = frac.map_or(0_u64, |digits| {
        let mut ms = 0_u64;
        let mut scale = 100_u64;
        for byte in digits.bytes().take(3) {
            if !byte.is_ascii_digit() {
                break;
            }
            ms += u64::from(byte - b'0') * scale;
            scale /= 10;
        }
        ms
    });
    let secs = (days as u64)
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60 + second)?;
    secs.checked_mul(1_000)?.checked_add(millis)
}

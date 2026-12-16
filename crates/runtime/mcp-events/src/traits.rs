use std::time::Duration;

use nanocode_mcp::{
    CallToolOutcome, CallToolParams, DetailedTask, EventStreamMessage, ListEventsResult,
    PollEventsParams, PollEventsResult, StreamEventsParams, SubscribeEventsParams,
    SubscribeEventsResult, UnsubscribeEventsParams, UpdateTaskParams,
};
use nanocode_platform::MaybeSend;

use crate::types::{
    EventInsertOutcome, IncomingEvent, McpDelivery, McpFuture, McpSinkError, McpStoreError,
    McpTransportError, StoredMcpEvent, SubscriptionRecord, SubscriptionStatus, TaskRecord,
};

pub trait McpStateStore: Send + Sync {
    fn upsert_subscription<'a>(
        &'a self,
        record: &'a SubscriptionRecord,
    ) -> McpFuture<'a, Result<(), McpStoreError>>;

    fn get_subscription<'a>(
        &'a self,
        sub_key: &'a str,
    ) -> McpFuture<'a, Result<Option<SubscriptionRecord>, McpStoreError>>;

    fn get_subscription_by_webhook_id<'a>(
        &'a self,
        webhook_id: &'a str,
    ) -> McpFuture<'a, Result<Option<SubscriptionRecord>, McpStoreError>>;

    fn list_subscriptions<'a>(
        &'a self,
        status: Option<SubscriptionStatus>,
    ) -> McpFuture<'a, Result<Vec<SubscriptionRecord>, McpStoreError>>;

    fn advance_subscription_cursor<'a>(
        &'a self,
        sub_key: &'a str,
        cursor: Option<&'a str>,
        next_poll_ms: u64,
        refresh_before_ms: Option<u64>,
        now_ms: u64,
    ) -> McpFuture<'a, Result<(), McpStoreError>>;

    fn set_subscription_terminated<'a>(
        &'a self,
        sub_key: &'a str,
        now_ms: u64,
    ) -> McpFuture<'a, Result<(), McpStoreError>>;

    fn delete_subscription<'a>(
        &'a self,
        sub_key: &'a str,
    ) -> McpFuture<'a, Result<(), McpStoreError>>;

    fn claim_subscription_lease<'a>(
        &'a self,
        sub_key: &'a str,
        holder: &'a str,
        now_ms: u64,
        lease_ms: u64,
    ) -> McpFuture<'a, Result<bool, McpStoreError>>;

    fn record_event_if_new<'a>(
        &'a self,
        event: &'a IncomingEvent,
    ) -> McpFuture<'a, Result<EventInsertOutcome, McpStoreError>>;

    fn tail_events<'a>(
        &'a self,
        after_seq: u64,
        limit: u32,
    ) -> McpFuture<'a, Result<Vec<StoredMcpEvent>, McpStoreError>>;

    fn read_cursor<'a>(&'a self, reader: &'a str) -> McpFuture<'a, Result<u64, McpStoreError>>;

    fn commit_cursor<'a>(
        &'a self,
        reader: &'a str,
        seq: u64,
        now_ms: u64,
    ) -> McpFuture<'a, Result<(), McpStoreError>>;

    fn upsert_task<'a>(
        &'a self,
        record: &'a TaskRecord,
    ) -> McpFuture<'a, Result<(), McpStoreError>>;

    fn get_task<'a>(
        &'a self,
        task_id: &'a str,
    ) -> McpFuture<'a, Result<Option<TaskRecord>, McpStoreError>>;

    fn list_active_tasks<'a>(
        &'a self,
        due_before_ms: Option<u64>,
    ) -> McpFuture<'a, Result<Vec<TaskRecord>, McpStoreError>>;
}

pub trait McpEventSink: Send + Sync {
    fn emit<'a>(&'a self, delivery: McpDelivery) -> McpFuture<'a, Result<(), McpSinkError>>;
}

pub trait WebhookSecretResolver: Send + Sync {
    fn secrets_for<'a>(
        &'a self,
        secret_ref: &'a str,
    ) -> McpFuture<'a, Result<Vec<String>, McpStoreError>>;

    fn pending_secrets<'a>(&'a self) -> McpFuture<'a, Result<Vec<String>, McpStoreError>>;
}

pub trait McpEventStream: MaybeSend {
    fn next<'a>(
        &'a mut self,
        idle_timeout: Option<Duration>,
    ) -> McpFuture<'a, Result<Option<EventStreamMessage>, McpTransportError>>;
}

pub trait McpTaskStream: MaybeSend {
    fn next<'a>(
        &'a mut self,
        idle_timeout: Option<Duration>,
    ) -> McpFuture<'a, Result<Option<DetailedTask>, McpTransportError>>;
}

pub trait McpTransport: Send + Sync {
    fn call_tool<'a>(
        &'a self,
        params: &'a CallToolParams,
    ) -> McpFuture<'a, Result<CallToolOutcome, McpTransportError>>;

    fn get_task<'a>(
        &'a self,
        task_id: &'a str,
    ) -> McpFuture<'a, Result<DetailedTask, McpTransportError>>;

    fn update_task<'a>(
        &'a self,
        params: &'a UpdateTaskParams,
    ) -> McpFuture<'a, Result<(), McpTransportError>>;

    fn cancel_task<'a>(&'a self, task_id: &'a str) -> McpFuture<'a, Result<(), McpTransportError>>;

    fn list_events<'a>(
        &'a self,
        cursor: Option<String>,
    ) -> McpFuture<'a, Result<ListEventsResult, McpTransportError>>;

    fn poll_events<'a>(
        &'a self,
        params: &'a PollEventsParams,
    ) -> McpFuture<'a, Result<PollEventsResult, McpTransportError>>;

    fn open_event_stream<'a>(
        &'a self,
        params: &'a StreamEventsParams,
    ) -> McpFuture<'a, Result<Box<dyn McpEventStream>, McpTransportError>>;

    fn subscribe_events<'a>(
        &'a self,
        params: &'a SubscribeEventsParams,
    ) -> McpFuture<'a, Result<SubscribeEventsResult, McpTransportError>>;

    fn unsubscribe_events<'a>(
        &'a self,
        params: &'a UnsubscribeEventsParams,
    ) -> McpFuture<'a, Result<(), McpTransportError>>;

    fn open_task_stream<'a>(
        &'a self,
        task_ids: &'a [String],
    ) -> McpFuture<'a, Result<Box<dyn McpTaskStream>, McpTransportError>>;
}

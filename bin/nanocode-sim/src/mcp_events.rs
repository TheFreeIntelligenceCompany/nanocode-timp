use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ops::Range,
    process::ExitCode,
    sync::{Arc, Mutex},
    time::Duration,
};

use nanocode_durability_core::{Migrated, Sql, SqlRow, SqlStatement, StoreError, StoreFuture};
use nanocode_mcp::{
    CallToolOutcome, CallToolParams, CallToolResult, DeliveryMode, DetailedTask, EventOccurrence,
    EventStreamMessage, EventsActiveParams, EventsErrorParams, EventsHeartbeatParams,
    EventsTerminatedParams, InputRequest, InputResponse, ListEventsResult, Message,
    PollEventsParams, PollEventsResult, RequestId, RpcError, Session, StreamEventsParams,
    StreamFrame, SubscribeEventsParams, SubscribeEventsResult, TaskMeta, TaskStatus,
    UnsubscribeEventsParams, UpdateTaskParams, WebhookHeaders, decode_event_stream_message,
    events::{
        WEBHOOK_TIMESTAMP_TOLERANCE_SECS, format_webhook_secret, sign_webhook, subscription_key,
    },
    protocol::{EVENTS_ACTIVE, EVENTS_EVENT, FORBIDDEN, JsonObject, SUBSCRIPTION_ID_META_KEY},
};
use nanocode_mcp_events::{
    ChannelSink, EventDriverConfig, McpDelivery, McpEventDriver, McpEventSink, McpEventStream,
    McpFuture, McpStateStore, McpTaskDriver, McpTaskStream, McpTransport, McpTransportError,
    MemoryMcpStore, NoopSink, SqlMcpStore, StaticSecretResolver, SubscriptionSpec,
    SubscriptionStatus, TaskCallResult, TaskDriverConfig, WebhookAck, delivery_to_wake,
    sim::{self as mcp_sim, Mutation as McpEventsMutation},
};
use nanocode_sync::{Atom, block_on};
use rusqlite::{Connection, types::ValueRef};
use serde_json::json;

use crate::rng::{FNV_OFFSET, Rng, fnv};

pub use mcp_sim::Mutation as McpEventsSimMutation;

const SERVER: &str = "sim-mcp";
const PRINCIPAL: &str = "tenant-a";
const EVENT_POLL: &str = "order.created";
const EVENT_PUSH: &str = "build.finished";
const EVENT_HOOK: &str = "incident.opened";

pub fn names() -> String {
    McpEventsMutation::ALL
        .iter()
        .map(|mutation| mutation.name())
        .collect::<Vec<_>>()
        .join("|")
}

#[derive(Clone, Copy, Debug, Default)]
pub struct McpEventsStats {
    pub seeds: u64,
    pub poll_events: u64,
    pub push_events: u64,
    pub webhook_events: u64,
    pub tasks_completed: u64,
    pub tasks_cancelled: u64,
    pub sql_rows: u64,
}

impl McpEventsStats {
    pub const fn add(&mut self, other: &Self) {
        self.seeds += other.seeds;
        self.poll_events += other.poll_events;
        self.push_events += other.push_events;
        self.webhook_events += other.webhook_events;
        self.tasks_completed += other.tasks_completed;
        self.tasks_cancelled += other.tasks_cancelled;
        self.sql_rows += other.sql_rows;
    }
}

struct SimSqlite {
    conn: Mutex<Connection>,
}

impl SimSqlite {
    fn open() -> Result<Self, StoreError> {
        let conn =
            Connection::open_in_memory().map_err(|error| StoreError::Backend(error.to_string()))?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }
}

impl Sql for SimSqlite {
    fn transaction<'a>(
        &'a self,
        _operation: &'static str,
        statements: &'a [SqlStatement<'a>],
    ) -> StoreFuture<'a, Result<Vec<Vec<SqlRow>>, StoreError>> {
        let result = (|| -> Result<Vec<Vec<SqlRow>>, StoreError> {
            let mut conn = self
                .conn
                .lock()
                .map_err(|_| StoreError::Backend("sqlite mutex poisoned".to_owned()))?;
            let tx = conn
                .transaction()
                .map_err(|error| StoreError::Backend(error.to_string()))?;
            let mut all = Vec::with_capacity(statements.len());
            for stmt in statements {
                let mut prepared = tx
                    .prepare(stmt.sql)
                    .map_err(|error| StoreError::Backend(format!("{error} ({})", stmt.sql)))?;
                let cols = prepared.column_count();
                let mut rows_out = Vec::new();
                let mut rows = prepared
                    .query(rusqlite::params_from_iter(stmt.params.iter().copied()))
                    .map_err(|error| StoreError::Backend(format!("{error} ({})", stmt.sql)))?;
                while let Some(row) = rows
                    .next()
                    .map_err(|error| StoreError::Backend(error.to_string()))?
                {
                    let mut out = Vec::with_capacity(cols);
                    for idx in 0..cols {
                        let cell = match row
                            .get_ref(idx)
                            .map_err(|error| StoreError::Backend(error.to_string()))?
                        {
                            ValueRef::Null => None,
                            ValueRef::Integer(value) => Some(value.to_string()),
                            ValueRef::Real(value) => Some(value.to_string()),
                            ValueRef::Text(bytes) => {
                                Some(String::from_utf8_lossy(bytes).into_owned())
                            }
                            ValueRef::Blob(bytes) => {
                                Some(String::from_utf8_lossy(bytes).into_owned())
                            }
                        };
                        out.push(cell);
                    }
                    rows_out.push(out);
                }
                all.push(rows_out);
            }
            tx.commit()
                .map_err(|error| StoreError::Backend(error.to_string()))?;
            Ok(all)
        })();
        Box::pin(async move { result })
    }

    fn call_bound(&self) -> Option<Duration> {
        None
    }
}

#[derive(Clone, Default)]
struct FakeServerState {
    poll_batches: VecDeque<Result<PollEventsResult, McpTransportError>>,
    stream_frames: VecDeque<VecDeque<EventStreamMessage>>,
    tasks: BTreeMap<String, VecDeque<DetailedTask>>,
    task_updates_received: Vec<(String, BTreeSet<String>)>,
    cancelled_tasks: BTreeSet<String>,
    webhook_sub_id: String,
    last_poll_cursors: Vec<Option<String>>,
    last_stream_cursors: Vec<Option<String>>,
}

struct FakeTransport {
    state: Atom<FakeServerState>,
}

impl FakeTransport {
    fn new(webhook_sub_id: String) -> Self {
        Self {
            state: Atom::new(FakeServerState {
                webhook_sub_id,
                ..FakeServerState::default()
            }),
        }
    }
}

struct FakeEventStream {
    frames: VecDeque<EventStreamMessage>,
}

impl McpEventStream for FakeEventStream {
    fn next<'a>(
        &'a mut self,
        _idle_timeout: Option<Duration>,
    ) -> McpFuture<'a, Result<Option<EventStreamMessage>, McpTransportError>> {
        let item = self.frames.pop_front();
        Box::pin(async move { Ok(item) })
    }
}

struct EmptyTaskStream;

impl McpTaskStream for EmptyTaskStream {
    fn next<'a>(
        &'a mut self,
        _idle_timeout: Option<Duration>,
    ) -> McpFuture<'a, Result<Option<DetailedTask>, McpTransportError>> {
        Box::pin(async { Ok(None) })
    }
}

impl McpTransport for FakeTransport {
    fn call_tool<'a>(
        &'a self,
        params: &'a CallToolParams,
    ) -> McpFuture<'a, Result<CallToolOutcome, McpTransportError>> {
        let name = params.name.clone();
        Box::pin(async move {
            if name == "sync_tool" {
                return Ok(CallToolOutcome::Complete(CallToolResult {
                    content: Vec::new(),
                    structured_content: Some(json!({"ok": true})),
                    is_error: Some(false),
                    meta: None,
                }));
            }
            let task_id = format!("task-{name}");
            let first = self
                .state
                .update(|state| state.tasks.get_mut(&task_id).and_then(VecDeque::pop_front));
            match first {
                Some(task) => Ok(CallToolOutcome::Task(task)),
                None => Err(McpTransportError::Protocol(format!(
                    "missing task {task_id}"
                ))),
            }
        })
    }

    fn get_task<'a>(
        &'a self,
        task_id: &'a str,
    ) -> McpFuture<'a, Result<DetailedTask, McpTransportError>> {
        let task_id = task_id.to_owned();
        Box::pin(async move {
            let next = self
                .state
                .update(|state| state.tasks.get_mut(&task_id).and_then(VecDeque::pop_front));
            next.ok_or_else(|| McpTransportError::Protocol(format!("no next state for {task_id}")))
        })
    }

    fn update_task<'a>(
        &'a self,
        params: &'a UpdateTaskParams,
    ) -> McpFuture<'a, Result<(), McpTransportError>> {
        let id = params.task_id.clone();
        let keys: BTreeSet<String> = params.input_responses.keys().cloned().collect();
        Box::pin(async move {
            self.state.update(|state| {
                state.task_updates_received.push((id.clone(), keys.clone()));
            });
            Ok(())
        })
    }

    fn cancel_task<'a>(&'a self, task_id: &'a str) -> McpFuture<'a, Result<(), McpTransportError>> {
        let task_id = task_id.to_owned();
        Box::pin(async move {
            self.state.update(|state| {
                state.cancelled_tasks.insert(task_id.clone());
            });
            Ok(())
        })
    }

    fn list_events<'a>(
        &'a self,
        _cursor: Option<String>,
    ) -> McpFuture<'a, Result<ListEventsResult, McpTransportError>> {
        Box::pin(async {
            Ok(ListEventsResult {
                events: Vec::new(),
                next_cursor: None,
            })
        })
    }

    fn poll_events<'a>(
        &'a self,
        params: &'a PollEventsParams,
    ) -> McpFuture<'a, Result<PollEventsResult, McpTransportError>> {
        let cursor = params.cursor.clone();
        Box::pin(async move {
            let next = self.state.update(|state| {
                state.last_poll_cursors.push(cursor.clone());
                state.poll_batches.pop_front()
            });
            next.unwrap_or_else(|| {
                Ok(PollEventsResult {
                    events: Vec::new(),
                    cursor,
                    truncated: false,
                    has_more: false,
                    next_poll_ms: Some(1_000),
                })
            })
        })
    }

    fn open_event_stream<'a>(
        &'a self,
        params: &'a StreamEventsParams,
    ) -> McpFuture<'a, Result<Box<dyn McpEventStream>, McpTransportError>> {
        let cursor = params.cursor.clone();
        Box::pin(async move {
            let frames = self.state.update(|state| {
                state.last_stream_cursors.push(cursor.clone());
                state.stream_frames.pop_front().unwrap_or_default()
            });
            Ok(Box::new(FakeEventStream { frames }) as Box<dyn McpEventStream>)
        })
    }

    fn subscribe_events<'a>(
        &'a self,
        params: &'a SubscribeEventsParams,
    ) -> McpFuture<'a, Result<SubscribeEventsResult, McpTransportError>> {
        let cursor = params.cursor.clone();
        Box::pin(async move {
            let id = self.state.read(|state| state.webhook_sub_id.clone());
            Ok(SubscribeEventsResult {
                id,
                refresh_before: Some("2026-12-03T18:00:00Z".to_owned()),
                cursor: cursor.or_else(|| Some("wh_cur_0".to_owned())),
                truncated: false,
                delivery_status: None,
            })
        })
    }

    fn unsubscribe_events<'a>(
        &'a self,
        _params: &'a UnsubscribeEventsParams,
    ) -> McpFuture<'a, Result<(), McpTransportError>> {
        Box::pin(async { Ok(()) })
    }

    fn open_task_stream<'a>(
        &'a self,
        _task_ids: &'a [String],
    ) -> McpFuture<'a, Result<Box<dyn McpTaskStream>, McpTransportError>> {
        Box::pin(async { Ok(Box::new(EmptyTaskStream) as Box<dyn McpTaskStream>) })
    }
}

struct Outcome {
    digest: u64,
    wrong: Option<String>,
    stats: McpEventsStats,
}

fn run_seed(seed: u64, mutation: McpEventsMutation, _verbose: bool) -> Outcome {
    crate::host::enter(seed, &crate::executor::Clock::new());
    mcp_sim::mutate(mutation);
    let result = std::panic::catch_unwind(|| block_on(simulate(seed)));
    mcp_sim::mutate(McpEventsMutation::None);
    match result {
        Ok(Ok((digest, stats))) => Outcome {
            digest,
            wrong: None,
            stats,
        },
        Ok(Err(wrong)) => Outcome {
            digest: 0,
            wrong: Some(wrong),
            stats: McpEventsStats::default(),
        },
        Err(panic) => Outcome {
            digest: 0,
            wrong: Some(format!(
                "panic: {}",
                panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_owned()))
                    .unwrap_or_default()
            )),
            stats: McpEventsStats::default(),
        },
    }
}

async fn simulate(seed: u64) -> Result<(u64, McpEventsStats), String> {
    let mut rng = Rng::derive(seed, "mcp_events");
    let mut stats = McpEventsStats {
        seeds: 1,
        ..McpEventsStats::default()
    };
    let use_sql = rng.draw().is_multiple_of(2);
    let store: Arc<dyn McpStateStore> = if use_sql {
        let sqlite = Arc::new(SimSqlite::open().map_err(|error| error.to_string())?);
        let migrated = Migrated::migrate(
            sqlite.as_ref(),
            SqlMcpStore::<dyn Sql>::SCHEMA.component,
            SqlMcpStore::<dyn Sql>::SCHEMA.migrations,
        )
        .await
        .map_err(|error| error.to_string())?;
        Arc::new(SqlMcpStore::new(sqlite, &migrated).with_notify(false))
    } else {
        Arc::new(MemoryMcpStore::new())
    };
    let (sink, mut deliveries) = ChannelSink::new(256);
    let sink = Arc::new(sink);
    let mut raw_secret_a = [0_u8; 32];
    let mut raw_secret_b = [0_u8; 32];
    for byte in &mut raw_secret_a {
        *byte = (rng.draw() & 0xff) as u8;
    }
    for byte in &mut raw_secret_b {
        *byte = (rng.draw() & 0xff) as u8;
    }
    let secret_a = format_webhook_secret(&raw_secret_a).map_err(|error| error.to_string())?;
    let secret_b = format_webhook_secret(&raw_secret_b).map_err(|error| error.to_string())?;
    let resolver = Arc::new(StaticSecretResolver::new());
    resolver.register("sec-ref-1", vec![secret_b.clone(), secret_a.clone()]);
    resolver.add_pending(secret_a.clone());

    let transport = FakeTransport::new(format!("sub_wh_{seed}"));
    let now_ms = nanocode_platform::unix_millis();
    let now_secs = (now_ms / 1_000) as i64;

    let event_driver = McpEventDriver::new(
        Arc::clone(&store),
        Arc::clone(&sink) as Arc<dyn nanocode_mcp_events::McpEventSink>,
        EventDriverConfig::default(),
    )
    .with_secret_resolver(
        Arc::clone(&resolver) as Arc<dyn nanocode_mcp_events::WebhookSecretResolver>
    );

    check_poll(
        &event_driver,
        &store,
        &transport,
        &mut rng,
        now_ms,
        &mut stats,
    )
    .await?;
    check_push(&event_driver, &store, &transport, now_ms, &mut stats).await?;
    check_webhook(
        &event_driver,
        &store,
        &transport,
        &secret_a,
        &secret_b,
        now_secs,
        now_ms,
        &mut stats,
    )
    .await?;
    check_tasks(&store, &sink, &transport, now_ms, &mut stats).await?;
    check_session_stream_demux().await?;

    let tailed = store
        .tail_events(0, 500)
        .await
        .map_err(|error| error.to_string())?;
    stats.sql_rows = tailed.len() as u64;
    let mut seen_ids = BTreeSet::new();
    let mut digest = FNV_OFFSET;
    let mut last_seq = 0_u64;
    for row in &tailed {
        if row.seq <= last_seq {
            return Err(format!(
                "non-monotonic nc_events seq {} <= {last_seq}",
                row.seq
            ));
        }
        last_seq = row.seq;
        if !seen_ids.insert((row.subscription_key.clone(), row.event_id.clone())) {
            return Err(format!(
                "duplicate event persisted: ({}, {})",
                row.subscription_key, row.event_id
            ));
        }
        digest = fnv(digest, row.subscription_key.as_bytes());
        digest = fnv(digest, row.event_id.as_bytes());
    }
    store
        .commit_cursor("sim-reader", last_seq, now_ms)
        .await
        .map_err(|error| error.to_string())?;
    let cursor_read = store
        .read_cursor("sim-reader")
        .await
        .map_err(|error| error.to_string())?;
    if cursor_read != last_seq {
        return Err(format!("reader cursor {cursor_read} != {last_seq}"));
    }

    let mut delivered_events = BTreeSet::new();
    while let Ok(delivery) = deliveries.try_recv() {
        let wake = delivery_to_wake(&delivery).map_err(|error| error.to_string())?;
        digest = fnv(digest, wake.topic.as_bytes());
        if let McpDelivery::Event {
            subscription_key,
            occurrence,
            ..
        } = delivery
            && !delivered_events.insert((subscription_key.clone(), occurrence.event_id.clone()))
        {
            return Err(format!(
                "duplicate event delivered to sink: ({subscription_key}, {})",
                occurrence.event_id
            ));
        }
    }
    Ok((digest, stats))
}

async fn check_poll(
    driver: &McpEventDriver,
    store: &Arc<dyn McpStateStore>,
    transport: &FakeTransport,
    rng: &mut Rng,
    now_ms: u64,
    stats: &mut McpEventsStats,
) -> Result<(), String> {
    let spec = SubscriptionSpec {
        server: SERVER.to_owned(),
        principal: PRINCIPAL.to_owned(),
        event_name: EVENT_POLL.to_owned(),
        arguments: JsonObject::new(),
        mode: DeliveryMode::Poll,
        webhook_url: None,
        secret_ref: None,
        max_age_ms: Some(60_000),
        ttl_ms: None,
        heartbeat_ms: None,
    };
    let sub = driver
        .subscribe(transport, &spec, now_ms)
        .await
        .map_err(|error| error.to_string())?;
    let expected_key = subscription_key(SERVER, PRINCIPAL, EVENT_POLL, &JsonObject::new());
    if sub.sub_key != expected_key {
        return Err(format!("unexpected sub_key {}", sub.sub_key));
    }
    let claimed = store
        .claim_subscription_lease(&sub.sub_key, "node-1", now_ms, 5_000)
        .await
        .map_err(|error| error.to_string())?;
    let stolen = store
        .claim_subscription_lease(&sub.sub_key, "node-2", now_ms + 1_000, 5_000)
        .await
        .map_err(|error| error.to_string())?;
    if !claimed || stolen {
        return Err(format!(
            "lease fencing failed: claimed={claimed} stolen={stolen}"
        ));
    }
    let count = 2 + (rng.draw() % 3) as usize;
    let mut batch1 = Vec::with_capacity(count);
    for idx in 0..count {
        batch1.push(EventOccurrence {
            event_id: format!("poll_evt_{idx}"),
            name: EVENT_POLL.to_owned(),
            timestamp: "2026-12-03T16:00:00Z".to_owned(),
            data: json!({"idx": idx}),
            cursor: None,
            meta: None,
        });
    }
    let dup = batch1[0].clone();
    transport.state.update(|state| {
        state.poll_batches.push_back(Ok(PollEventsResult {
            events: batch1.clone(),
            cursor: Some("p_cur_1".to_owned()),
            truncated: false,
            has_more: true,
            next_poll_ms: Some(2_000),
        }));
        state.poll_batches.push_back(Ok(PollEventsResult {
            events: vec![dup.clone()],
            cursor: Some("p_cur_2".to_owned()),
            truncated: true,
            has_more: false,
            next_poll_ms: Some(2_000),
        }));
        state.poll_batches.push_back(Ok(PollEventsResult {
            events: Vec::new(),
            cursor: Some("p_cur_3".to_owned()),
            truncated: false,
            has_more: false,
            next_poll_ms: Some(2_000),
        }));
        state
            .poll_batches
            .push_back(Err(McpTransportError::Rpc(RpcError::new(
                FORBIDDEN, "revoked",
            ))));
    });
    let delivered = driver
        .poll_once(transport, &sub.sub_key, Some(60_000), Some(10), now_ms)
        .await
        .map_err(|error| error.to_string())?;
    if delivered != count as u32 {
        return Err(format!(
            "poll delivered {delivered} events, expected {count} (duplicate was not deduped)"
        ));
    }
    stats.poll_events += u64::from(delivered);
    let _ = driver
        .poll_once(
            transport,
            &sub.sub_key,
            Some(60_000),
            Some(10),
            now_ms + 2_000,
        )
        .await
        .map_err(|error| error.to_string())?;
    let after_quiet = store
        .get_subscription(&sub.sub_key)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "missing poll subscription".to_owned())?;
    if after_quiet.cursor.as_deref() != Some("p_cur_3") {
        return Err(format!(
            "quiet poll did not advance cursor: {:?}",
            after_quiet.cursor
        ));
    }
    let _ = driver
        .poll_once(
            transport,
            &sub.sub_key,
            Some(60_000),
            Some(10),
            now_ms + 4_000,
        )
        .await
        .map_err(|error| error.to_string())?;
    let terminated = store
        .get_subscription(&sub.sub_key)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "missing terminated subscription".to_owned())?;
    if terminated.status != SubscriptionStatus::Terminated {
        return Err("forbidden poll did not terminate subscription".to_owned());
    }
    Ok(())
}

async fn check_push(
    driver: &McpEventDriver,
    store: &Arc<dyn McpStateStore>,
    transport: &FakeTransport,
    now_ms: u64,
    stats: &mut McpEventsStats,
) -> Result<(), String> {
    let spec = SubscriptionSpec {
        server: SERVER.to_owned(),
        principal: PRINCIPAL.to_owned(),
        event_name: EVENT_PUSH.to_owned(),
        arguments: JsonObject::new(),
        mode: DeliveryMode::Push,
        webhook_url: None,
        secret_ref: None,
        max_age_ms: None,
        ttl_ms: None,
        heartbeat_ms: Some(5_000),
    };
    let sub = driver
        .subscribe(transport, &spec, now_ms)
        .await
        .map_err(|error| error.to_string())?;
    let mut stream1 = VecDeque::new();
    stream1.push_back(EventStreamMessage::Active(EventsActiveParams {
        cursor: Some("s_cur_0".to_owned()),
        truncated: false,
        heartbeat_ms: Some(5_000),
        meta: None,
    }));
    stream1.push_back(EventStreamMessage::Event(EventOccurrence {
        event_id: "push_evt_1".to_owned(),
        name: EVENT_PUSH.to_owned(),
        timestamp: "2026-12-03T16:01:00Z".to_owned(),
        data: json!({"status": "green"}),
        cursor: Some("s_cur_1".to_owned()),
        meta: None,
    }));
    stream1.push_back(EventStreamMessage::Error(EventsErrorParams {
        error: RpcError::new(-32603, "transient"),
        meta: None,
    }));
    stream1.push_back(EventStreamMessage::Heartbeat(EventsHeartbeatParams {
        cursor: Some("s_cur_2".to_owned()),
        meta: None,
    }));
    stream1.push_back(EventStreamMessage::Closed);

    let mut stream2 = VecDeque::new();
    stream2.push_back(EventStreamMessage::Active(EventsActiveParams {
        cursor: Some("s_cur_2".to_owned()),
        truncated: false,
        heartbeat_ms: Some(5_000),
        meta: None,
    }));
    stream2.push_back(EventStreamMessage::Event(EventOccurrence {
        event_id: "push_evt_1".to_owned(),
        name: EVENT_PUSH.to_owned(),
        timestamp: "2026-12-03T16:01:00Z".to_owned(),
        data: json!({"status": "green"}),
        cursor: Some("s_cur_2".to_owned()),
        meta: None,
    }));
    stream2.push_back(EventStreamMessage::Terminated(EventsTerminatedParams {
        error: RpcError::new(FORBIDDEN, "ended"),
        meta: None,
    }));

    transport.state.update(|state| {
        state.stream_frames.push_back(stream1.clone());
        state.stream_frames.push_back(stream2.clone());
    });
    let first = driver
        .drive_stream_once(transport, &sub.sub_key, None)
        .await
        .map_err(|error| error.to_string())?;
    if first != 1 {
        return Err(format!("push stream 1 delivered {first}, expected 1"));
    }
    let after_hb = store
        .get_subscription(&sub.sub_key)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "missing push subscription".to_owned())?;
    if after_hb.cursor.as_deref() != Some("s_cur_2") {
        return Err(format!(
            "heartbeat did not advance persisted cursor: {:?}",
            after_hb.cursor
        ));
    }
    let second = driver
        .drive_stream_once(transport, &sub.sub_key, None)
        .await
        .map_err(|error| error.to_string())?;
    if second != 0 {
        return Err(format!("replayed push event delivered {second} duplicates"));
    }
    let resumed_cursor = transport
        .state
        .read(|state| state.last_stream_cursors.last().cloned().flatten());
    if resumed_cursor.as_deref() != Some("s_cur_2") {
        return Err(format!(
            "stream did not resume at s_cur_2: {resumed_cursor:?}"
        ));
    }
    stats.push_events += u64::from(first);
    Ok(())
}

#[expect(clippy::too_many_arguments, reason = "simulator check helper")]
async fn check_webhook(
    driver: &McpEventDriver,
    store: &Arc<dyn McpStateStore>,
    transport: &FakeTransport,
    secret_a: &str,
    secret_b: &str,
    now_secs: i64,
    now_ms: u64,
    stats: &mut McpEventsStats,
) -> Result<(), String> {
    let challenge_body = br#"{"type":"verification","challenge":"nonce_42"}"#;
    let challenge_sig = sign_webhook(secret_a, "msg_ver_1", now_secs, challenge_body)
        .map_err(|error| error.to_string())?;
    let challenge_headers = WebhookHeaders {
        webhook_id: "msg_ver_1",
        webhook_timestamp: &now_secs.to_string(),
        webhook_signature: &challenge_sig,
        subscription_id: "unregistered_id",
    };
    let ack = driver
        .ingest_webhook(&challenge_headers, challenge_body, now_secs)
        .await
        .map_err(|error| error.to_string())?;
    if ack != WebhookAck::Challenge("nonce_42".to_owned()) {
        return Err(format!("verification handshake failed: {ack:?}"));
    }

    let spec = SubscriptionSpec {
        server: SERVER.to_owned(),
        principal: PRINCIPAL.to_owned(),
        event_name: EVENT_HOOK.to_owned(),
        arguments: JsonObject::new(),
        mode: DeliveryMode::Webhook,
        webhook_url: Some("https://hooks.example.com/mcp".to_owned()),
        secret_ref: Some("sec-ref-1".to_owned()),
        max_age_ms: None,
        ttl_ms: Some(Some(3_600_000)),
        heartbeat_ms: None,
    };
    let sub = driver
        .subscribe(transport, &spec, now_ms)
        .await
        .map_err(|error| error.to_string())?;
    let webhook_id = sub
        .webhook_id
        .clone()
        .ok_or_else(|| "webhook subscribe returned no id".to_owned())?;

    let event_body = serde_json::to_vec(&json!({
        "eventId": "wh_evt_1",
        "name": EVENT_HOOK,
        "timestamp": "2026-12-03T16:02:00Z",
        "data": {"severity": "P1"},
        "cursor": "wh_cur_1"
    }))
    .map_err(|error| error.to_string())?;
    let forged_headers = WebhookHeaders {
        webhook_id: "msg_forged",
        webhook_timestamp: &now_secs.to_string(),
        webhook_signature: "v1,AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
        subscription_id: &webhook_id,
    };
    if driver
        .ingest_webhook(&forged_headers, &event_body, now_secs)
        .await
        .is_ok()
    {
        return Err("forged webhook signature was accepted".to_owned());
    }
    let stale_ts = (now_secs - (WEBHOOK_TIMESTAMP_TOLERANCE_SECS as i64) - 60).to_string();
    let stale_sig = sign_webhook(
        secret_b,
        "msg_stale",
        stale_ts.parse().unwrap_or(0),
        &event_body,
    )
    .map_err(|error| error.to_string())?;
    let stale_headers = WebhookHeaders {
        webhook_id: "msg_stale",
        webhook_timestamp: &stale_ts,
        webhook_signature: &stale_sig,
        subscription_id: &webhook_id,
    };
    if driver
        .ingest_webhook(&stale_headers, &event_body, now_secs)
        .await
        .is_ok()
    {
        return Err("stale webhook timestamp was accepted".to_owned());
    }

    let sig_a = sign_webhook(secret_a, "msg_1", now_secs, &event_body)
        .map_err(|error| error.to_string())?;
    let dual_sig = format!("v1,invalidSig== {sig_a}");
    let valid_headers = WebhookHeaders {
        webhook_id: "msg_1",
        webhook_timestamp: &now_secs.to_string(),
        webhook_signature: &dual_sig,
        subscription_id: &webhook_id,
    };
    let wrong_server = driver
        .ingest_webhook_for_server(Some("other-server"), &valid_headers, &event_body, now_secs)
        .await
        .map_err(|error| error.to_string())?;
    if wrong_server != WebhookAck::UnknownSubscription {
        return Err(format!(
            "webhook accepted for mismatched server: {wrong_server:?}"
        ));
    }
    let accepted = driver
        .ingest_webhook_for_server(Some(SERVER), &valid_headers, &event_body, now_secs)
        .await
        .map_err(|error| error.to_string())?;
    if !matches!(accepted, WebhookAck::Accepted { .. }) {
        return Err(format!("valid webhook rejected: {accepted:?}"));
    }
    let dup_ack = driver
        .ingest_webhook(&valid_headers, &event_body, now_secs)
        .await
        .map_err(|error| error.to_string())?;
    if dup_ack != WebhookAck::Duplicate {
        return Err(format!("duplicate webhook not deduped: {dup_ack:?}"));
    }
    let persisted = store
        .get_subscription(&sub.sub_key)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "missing webhook subscription".to_owned())?;
    if persisted.cursor.as_deref() != Some("wh_cur_1") {
        return Err(format!(
            "webhook cursor not persisted: {:?}",
            persisted.cursor
        ));
    }
    driver
        .unsubscribe_webhook(transport, &sub.sub_key)
        .await
        .map_err(|error| error.to_string())?;
    stats.webhook_events += 1;
    Ok(())
}

async fn check_tasks(
    store: &Arc<dyn McpStateStore>,
    sink: &Arc<ChannelSink>,
    transport: &FakeTransport,
    now_ms: u64,
    stats: &mut McpEventsStats,
) -> Result<(), String> {
    let meta = |updated: &str| TaskMeta {
        task_id: "task-slow_tool".to_owned(),
        status_message: Some("running".to_owned()),
        created_at: "2026-12-03T16:00:00Z".to_owned(),
        last_updated_at: updated.to_owned(),
        ttl_ms: Some(60_000),
        poll_interval_ms: Some(1_000),
    };
    let mut input_requests = BTreeMap::new();
    input_requests.insert(
        "req-1".to_owned(),
        InputRequest {
            method: "elicitation/create".to_owned(),
            params: Some(json!({"message": "approve"})),
        },
    );
    let completed = DetailedTask::Completed {
        meta: meta("2026-12-03T16:00:05Z"),
        result: json!({
            "content": [{"type": "text", "text": "done"}],
            "isError": false
        }),
    };
    transport.state.update(|state| {
        let mut seq = VecDeque::new();
        seq.push_back(DetailedTask::Working {
            meta: meta("2026-12-03T16:00:00Z"),
        });
        seq.push_back(DetailedTask::InputRequired {
            meta: meta("2026-12-03T16:00:01Z"),
            input_requests: input_requests.clone(),
        });
        seq.push_back(DetailedTask::InputRequired {
            meta: meta("2026-12-03T16:00:02Z"),
            input_requests: input_requests.clone(),
        });
        seq.push_back(completed.clone());
        seq.push_back(DetailedTask::Working {
            meta: meta("2026-12-03T16:00:06Z"),
        });
        state.tasks.insert("task-slow_tool".to_owned(), seq);

        let mut cancel_seq = VecDeque::new();
        cancel_seq.push_back(DetailedTask::Working {
            meta: TaskMeta {
                task_id: "task-cancel_tool".to_owned(),
                status_message: None,
                created_at: "2026-12-03T16:00:00Z".to_owned(),
                last_updated_at: "2026-12-03T16:00:00Z".to_owned(),
                ttl_ms: Some(60_000),
                poll_interval_ms: Some(1_000),
            },
        });
        state
            .tasks
            .insert("task-cancel_tool".to_owned(), cancel_seq);
    });

    let driver = McpTaskDriver::new(
        Arc::clone(store),
        Arc::clone(sink) as Arc<dyn nanocode_mcp_events::McpEventSink>,
        TaskDriverConfig::default(),
    );
    let sync_out = driver
        .start_or_await_tool_call(
            transport,
            SERVER,
            "scope-1",
            "call-sync",
            &CallToolParams::new("sync_tool"),
        )
        .await
        .map_err(|error| error.to_string())?;
    if !matches!(sync_out, TaskCallResult::Completed(_)) {
        return Err(format!("sync tool did not complete: {sync_out:?}"));
    }

    let started = driver
        .start_or_await_tool_call(
            transport,
            SERVER,
            "scope-1",
            "call-1",
            &CallToolParams::new("slow_tool"),
        )
        .await
        .map_err(|error| error.to_string())?;
    if !matches!(started, TaskCallResult::Pending(_)) {
        return Err(format!("expected Pending task, got {started:?}"));
    }

    let first_poll = driver
        .poll_task(transport, "task-slow_tool", now_ms + 1_000)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "missing task".to_owned())?;
    if first_poll.task.status() != TaskStatus::InputRequired {
        return Err(format!(
            "expected input_required, got {}",
            first_poll.task.status()
        ));
    }
    let mut responses = BTreeMap::new();
    responses.insert(
        "req-1".to_owned(),
        InputResponse::ok(json!({"action": "accept"})),
    );
    driver
        .submit_task_input(transport, "task-slow_tool", responses, now_ms + 1_500)
        .await
        .map_err(|error| error.to_string())?;

    let second_poll = driver
        .poll_task(transport, "task-slow_tool", now_ms + 2_000)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "missing task after second poll".to_owned())?;
    let tracker = nanocode_mcp::TaskTracker::restore(
        second_poll.task.clone(),
        second_poll.answered_keys.clone(),
        1_000,
        second_poll.next_poll_ms,
        second_poll.ttl_deadline_ms,
    );
    if !tracker.pending_input_requests().is_empty() {
        return Err("already answered inputRequest resurfaced on repeat poll".to_owned());
    }

    let finished = driver
        .poll_task(transport, "task-slow_tool", now_ms + 3_000)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "missing finished task".to_owned())?;
    if finished.task.status() != TaskStatus::Completed {
        return Err(format!(
            "expected completed, got {}",
            finished.task.status()
        ));
    }
    let after_terminal = driver
        .poll_task(transport, "task-slow_tool", now_ms + 4_000)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "missing terminal task".to_owned())?;
    if after_terminal.task.status() != TaskStatus::Completed {
        return Err(format!(
            "terminal task regressed to {}",
            after_terminal.task.status()
        ));
    }
    let task_events = store
        .tail_events(0, 256)
        .await
        .map_err(|error| error.to_string())?;
    let completed_event = task_events
        .iter()
        .rev()
        .find(|row| row.subscription_key == "task:task-slow_tool")
        .ok_or_else(|| "missing persisted task update event".to_owned())?;
    if completed_event.payload["scope"] != "scope-1"
        || completed_event.payload["toolName"] != "slow_tool"
    {
        return Err(format!(
            "task event payload missing scope/toolName: {}",
            completed_event.payload
        ));
    }
    NoopSink
        .emit(McpDelivery::TaskUpdated {
            seq: Some(completed_event.seq),
            scope: "scope-1".to_owned(),
            call_id: "call-1".to_owned(),
            server: SERVER.to_owned(),
            task: finished.task.clone(),
        })
        .await
        .map_err(|error| error.to_string())?;
    stats.tasks_completed += 1;

    let _ = driver
        .start_or_await_tool_call(
            transport,
            SERVER,
            "scope-1",
            "call-cancel",
            &CallToolParams::new("cancel_tool"),
        )
        .await
        .map_err(|error| error.to_string())?;
    let cancelled = driver
        .cancel_task(transport, "task-cancel_tool", now_ms + 5_000)
        .await
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "missing cancelled task".to_owned())?;
    if cancelled.task.status() != TaskStatus::Cancelled {
        return Err("task cancel did not transition to cancelled".to_owned());
    }
    stats.tasks_cancelled += 1;
    Ok(())
}

async fn check_session_stream_demux() -> Result<(), String> {
    let (session, _outgoing, inbound) = Session::new();
    let mut stream = session
        .stream_events(&StreamEventsParams {
            name: EVENT_PUSH.to_owned(),
            arguments: JsonObject::new(),
            cursor: None,
            max_age_ms: None,
            heartbeat_ms: Some(5_000),
        })
        .map_err(|error| error.to_string())?;
    let sub_id = stream.id().clone();
    let delivered_active = inbound.deliver(Message::Notification {
        method: EVENTS_ACTIVE.to_owned(),
        params: Some(json!({
            "cursor": "c0",
            "truncated": false,
            "heartbeatMs": 5000,
            "_meta": { SUBSCRIPTION_ID_META_KEY: sub_id }
        })),
    });
    let delivered_event = inbound.deliver(Message::Notification {
        method: EVENTS_EVENT.to_owned(),
        params: Some(json!({
            "eventId": "demux-1",
            "name": EVENT_PUSH,
            "timestamp": "2026-12-03T16:00:00Z",
            "data": {"ok": true},
            "cursor": "c1",
            "_meta": { SUBSCRIPTION_ID_META_KEY: sub_id }
        })),
    });
    let _ = inbound.deliver(Message::Response {
        id: RequestId::Number(0),
        result: json!({"resultType": "complete"}),
    });
    if !delivered_active || !delivered_event {
        return Err("inbound session notification delivery returned false".to_owned());
    }
    let first = stream
        .next()
        .await
        .ok_or_else(|| "missing active frame".to_owned())?;
    let StreamFrame::Notification(notif) = first else {
        return Err("expected notification frame for active".to_owned());
    };
    let decoded = decode_event_stream_message(&notif).map_err(|error| error.to_string())?;
    if !matches!(decoded, Some(EventStreamMessage::Active(_))) {
        return Err(format!("expected Active, got {decoded:?}"));
    }
    let second = stream
        .next()
        .await
        .ok_or_else(|| "missing event frame".to_owned())?;
    let StreamFrame::Notification(notif) = second else {
        return Err("expected notification frame for event".to_owned());
    };
    let decoded = decode_event_stream_message(&notif).map_err(|error| error.to_string())?;
    if !matches!(decoded, Some(EventStreamMessage::Event(_))) {
        return Err(format!("expected Event, got {decoded:?}"));
    }
    Ok(())
}

pub fn judge(
    seed: u64,
    mutation: McpEventsMutation,
    twice: bool,
    verbose: bool,
    totals: &mut McpEventsStats,
) -> Option<String> {
    let first = run_seed(seed, mutation, verbose);
    totals.add(&first.stats);
    if verbose {
        println!(
            "seed {seed} digest {:016x} stats={:?}",
            first.digest, first.stats
        );
    }
    if first.wrong.is_some() || !twice {
        return first.wrong;
    }
    let second = run_seed(seed, mutation, false);
    (second.digest != first.digest || second.wrong.is_some()).then(|| {
        format!(
            "nondeterminism: digest {:016x} then {:016x}",
            first.digest, second.digest
        )
    })
}

pub fn replay(seed: u64, mutation: McpEventsMutation) -> String {
    let mut command = format!("nanocode-sim --scenario mcp_events --seed {seed}");
    if mutation != McpEventsMutation::None {
        command.push_str(" --mutation ");
        command.push_str(mutation.name());
    }
    command
}

pub fn report(
    seeds: &Range<u64>,
    passed: u64,
    failed: u64,
    twice: bool,
    mutation: McpEventsMutation,
    totals: &McpEventsStats,
) -> ExitCode {
    println!(
        "RESULT seeds={}..{} scenario=mcp_events mutation={} passed={passed} failed={failed} twice={twice} stats={totals:?}",
        seeds.start,
        seeds.end,
        mutation.name()
    );
    match mutation {
        McpEventsMutation::None if failed == 0 => ExitCode::SUCCESS,
        McpEventsMutation::None => ExitCode::FAILURE,
        _ if failed > 0 => {
            println!("MUTATION {} caught by {failed} seeds", mutation.name());
            ExitCode::SUCCESS
        }
        _ => {
            println!("MUTATION {} NOT caught", mutation.name());
            ExitCode::FAILURE
        }
    }
}

use std::{
    future::poll_fn,
    pin::pin,
    sync::{Arc, OnceLock},
    task::{Context, Poll},
    time::Duration,
};

use nanocode_platform::Instant;
#[cfg(feature = "full")]
use nanocode_subagents::{AgentUpdate, ScopedAgentUpdate};
use nanocode_sync::future::select;
use nanocode_sync::{mpsc, oneshot};
use nanocode_tool_host::embedded::HostFuture;
use serde::{Serialize, Serializer, ser::SerializeMap};
use serde_json::{Map, Value};

use crate::{
    AgentEvents,
    events::{AgentEvent, AgentEventKind, AgentEventTiming, monotonic_now_ns},
};
#[cfg(feature = "full")]
use crate::SubagentUpdates;

const MERGED_FIELDS: [&str; 6] = [
    "item_id",
    "call_id",
    "tool",
    "turn_id",
    "model_call_index",
    "phase",
];

pub enum SessionEvent {
    Agent {
        event: AgentEvent,
        timing: AgentEventTiming,
        received_ns: u64,
    },
    #[cfg(feature = "full")]
    Subagent(ScopedAgentUpdate),
}

pub trait EventSink: Send + Sync + 'static {
    fn deliver(&self, events: Vec<SessionEvent>) -> HostFuture<'_, Result<(), String>>;

    fn coalesces(&self) -> bool {
        true
    }

    fn tick(&self) -> Option<Duration> {
        None
    }

    fn ticked(&self) -> HostFuture<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

struct Drain {
    answer: oneshot::Sender<Result<(), String>>,
    flush: bool,
}

enum Polled {
    Batch(Vec<SessionEvent>),
    Drained,
    Ended,
    Tick,
}

#[derive(Clone)]
pub struct SessionEvents {
    requests: mpsc::UnboundedSender<Drain>,
    outcome: Arc<OnceLock<Result<(), String>>>,
}

struct Sources {
    agent: Option<AgentEvents>,
    #[cfg(feature = "full")]
    subagents: Option<SubagentUpdates>,
}

const fn is_delta(kind: AgentEventKind) -> bool {
    matches!(
        kind,
        AgentEventKind::AssistantDelta
            | AgentEventKind::ReasoningSummaryDelta
            | AgentEventKind::ToolInputDelta
    )
}

impl SessionEvent {
    const fn delta(&self) -> Option<&AgentEvent> {
        match self {
            Self::Agent { event, .. } if is_delta(event.kind) => Some(event),
            #[cfg(feature = "full")]
            Self::Subagent(ScopedAgentUpdate {
                update: AgentUpdate::Event { event, .. },
                ..
            }) if is_delta(event.kind) => Some(event),
            _ => None,
        }
    }

    const fn delta_mut(&mut self) -> Option<&mut AgentEvent> {
        match self {
            Self::Agent { event, .. } => Some(event),
            #[cfg(feature = "full")]
            Self::Subagent(ScopedAgentUpdate {
                update: AgentUpdate::Event { event, .. },
                ..
            }) => Some(event),
            #[cfg(feature = "full")]
            Self::Subagent(_) => None,
        }
    }

    fn same_source(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Agent { .. }, Self::Agent { .. }) => true,
            #[cfg(feature = "full")]
            (
                Self::Subagent(ScopedAgentUpdate {
                    root_session_id: left_root,
                    update: AgentUpdate::Event { id: left, .. },
                    ..
                }),
                Self::Subagent(ScopedAgentUpdate {
                    root_session_id: right_root,
                    update: AgentUpdate::Event { id: right, .. },
                    ..
                }),
            ) => left_root == right_root && left == right,
            #[cfg(feature = "full")]
            _ => false,
        }
    }
}

struct SdkTiming {
    emitted_ns: u64,
    received_ns: u64,
    source_received_ns: Option<u64>,
}

impl Serialize for SdkTiming {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(4))?;
        map.serialize_entry("emitted_ns", &self.emitted_ns)?;
        map.serialize_entry("received_ns", &self.received_ns)?;
        map.serialize_entry(
            "queue_ns",
            &self.received_ns.saturating_sub(self.emitted_ns),
        )?;
        map.serialize_entry("source_received_ns", &self.source_received_ns)?;
        map.end()
    }
}

#[cfg(feature = "full")]
struct Update<'a>(&'a AgentUpdate);

#[cfg(feature = "full")]
impl Serialize for Update<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        match self.0 {
            AgentUpdate::Added(agent) => {
                map.serialize_entry("type", "added")?;
                map.serialize_entry("agent", agent)?;
            }
            AgentUpdate::Event { id, parent, event } => {
                map.serialize_entry("type", "event")?;
                map.serialize_entry("id", id)?;
                map.serialize_entry("parent", parent)?;
                map.serialize_entry("event", event)?;
            }
            AgentUpdate::Status { id, status } => {
                map.serialize_entry("type", "status")?;
                map.serialize_entry("id", id)?;
                map.serialize_entry("status", status)?;
            }
            AgentUpdate::Completion {
                id,
                status,
                revision,
            } => {
                map.serialize_entry("type", "completion")?;
                map.serialize_entry("id", id)?;
                map.serialize_entry("status", status)?;
                map.serialize_entry("revision", revision)?;
            }
            AgentUpdate::Message(message) => {
                map.serialize_entry("type", "message")?;
                map.serialize_entry("message", message)?;
            }
        }
        map.end()
    }
}

impl Serialize for SessionEvent {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        match self {
            Self::Agent {
                event,
                timing,
                received_ns,
            } => {
                map.serialize_entry("source", "agent")?;
                map.serialize_entry("event", event)?;
                map.serialize_entry(
                    "sdk_timing",
                    &SdkTiming {
                        emitted_ns: timing.emitted_ns,
                        received_ns: *received_ns,
                        source_received_ns: timing.source_received_ns,
                    },
                )?;
            }
            #[cfg(feature = "full")]
            Self::Subagent(update) => {
                map.serialize_entry("source", "subagent")?;
                map.serialize_entry("root_session_id", &update.root_session_id)?;
                map.serialize_entry("detach", &update.detach)?;
                map.serialize_entry("update", &Update(&update.update))?;
            }
        }
        map.end()
    }
}

fn payload(event: &AgentEvent) -> Option<Map<String, Value>> {
    match serde_json::from_str(event.payload.get()) {
        Ok(Value::Object(fields)) => Some(fields),
        _ => None,
    }
}

struct Open {
    fields: Map<String, Value>,
    appended: bool,
}

impl Open {
    fn of(event: &SessionEvent) -> Option<Self> {
        let fields = payload(event.delta()?)?;
        matches!(fields.get("text"), Some(Value::String(_))).then_some(Self {
            fields,
            appended: false,
        })
    }

    fn append(&mut self, previous: &SessionEvent, next: &SessionEvent) -> bool {
        let (Some(before), Some(after)) = (previous.delta(), next.delta()) else {
            return false;
        };
        if !previous.same_source(next)
            || before.kind != after.kind
            || before.request_id != after.request_id
        {
            return false;
        }
        let Some(appended) = payload(after) else {
            return false;
        };
        if MERGED_FIELDS
            .iter()
            .any(|field| self.fields.get(*field) != appended.get(*field))
        {
            return false;
        }
        let (Some(Value::String(text)), Some(Value::String(more))) =
            (self.fields.get_mut("text"), appended.get("text"))
        else {
            return false;
        };
        text.push_str(more);
        self.appended = true;
        true
    }

    fn close(self, event: &mut SessionEvent) {
        if !self.appended {
            return;
        }
        let (Ok(raw), Some(delta)) = (
            serde_json::value::to_raw_value(&self.fields),
            event.delta_mut(),
        ) else {
            return;
        };
        delta.payload = raw.into();
    }
}

fn coalesce(batch: Vec<SessionEvent>) -> Vec<SessionEvent> {
    let mut merged: Vec<SessionEvent> = Vec::with_capacity(batch.len());
    let mut open: Option<Open> = None;
    for event in batch {
        if let (Some(previous), Some(fields)) = (merged.last(), open.as_mut())
            && fields.append(previous, &event)
        {
            continue;
        }
        if let (Some(previous), Some(fields)) = (merged.last_mut(), open.take()) {
            fields.close(previous);
        }
        open = Open::of(&event);
        merged.push(event);
    }
    if let (Some(previous), Some(fields)) = (merged.last_mut(), open) {
        fields.close(previous);
    }
    merged
}

impl Sources {
    fn subagents_done(&self) -> bool {
        #[cfg(feature = "full")]
        { self.subagents.is_none() }
        #[cfg(not(feature = "full"))]
        { true }
    }

    fn poll_batch(&mut self, context: &mut Context<'_>) -> Poll<Option<Vec<SessionEvent>>> {
        let mut batch = Vec::new();
        loop {
            let mut progressed = false;
            if let Some(agent) = &mut self.agent {
                match agent.poll_recv_timed(context) {
                    Poll::Ready(Some(timed)) => {
                        progressed = true;
                        batch.push(SessionEvent::Agent {
                            event: timed.event,
                            timing: timed.timing,
                            received_ns: monotonic_now_ns(),
                        });
                    }
                    Poll::Ready(None) => self.agent = None,
                    Poll::Pending => {}
                }
            }
            #[cfg(feature = "full")]
            if let Some(subagents) = &mut self.subagents {
                match subagents.poll_recv(context) {
                    Poll::Ready(Some(update)) => {
                        progressed = true;
                        batch.push(SessionEvent::Subagent(update));
                    }
                    Poll::Ready(None) => self.subagents = None,
                    Poll::Pending => {}
                }
            }
            if !progressed {
                break;
            }
        }
        if !batch.is_empty() {
            Poll::Ready(Some(batch))
        } else if self.agent.is_none() && self.subagents_done() {
            Poll::Ready(None)
        } else {
            Poll::Pending
        }
    }
}

impl SessionEvents {
    #[cfg(feature = "full")]
    pub fn start(
        agent: AgentEvents,
        subagents: Option<SubagentUpdates>,
        window: Duration,
        sink: impl EventSink,
    ) -> (Self, HostFuture<'static, ()>) {
        let (requests, drains) = mpsc::unbounded_channel();
        let outcome = Arc::new(OnceLock::new());
        let sources = Sources {
            agent: Some(agent),
            subagents,
        };
        let pump = Box::pin(run(sources, drains, Arc::clone(&outcome), window, sink));
        (Self { requests, outcome }, pump)
    }

    #[cfg(not(feature = "full"))]
    pub fn start(
        agent: AgentEvents,
        window: Duration,
        sink: impl EventSink,
    ) -> (Self, HostFuture<'static, ()>) {
        let (requests, drains) = mpsc::unbounded_channel();
        let outcome = Arc::new(OnceLock::new());
        let sources = Sources {
            agent: Some(agent),
        };
        let pump = Box::pin(run(sources, drains, Arc::clone(&outcome), window, sink));
        (Self { requests, outcome }, pump)
    }

    pub async fn drained(&self) -> Result<(), String> {
        self.request(false).await
    }

    pub async fn flushed(&self) -> Result<(), String> {
        self.request(true).await
    }

    async fn request(&self, flush: bool) -> Result<(), String> {
        if let Some(outcome) = self.outcome.get() {
            return outcome.clone();
        }
        let (answer, receiver) = oneshot::channel();
        if self.requests.send(Drain { answer, flush }).is_err() {
            return self.stopped();
        }
        match receiver.await {
            Ok(outcome) => outcome,
            Err(_) => self.stopped(),
        }
    }

    fn stopped(&self) -> Result<(), String> {
        self.outcome
            .get()
            .cloned()
            .unwrap_or_else(|| Err("agent event delivery stopped".into()))
    }
}

fn answer(waiting: &mut Vec<Drain>, outcome: &Result<(), String>) {
    for waiter in waiting.drain(..) {
        let _ = waiter.answer.send(outcome.clone());
    }
}

async fn run(
    mut sources: Sources,
    mut drains: mpsc::UnboundedReceiver<Drain>,
    outcome: Arc<OnceLock<Result<(), String>>>,
    window: Duration,
    sink: impl EventSink,
) {
    let mut waiting = Vec::new();
    let mut flushed: Option<Instant> = None;
    let mut tick = None;
    let result = loop {
        let period = sink.tick();
        if period.is_none() {
            tick = None;
        } else if let Some((armed, _)) = &tick
            && Some(*armed) != period
        {
            tick = None;
        }
        let polled = poll_fn(|context| {
            while let Poll::Ready(Some(drain)) = drains.poll_recv(context) {
                waiting.push(drain);
            }
            match sources.poll_batch(context) {
                Poll::Ready(Some(batch)) => return Poll::Ready(Polled::Batch(batch)),
                Poll::Ready(None) => return Poll::Ready(Polled::Ended),
                Poll::Pending if !waiting.is_empty() => return Poll::Ready(Polled::Drained),
                Poll::Pending => {}
            }
            if let Some(period) = period {
                let (_, timer) = tick.get_or_insert_with(|| (period, Box::pin(nanocode_platform::sleep(period))));
                if timer.as_mut().poll(context).is_ready() {
                    tick = None;
                    return Poll::Ready(Polled::Tick);
                }
            }
            Poll::Pending
        })
        .await;
        let mut batch = match polled {
            Polled::Batch(batch) => batch,
            Polled::Ended => break Ok(()),
            Polled::Tick => {
                if let Err(error) = sink.ticked().await {
                    break Err(format!("persist agent events: {error}"));
                }
                continue;
            }
            Polled::Drained => {
                if waiting.iter().any(|drain| drain.flush)
                    && let Err(error) = sink.ticked().await
                {
                    break Err(format!("persist agent events: {error}"));
                }
                answer(&mut waiting, &Ok(()));
                continue;
            }
        };
        if waiting.is_empty()
            && batch.last().is_some_and(|event| event.delta().is_some())
            && let Some(since) = flushed
                .map(nanocode_platform::elapsed)
                .filter(|since| *since < window)
        {
            let requested = poll_fn(|context| {
                if let Poll::Ready(Some(drain)) = drains.poll_recv(context) {
                    waiting.push(drain);
                    return Poll::Ready(());
                }
                loop {
                    match sources.poll_batch(context) {
                        Poll::Ready(Some(more)) => {
                            let ends = more.iter().any(|event| event.delta().is_none());
                            batch.extend(more);
                            if ends {
                                return Poll::Ready(());
                            }
                        }
                        Poll::Ready(None) => return Poll::Ready(()),
                        Poll::Pending => return Poll::Pending,
                    }
                }
            });
            select(
                pin!(nanocode_platform::sleep(window - since)),
                pin!(requested),
            )
            .await;
            while let Poll::Ready(Some(more)) =
                poll_fn(|context| Poll::Ready(sources.poll_batch(context))).await
            {
                batch.extend(more);
            }
        }
        let streamed = batch.iter().any(|event| event.delta().is_some());
        let batch = if sink.coalesces() {
            coalesce(batch)
        } else {
            batch
        };
        if let Err(error) = sink.deliver(batch).await {
            break Err(format!("persist agent events: {error}"));
        }
        flushed = streamed.then(nanocode_platform::now);
    };
    let _ = outcome.set(result.clone());
    drains.close();
    while let Some(drain) = drains.recv().await {
        waiting.push(drain);
    }
    answer(&mut waiting, &result);
}

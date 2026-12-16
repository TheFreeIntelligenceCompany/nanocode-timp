use std::{
    borrow::Cow,
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};

use nanocode_platform::{Duration, Instant};
use nanocode_sync::future::{AbortHandle, Abortable, select_all};
use nanocode_sync::{Atom, Signal, Slot};
use nanocode_sync::{mpsc, oneshot, watch};
use nanocode_tool_contracts::RunningTask;
use serde_json::{Map, Value, json};

use super::{
    Answers, HandCapability, HandEnvironment, HandHostInfo, HandPermission, LOCAL_TOOLS_UNKNOWN,
    NOT_RECEIVED, PeerOperation, REQUEST_IN_USE, RemoteContext, RemoteFrame as Frame,
    RemoteOperation, SentCalls, asked_key,
    compact::{FastCallEncode, encode_call_reply_fast},
    encode_output, output_from_wire,
};
use crate::{
    Tool, ToolContext, ToolDefinition, ToolInput, ToolOutput,
    embedded::{
        CodeModeExecution, CodeModeHostError, CodeModeObserver, CodeModeUpdate, HandCalls,
        HostFuture, JobNotices, OwnedToolContext,
    },
};

pub const BRAIN_DISCONNECTED: &str = "the hand is not connected to its brain";

pub const CALL_CANCELLED: &str = "the call or its session was cancelled while it ran; its outcome is unknown and it was not retried";

const CALLBACK_DROPPED: &str = "the hand's connection to its brain dropped while the callback ran; its outcome is unknown and it was not retried";

const NO_CELLS: &str = "this hand has no cells for the session: it restarted or reconnected since the cell started, so the cell's outcome is unknown";

const DEFAULT_CALLBACK_HOLD: Duration = Duration::from_secs(60);

const MAX_BUFFERED_FRAMES: usize = 1024;

const BACKLOG_OVERFLOWED: &str = "the hand held more frames for its brain than it can buffer while the link was down; it starts a new runtime, so the brain reports the old one's outcomes as unknown";

const WORK_PUBLISH_DELAY: Duration = Duration::from_millis(10);

fn error(value: impl std::fmt::Display) -> CodeModeHostError {
    CodeModeHostError::new(value.to_string())
}

pub trait HandCapabilities: Send + Sync + 'static {
    fn capabilities(&self) -> HostFuture<'_, Vec<HandCapability>>;

    fn request<'a>(
        &'a self,
        name: &'a str,
        reason: &'a str,
    ) -> HostFuture<'a, Result<HandPermission, String>>;
}

pub type HostInfoSource = Arc<dyn Fn() -> HostFuture<'static, HandHostInfo> + Send + Sync>;

#[derive(Clone, Default)]
pub struct ExecutorOptions {
    pub name: Option<String>,
    pub runtime_id: Option<String>,
    pub callback_timeout: Option<Duration>,
    pub callback_hold: Option<Duration>,
    pub device: Option<Arc<dyn HandCapabilities>>,
    pub tools_only: bool,
    pub environment: Option<HandEnvironment>,
    pub moves: bool,
    pub version: Option<String>,
    pub host_info: Option<HostInfoSource>,
}

pub trait HandHost: Send + Sync + 'static {
    fn definitions(&self) -> HostFuture<'_, Vec<ToolDefinition>>;

    fn workspace(&self) -> Option<String>;

    fn selects_tools(&self) -> bool;

    fn open(
        &self,
        session_id: &str,
        excluded: Vec<String>,
        brain: HandBrain,
    ) -> Result<Arc<dyn HandSession>, CodeModeHostError>;

    fn end_turn<'a>(
        &'a self,
        session_id: &'a str,
        turn_id: &'a str,
        hook_event_name: &'a str,
    ) -> HostFuture<'a, ()>;

    fn spawn(&self, task: HostFuture<'static, ()>);

    fn environment(&self) -> Option<HandEnvironment> {
        None
    }

    fn runs_cells(&self) -> bool {
        true
    }

    fn capabilities(&self) -> HostFuture<'_, Vec<HandCapability>> {
        Box::pin(async { Vec::new() })
    }

    fn request_capability<'a>(
        &'a self,
        name: &'a str,
        _reason: &'a str,
    ) -> HostFuture<'a, Result<HandPermission, String>> {
        Box::pin(async move { Err(format!("this hand offers no capability named `{name}`")) })
    }

    fn peer(&self, _operation: PeerOperation) -> HostFuture<'_, Result<Value, CodeModeHostError>> {
        Box::pin(async {
            Err(CodeModeHostError::new(
                "this hand does not support peer file transfer",
            ))
        })
    }
}

async fn listed(
    host: &Arc<dyn HandHost>,
    device: Option<&Arc<dyn HandCapabilities>>,
) -> Vec<HandCapability> {
    let mut capabilities = host.capabilities().await;
    if let Some(device) = device {
        capabilities.extend(device.capabilities().await);
    }
    capabilities
}

pub type DetachedObservers<'a> = &'a mut (dyn FnMut(&str) -> Box<dyn CodeModeObserver> + Send);

pub trait HandSession: Send + Sync + 'static {
    fn execute<'a>(
        &'a self,
        source: &'a str,
        context: OwnedToolContext,
        observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>>;

    fn wait<'a>(
        &'a self,
        input: &'a str,
        context: OwnedToolContext,
        observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>>;

    fn call<'a>(
        &'a self,
        name: &'a str,
        input: Value,
        context: OwnedToolContext,
    ) -> HostFuture<'a, ToolOutput>;

    fn cancel<'a>(&'a self, observer: &'a mut dyn CodeModeObserver) -> HostFuture<'a, ()>;

    fn cancel_turn<'a>(&'a self, observer: &'a mut dyn CodeModeObserver) -> HostFuture<'a, ()>;

    fn detach_turn<'a>(&'a self, observers: DetachedObservers<'a>) -> HostFuture<'a, ()>;

    fn begin_turn(&self);

    fn preempt(&self) -> HostFuture<'_, ()>;

    fn settle_preempt(&self);

    fn running_tasks(&self) -> Vec<RunningTask> {
        Vec::new()
    }

    fn notices<'a>(&'a self, _session_id: &'a str, _wait: Duration) -> HostFuture<'a, JobNotices> {
        Box::pin(std::future::ready(JobNotices::default()))
    }

    fn close(&self) -> HostFuture<'_, ()>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BusyKind {
    Cell,
    Call,
    Task,
    Request,
    Reply,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BusyItem {
    pub kind: BusyKind,
    pub id: String,
    pub label: String,
    pub session_id: Option<String>,
    pub silent_for: Duration,
}

impl BusyItem {
    fn task(task: RunningTask, session_id: Option<&str>) -> Self {
        Self {
            kind: BusyKind::Task,
            id: task.id,
            label: task.label,
            session_id: session_id.map(str::to_owned),
            silent_for: task.silent_for,
        }
    }
}

#[derive(Clone)]
pub struct HandActivity {
    shared: Arc<ActivityShared>,
}

struct ActivityShared {
    draining: AtomicBool,
    busy: watch::Sender<usize>,
    tools: Vec<Weak<dyn Tool>>,
    boards: Atom<Vec<Arc<Board>>>,
    runtime: Atom<Option<String>>,
}

impl Default for HandActivity {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

impl HandActivity {
    #[must_use]
    pub fn new(tools: Vec<Weak<dyn Tool>>) -> Self {
        Self {
            shared: Arc::new(ActivityShared {
                draining: AtomicBool::new(false),
                busy: watch::channel(0).0,
                tools,
                boards: Atom::default(),
                runtime: Atom::default(),
            }),
        }
    }

    #[must_use]
    pub fn runtime(&self) -> Option<String> {
        Option::clone(&self.shared.runtime.get())
    }

    #[must_use]
    pub fn busy(&self) -> bool {
        *self.shared.busy.borrow() > 0
    }

    #[must_use]
    pub fn items(&self) -> Vec<BusyItem> {
        let mut items = Vec::new();
        for board in self.shared.boards.get().iter() {
            board.items(&mut items);
        }
        for tool in self.shared.tools.iter().filter_map(Weak::upgrade) {
            items.extend(
                tool.running_tasks()
                    .into_iter()
                    .map(|task| BusyItem::task(task, None)),
            );
        }
        items
    }

    pub async fn idle(&self) {
        let _ = self
            .shared
            .busy
            .subscribe()
            .wait_for(|busy| *busy == 0)
            .await;
    }

    pub fn drain(&self) {
        self.shared.draining.store(true, Ordering::Release);
    }

    pub fn undrain(&self) {
        self.shared.draining.store(false, Ordering::Release);
    }

    fn draining(&self) -> bool {
        self.shared.draining.load(Ordering::Acquire)
    }

    fn attach(&self) -> Arc<Board> {
        let board = Arc::<Board>::default();
        self.shared
            .boards
            .update(|boards| boards.push(Arc::clone(&board)));
        board
    }

    fn detach(&self, board: &Arc<Board>) {
        self.shared
            .boards
            .update(|boards| boards.retain(|other| !Arc::ptr_eq(other, board)));
    }

    fn report(&self, was: bool, now: bool) {
        if was != now {
            self.shared.busy.send_modify(|busy| {
                if now {
                    *busy += 1;
                } else {
                    *busy -= 1;
                }
            });
        }
    }
}

struct LastActivity {
    origin: Instant,
    last_us: AtomicU64,
}

impl LastActivity {
    fn new() -> Self {
        Self {
            origin: Instant::now(),
            last_us: AtomicU64::new(0),
        }
    }

    fn touch(&self) {
        let elapsed = u64::try_from(self.origin.elapsed().as_micros()).unwrap_or(u64::MAX);
        self.last_us.store(elapsed, Ordering::Relaxed);
    }

    fn silent_for(&self) -> Duration {
        self.origin
            .elapsed()
            .saturating_sub(Duration::from_micros(self.last_us.load(Ordering::Relaxed)))
    }
}

#[derive(Clone, Default)]
struct Cancel(Arc<CancelNode>);

#[derive(Default)]
struct CancelNode {
    signal: Signal,
    parent: Option<Cancel>,
}

impl Cancel {
    fn child(&self) -> Self {
        Self(Arc::new(CancelNode {
            signal: Signal::new(),
            parent: Some(self.clone()),
        }))
    }

    fn cancel(&self) {
        self.0.signal.fire();
    }

    async fn cancelled(&self) {
        let mut waits = Vec::new();
        let mut node = Some(self);
        while let Some(current) = node {
            waits.push(Box::pin(current.0.signal.wait()));
            node = current.0.parent.as_ref();
        }
        select_all(waits).await;
    }
}

#[derive(Clone)]
enum OutboundWire {
    Owned(mpsc::UnboundedSender<String>),
    Shared(mpsc::UnboundedSender<Arc<String>>),
}

impl OutboundWire {
    fn send_owned(&self, text: String) -> Result<(), (String, CodeModeHostError)> {
        match self {
            Self::Owned(wire) => wire.send(text).map_err(|issue| {
                let reason = error(&issue);
                (issue.0, reason)
            }),
            Self::Shared(wire) => wire.send(Arc::new(text)).map_err(|issue| {
                let reason = error(&issue);
                let text = Arc::try_unwrap(issue.0).unwrap_or_else(|shared| String::clone(&shared));
                (text, reason)
            }),
        }
    }

    fn send_shared(&self, text: Arc<String>) -> Result<(), CodeModeHostError> {
        match self {
            Self::Owned(wire) => wire.send(String::clone(&text)).map_err(error),
            Self::Shared(wire) => wire.send(text).map_err(error),
        }
    }
}

#[derive(Clone)]
struct Outgoing {
    wire: Arc<Atom<Option<OutboundWire>>>,
    limit: Arc<AtomicUsize>,
    backlog: Arc<Atom<VecDeque<Arc<String>>>>,
    flushing: Arc<AtomicBool>,
    resumed: Arc<AtomicBool>,
    lost: Arc<AtomicBool>,
    epoch: Arc<AtomicU64>,
}

impl Outgoing {
    fn new() -> Self {
        Self {
            wire: Arc::default(),
            limit: Arc::new(AtomicUsize::new(usize::MAX)),
            backlog: Arc::default(),
            flushing: Arc::default(),
            resumed: Arc::default(),
            lost: Arc::default(),
            epoch: Arc::default(),
        }
    }
    fn connect(&self, wire: OutboundWire) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.resumed.store(false, Ordering::SeqCst);
        self.wire.set(Some(wire));
    }
    fn clear_backlog(&self) {
        self.backlog.set(VecDeque::new());
        self.lost.store(false, Ordering::SeqCst);
    }
    fn lost(&self) -> bool {
        self.lost.load(Ordering::SeqCst)
    }
    fn overflowed(&self) {
        self.lost.store(true, Ordering::SeqCst);
        self.backlog.set(VecDeque::new());
    }
    fn queue(&self, text: String) {
        if self.lost() {
            return;
        }
        let text = if self.backlog.read(VecDeque::is_empty) && !self.flushing.load(Ordering::SeqCst)
        {
            match self.offer(text) {
                Ok(()) => return,
                Err((text, _)) => text,
            }
        } else {
            text
        };
        let text = Arc::new(text);
        let kept = self.backlog.update(|backlog| {
            if backlog.len() >= MAX_BUFFERED_FRAMES {
                return false;
            }
            backlog.push_back(Arc::clone(&text));
            true
        });
        if !kept {
            self.overflowed();
            return;
        }
        if self.resumed.load(Ordering::SeqCst) && self.claim() {
            let _ = self.drain();
        }
    }
    fn claim(&self) -> bool {
        self.flushing
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }
    fn flush(&self) -> Result<(), CodeModeHostError> {
        if self.lost() {
            return Err(error(BACKLOG_OVERFLOWED));
        }
        self.resumed.store(true, Ordering::SeqCst);
        if self.claim() { self.drain() } else { Ok(()) }
    }
    fn drain(&self) -> Result<(), CodeModeHostError> {
        loop {
            let mut frames = self.backlog.update(std::mem::take).into_iter();
            while let Some(text) = frames.next() {
                let text = Arc::try_unwrap(text).unwrap_or_else(|shared| String::clone(&shared));
                if let Err((text, issue)) = self.offer(text) {
                    let unsent = std::iter::once(Arc::new(text))
                        .chain(frames)
                        .collect::<VecDeque<_>>();
                    let kept = self.backlog.update(|backlog| {
                        if unsent.len() + backlog.len() > MAX_BUFFERED_FRAMES {
                            return false;
                        }
                        let mut held = unsent.clone();
                        held.extend(backlog.iter().cloned());
                        *backlog = held;
                        true
                    });
                    if !kept {
                        self.overflowed();
                    }
                    self.flushing.store(false, Ordering::SeqCst);
                    return Err(issue);
                }
            }
            self.flushing.store(false, Ordering::SeqCst);
            if self.backlog.read(VecDeque::is_empty) || !self.claim() {
                return Ok(());
            }
        }
    }
    fn encode(&self, frame: &Frame) -> Result<String, CodeModeHostError> {
        let limit = self.limit.load(Ordering::Relaxed);
        frame
            .encode(limit)
            .or_else(|issue| fit_images(frame, limit).map(|(_, text)| text).ok_or(issue))
    }
    fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }
    fn connected(&self) -> bool {
        self.wire.get().is_some()
    }
    fn push(&self, text: String) -> Result<(), CodeModeHostError> {
        self.offer(text).map_err(|(_, issue)| issue)
    }
    fn push_shared(&self, text: Arc<String>) -> Result<(), CodeModeHostError> {
        match Option::clone(&self.wire.get()) {
            Some(wire) => wire.send_shared(text),
            None => Err(error(BRAIN_DISCONNECTED)),
        }
    }
    fn offer(&self, text: String) -> Result<(), (String, CodeModeHostError)> {
        match Option::clone(&self.wire.get()) {
            Some(wire) => wire.send_owned(text),
            None => Err((text, error(BRAIN_DISCONNECTED))),
        }
    }
    fn send(&self, frame: &Frame) -> Result<(), CodeModeHostError> {
        self.push(self.encode(frame)?)
    }
    fn send_or(
        &self,
        frame: &Frame,
        fallback: impl FnOnce(&CodeModeHostError) -> Frame,
    ) -> Result<bool, CodeModeHostError> {
        match self.encode(frame) {
            Ok(text) => self.push(text).map(|()| true),
            Err(issue) => self.send(&fallback(&issue)).map(|()| false),
        }
    }
}

pub(super) fn fit_images(frame: &Frame, limit: usize) -> Option<(Frame, String)> {
    let bytes = serde_json::to_string(frame).ok()?.len();
    let fitted = |value: &Value| {
        let mut value = value.clone();
        shrink_images(&mut value, bytes, limit).then_some(value)
    };
    let frame = match frame {
        Frame::Reply {
            id,
            result: Ok(Some(value)),
        } => Frame::Reply {
            id: *id,
            result: Ok(Some(fitted(value)?)),
        },
        Frame::Update { id, update } => Frame::Update {
            id: *id,
            update: fitted(update)?,
        },
        Frame::DetachedUpdate {
            session_id,
            origin_call_id,
            update,
        } => Frame::DetachedUpdate {
            session_id: session_id.clone(),
            origin_call_id: origin_call_id.clone(),
            update: fitted(update)?,
        },
        Frame::CallbackResult {
            id,
            result: Ok(value),
        } => Frame::CallbackResult {
            id: *id,
            result: Ok(fitted(value)?),
        },
        _ => return None,
    };
    let text = frame.encode(limit).ok()?;
    Some((frame, text))
}

fn image_block_url(fields: &Map<String, Value>) -> Option<String> {
    if fields.get("type")?.as_str()? != "image" {
        return None;
    }
    let mime_type = fields.get("mimeType")?.as_str()?;
    let data = fields.get("data")?.as_str()?;
    Some(format!("data:{mime_type};base64,{data}"))
}

fn image_data_urls<'a>(value: &'a Value, urls: &mut HashMap<Cow<'a, str>, usize>) {
    match value {
        Value::String(text) if text.starts_with("data:image/") && text.contains(";base64,") => {
            *urls.entry(Cow::Borrowed(text.as_str())).or_default() += 1;
        }
        Value::Array(items) => items.iter().for_each(|item| image_data_urls(item, urls)),
        Value::Object(fields) => match image_block_url(fields) {
            Some(url) => *urls.entry(Cow::Owned(url)).or_default() += 1,
            None => fields.values().for_each(|item| image_data_urls(item, urls)),
        },
        _ => {}
    }
}

fn replace_strings(value: &mut Value, replacements: &HashMap<String, String>) {
    match value {
        Value::String(text) => {
            if let Some(replacement) = replacements.get(text.as_str()) {
                text.clone_from(replacement);
            }
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| replace_strings(item, replacements)),
        Value::Object(fields) => match image_block_url(fields) {
            Some(url) => {
                if let Some((mime_type, data)) = replacements
                    .get(&url)
                    .and_then(|fitted| fitted.strip_prefix("data:")?.split_once(";base64,"))
                {
                    fields.insert("mimeType".into(), Value::from(mime_type));
                    fields.insert("data".into(), Value::from(data));
                }
            }
            None => fields
                .values_mut()
                .for_each(|item| replace_strings(item, replacements)),
        },
        _ => {}
    }
}

fn shrink_images(value: &mut Value, frame_bytes: usize, limit: usize) -> bool {
    let mut urls = HashMap::new();
    image_data_urls(value, &mut urls);
    let images = urls
        .iter()
        .map(|(url, count)| url.len().saturating_mul(*count))
        .sum::<usize>();
    let Some(available) = limit.checked_sub(frame_bytes.saturating_sub(images)) else {
        return false;
    };
    if images == 0 {
        return false;
    }
    let replacements = urls
        .keys()
        .filter_map(|url| {
            let share = u128::try_from(available).ok()? * u128::try_from(url.len()).ok()?
                / u128::try_from(images).ok()?;
            let share = usize::try_from(share).ok()?;
            (url.len() > share).then(|| {
                let fitted =
                    nanocode_image::fit_data_url(url, share).unwrap_or_else(|_| url.to_string());
                (url.to_string(), fitted)
            })
        })
        .collect::<HashMap<_, _>>();
    replace_strings(value, &replacements);
    true
}

fn unsent_update(update: &CodeModeUpdate<'_>, issue: &CodeModeHostError) -> Value {
    match update {
        CodeModeUpdate::NestedCallStarted { call_id, name, .. } => {
            json!({"call_id":call_id,"name":name,"input":Value::Null})
        }
        CodeModeUpdate::NestedCallCompleted(call) => json!({"completed":{
            "call_id":call.call_id,
            "name":call.name,
            "input":Value::Null,
            "output":format!("{issue}; the call's input and output were not sent"),
            "structured_result":Value::Null,
            "success":call.success,
            "started_after_ns":call.started_after_ns,
            "duration_ns":call.duration_ns,
            "metadata":Value::Null,
        }}),
        CodeModeUpdate::Notification(notification) => {
            json!({"notification":{"call_id":notification.call_id,"text":format!("{issue}; the notification was not sent")}})
        }
    }
}

fn status_line(execution: &CodeModeExecution) -> String {
    let header = match &execution.output {
        nanocode_tool_contracts::ToolOutputBody::Text(text) => Some(text.as_str()),
        nanocode_tool_contracts::ToolOutputBody::Content(content) => {
            content.first().and_then(|item| match item {
                nanocode_tool_contracts::ToolOutputContent::InputText { text } => {
                    Some(text.as_str())
                }
                _ => None,
            })
        }
    };
    header
        .and_then(|header| header.lines().next())
        .unwrap_or("Script failed")
        .to_owned()
}

fn reply_text(
    outgoing: &Outgoing,
    id: u64,
    result: Result<Option<Value>, String>,
    status: Option<&str>,
) -> Result<String, CodeModeHostError> {
    let mut frame = Frame::Reply { id, result };
    let mut issue = match outgoing.encode(&frame) {
        Ok(text) => return Ok(text),
        Err(issue) => issue,
    };
    let execution = match &mut frame {
        Frame::Reply {
            result: Ok(Some(Value::Object(execution))),
            ..
        } if status.is_some() => Some(execution),
        _ => None,
    };
    let Some(execution) = execution else {
        return outgoing.encode(&Frame::Reply {
            id,
            result: Err(format!("{issue}; the result was not sent")),
        });
    };
    if let Some(Value::Array(calls)) = execution.get_mut("nested_calls") {
        for call in calls
            .iter_mut()
            .filter_map(Value::as_object_mut)
            .filter(|call| !call.contains_key("delivered"))
        {
            call.insert("input".into(), Value::Null);
            call.insert(
                "output".into(),
                Value::String(format!(
                    "{issue}; the call's input and output were not sent"
                )),
            );
            call.insert("structured_result".into(), Value::Null);
            call.insert("metadata".into(), Value::Null);
        }
    }
    if let Some(Value::Array(notifications)) = execution.get_mut("notifications") {
        for notification in notifications.iter_mut() {
            let update = Frame::Update {
                id,
                update: json!({ "notification": notification }),
            };
            if let Err(unsent) = outgoing.encode(&update)
                && let Some(fields) = notification.as_object_mut()
            {
                fields.insert(
                    "text".into(),
                    Value::String(format!("{unsent}; the notification was not sent")),
                );
            }
        }
    }
    match outgoing.encode(&frame) {
        Ok(text) => return Ok(text),
        Err(next) => issue = next,
    }
    if let Some(text) = cut_output(outgoing, &mut frame) {
        return Ok(text);
    }
    if let Frame::Reply {
        result: Ok(Some(Value::Object(execution))),
        ..
    } = &mut frame
    {
        let status = status.unwrap_or_default();
        execution.insert(
            "output".into(),
            Value::String(format!(
                "{status}\nOutput:\n{issue}; the script's output was not sent"
            )),
        );
        execution.insert("success".into(), Value::Bool(false));
        execution.insert("notifications".into(), json!([]));
    }
    outgoing.encode(&frame)
}

#[doc(hidden)]
pub fn cut_output_for_sim(execution: Value, limit: usize) -> Option<Value> {
    let outgoing = Outgoing::new();
    outgoing.limit.store(limit, Ordering::Relaxed);
    let mut frame = Frame::Reply {
        id: 1,
        result: Ok(Some(execution)),
    };
    let encoded = cut_output(&outgoing, &mut frame)?;
    let parsed: Frame = serde_json::from_str(&encoded).ok()?;
    match parsed {
        Frame::Reply {
            result: Ok(Some(value)),
            ..
        } => Some(value),
        _ => None,
    }
}

fn set_execution_output(frame: &mut Frame, output: Value) {
    if let Frame::Reply {
        result: Ok(Some(Value::Object(execution))),
        ..
    } = frame
    {
        execution.insert("output".into(), output);
    }
}

fn format_cut(whole: &str, keep: usize, omitted_media: usize, limit: usize) -> String {
    let (head, tail) = if keep >= whole.len() {
        (whole.len(), whole.len())
    } else {
        let head = whole.floor_char_boundary(keep / 2);
        let tail = whole.ceil_char_boundary(whole.len() - (keep - keep / 2));
        (head, tail)
    };
    let omitted = if omitted_media == 0 {
        String::new()
    } else {
        format!(" and {omitted_media} image, audio or file item(s)")
    };
    format!(
        "{}\n…[{} of this output's {} bytes{omitted} were cut here: the result exceeded the connection's max_frame_bytes policy of {limit} bytes. Print less, or write large results to a file and read the part you need.]…\n{}",
        &whole[..head],
        tail - head,
        whole.len(),
        &whole[tail..]
    )
}

fn cut_output(outgoing: &Outgoing, frame: &mut Frame) -> Option<String> {
    let limit = outgoing.limit.load(Ordering::Relaxed);
    let (whole, media_items) = match frame {
        Frame::Reply {
            result: Ok(Some(Value::Object(execution))),
            ..
        } => match execution.get("output")? {
            Value::String(text) => (text.clone(), Vec::new()),
            Value::Array(items) => {
                let mut texts = Vec::new();
                let mut media_items = Vec::new();
                for item in items {
                    if let Some(text) = item.get("text").and_then(Value::as_str) {
                        texts.push(text);
                    } else {
                        media_items.push(item.clone());
                    }
                }
                (texts.join("\n"), media_items)
            }
            _ => return None,
        },
        _ => return None,
    };
    if !media_items.is_empty() && !whole.is_empty() {
        let mut keep = whole.len();
        loop {
            let size = serde_json::to_string(frame).ok()?.len();
            if size <= limit {
                return outgoing.encode(frame).ok();
            }
            if keep == 0 {
                break;
            }
            keep = keep.saturating_sub(size - limit);
            let cut = format_cut(&whole, keep, 0, limit);
            let mut output = Vec::with_capacity(1 + media_items.len());
            output.push(json!({"type": "input_text", "text": cut}));
            output.extend(media_items.iter().cloned());
            set_execution_output(frame, Value::Array(output));
        }
    }
    let media = media_items.len();
    if media > 0 {
        let cut = format_cut(&whole, whole.len(), media, limit);
        set_execution_output(frame, Value::String(cut));
    }
    let mut keep = whole.len();
    loop {
        let size = serde_json::to_string(frame).ok()?.len();
        if size <= limit {
            return outgoing.encode(frame).ok();
        }
        if keep == 0 {
            return None;
        }
        keep = keep.saturating_sub(size - limit);
        let cut = format_cut(&whole, keep, media, limit);
        set_execution_output(frame, Value::String(cut));
    }
}

fn origin(call_id: &str) -> &str {
    call_id
        .rsplit_once("/code-")
        .map_or(call_id, |(origin, _)| origin)
}

fn update_call_id<'a>(update: &CodeModeUpdate<'a>) -> &'a str {
    match update {
        CodeModeUpdate::NestedCallStarted { call_id, .. } => call_id,
        CodeModeUpdate::NestedCallCompleted(call) => &call.call_id,
        CodeModeUpdate::Notification(notification) => &notification.call_id,
    }
}

struct Observer {
    id: u64,
    outgoing: Outgoing,
    catalog: CallbackCatalog,
    calls: SentCalls,
    extend_yield: bool,
}

impl CodeModeObserver for Observer {
    fn update(&mut self, update: CodeModeUpdate<'_>) {
        self.catalog.touch(update_call_id(&update));
        self.calls.rebase(self.outgoing.epoch());
        let id = self.id;
        let sent = self.outgoing.send_or(
            &Frame::Update {
                id,
                update: self.calls.update(&update),
            },
            |issue| Frame::Update {
                id,
                update: unsent_update(&update, issue),
            },
        );
        if matches!(sent, Ok(true)) {
            self.calls.sent(&update);
        }
    }

    fn yield_extended(&mut self, remaining: Duration) {
        if !self.extend_yield {
            return;
        }
        let ms = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
        let _ = self.outgoing.send(&Frame::Update {
            id: self.id,
            update: json!({ "await_ms": ms }),
        });
    }
}

struct DetachedObserver {
    session_id: String,
    origin_call_id: String,
    outgoing: Outgoing,
    catalog: CallbackCatalog,
    calls: SentCalls,
}

impl CodeModeObserver for DetachedObserver {
    fn update(&mut self, update: CodeModeUpdate<'_>) {
        self.catalog.touch(&self.origin_call_id);
        self.calls.rebase(self.outgoing.epoch());
        let frame = |update| Frame::DetachedUpdate {
            session_id: self.session_id.clone(),
            origin_call_id: self.origin_call_id.clone(),
            update,
        };
        let text = self
            .outgoing
            .encode(&frame(self.calls.update(&update)))
            .or_else(|issue| self.outgoing.encode(&frame(unsent_update(&update, &issue))));
        if let Ok(text) = text {
            self.outgoing.queue(text);
        }
    }
}

type CallbackReply = Arc<Slot<oneshot::Sender<Result<Value, String>>>>;

#[derive(Clone)]
struct PendingCallback {
    reply: CallbackReply,
    frame: Arc<str>,
    held: Arc<AtomicBool>,
}

struct CallbackBus {
    outgoing: Outgoing,
    pending: Atom<nanocode_sync::Map<u64, PendingCallback>>,
    next: AtomicU64,
    timeout: Option<Duration>,
    holding: AtomicBool,
    answers: Arc<Answers>,
}

impl CallbackBus {
    fn hold(&self) {
        self.pending.read(|pending| {
            for entry in pending.values() {
                entry.held.store(true, Ordering::SeqCst);
            }
        });
        self.holding.store(true, Ordering::SeqCst);
    }

    fn take_held(&self) -> Vec<String> {
        self.holding.store(false, Ordering::SeqCst);
        self.pending.read(|pending| {
            let mut held = pending
                .iter()
                .filter(|(_, entry)| entry.held.swap(false, Ordering::SeqCst))
                .map(|(id, entry)| (*id, entry.frame.to_string()))
                .collect::<Vec<_>>();
            held.sort_unstable_by_key(|(id, _)| *id);
            held.into_iter().map(|(_, frame)| frame).collect()
        })
    }

    fn fail_pending(&self) {
        self.holding.store(false, Ordering::SeqCst);
        for (_, entry) in self.pending.update(std::mem::take) {
            if let Some(reply) = entry.reply.take() {
                let _ = reply.send(Err(CALLBACK_DROPPED.into()));
            }
        }
    }

    fn answer(&self, id: u64, result: Result<Value, String>) {
        if let Some(reply) = self
            .pending
            .update(|pending| pending.remove(&id))
            .and_then(|entry| entry.reply.take())
        {
            let _ = reply.send(result);
        }
    }

    fn idle(&self) -> bool {
        self.pending.read(nanocode_sync::Map::is_empty)
    }
}

struct CallbackPending {
    bus: Arc<CallbackBus>,
    id: u64,
}

impl Drop for CallbackPending {
    fn drop(&mut self) {
        if self
            .bus
            .pending
            .update(|pending| pending.remove(&self.id))
            .is_some()
        {
            let _ = self
                .bus
                .outgoing
                .send(&Frame::CallbackCancel { id: self.id });
        }
    }
}

async fn callback(
    bus: &Arc<CallbackBus>,
    recorded: Option<String>,
    asked: Option<(String, Value)>,
    frame: impl FnOnce(u64) -> Frame,
) -> Result<ToolOutput, CodeModeHostError> {
    let id = bus.next.fetch_add(1, Ordering::Relaxed);
    let text = bus
        .outgoing
        .encode(&frame(id))
        .map_err(|issue| error(format!("{issue}; the call was not dispatched")))?;
    let (tx, rx) = oneshot::channel();
    let tx = Arc::new(Slot::new(Some(tx)));
    let held = !bus.outgoing.connected();
    let shared: Arc<str> = Arc::from(text.as_str());
    let held_flag = Arc::new(AtomicBool::new(held));
    bus.pending.update(|pending| {
        pending.insert(
            id,
            PendingCallback {
                reply: Arc::clone(&tx),
                frame: Arc::clone(&shared),
                held: Arc::clone(&held_flag),
            },
        );
    });
    let _pending = CallbackPending {
        bus: Arc::clone(bus),
        id,
    };
    if held {
        if !bus.holding.load(Ordering::SeqCst) {
            return Err(error(BRAIN_DISCONNECTED));
        }
    } else {
        bus.outgoing.push(text)?;
        if let Some((key, input)) = asked {
            bus.answers.keep(key, input);
        }
    }
    let result = match bus.timeout {
        Some(deadline) => nanocode_platform::timeout(deadline, rx)
            .await
            .map_err(|_| error("brain callback deadline elapsed; outcome unknown"))?,
        None => rx.await,
    };
    let value = result.map_err(error)?.map_err(error)?;
    let output = output_from_wire(value)?;
    if let Some(recorded) = recorded {
        bus.answers.record(recorded, &output);
    }
    Ok(output)
}

struct CallbackTool {
    definition: ToolDefinition,
    bus: Arc<CallbackBus>,
}

async fn execute_callback(
    bus: &Arc<CallbackBus>,
    name: String,
    input: Value,
    freeform: bool,
    context: RemoteContext,
) -> Result<ToolOutput, CodeModeHostError> {
    let recorded = Some(context.call_id.clone());
    let asked = Some((asked_key(&context.call_id), input.clone()));
    callback(bus, recorded, asked, |id| Frame::Callback {
        id,
        name,
        input,
        freeform,
        context,
        hand: None,
    })
    .await
}

impl Tool for CallbackTool {
    fn definition(&self) -> ToolDefinition {
        self.definition.clone()
    }

    fn execute<'life0, 'life1, 'async_trait>(
        &'life0 self,
        input: ToolInput,
        context: ToolContext<'life1>,
    ) -> HostFuture<'async_trait, nanocode_tool_contracts::ToolResult>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        let context = RemoteContext::from_context(context);
        Box::pin(async move {
            let (input, freeform) = match input {
                ToolInput::Function(input) => (serde_json::from_str(input.get())?, false),
                ToolInput::SharedFunction(input) => (serde_json::from_str(input.get())?, false),
                ToolInput::Freeform(input) => (Value::String(input), true),
            };
            execute_callback(
                &self.bus,
                self.definition.name().into(),
                input,
                freeform,
                context,
            )
            .await
            .map_err(|issue| issue.to_string().into())
        })
    }
}

struct HandCallbacks {
    bus: Arc<CallbackBus>,
    name: Atom<Option<String>>,
}

impl HandCalls for HandCallbacks {
    fn here(&self, hand: &str) -> bool {
        self.name.read(|name| name.as_deref() == Some(hand))
    }

    fn call<'a>(
        &'a self,
        hand: &'a str,
        name: &'a str,
        input: Value,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, ToolOutput> {
        let context = RemoteContext::from_context(context);
        Box::pin(async move {
            let recorded = Some(context.call_id.clone());
            let mut kept = input.clone();
            if let Value::Object(fields) = &mut kept {
                fields.insert("hand".into(), Value::String(hand.into()));
            }
            let asked = Some((asked_key(&context.call_id), kept));
            callback(&self.bus, recorded, asked, |id| Frame::Callback {
                id,
                name: name.into(),
                input,
                freeform: false,
                context,
                hand: Some(hand.into()),
            })
            .await
            .unwrap_or_else(|error| ToolOutput::error(error.to_string()))
        })
    }

    fn copy<'a>(
        &'a self,
        from_hand: Option<&'a str>,
        from_path: &'a str,
        to_hand: Option<&'a str>,
        to_path: &'a str,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, ToolOutput> {
        let context = RemoteContext::from_context(context);
        let here = Option::clone(&self.name.get());
        let from_hand = from_hand.map(str::to_owned).or_else(|| here.clone());
        let to_hand = to_hand.map(str::to_owned).or(here);
        let input = json!({
            "from_hand": from_hand,
            "from_path": from_path,
            "to_hand": to_hand,
            "to_path": to_path,
        });
        Box::pin(async move {
            let recorded = Some(context.call_id.clone());
            let asked = Some((asked_key(&context.call_id), input.clone()));
            callback(&self.bus, recorded, asked, |id| Frame::Callback {
                id,
                name: crate::embedded::COPY_HOST_TOOL.into(),
                input,
                freeform: false,
                context,
                hand: None,
            })
            .await
            .unwrap_or_else(|error| ToolOutput::error(error.to_string()))
        })
    }
}

#[derive(Clone)]
struct CallbackOrigin {
    id: String,
    label: String,
    activity: Arc<LastActivity>,
    turn: u64,
    definitions: Arc<[ToolDefinition]>,
}

#[derive(Clone, Default)]
struct CallbackCatalogState {
    turn: u64,
    origins: Vec<CallbackOrigin>,
    selected_tools: Option<Vec<String>>,
}

#[derive(Clone)]
struct CallbackCatalog {
    session_id: Arc<str>,
    state: Arc<Atom<CallbackCatalogState>>,
    bus: Arc<CallbackBus>,
}

impl CallbackCatalog {
    fn register(
        &self,
        origin: &str,
        label: &str,
        definitions: Vec<ToolDefinition>,
    ) -> Result<(), CodeModeHostError> {
        let activity = Arc::new(LastActivity::new());
        let definitions: Arc<[ToolDefinition]> = Arc::from(definitions);
        self.state.modify(|state| {
            if state.origins.iter().any(|entry| entry.id == origin) {
                return Err(error("callback origin is already active"));
            }
            let turn = state.turn;
            state.origins.push(CallbackOrigin {
                id: origin.into(),
                label: label.into(),
                activity: Arc::clone(&activity),
                turn,
                definitions: Arc::clone(&definitions),
            });
            Ok(())
        })
    }

    fn touch(&self, call_id: &str) {
        let origin = origin(call_id);
        self.state.read(|state| {
            if let Some(entry) = state.origins.iter().find(|entry| entry.id == origin) {
                entry.activity.touch();
            }
        });
    }

    fn turn(&self) -> u64 {
        self.state.read(|state| state.turn)
    }

    fn begin_turn(&self) {
        self.state.update(|state| state.turn += 1);
    }

    fn adopt(&self, origin: &str, turn: u64) {
        self.state.update(|state| {
            if let Some(entry) = state.origins.iter_mut().find(|entry| entry.id == origin) {
                entry.turn = turn;
            }
        });
    }

    fn forget(&self, origin: &str) -> bool {
        self.bus.answers.forget(&format!("{origin}/"));
        self.state
            .try_update(|state| {
                let index = state.origins.iter().position(|entry| entry.id == origin)?;
                state.origins.remove(index);
                Some(())
            })
            .is_some()
    }

    fn finish(&self, origin: &str) {
        if self.forget(origin)
            && let Ok(text) = self.bus.outgoing.encode(&Frame::DetachedComplete {
                session_id: self.session_id.to_string(),
                origin_call_id: origin.into(),
            })
        {
            self.bus.outgoing.queue(text);
        }
    }

    fn finish_turn(&self, turn: Option<u64>) {
        let origins = self.state.read(|state| {
            state
                .origins
                .iter()
                .filter(|entry| turn.is_none_or(|turn| entry.turn == turn))
                .map(|entry| entry.id.clone())
                .collect::<Vec<_>>()
        });
        for origin in origins {
            self.finish(&origin);
        }
    }

    fn definition(&self, origin: &str, name: &str) -> Option<ToolDefinition> {
        self.state.read(|state| {
            state
                .origins
                .iter()
                .find(|entry| entry.id == origin)?
                .definitions
                .iter()
                .find(|definition| definition.name() == name)
                .cloned()
        })
    }
}

#[derive(Clone)]
pub struct HandBrain {
    catalog: CallbackCatalog,
    hands: Arc<HandCallbacks>,
}

impl HandBrain {
    #[must_use]
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        let state = self.catalog.state.get();
        let mut names = HashSet::new();
        state
            .origins
            .iter()
            .rev()
            .flat_map(|entry| entry.definitions.iter())
            .filter(|definition| names.insert(definition.name().to_owned()))
            .cloned()
            .collect()
    }

    #[must_use]
    pub fn tools(&self, call_id: &str) -> Vec<Arc<dyn Tool>> {
        let origin = origin(call_id);
        self.catalog.state.read(|state| {
            state
                .origins
                .iter()
                .find(|entry| entry.id == origin)
                .map(|entry| {
                    entry
                        .definitions
                        .iter()
                        .map(|definition| {
                            Arc::new(CallbackTool {
                                definition: definition.clone(),
                                bus: Arc::clone(&self.catalog.bus),
                            }) as Arc<dyn Tool>
                        })
                        .collect()
                })
                .unwrap_or_default()
        })
    }

    pub async fn execute(
        &self,
        name: &str,
        input: Value,
        context: ToolContext<'_>,
    ) -> Option<ToolOutput> {
        let definition = self.catalog.definition(origin(context.call_id()), name)?;
        let freeform = matches!(definition, ToolDefinition::Custom { .. });
        if freeform && !input.is_string() {
            return Some(ToolOutput::error("custom callback input must be a string"));
        }
        let context = RemoteContext::from_context(context);
        Some(
            match execute_callback(
                &self.catalog.bus,
                definition.name().into(),
                input,
                freeform,
                context,
            )
            .await
            {
                Ok(output) => output,
                Err(error) => ToolOutput::error(error.to_string()),
            },
        )
    }

    #[must_use]
    pub fn hand_calls(&self) -> Arc<dyn HandCalls> {
        self.hands.clone()
    }
}

struct OriginGuard {
    catalog: CallbackCatalog,
    origin: String,
    replied: bool,
}

impl Drop for OriginGuard {
    fn drop(&mut self) {
        if !self.replied {
            self.catalog.finish(&self.origin);
        }
    }
}

type ReplyResult = Result<Option<Value>, String>;

enum LiveReply {
    Encoded(String),
    Result(ReplyResult),
}

enum FullReply {
    Execution {
        execution: Box<CodeModeExecution>,
        status: Option<String>,
    },
}

impl FullReply {
    fn encode(self, outgoing: &Outgoing, id: u64) -> Result<String, CodeModeHostError> {
        match self {
            Self::Execution { execution, status } => {
                let value = SentCalls::new().encode(&execution);
                reply_text(outgoing, id, Ok(Some(value)), status.as_deref())
            }
        }
    }
}

enum RetainedText {
    Ready(Arc<String>),
    Lazy(Option<FullReply>),
}

impl RetainedText {
    fn text(&mut self, outgoing: &Outgoing, id: u64) -> Result<Arc<String>, CodeModeHostError> {
        match self {
            Self::Ready(text) => Ok(Arc::clone(text)),
            Self::Lazy(slot) => {
                let full = slot.take().expect("lazy retained reply is populated");
                let text = Arc::new(full.encode(outgoing, id)?);
                *self = Self::Ready(Arc::clone(&text));
                Ok(text)
            }
        }
    }
}

struct Done {
    id: u64,
    live: LiveReply,
    full: Option<FullReply>,
    status: Option<String>,
}

struct Running {
    resumable: bool,
    connection: u64,
    work: Arc<Pending>,
    ended: Arc<AtomicBool>,
    cancel: Option<Cancel>,
}

struct Retained {
    text: RetainedText,
    work: Arc<Pending>,
    ended: Arc<AtomicBool>,
}

#[derive(Clone)]
struct Pending {
    kind: BusyKind,
    id: String,
    label: String,
    session_id: String,
    since: Instant,
}

impl Pending {
    fn new(id: u64, operation: &RemoteOperation) -> Self {
        let request = |label: &str, session_id: &str| {
            (
                BusyKind::Request,
                id.to_string(),
                label.to_owned(),
                session_id.to_owned(),
            )
        };
        let (kind, id, label, session_id) = match operation {
            RemoteOperation::Execute {
                source, context, ..
            } => (
                BusyKind::Cell,
                context.call_id.clone(),
                source
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty() && !line.starts_with("// @exec:"))
                    .unwrap_or_default()
                    .to_owned(),
                context.session_id.clone(),
            ),
            RemoteOperation::Call { name, context, .. } => (
                BusyKind::Call,
                context.call_id.clone(),
                name.clone(),
                context.session_id.clone(),
            ),
            RemoteOperation::Wait { context, .. } => request("wait", &context.session_id),
            RemoteOperation::DetachTurn { session_id } => request("detach turn", session_id),
            RemoteOperation::CancelTurn { session_id, .. } => request("cancel turn", session_id),
            RemoteOperation::Cancel { session_id } => request("cancel", session_id),
            RemoteOperation::CancelCall { session_id, .. } => request("cancel call", session_id),
            RemoteOperation::BeginTurn { session_id } => request("begin turn", session_id),
            RemoteOperation::Preempt { session_id } => request("preempt", session_id),
            RemoteOperation::SettlePreempt { session_id } => request("settle preempt", session_id),
            RemoteOperation::EndTurn { session_id, .. } => request("end turn", session_id),
            RemoteOperation::Notices { session_id, .. } => request("notices", session_id),
            RemoteOperation::Capabilities => request("capabilities", ""),
            RemoteOperation::RequestCapability { name, .. } => request(name, ""),
            RemoteOperation::HostInfo => request("host info", ""),
            RemoteOperation::Peer { .. } => request("peer", ""),
        };
        Self {
            kind,
            id,
            label,
            session_id,
            since: Instant::now(),
        }
    }

    fn item(&self) -> BusyItem {
        BusyItem {
            kind: self.kind,
            id: self.id.clone(),
            label: self.label.clone(),
            session_id: Some(self.session_id.clone()),
            silent_for: self.since.elapsed(),
        }
    }
}

struct Listed {
    work: Arc<Pending>,
    ended: Arc<AtomicBool>,
    next: Option<Arc<Self>>,
}

impl Drop for Listed {
    fn drop(&mut self) {
        let mut next = self.next.take();
        while let Some(node) = next {
            next = Arc::try_unwrap(node)
                .ok()
                .and_then(|mut node| node.next.take());
        }
    }
}

type Session = (Arc<dyn HandSession>, CallbackCatalog);

type Listing = (String, Arc<dyn HandSession>, CallbackCatalog);

#[derive(Default)]
struct Board {
    sessions: Atom<Vec<Listing>>,
    work: Atom<Option<Arc<Listed>>>,
}

impl Board {
    fn items(&self, items: &mut Vec<BusyItem>) {
        for (session_id, session, catalog) in self.sessions.get().iter() {
            catalog.state.read(|state| {
                items.extend(state.origins.iter().map(|origin| BusyItem {
                    kind: BusyKind::Cell,
                    id: origin.id.clone(),
                    label: origin.label.clone(),
                    session_id: Some(session_id.clone()),
                    silent_for: origin.activity.silent_for(),
                }));
            });
            items.extend(
                session
                    .running_tasks()
                    .into_iter()
                    .map(|task| BusyItem::task(task, Some(session_id))),
            );
        }
        let mut next = Option::clone(&self.work.get());
        while let Some(node) = next {
            next = node.next.clone();
            if node.ended.load(Ordering::Acquire) {
                continue;
            }
            let work = &node.work;
            let listed = work.kind == BusyKind::Cell
                && items.iter().any(|item| {
                    item.kind == BusyKind::Cell
                        && item.id == work.id
                        && item.session_id.as_deref() == Some(work.session_id.as_str())
                });
            if !listed {
                items.push(work.item());
            }
        }
    }
}

enum Event {
    Catalog {
        max_frame_bytes: usize,
        held: Option<String>,
        reply: oneshot::Sender<Result<String, CodeModeHostError>>,
    },
    Digest {
        reply: oneshot::Sender<Result<String, CodeModeHostError>>,
    },
    Connect {
        link: Link,
        standby: bool,
    },
    Promote {
        connection: u64,
    },
    Frame {
        connection: u64,
        frame: Frame,
    },
    Closed {
        connection: u64,
        reply: oneshot::Sender<()>,
    },
    Reset {
        reply: oneshot::Sender<()>,
    },
}

struct Link {
    connection: u64,
    wire: OutboundWire,
    max_frame_bytes: usize,
    ended: oneshot::Sender<CodeModeHostError>,
    moved: oneshot::Sender<()>,
}

pub struct HandConnection {
    pub id: u64,
    pub failed: oneshot::Receiver<CodeModeHostError>,
    pub moved: oneshot::Receiver<()>,
}

#[derive(Clone)]
pub struct HandCore {
    events: mpsc::UnboundedSender<Event>,
    connections: Arc<AtomicU64>,
}

impl HandCore {
    pub fn new(
        host: Arc<dyn HandHost>,
        options: ExecutorOptions,
        activity: HandActivity,
    ) -> (Self, HostFuture<'static, ()>) {
        let (events, inbox) = mpsc::unbounded_channel();
        let state = State::new(host, options, activity);
        (
            Self {
                events,
                connections: Arc::default(),
            },
            Box::pin(drive(state, inbox)),
        )
    }

    pub async fn catalog(&self, max_frame_bytes: usize) -> Result<String, CodeModeHostError> {
        self.held_catalog(max_frame_bytes, None).await
    }

    pub async fn held_catalog(
        &self,
        max_frame_bytes: usize,
        held: Option<String>,
    ) -> Result<String, CodeModeHostError> {
        let (reply, answer) = oneshot::channel();
        self.events
            .send(Event::Catalog {
                max_frame_bytes,
                held,
                reply,
            })
            .map_err(|_| error("the hand stopped"))?;
        answer.await.map_err(|_| error("the hand stopped"))?
    }

    pub async fn catalog_digest(&self) -> Result<String, CodeModeHostError> {
        let (reply, answer) = oneshot::channel();
        self.events
            .send(Event::Digest { reply })
            .map_err(|_| error("the hand stopped"))?;
        answer.await.map_err(|_| error("the hand stopped"))?
    }

    #[must_use]
    pub fn connect(
        &self,
        wire: mpsc::UnboundedSender<String>,
        max_frame_bytes: usize,
    ) -> HandConnection {
        self.link(OutboundWire::Owned(wire), max_frame_bytes, false)
    }

    #[must_use]
    pub fn connect_shared(
        &self,
        wire: mpsc::UnboundedSender<Arc<String>>,
        max_frame_bytes: usize,
    ) -> HandConnection {
        self.link(OutboundWire::Shared(wire), max_frame_bytes, false)
    }

    #[must_use]
    pub fn standby(
        &self,
        wire: mpsc::UnboundedSender<String>,
        max_frame_bytes: usize,
    ) -> HandConnection {
        self.link(OutboundWire::Owned(wire), max_frame_bytes, true)
    }

    #[must_use]
    pub fn standby_shared(
        &self,
        wire: mpsc::UnboundedSender<Arc<String>>,
        max_frame_bytes: usize,
    ) -> HandConnection {
        self.link(OutboundWire::Shared(wire), max_frame_bytes, true)
    }

    fn link(&self, wire: OutboundWire, max_frame_bytes: usize, standby: bool) -> HandConnection {
        let connection = self.connections.fetch_add(1, Ordering::Relaxed) + 1;
        let (ended, failed) = oneshot::channel();
        let (moved, moving) = oneshot::channel();
        let _ = self.events.send(Event::Connect {
            link: Link {
                connection,
                wire,
                max_frame_bytes,
                ended,
                moved,
            },
            standby,
        });
        HandConnection {
            id: connection,
            failed,
            moved: moving,
        }
    }

    pub fn promote(&self, connection: u64) {
        let _ = self.events.send(Event::Promote { connection });
    }

    pub fn receive(&self, connection: u64, frame: Frame) {
        let _ = self.events.send(Event::Frame { connection, frame });
    }

    pub async fn closed(&self, connection: u64) {
        let (reply, done) = oneshot::channel();
        if self
            .events
            .send(Event::Closed { connection, reply })
            .is_ok()
        {
            let _ = done.await;
        }
    }

    pub async fn reset(&self) {
        let (reply, done) = oneshot::channel();
        if self.events.send(Event::Reset { reply }).is_ok() {
            let _ = done.await;
        }
    }
}

async fn due(sleep: &mut Option<HostFuture<'static, ()>>) {
    match sleep {
        Some(sleep) => sleep.as_mut().await,
        None => std::future::pending().await,
    }
}

async fn drive(mut state: State, mut inbox: mpsc::UnboundedReceiver<Event>) {
    loop {
        state.publish();
        nanocode_sync::select! {
            Some(done) = state.results.recv() => {
                if let Err(issue) = state.deliver(done) {
                    nanocode_trace::error!(%issue, "remote reply could not be encoded");
                }
            },
            () = due(&mut state.work_due) => state.publish_work(),
            event = inbox.recv() => match event {
                Some(event) => state.event(event).await,
                None => break,
            },
        }
    }
    state.reset().await;
}

struct State {
    host: Arc<dyn HandHost>,
    options: ExecutorOptions,
    definitions: Option<Vec<ToolDefinition>>,
    outgoing: Outgoing,
    bus: Arc<CallbackBus>,
    callbacks: Arc<HandCallbacks>,
    sessions: HashMap<String, Session>,
    tasks: HashMap<u64, AbortHandle>,
    finished: mpsc::UnboundedSender<Done>,
    results: mpsc::UnboundedReceiver<Done>,
    running: HashMap<u64, Running>,
    calls: HashMap<String, Cancel>,
    turn_calls: HashMap<(String, String), Cancel>,
    retained: HashMap<u64, Retained>,
    brain_tools: HashMap<String, Vec<ToolDefinition>>,
    earlier_brain_tools: HashMap<String, Vec<ToolDefinition>>,
    connection: u64,
    ended: Option<oneshot::Sender<CodeModeHostError>>,
    moving: Option<oneshot::Sender<()>>,
    standby: Option<Link>,
    resumable: bool,
    activity: HandActivity,
    board: Arc<Board>,
    work: Option<Arc<Listed>>,
    work_due: Option<HostFuture<'static, ()>>,
    listed: usize,
    unlisted: usize,
    busy: bool,
    hold: Option<AbortHandle>,
}

impl State {
    fn new(host: Arc<dyn HandHost>, options: ExecutorOptions, activity: HandActivity) -> Self {
        let outgoing = Outgoing::new();
        let bus = Arc::new(CallbackBus {
            outgoing: outgoing.clone(),
            pending: Atom::default(),
            next: AtomicU64::new(0),
            timeout: options.callback_timeout,
            holding: AtomicBool::new(false),
            answers: Arc::default(),
        });
        let callbacks = Arc::new(HandCallbacks {
            bus: Arc::clone(&bus),
            name: Atom::new(options.name.clone()),
        });
        let (finished, results) = mpsc::unbounded_channel();
        let board = activity.attach();
        Self {
            host,
            options,
            definitions: None,
            outgoing,
            bus,
            callbacks,
            sessions: HashMap::new(),
            tasks: HashMap::new(),
            finished,
            results,
            running: HashMap::new(),
            calls: HashMap::new(),
            turn_calls: HashMap::new(),
            retained: HashMap::new(),
            brain_tools: HashMap::new(),
            earlier_brain_tools: HashMap::new(),
            connection: 0,
            ended: None,
            moving: None,
            standby: None,
            resumable: false,
            activity,
            board,
            work: None,
            work_due: None,
            listed: 0,
            unlisted: 0,
            busy: false,
            hold: None,
        }
    }

    async fn event(&mut self, event: Event) {
        match event {
            Event::Catalog {
                max_frame_bytes,
                held,
                reply,
            } => {
                let _ = reply.send(self.catalog(max_frame_bytes, held).await);
            }
            Event::Digest { reply } => {
                let _ = reply.send(super::catalog_digest(&self.definitions().await));
            }
            Event::Connect { link, standby } => {
                if standby {
                    self.standby = Some(link);
                } else {
                    self.attach(link);
                }
            }
            Event::Promote { connection } => {
                self.promote(connection);
            }
            Event::Frame { connection, frame } => {
                if connection != self.connection && !self.promote(connection) {
                    return;
                }
                if let Err(issue) = self.frame(frame).await
                    && let Some(ended) = self.ended.take()
                {
                    self.outgoing.wire.set(None);
                    let _ = ended.send(issue);
                }
            }
            Event::Closed { connection, reply } => {
                if self
                    .standby
                    .as_ref()
                    .is_some_and(|link| link.connection == connection)
                {
                    self.standby = None;
                } else if connection == self.connection {
                    self.ended = None;
                    self.disconnected();
                    if !self.resumable {
                        self.reset().await;
                    }
                    self.publish();
                }
                let _ = reply.send(());
            }
            Event::Reset { reply } => {
                self.reset().await;
                let _ = reply.send(());
            }
        }
    }

    fn attach(&mut self, link: Link) {
        self.connection = link.connection;
        self.ended = Some(link.ended);
        self.moving = Some(link.moved);
        self.outgoing
            .limit
            .store(link.max_frame_bytes, Ordering::Relaxed);
        self.outgoing.connect(link.wire);
        self.earlier_brain_tools = std::mem::take(&mut self.brain_tools);
    }

    fn promote(&mut self, connection: u64) -> bool {
        let Some(link) = self.standby.take_if(|link| link.connection == connection) else {
            return false;
        };
        if self.ended.take().is_some() {
            self.disconnected();
        }
        self.attach(link);
        self.publish();
        true
    }

    async fn catalog(
        &mut self,
        max_frame_bytes: usize,
        held: Option<String>,
    ) -> Result<String, CodeModeHostError> {
        if self.outgoing.lost() {
            self.reset().await;
            if self.options.runtime_id.is_some() {
                self.options.runtime_id = Some(nanocode_platform::uuid_v4().to_string());
            }
        }
        self.activity
            .shared
            .runtime
            .set(self.options.runtime_id.clone());
        let mut capabilities = self.capability_list().await;
        if self.options.moves {
            capabilities.push(super::move_capability());
        }
        let frame = Frame::Catalog {
            definitions: if held.is_some() {
                Vec::new()
            } else {
                self.definitions().await
            },
            name: self.options.name.clone(),
            workspace: self.host.workspace(),
            runtime_id: self.options.runtime_id.clone(),
            max_frame_bytes: Some(max_frame_bytes),
            resumable: self.options.runtime_id.is_some(),
            tool_selection: self.host.selects_tools(),
            cancels_calls: true,
            caches_local_tools: true,
            job_notices: true,
            environment: self
                .options
                .environment
                .clone()
                .or_else(|| self.host.environment()),
            capabilities,
            tools_only: self.tools_only(),
            version: self.options.version.clone(),
            host: match &self.options.host_info {
                Some(source) => Some(source().await),
                None => None,
            },
        };
        match held {
            Some(catalog_hash) => super::bodiless_catalog(&frame, &catalog_hash, max_frame_bytes),
            None => frame.encode(max_frame_bytes),
        }
    }

    async fn definitions(&mut self) -> Vec<ToolDefinition> {
        if let Some(definitions) = &self.definitions {
            return definitions.clone();
        }
        let definitions = self.host.definitions().await;
        self.definitions = Some(definitions.clone());
        definitions
    }

    fn spawn(&mut self, id: u64, task: HostFuture<'static, ()>) {
        let (handle, registration) = AbortHandle::new_pair();
        self.tasks.insert(id, handle);
        self.host.spawn(Box::pin(async move {
            let _ = Abortable::new(task, registration).await;
        }));
    }

    fn list(&mut self, work: &Arc<Pending>) -> Arc<AtomicBool> {
        let ended = Arc::new(AtomicBool::new(false));
        self.work = Some(Arc::new(Listed {
            work: Arc::clone(work),
            ended: Arc::clone(&ended),
            next: self.work.take(),
        }));
        self.listed += 1;
        self.work_changed();
        ended
    }

    fn work_changed(&mut self) {
        if self.work_due.is_none() {
            self.work_due = Some(Box::pin(nanocode_platform::sleep(WORK_PUBLISH_DELAY)));
        }
    }

    fn publish_work(&mut self) {
        self.work_due = None;
        self.board.work.set(self.work.clone());
    }

    fn unlist(&mut self, ended: &AtomicBool) {
        ended.store(true, Ordering::Release);
        self.unlisted += 1;
        if self.unlisted * 2 <= self.listed {
            return;
        }
        let mut live = Vec::new();
        let mut next = self.work.clone();
        while let Some(node) = next {
            if !node.ended.load(Ordering::Acquire) {
                live.push((Arc::clone(&node.work), Arc::clone(&node.ended)));
            }
            next = node.next.clone();
        }
        self.listed = live.len();
        self.unlisted = 0;
        let mut head = None;
        for (work, ended) in live.into_iter().rev() {
            head = Some(Arc::new(Listed {
                work,
                ended,
                next: head,
            }));
        }
        self.work = head;
        self.work_changed();
    }

    fn publish_sessions(&self) {
        self.board.sessions.set(
            self.sessions
                .iter()
                .map(|(session_id, (session, catalog))| {
                    (session_id.clone(), Arc::clone(session), catalog.clone())
                })
                .collect(),
        );
    }

    fn publish(&mut self) {
        let busy = !self.running.is_empty()
            || !self.retained.is_empty()
            || !self.bus.idle()
            || self
                .sessions
                .values()
                .any(|(_, catalog)| catalog.state.read(|state| !state.origins.is_empty()));
        self.activity.report(self.busy, busy);
        self.busy = busy;
    }

    fn disconnected(&mut self) {
        self.outgoing.wire.set(None);
        self.bus.hold();
        let bus = Arc::clone(&self.bus);
        let hold = self.options.callback_hold.unwrap_or(DEFAULT_CALLBACK_HOLD);
        let (handle, registration) = AbortHandle::new_pair();
        self.host.spawn(Box::pin(async move {
            if Abortable::new(nanocode_platform::sleep(hold), registration)
                .await
                .is_ok()
            {
                bus.fail_pending();
            }
        }));
        if let Some(previous) = self.hold.replace(handle) {
            previous.abort();
        }
        self.publish_work();
    }

    async fn reset(&mut self) {
        self.outgoing.wire.set(None);
        if let Some(timer) = self.hold.take() {
            timer.abort();
        }
        self.bus.fail_pending();
        self.outgoing.clear_backlog();
        for (_, task) in self.tasks.drain() {
            task.abort();
        }
        for (_, (session, _)) in std::mem::take(&mut self.sessions) {
            session.close().await;
        }
        while self.results.try_recv().is_ok() {}
        self.running.clear();
        self.calls.clear();
        self.turn_calls.clear();
        self.retained.clear();
        self.work = None;
        self.publish_work();
        self.listed = 0;
        self.unlisted = 0;
        self.publish_sessions();
        self.resumable = false;
        self.publish();
    }

    fn finish(&self, id: u64, live: ReplyResult) {
        let _ = self.finished.send(Done {
            id,
            live: LiveReply::Result(live),
            full: None,
            status: None,
        });
    }

    fn deliver(&mut self, done: Done) -> Result<(), CodeModeHostError> {
        let Done {
            id,
            live,
            full,
            status,
        } = done;
        self.tasks.remove(&id);
        let running = self.running.remove(&id);
        let reconnected = running
            .as_ref()
            .is_some_and(|running| running.connection != self.connection);
        let status = status.as_deref();
        let refused = matches!(&live, LiveReply::Result(Err(message)) if message == NOT_RECEIVED);
        let encode_live = |outgoing: &Outgoing, live: LiveReply| match live {
            LiveReply::Encoded(text) => Ok(text),
            LiveReply::Result(result) => reply_text(outgoing, id, result, status),
        };
        match running {
            Some(running) if running.resumable && !refused => {
                let (retained, shared) = match full {
                    Some(full) if !reconnected => {
                        let text = encode_live(&self.outgoing, live)?;
                        (RetainedText::Lazy(Some(full)), Arc::new(text))
                    }
                    Some(full) => {
                        let shared = Arc::new(full.encode(&self.outgoing, id)?);
                        (RetainedText::Ready(Arc::clone(&shared)), shared)
                    }
                    None => {
                        let shared = Arc::new(encode_live(&self.outgoing, live)?);
                        (RetainedText::Ready(Arc::clone(&shared)), shared)
                    }
                };
                let work = Arc::new(Pending {
                    kind: BusyKind::Reply,
                    since: Instant::now(),
                    ..Pending::clone(&running.work)
                });
                self.unlist(&running.ended);
                let ended = self.list(&work);
                self.retained.insert(
                    id,
                    Retained {
                        text: retained,
                        work,
                        ended,
                    },
                );
                let _ = self.outgoing.push_shared(shared);
            }
            Some(running) => {
                self.unlist(&running.ended);
                let text = encode_live(&self.outgoing, live)?;
                let _ = self.outgoing.push(text);
            }
            None => {
                let text = encode_live(&self.outgoing, live)?;
                let _ = self.outgoing.push(text);
            }
        }
        Ok(())
    }

    fn resume(&mut self, pending: &[u64]) -> Result<(), CodeModeHostError> {
        if let Some(timer) = self.hold.take() {
            timer.abort();
        }
        for text in self.bus.take_held() {
            self.outgoing.push(text)?;
        }
        self.outgoing.flush()?;
        let wanted = pending.iter().copied().collect::<HashSet<_>>();
        let forgotten = self
            .retained
            .keys()
            .filter(|id| !wanted.contains(id))
            .copied()
            .collect::<Vec<_>>();
        for id in forgotten {
            if let Some(retained) = self.retained.remove(&id) {
                self.unlist(&retained.ended);
            }
        }
        for id in pending {
            if let Some(retained) = self.retained.get_mut(id) {
                let text = retained.text.text(&self.outgoing, *id)?;
                self.outgoing.push_shared(text)?;
            } else if !self.running.contains_key(id) {
                self.outgoing.send(&Frame::Reply {
                    id: *id,
                    result: Err(NOT_RECEIVED.into()),
                })?;
            }
        }
        Ok(())
    }

    fn end_turn(&mut self, id: u64, session_id: String, turn_id: String, hook_event_name: String) {
        self.turn_calls
            .remove(&(session_id.clone(), turn_id.clone()));
        let host = Arc::clone(&self.host);
        let finished = self.finished.clone();
        self.spawn(
            id,
            Box::pin(async move {
                host.end_turn(&session_id, &turn_id, &hook_event_name).await;
                let _ = finished.send(Done {
                    id,
                    live: LiveReply::Result(Ok(None)),
                    full: None,
                    status: None,
                });
            }),
        );
    }

    fn tools_only(&self) -> bool {
        self.options.tools_only || !self.host.runs_cells()
    }

    fn capability_list(&self) -> HostFuture<'static, Vec<HandCapability>> {
        let host = Arc::clone(&self.host);
        let device = self.options.device.clone();
        Box::pin(async move { listed(&host, device.as_ref()).await })
    }

    fn capability(&mut self, id: u64, operation: RemoteOperation) {
        let host = Arc::clone(&self.host);
        let device = self.options.device.clone();
        let host_info = self.options.host_info.clone();
        let finished = self.finished.clone();
        self.spawn(
            id,
            Box::pin(async move {
                let live = match operation {
                    RemoteOperation::RequestCapability { name, reason } => {
                        let offered = match &device {
                            Some(device) => device
                                .capabilities()
                                .await
                                .iter()
                                .any(|capability| capability.name == name),
                            None => false,
                        };
                        match (&device, offered) {
                            (Some(device), true) => device.request(&name, &reason).await,
                            _ => host.request_capability(&name, &reason).await,
                        }
                        .map(|permission| Some(json!({ "permission": permission })))
                    }
                    RemoteOperation::HostInfo => match host_info {
                        Some(source) => Ok(Some(json!({ "host": source().await }))),
                        None => Err("this hand reports no host information".to_owned()),
                    },
                    RemoteOperation::Peer { operation } => host
                        .peer(operation)
                        .await
                        .map(Some)
                        .map_err(|issue| issue.to_string()),
                    _ => Ok(Some(
                        json!({ "capabilities": listed(&host, device.as_ref()).await }),
                    )),
                };
                let _ = finished.send(Done {
                    id,
                    live: LiveReply::Result(live),
                    full: None,
                    status: None,
                });
            }),
        );
    }

    async fn frame(&mut self, frame: Frame) -> Result<(), CodeModeHostError> {
        match frame {
            Frame::CallbackResult { id, result } => self.bus.answer(id, result),
            Frame::Ack { ids } => {
                for id in ids {
                    if let Some(retained) = self.retained.remove(&id) {
                        self.unlist(&retained.ended);
                    }
                }
            }
            Frame::Resume { pending } => self.resume(&pending)?,
            Frame::Move => {
                if let Some(moving) = self.moving.take() {
                    let _ = moving.send(());
                }
            }
            Frame::Request {
                id,
                operation,
                max_frame_bytes,
                resumable,
                extend_yield,
            } => {
                self.request(id, operation, max_frame_bytes, resumable, extend_yield)
                    .await?;
            }
            _ => return Err(error("unexpected brain frame")),
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    async fn request(
        &mut self,
        id: u64,
        mut operation: RemoteOperation,
        max_frame_bytes: Option<usize>,
        resumable: bool,
        extend_yield: bool,
    ) -> Result<(), CodeModeHostError> {
        let outgoing = self.outgoing.clone();
        if let Some(bytes) = max_frame_bytes {
            outgoing.limit.fetch_min(bytes, Ordering::Relaxed);
        }
        self.resumable |= resumable;
        let work = Arc::new(Pending::new(id, &operation));
        let known = self
            .running
            .get(&id)
            .map(|running| Arc::clone(&running.work))
            .or_else(|| {
                self.retained
                    .get(&id)
                    .map(|retained| Arc::clone(&retained.work))
            });
        if let Some(known) = known {
            if known.id != work.id {
                outgoing.send(&Frame::Reply {
                    id,
                    result: Err(REQUEST_IN_USE.into()),
                })?;
            } else if let Some(retained) = self.retained.get_mut(&id) {
                let text = retained.text.text(&outgoing, id)?;
                outgoing.push_shared(text)?;
            }
            return Ok(());
        }
        if self.activity.draining()
            && matches!(
                &operation,
                RemoteOperation::Execute { .. } | RemoteOperation::Call { .. }
            )
        {
            return outgoing.send(&Frame::Reply {
                id,
                result: Err(NOT_RECEIVED.into()),
            });
        }
        let session_id = work.session_id.clone();
        let ended = self.list(&work);
        self.running.insert(
            id,
            Running {
                resumable,
                connection: self.connection,
                work: Arc::clone(&work),
                ended,
                cancel: None,
            },
        );
        self.publish();
        if let RemoteOperation::Execute {
            local_tools,
            local_tools_key: Some(key),
            ..
        } = &mut operation
        {
            if !local_tools.is_empty() {
                self.brain_tools.insert(key.clone(), local_tools.clone());
            } else if let Some(known) = self.brain_tools.get(key) {
                local_tools.clone_from(known);
            } else if let Some(known) = self.earlier_brain_tools.remove(key) {
                local_tools.clone_from(&known);
                self.brain_tools.insert(key.clone(), known);
            } else {
                self.finish(id, Err(LOCAL_TOOLS_UNKNOWN.into()));
                return Ok(());
            }
        }
        if let RemoteOperation::EndTurn {
            session_id,
            turn_id,
            hook_event_name,
        } = operation
        {
            self.end_turn(id, session_id, turn_id, hook_event_name);
            return Ok(());
        }
        if matches!(
            operation,
            RemoteOperation::Capabilities
                | RemoteOperation::RequestCapability { .. }
                | RemoteOperation::HostInfo
                | RemoteOperation::Peer { .. }
        ) {
            self.capability(id, operation);
            return Ok(());
        }
        if matches!(operation, RemoteOperation::Execute { .. }) && self.tools_only() {
            self.finish(
                id,
                Err("this hand runs no scripts; call its tools with hand from a script that runs elsewhere. Nothing ran.".into()),
            );
            return Ok(());
        }
        let selected = match &operation {
            RemoteOperation::Execute { selected_tools, .. }
            | RemoteOperation::Call { selected_tools, .. } => Some(selected_tools.clone()),
            _ => None,
        };
        if let Some(Some(_)) = &selected
            && !self.host.selects_tools()
        {
            self.finish(
                id,
                Err("hand tool selection is unavailable with dynamic hand providers; nothing was dispatched".into()),
            );
            return Ok(());
        }
        if let Some(selected_tools) = &selected
            && let Some((session, catalog)) = self.sessions.get(&session_id)
            && catalog
                .state
                .read(|state| &state.selected_tools != selected_tools)
        {
            if catalog.state.read(|state| !state.origins.is_empty())
                || !session.running_tasks().is_empty()
                || self
                    .running
                    .iter()
                    .any(|(other, running)| *other != id && running.work.session_id == session_id)
            {
                self.finish(
                    id,
                    Err("hand tool selection cannot change while this session runs work; nothing was dispatched".into()),
                );
                return Ok(());
            }
            if let Some((session, _)) = self.sessions.remove(&session_id) {
                self.publish_sessions();
                session.close().await;
            }
        }
        if let Some(selected_tools) = &selected
            && !self.sessions.contains_key(&session_id)
        {
            let catalog = CallbackCatalog {
                session_id: Arc::from(session_id.as_str()),
                state: Arc::new(Atom::new(CallbackCatalogState {
                    selected_tools: selected_tools.clone(),
                    ..Default::default()
                })),
                bus: Arc::clone(&self.bus),
            };
            let brain = HandBrain {
                catalog: catalog.clone(),
                hands: Arc::clone(&self.callbacks),
            };
            let excluded = self
                .definitions()
                .await
                .into_iter()
                .filter(|definition| {
                    selected_tools
                        .as_ref()
                        .is_some_and(|names| !names.iter().any(|name| name == definition.name()))
                })
                .map(|definition| definition.name().to_owned())
                .collect();
            match self.host.open(&session_id, excluded, brain) {
                Ok(session) => {
                    self.sessions.insert(session_id.clone(), (session, catalog));
                    self.publish_sessions();
                }
                Err(issue) => {
                    self.finish(id, Err(issue.to_string()));
                    return Ok(());
                }
            }
        }
        if matches!(
            &operation,
            RemoteOperation::Cancel { .. } | RemoteOperation::CancelTurn { turn_id: None, .. }
        ) {
            if let Some(calls) = self.calls.remove(&session_id) {
                calls.cancel();
            }
            self.turn_calls
                .retain(|(session, _), _| session != &session_id);
        }
        if let RemoteOperation::CancelTurn {
            turn_id: Some(turn_id),
            ..
        } = &operation
        {
            if let Some(calls) = self
                .turn_calls
                .remove(&(session_id.clone(), turn_id.clone()))
            {
                calls.cancel();
            }
            self.finish(id, Ok(None));
            return Ok(());
        }
        if let RemoteOperation::CancelCall { call_id, .. } = &operation {
            for running in self.running.values().filter(|running| {
                running.work.session_id == session_id && running.work.id == *call_id
            }) {
                if let Some(cancel) = &running.cancel {
                    cancel.cancel();
                }
            }
            self.finish(id, Ok(None));
            return Ok(());
        }
        let session_calls = self.calls.entry(session_id.clone()).or_default().clone();
        let cancelled = match &operation {
            RemoteOperation::Call {
                context:
                    RemoteContext {
                        turn_id: Some(turn_id),
                        ..
                    },
                ..
            } => self
                .turn_calls
                .entry((session_id.clone(), turn_id.clone()))
                .or_insert_with(|| session_calls.child())
                .clone(),
            _ => session_calls,
        };
        let cancelled = match &operation {
            RemoteOperation::Call { .. } => {
                let call = cancelled.child();
                if let Some(running) = self.running.get_mut(&id) {
                    running.cancel = Some(call.clone());
                }
                call
            }
            _ => cancelled,
        };
        if let RemoteOperation::Execute {
            hand: Some(hand), ..
        } = &operation
        {
            self.callbacks.name.set(Some(hand.clone()));
        }
        if let RemoteOperation::Execute {
            local_tools,
            context,
            ..
        } = &operation
            && let Some((_, catalog)) = self.sessions.get(&session_id)
            && let Err(issue) = catalog.register(&context.call_id, &work.label, local_tools.clone())
        {
            self.finish(id, Err(issue.to_string()));
            return Ok(());
        }
        let session = if matches!(&operation, RemoteOperation::Cancel { .. }) {
            let removed = self.sessions.remove(&session_id);
            self.publish_sessions();
            removed
        } else {
            self.sessions
                .get(&session_id)
                .map(|(session, catalog)| (Arc::clone(session), catalog.clone()))
        };
        let session = session.map(|(session, catalog)| {
            let turn = catalog.turn();
            (session, catalog, turn)
        });
        if let Some((session, catalog, turn)) = &session {
            match &operation {
                RemoteOperation::CancelTurn { .. } => {
                    session
                        .cancel_turn(&mut Observer {
                            id,
                            outgoing: outgoing.clone(),
                            catalog: catalog.clone(),
                            calls: SentCalls::new(),
                            extend_yield: false,
                        })
                        .await;
                    catalog.finish_turn(Some(*turn));
                    self.finish(id, Ok(None));
                    return Ok(());
                }
                RemoteOperation::BeginTurn { .. } => {
                    session.begin_turn();
                    catalog.begin_turn();
                    self.finish(id, Ok(None));
                    return Ok(());
                }
                RemoteOperation::SettlePreempt { .. } => {
                    session.settle_preempt();
                    self.finish(id, Ok(None));
                    return Ok(());
                }
                RemoteOperation::DetachTurn { session_id } => {
                    session
                        .detach_turn(&mut |origin| {
                            Box::new(DetachedObserver {
                                session_id: session_id.clone(),
                                origin_call_id: origin.into(),
                                outgoing: outgoing.clone(),
                                catalog: catalog.clone(),
                                calls: SentCalls::new(),
                            })
                        })
                        .await;
                    self.finish(id, Ok(None));
                    return Ok(());
                }
                _ => {}
            }
        }
        let finished = self.finished.clone();
        self.spawn(
            id,
            Box::pin(async move {
                let mut status = None;
                let mut full = None;
                let live = match run(
                    id,
                    operation,
                    session,
                    &outgoing,
                    resumable,
                    extend_yield,
                    &cancelled,
                    &mut status,
                    &mut full,
                )
                .await
                {
                    Ok(live) => live,
                    Err(issue) => LiveReply::Result(Err(issue.to_string())),
                };
                let _ = finished.send(Done {
                    id,
                    live,
                    full,
                    status,
                });
            }),
        );
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
async fn run(
    id: u64,
    operation: RemoteOperation,
    session: Option<(Arc<dyn HandSession>, CallbackCatalog, u64)>,
    outgoing: &Outgoing,
    resumable: bool,
    extend_yield: bool,
    cancelled: &Cancel,
    status: &mut Option<String>,
    full: &mut Option<FullReply>,
) -> Result<LiveReply, CodeModeHostError> {
    let Some((session, catalog, turn)) = session else {
        return match operation {
            RemoteOperation::Wait { input, .. } => {
                let started = Instant::now();
                match crate::code_mode_spec::wait_arguments(&input) {
                    Ok(_) => Err(error(NO_CELLS)),
                    Err(message) => {
                        let execution = CodeModeExecution::failed(
                            started.elapsed().as_secs_f64(),
                            &message,
                            Vec::new(),
                        );
                        *status = Some(status_line(&execution));
                        Ok(LiveReply::Result(Ok(Some(
                            SentCalls::new().execution(execution),
                        ))))
                    }
                }
            }
            RemoteOperation::Execute { .. } | RemoteOperation::Call { .. } => Err(error(NO_CELLS)),
            RemoteOperation::Notices { .. } => {
                Ok(LiveReply::Result(Ok(Some(json!(JobNotices::default())))))
            }
            _ => Ok(LiveReply::Result(Ok(None))),
        };
    };
    let answered = Some(Arc::clone(&catalog.bus.answers));
    let mut observer = Observer {
        id,
        outgoing: outgoing.clone(),
        catalog: catalog.clone(),
        calls: SentCalls::new().answers(answered.clone()).asks(answered),
        extend_yield,
    };
    match operation {
        RemoteOperation::Execute {
            source, context, ..
        } => {
            let mut guard = OriginGuard {
                catalog: catalog.clone(),
                origin: context.call_id.clone(),
                replied: false,
            };
            let result = session
                .execute(&source, context.owned(), &mut observer)
                .await;
            if !result
                .as_ref()
                .is_ok_and(|execution| execution.cell.as_ref().is_some_and(|cell| cell.running))
            {
                catalog.forget(&guard.origin);
            }
            guard.replied = true;
            result.map(|value| {
                let line = status_line(&value);
                *status = Some(line.clone());
                observer.calls.rebase(outgoing.epoch());
                let live = observer.calls.encode(&value);
                if resumable {
                    *full = Some(FullReply::Execution {
                        execution: Box::new(value),
                        status: Some(line),
                    });
                }
                LiveReply::Result(Ok(Some(live)))
            })
        }
        RemoteOperation::Wait { input, context } => {
            let execution = session.wait(&input, context.owned(), &mut observer).await?;
            if let Some(cell) = &execution.cell {
                if cell.running {
                    catalog.adopt(&cell.origin_call_id, turn);
                } else {
                    catalog.forget(&cell.origin_call_id);
                }
            }
            let line = status_line(&execution);
            *status = Some(line.clone());
            observer.calls.rebase(outgoing.epoch());
            let live = observer.calls.encode(&execution);
            if resumable {
                *full = Some(FullReply::Execution {
                    execution: Box::new(execution),
                    status: Some(line),
                });
            }
            Ok(LiveReply::Result(Ok(Some(live))))
        }
        RemoteOperation::Call {
            name,
            input,
            context,
            ..
        } => {
            nanocode_sync::select! {
                output = session.call(&name, input, context.owned()) => {
                    match encode_call_reply_fast(
                        id,
                        output,
                        outgoing.limit.load(Ordering::Relaxed),
                    )? {
                        FastCallEncode::Direct(text) => Ok(LiveReply::Encoded(text)),
                        FastCallEncode::Fallback(output) => {
                            encode_output(*output).map(|value| LiveReply::Result(Ok(Some(value))))
                        }
                    }
                }
                () = cancelled.cancelled() => Err(error(CALL_CANCELLED)),
            }
        }
        RemoteOperation::Notices {
            session_id,
            yield_time_ms,
        } => Ok(LiveReply::Result(Ok(Some(json!(
            session
                .notices(&session_id, Duration::from_millis(yield_time_ms))
                .await
        ))))),
        RemoteOperation::Cancel { .. } => {
            session.cancel(&mut observer).await;
            catalog.finish_turn(None);
            session.close().await;
            Ok(LiveReply::Result(Ok(None)))
        }
        RemoteOperation::CancelTurn { .. } => {
            session.cancel_turn(&mut observer).await;
            catalog.finish_turn(Some(turn));
            Ok(LiveReply::Result(Ok(None)))
        }
        RemoteOperation::DetachTurn { session_id } => {
            session
                .detach_turn(&mut |origin| {
                    Box::new(DetachedObserver {
                        session_id: session_id.clone(),
                        origin_call_id: origin.into(),
                        outgoing: outgoing.clone(),
                        catalog: catalog.clone(),
                        calls: SentCalls::new(),
                    })
                })
                .await;
            Ok(LiveReply::Result(Ok(None)))
        }
        RemoteOperation::BeginTurn { .. } => {
            session.begin_turn();
            catalog.begin_turn();
            Ok(LiveReply::Result(Ok(None)))
        }
        RemoteOperation::Preempt { .. } => {
            session.preempt().await;
            Ok(LiveReply::Result(Ok(None)))
        }
        RemoteOperation::SettlePreempt { .. } => {
            session.settle_preempt();
            Ok(LiveReply::Result(Ok(None)))
        }
        RemoteOperation::EndTurn { .. }
        | RemoteOperation::CancelCall { .. }
        | RemoteOperation::Capabilities
        | RemoteOperation::RequestCapability { .. }
        | RemoteOperation::HostInfo
        | RemoteOperation::Peer { .. } => Ok(LiveReply::Result(Ok(None))),
    }
}

impl Drop for State {
    fn drop(&mut self) {
        self.activity.report(self.busy, false);
        self.activity.detach(&self.board);
    }
}

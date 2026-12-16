use super::*;
use nanocode_backend_claude_client::{ASYNC_WAIT_TOOL_NAME, ToolResultStatus};
use nanocode_code_mode::code_mode_spec::{RUNNING_STATUS, unchanged_yield};
use std::collections::BTreeMap;

pub(super) type Jobs = Arc<Atom<Board>>;

#[derive(Clone, Default)]
pub(super) struct Board {
    jobs: BTreeMap<String, Job>,
    next: u64,
    scanned: bool,
}

#[derive(Clone)]
struct Job {
    order: u64,
    work: Work,
}

#[derive(Clone)]
enum Work {
    Cell(u64),
    Host(Arc<Live>),
    Lost,
}

#[derive(Default)]
struct Live {
    done: nanocode_sync::Notify,
    reply: Slot<std::result::Result<ClaudeToolReply, String>>,
}

const ARRIVED: &str = "A result arrived.";
const DETACHED: &str = "This tool call is still running. Its result arrives later.";
const STOPPED: &str = "This tool call was stopped before it finished. Its outcome is unknown.";
const NOTHING_RUNNING: &str = "No call is running.";
const LATE: &str = "_nanocode_late";
const CALL: &str = "_nanocode_async_call";
const WAITED: &str = "_nanocode_async_waited";
const QUIET: &str = "_nanocode_async_quiet";
const RUNNING: &str = "_nanocode_async_running";
const CODE_EXEC: &str = "exec";
const CODE_WAIT: &str = "wait";
const MILLIS_PER_SECOND: u64 = 1000;
const HOLD_SLICE_SECONDS: u64 = 30;

pub(super) enum Held {
    Late(ContentBlock),
    Quiet,
}

pub(super) fn is_wait(state: &State, name: &str) -> bool {
    state.async_cells.is_some() && name == ASYNC_WAIT_TOOL_NAME
}

pub(super) fn install(
    definitions: &mut Vec<ToolDefinition>,
    handlers: &mut HashMap<String, Handler>,
    dynamic: &mut Vec<DynamicToolsFactory>,
    hooks: &[Arc<dyn crate::ClaudeToolHooks>],
    code_cells: &mut HashSet<String>,
    after: Option<Duration>,
) -> Option<Jobs> {
    let inner = Arc::new(Atom::new(None::<Handler>));
    let jobs = Jobs::default();
    let code = handlers.contains_key(CODE_EXEC);
    if code {
        inner.set(Some(handlers.remove(CODE_WAIT)?));
        definitions.retain(|definition| definition.name != CODE_WAIT);
    } else if dynamic.is_empty() && after.is_none() {
        return None;
    }
    if let Some(after) = after {
        for (name, handler) in handlers.iter_mut() {
            if !matches!(name.as_str(), CODE_EXEC | CODE_WAIT) && !code_cells.contains(name) {
                *handler = detach(handler.clone(), jobs.clone(), after);
            }
        }
    }
    if !dynamic.is_empty() && (!code || after.is_some()) {
        *dynamic = std::mem::take(dynamic)
            .into_iter()
            .map(|factory| {
                let inner = inner.clone();
                let hooks = hooks.to_vec();
                let jobs = jobs.clone();
                Arc::new(move || {
                    let mut catalog = factory();
                    if !code
                        && catalog.tools.iter().any(|(tool, _)| tool.name == CODE_EXEC)
                        && let Some(at) = catalog
                            .tools
                            .iter()
                            .position(|(tool, _)| tool.name == CODE_WAIT)
                    {
                        let (_, mut handler) = catalog.tools.remove(at);
                        for hook in hooks.iter().rev() {
                            handler = hooked_handler(CODE_WAIT.into(), handler, hook.clone());
                        }
                        inner.set(Some(handler));
                    }
                    if let Some(after) = after {
                        for (tool, handler) in &mut catalog.tools {
                            if !matches!(tool.name.as_str(), CODE_EXEC | CODE_WAIT) {
                                *handler = detach(handler.clone(), jobs.clone(), after);
                            }
                        }
                    }
                    catalog
                }) as DynamicToolsFactory
            })
            .collect();
        if !code {
            code_cells.insert(ASYNC_WAIT_TOOL_NAME.into());
        }
    }
    handlers.insert(
        ASYNC_WAIT_TOOL_NAME.into(),
        wait_handler(inner, jobs.clone()),
    );
    Some(jobs)
}

fn detach(handler: Handler, jobs: Jobs, after: Duration) -> Handler {
    Arc::new(move |input, invocation| {
        let call = invocation.call_id.clone();
        let jobs = jobs.clone();
        let mut work = handler(input, invocation);
        Box::pin(async move {
            if let Ok(reply) = nanocode_platform::timeout(after, &mut work).await {
                return reply;
            }
            let live = Arc::new(Live::default());
            let sink = live.clone();
            nanocode_platform::spawn(async move {
                sink.reply.put(work.await);
                sink.done.notify_one();
            });
            enroll(&jobs, call, Work::Host(live));
            Ok(ClaudeToolReply {
                content: ToolResultContent::Text(DETACHED.into()),
                is_error: false,
                metadata: Some(json!({ RUNNING: true })),
                structured_result: None,
            })
        })
    })
}

fn enroll(jobs: &Jobs, call: String, work: Work) {
    jobs.update(|board| {
        let order = board.next;
        board.next = order.saturating_add(1);
        board.jobs.insert(
            call.clone(),
            Job {
                order,
                work: work.clone(),
            },
        );
    });
}

fn revive_one(
    state: &State,
    jobs: &Jobs,
    call: &str,
    name: &str,
    events: &AgentEventPublisher,
    cursor: &Cursor,
) {
    let work = match &state.recovery {
        Some(recovery) if hosted(name) => {
            let live = Arc::new(Live::default());
            let sink = live.clone();
            let recovered = recovery(name, state.invocation(call, events, cursor));
            nanocode_platform::spawn(async move {
                sink.reply
                    .put(recovered.await.map_err(|_| STOPPED.to_owned()));
                sink.done.notify_one();
            });
            Work::Host(live)
        }
        _ => Work::Lost,
    };
    enroll(jobs, call.to_owned(), work);
}

pub(crate) fn detached(metadata: Option<&Value>) -> bool {
    metadata.is_some_and(|metadata| metadata.get(RUNNING).is_some())
}

pub(super) fn crashed(
    state: &State,
    id: &str,
    name: &str,
    events: &AgentEventPublisher,
    cursor: &Cursor,
) -> Option<ContentBlock> {
    let jobs = state.async_cells.as_ref().filter(|_| hosted(name))?;
    if jobs.read(|board| !board.jobs.contains_key(id)) {
        revive_one(state, jobs, id, name, events, cursor);
    }
    Some(unanswered(id.to_owned()))
}

pub(super) fn hosted(name: &str) -> bool {
    name != CODE_EXEC && name != CODE_WAIT && name != ASYNC_WAIT_TOOL_NAME
}

pub(super) fn unanswered(id: String) -> ContentBlock {
    ContentBlock::tool_result_with_status(
        id,
        ToolResultContent::Text(DETACHED.into()),
        ToolResultStatus::Running,
    )
}

pub(super) fn revive(
    state: &State,
    messages: &[HistoryMessage],
    events: &AgentEventPublisher,
    cursor: &Cursor,
) {
    let Some(jobs) = &state.async_cells else {
        return;
    };
    if jobs.read(|board| board.scanned) {
        return;
    }
    jobs.update(|board| board.scanned = true);
    let mut open = Vec::<String>::new();
    for message in messages
        .iter()
        .filter(|message| message.role() == Role::User && message.mentions("status"))
    {
        for block in &message.view().content {
            let ContentBlock::ToolResult { tool_use_id, .. } = block else {
                continue;
            };
            match block.tool_result_status() {
                Some(ToolResultStatus::Running) => {
                    if !open.contains(tool_use_id) {
                        open.push(tool_use_id.clone());
                    }
                }
                Some(_) => open.retain(|call| call != tool_use_id),
                None => {}
            }
        }
    }
    open.retain(|call| jobs.read(|board| !board.jobs.contains_key(call)));
    if open.is_empty() {
        return;
    }
    let mut names = BTreeMap::<String, String>::new();
    for message in messages
        .iter()
        .rev()
        .filter(|message| message.role() == Role::Assistant && message.mentions("tool_use"))
    {
        for block in &message.view().content {
            if let ContentBlock::ToolUse { id, name, .. } = block
                && open.contains(id)
            {
                names.insert(id.clone(), name.clone());
            }
        }
        if names.len() == open.len() {
            break;
        }
    }
    for call in open {
        let name = names.get(&call).map_or("", String::as_str);
        revive_one(state, jobs, &call, name, events, cursor);
    }
}

fn forget(jobs: &Jobs, call: &str) {
    jobs.update(|board| board.jobs.remove(call));
}

fn oldest(jobs: &Jobs) -> Option<(String, Work)> {
    jobs.read(|board| {
        board
            .jobs
            .iter()
            .min_by_key(|(_, job)| job.order)
            .map(|(call, job)| (call.clone(), job.work.clone()))
    })
}

fn named(jobs: &Jobs, input: &Value) -> Option<(String, Work)> {
    let wanted = match input.get("cell_id")? {
        Value::String(text) => text.parse().ok()?,
        other => other.as_u64()?,
    };
    jobs.read(|board| {
        board
            .jobs
            .iter()
            .find(|(_, job)| matches!(job.work, Work::Cell(cell) if cell == wanted))
            .map(|(call, job)| (call.clone(), job.work.clone()))
    })
}

async fn receive(
    live: &Live,
    seconds: u64,
) -> Option<std::result::Result<ClaudeToolReply, String>> {
    nanocode_platform::timeout(Duration::from_secs(seconds), async {
        loop {
            if let Some(outcome) = live.reply.take() {
                return outcome;
            }
            live.done.notified().await;
        }
    })
    .await
    .ok()
}

const fn failure(text: String) -> ClaudeToolReply {
    ClaudeToolReply {
        content: ToolResultContent::Text(text),
        is_error: true,
        metadata: None,
        structured_result: None,
    }
}

fn wait_handler(inner: Arc<Atom<Option<Handler>>>, jobs: Jobs) -> Handler {
    Arc::new(move |input, invocation| {
        let inner = inner.get();
        let jobs = jobs.clone();
        Box::pin(async move {
            let nothing = || {
                Ok(ClaudeToolReply::success(ToolResultContent::Text(
                    NOTHING_RUNNING.into(),
                )))
            };
            let Some((call, work)) = named(&jobs, &input).or_else(|| oldest(&jobs)) else {
                return nothing();
            };
            let seconds = input.get("timeout_seconds").and_then(Value::as_u64);
            let began = nanocode_platform::now();
            let mut reply = match work {
                Work::Cell(cell) => {
                    let Some(inner) = inner.as_ref().clone() else {
                        return nothing();
                    };
                    let mut arguments = json!({ "cell_id": cell.to_string() });
                    if let Some(seconds) = seconds {
                        arguments["yield_time_ms"] =
                            json!(seconds.saturating_mul(MILLIS_PER_SECOND));
                    }
                    inner(arguments, invocation).await?
                }
                Work::Host(live) => {
                    match receive(&live, seconds.unwrap_or(HOLD_SLICE_SECONDS)).await {
                        Some(Ok(reply)) => reply,
                        Some(Err(error)) => failure(error),
                        None => ClaudeToolReply {
                            content: ToolResultContent::Text(String::new()),
                            is_error: false,
                            metadata: Some(json!({ QUIET: true })),
                            structured_result: None,
                        },
                    }
                }
                Work::Lost => failure(STOPPED.into()),
            };
            let waited = nanocode_platform::elapsed(began).as_secs();
            let metadata = reply.metadata.get_or_insert_with(|| json!({}));
            if let Some(fields) = metadata.as_object_mut() {
                fields.insert(CALL.into(), Value::from(call));
                fields.insert(WAITED.into(), Value::from(waited));
            }
            Ok(reply)
        })
    })
}

fn leading_text(content: &ToolResultContent) -> Option<&str> {
    match content {
        ToolResultContent::Text(text) => Some(text),
        ToolResultContent::Blocks(blocks) => blocks
            .iter()
            .find_map(|block| block.get("text").and_then(Value::as_str)),
    }
}

fn running_cell(content: &ToolResultContent) -> Option<u64> {
    leading_text(content)?
        .strip_prefix(RUNNING_STATUS)?
        .lines()
        .next()?
        .trim()
        .parse()
        .ok()
}

pub(super) fn result(
    state: &State,
    revival: (&AgentEventPublisher, &Cursor),
    id: &str,
    name: &str,
    content: ToolResultContent,
    is_error: bool,
    metadata: Option<&Value>,
) -> std::result::Result<ContentBlock, ToolResultContent> {
    let Some(jobs) = &state.async_cells else {
        return Err(content);
    };
    if name == CODE_EXEC && !is_error {
        let Some(cell) = running_cell(&content) else {
            return Err(content);
        };
        enroll(jobs, id.to_owned(), Work::Cell(cell));
        return Ok(ContentBlock::tool_result_with_status(
            id,
            content,
            ToolResultStatus::Running,
        ));
    }
    if detached(metadata) {
        if jobs.read(|board| !board.jobs.contains_key(id)) {
            revive_one(state, jobs, id, name, revival.0, revival.1);
        }
        return Ok(ContentBlock::tool_result_with_status(
            id,
            content,
            ToolResultStatus::Running,
        ));
    }
    let Some(call) = metadata
        .filter(|_| name == ASYNC_WAIT_TOOL_NAME)
        .and_then(|metadata| metadata.get(CALL))
        .and_then(Value::as_str)
    else {
        return Err(content);
    };
    let quiet = metadata.is_some_and(|metadata| metadata.get(QUIET).is_some());
    let running = !quiet && running_cell(&content).is_some();
    if quiet || running && leading_text(&content).is_some_and(|text| unchanged_yield(text, None)) {
        let waited = metadata
            .and_then(|metadata| metadata.get(WAITED))
            .and_then(Value::as_u64)
            .unwrap_or_default();
        return Ok(ContentBlock::tool_result(
            id,
            format!("No news. The wait ended after {waited} seconds."),
            false,
        ));
    }
    if !running {
        forget(jobs, call);
    }
    let status = if running {
        ToolResultStatus::Running
    } else if is_error {
        ToolResultStatus::Failed
    } else {
        ToolResultStatus::Completed
    };
    let late = ContentBlock::tool_result_with_status(call, content, status);
    let mut answer = ContentBlock::tool_result(id, ARRIVED, false);
    if let ContentBlock::ToolResult { extra, .. } = &mut answer {
        extra.insert(
            LATE.into(),
            serde_json::to_value(&late).expect("content blocks serialize"),
        );
    }
    Ok(answer)
}

fn take_late(block: &mut ContentBlock) -> Option<ContentBlock> {
    let ContentBlock::ToolResult { extra, .. } = block else {
        return None;
    };
    extra
        .remove(LATE)
        .and_then(|value| serde_json::from_value(value).ok())
}

pub(super) fn expand(results: &mut Vec<ContentBlock>) {
    let mut late = Vec::<ContentBlock>::new();
    for result in results.iter_mut() {
        let Some(block) = take_late(result) else {
            continue;
        };
        if let ContentBlock::ToolResult { tool_use_id, .. } = &block {
            late.retain(|earlier| {
                !matches!(earlier, ContentBlock::ToolResult { tool_use_id: other, .. } if other == tool_use_id)
            });
        }
        late.push(block);
    }
    results.extend(late);
}

pub(super) async fn hold(
    state: &State,
    cursor: &Cursor,
    events: &AgentEventPublisher,
    cancel: &Cancellation,
) -> Option<Held> {
    let jobs = state.async_cells.as_ref()?;
    let handler = state.handlers.get(ASYNC_WAIT_TOOL_NAME)?;
    let (call, _) = oldest(jobs)?;
    let (sender, mut updates) = nanocode_sync::mpsc::unbounded_channel();
    let mut invocation = state.invocation(&call, events, cursor);
    invocation.progress = Some(ClaudeToolProgress(sender));
    let mut live = LiveNestedCalls {
        state,
        events,
        model_call_index: cursor.index,
        fallback_parent: &call,
        open: Vec::new(),
        completed: HashSet::new(),
        unknown: Vec::new(),
    };
    let mut waiting = handler(json!({ "timeout_seconds": HOLD_SLICE_SECONDS }), invocation);
    let outcome = loop {
        nanocode_sync::select! {
            Some(update) = updates.recv() => live.publish(update),
            outcome = &mut waiting => break Some(outcome),
            () = cancel.cancelled() => break None,
        }
    };
    while let Ok(update) = updates.try_recv() {
        live.publish(update);
    }
    let reply = match outcome? {
        Ok(reply) => reply,
        Err(_) => {
            forget(jobs, &call);
            return Some(Held::Quiet);
        }
    };
    let mut block = result(
        state,
        (events, cursor),
        &call,
        ASYNC_WAIT_TOOL_NAME,
        reply.content,
        reply.is_error,
        reply.metadata.as_ref(),
    )
    .ok()?;
    Some(take_late(&mut block).map_or(Held::Quiet, Held::Late))
}

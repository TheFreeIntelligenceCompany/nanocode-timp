use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io::Write as _,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use nanocode::{
    ClaudeClient, Nanocode, PromptRequest, Tools,
    backend::Prompt,
    claude::transport::{HttpError, HttpFuture, HttpRequest, HttpResponse, HttpTransport},
};
use nanocode_gatelog::{AtRisk, Codec, Dictionary, LEVEL_MIN, Level, SqlGates, ThinkingRetention};
use nanocode_gates::{GateConfig, GateFacts, Policy, SharedGates, Window};
use nanocode_sync::Atom;
use serde_json::{Value, json};

use super::host::{Kill, Killer, Killing, Point, shm_path, wal_path};
use super::{Backend, Mutation, Plan, Sync, prompt_text, reply_text, steer_text};

pub const DB: &str = "native.sqlite";
pub const LEDGER: &str = "ledger";
const TOOL: &str = "effect";
const CLAUDE_MODEL: &str = "claude-haiku-5-5";
const BASE_URL: &str = "http://model.sim/v1";
const POLL: Duration = Duration::from_millis(1);
const STUCK: Duration = Duration::from_secs(120);
const SEEN_TURNS: u64 = 64;
const PROBE: &str = "probe";
const PROBE_TEXT: &str = "NATIVEPROBE-END";

pub fn session_id(session: usize) -> String {
    format!("0190f5a2-7c1e-7000-8000-0000{session:08x}")
}

#[derive(Default, Clone)]
pub struct Ledger {
    pub created: BTreeSet<usize>,
    pub acked: BTreeSet<(usize, usize)>,
    pub steered: BTreeSet<(usize, usize)>,
    pub replies: BTreeMap<(usize, usize), Vec<String>>,
    pub dispatched: BTreeMap<String, (usize, u64)>,
    pub effected: BTreeSet<String>,
    pub finished: BTreeSet<(usize, usize)>,
    pub probe: bool,
}

impl Ledger {
    pub fn read(dir: &Path) -> Self {
        let mut ledger = Self::default();
        let text = std::fs::read_to_string(dir.join(LEDGER)).unwrap_or_default();
        for line in text.lines() {
            let words: Vec<&str> = line.split(' ').collect();
            let number = |at: usize| words.get(at).and_then(|word| word.parse::<usize>().ok());
            match (words.first().copied(), number(1), number(2)) {
                (Some("created"), Some(session), _) => {
                    ledger.created.insert(session);
                }
                (Some("acked"), Some(session), Some(turn)) => {
                    ledger.acked.insert((session, turn));
                }
                (Some("steer"), Some(session), Some(turn)) => {
                    ledger.steered.insert((session, turn));
                }
                (Some("reply"), Some(session), Some(turn)) => {
                    if let Some(text) = words.get(3) {
                        ledger
                            .replies
                            .entry((session, turn))
                            .or_default()
                            .push((*text).to_owned());
                    }
                }
                (Some("dispatch"), Some(session), _) => {
                    if let Some(call) = words.get(2) {
                        ledger
                            .dispatched
                            .entry((*call).to_owned())
                            .or_insert((session, 0))
                            .1 += 1;
                    }
                }
                (Some("effect"), Some(_), _) => {
                    if let Some(call) = words.get(2) {
                        ledger.effected.insert((*call).to_owned());
                    }
                }
                (Some("finished"), Some(session), Some(turn)) => {
                    ledger.finished.insert((session, turn));
                }
                _ => {}
            }
        }
        ledger
    }
}

struct Writer {
    path: PathBuf,
}

impl Writer {
    fn line(&self, line: &str) {
        let written = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .and_then(|mut file| file.write_all(format!("{line}\n").as_bytes()));
        if let Err(error) = written {
            say(&format!("error ledger {error}"));
        }
    }
}

fn say(line: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "NATIVE {line}");
    let _ = out.flush();
}

fn wrong(invariant: &str, message: &str) {
    say(&format!("wrong {invariant} {message}"));
}

fn cover(point: &str) {
    say(&format!("cover {point}"));
}

struct Wire {
    session: usize,
    epoch: u64,
    killer: Arc<Killer>,
    ledger: Arc<Writer>,
    expect: Option<Ledger>,
    checked: AtomicBool,
    script: Atom<VecDeque<bool>>,
    calls: AtomicU64,
    hold: AtomicBool,
    entered: AtomicBool,
    released: AtomicBool,
}

impl Wire {
    fn reply(&self, body: &[u8]) -> (bool, u64) {
        self.killer.point(Point::Model);
        if !self.checked.swap(true, Ordering::AcqRel)
            && let Some(expect) = &self.expect
        {
            check(self.session, &String::from_utf8_lossy(body), expect);
        }
        let number = self.calls.fetch_add(1, Ordering::AcqRel);
        (
            self.script.update(VecDeque::pop_front).unwrap_or(false),
            number,
        )
    }

    fn plan(&self, rounds: u64, hold: bool) {
        self.script
            .set((0..rounds).map(|_| true).chain([false]).collect());
        self.hold.store(hold, Ordering::Release);
        self.entered.store(false, Ordering::Release);
        self.released.store(false, Ordering::Release);
    }

    fn tag(&self, number: u64) -> String {
        format!("s{}e{}n{number}", self.session, self.epoch)
    }
}

fn count(body: &str, needle: &str) -> usize {
    body.matches(needle).count()
}

fn check(session: usize, body: &str, expect: &Ledger) {
    say("checked");
    for &(owner, turn) in &expect.acked {
        if owner != session {
            continue;
        }
        let prompt = prompt_text(session, turn);
        match count(body, &prompt) {
            1 => {}
            0 => wrong(
                "D1",
                &format!("acknowledged prompt {prompt} is missing after resume"),
            ),
            seen => wrong(
                "D2",
                &format!("acknowledged prompt {prompt} appears {seen} times after resume"),
            ),
        }
    }
    for &(owner, turn) in &expect.steered {
        if owner != session || !expect.probe {
            continue;
        }
        let steer = steer_text(session, turn);
        match count(body, &steer) {
            1 => {}
            0 => wrong(
                "D1",
                &format!("acknowledged steer {steer} is missing after resume"),
            ),
            seen => wrong(
                "D2",
                &format!("acknowledged steer {steer} appears {seen} times after resume"),
            ),
        }
    }
    for ((owner, _), texts) in &expect.replies {
        if *owner != session {
            continue;
        }
        for text in texts {
            match count(body, text) {
                1 => {}
                0 => wrong(
                    "D1",
                    &format!("a reply the user saw, {text}, is missing after resume"),
                ),
                seen => wrong(
                    "D2",
                    &format!("a reply the user saw, {text}, appears {seen} times after resume"),
                ),
            }
        }
    }
    for (call, (owner, _)) in &expect.dispatched {
        if *owner != session {
            continue;
        }
        match count(body, call) {
            0 => wrong(
                "D1",
                &format!("dispatched effect {call} is missing after resume"),
            ),
            1 => wrong(
                "D3",
                &format!("dispatched effect {call} has no result after resume"),
            ),
            _ => {}
        }
    }
}

struct ClaudeWire(Arc<Wire>);

impl HttpTransport for ClaudeWire {
    fn post(&self, request: HttpRequest) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let (tool, number) = self.0.reply(request.body.as_bytes());
            drop(request);
            let tag = self.0.tag(number);
            let (block, delta, stop) = if tool {
                (
                    json!({"type": "tool_use", "id": format!("toolu_native_{tag}"), "name": TOOL, "input": {}}),
                    json!({"type": "input_json_delta", "partial_json": "{}"}),
                    "tool_use",
                )
            } else {
                (
                    json!({"type": "text", "text": ""}),
                    json!({"type": "text_delta", "text": reply_text(&tag)}),
                    "end_turn",
                )
            };
            let sse = crate::server::events(
                CLAUDE_MODEL,
                &format!("native{tag}"),
                &block,
                Some(delta),
                stop,
            );
            Ok(HttpResponse::new(
                nanocode_http::types::StatusCode::OK,
                crate::steercarry::event_stream(),
                Box::pin(nanocode_sync::stream::once(
                    async move { Ok(sse.into_bytes()) },
                )),
            ))
        })
    }
}

struct CodexWire(Arc<Wire>);

impl nanocode::http::Layer for CodexWire {
    fn send<'a>(
        &'a self,
        request: nanocode::http::Request,
        _next: nanocode::http::Next<'a>,
    ) -> nanocode::http::BoxFuture<'a, Result<nanocode::http::Response, nanocode::http::Error>>
    {
        Box::pin(async move {
            let body = request.body.collect().await?;
            let (tool, number) = self.0.reply(&body);
            let tag = self.0.tag(number);
            let id = format!("resp_native_{tag}");
            let item = if tool {
                json!({
                    "type": "function_call",
                    "id": format!("fc_native_{tag}"),
                    "call_id": format!("call_native_{tag}"),
                    "name": TOOL,
                    "arguments": "{}",
                })
            } else {
                json!({
                    "type": "message",
                    "id": format!("msg_native_{tag}"),
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": reply_text(&tag)}],
                })
            };
            let events = [
                json!({"type": "response.created", "response": {"id": id}}),
                json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
                json!({"type": "response.completed", "response": {"id": id, "status": "completed", "output": [], "usage": {"input_tokens": 1, "output_tokens": 1, "total_tokens": 2}}}),
            ];
            let sse: String = events
                .iter()
                .map(|event| {
                    format!(
                        "event: {}\ndata: {event}\n\n",
                        event
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                    )
                })
                .collect();
            Ok(nanocode::http::Response::new(
                nanocode_http::types::StatusCode::OK,
                crate::steercarry::event_stream(),
                Box::pin(nanocode_sync::stream::once(
                    async move { Ok(sse.into_bytes()) },
                )),
            ))
        })
    }
}

struct Effect(Arc<Wire>);

impl nanocode::FunctionHandler for Effect {
    fn call<'a>(
        &'a self,
        _name: &'a str,
        _input: Value,
        context: nanocode::tools::ToolContext<'a>,
    ) -> nanocode::HostFuture<'a, Result<Value, String>> {
        let call = context.call_id().to_owned();
        Box::pin(async move {
            let wire = &self.0;
            wire.ledger
                .line(&format!("dispatch {} {call}", wire.session));
            wire.killer.point(Point::Dispatched);
            wire.entered.store(true, Ordering::Release);
            while wire.hold.load(Ordering::Acquire) && !wire.released.load(Ordering::Acquire) {
                nanocode_platform::sleep(POLL).await;
            }
            wire.ledger.line(&format!("effect {} {call}", wire.session));
            wire.killer.point(Point::Effected);
            Ok(Value::String(format!("NATIVEEFFECT-{call}-END")))
        })
    }
}

struct External;

impl nanocode_gates::Tools for External {
    fn effect(&self, _tool: &str) -> nanocode_tool_host::effects::EffectClass {
        nanocode_tool_host::effects::EffectClass::External
    }
}

fn policy(plan: &Plan) -> Result<Policy, String> {
    Ok(Policy {
        codec: if plan.zstd {
            Codec::Zstd {
                level: Level::new(LEVEL_MIN).ok_or("the zstd level")?,
                dictionary: Dictionary::NONE,
            }
        } else {
            Codec::Plain
        },
        at_risk: AtRisk { max: None },
        seen: Window::Turns(SEEN_TURNS),
        thinking: ThinkingRetention::Session,
    })
}

fn runtime(
    backend: Backend,
    wire: &Arc<Wire>,
    facts: &Arc<GateFacts>,
    id: &str,
    dir: &Path,
) -> Result<Nanocode, String> {
    let gate: Arc<dyn nanocode::turnlog::EffectGate> =
        Arc::new(nanocode_gates::GateEffects::new(facts.log(id)));
    let tools = Tools::builder()
        .without_defaults()
        .tool(nanocode::FunctionTool::new(
            TOOL,
            "Run an external effect",
            json!({"type": "object", "properties": {}}),
            Arc::new(Effect(Arc::clone(wire))),
        ))
        .effect_gate(gate)
        .build()
        .map_err(|error| format!("tools: {error}"))?;
    let builder = Nanocode::builder()
        .tools(tools)
        .runner_management(false)
        .workspace(dir.to_owned())
        .gates(Arc::clone(facts));
    match backend {
        Backend::Claude => {
            let client = ClaudeClient::messages_api(
                BASE_URL,
                "sk-sim",
                Duration::from_secs(10),
                Duration::from_secs(600),
            )
            .map_err(|error| format!("claude client: {error}"))?
            .with_transport(ClaudeWire(Arc::clone(wire)));
            builder.claude(nanocode::ClaudeHarness::new(client).direct_tools_for(|_| true))
        }
        Backend::Codex => {
            let openai = nanocode::OpenAi::builder(nanocode::codex::OpenAiAuth::api_key("sk-sim"))
                .api_base_url(BASE_URL)
                .transport(nanocode::codex::transport::ResponsesTransport::Https)
                .http_layer(CodexWire(Arc::clone(wire)))
                .model(nanocode::codex::Model::Luna)
                .store(false)
                .build()
                .map_err(|error| format!("openai client: {error}"))?;
            builder.openai(nanocode::CodexHarness::new(openai).direct_tools_for(|_| true))
        }
    }
    .build()
    .map_err(|error| format!("runtime build: {error}"))
}

async fn spawn(
    runtime: &Nanocode,
    backend: Backend,
    id: &str,
) -> nanocode_agent::configuration::AgentResult {
    let spawn = runtime.spawn().session_id(id);
    match backend {
        Backend::Claude => {
            spawn
                .backend::<nanocode::Claude>()
                .model(nanocode::ClaudeModel::Haiku55)
                .build()
                .await
        }
        Backend::Codex => {
            spawn
                .backend::<nanocode::Codex>()
                .model(nanocode::codex::Model::Luna)
                .build()
                .await
        }
    }
}

struct Session<'a> {
    number: usize,
    backend: Backend,
    plan: &'a Plan,
    dir: &'a Path,
    gates: SharedGates,
    killer: Arc<Killer>,
    ledger: Arc<Writer>,
    known: &'a Ledger,
    epoch: u64,
    probe: bool,
}

impl Session<'_> {
    async fn run(&self) -> Result<(), String> {
        let id = session_id(self.number);
        let wire = Arc::new(Wire {
            session: self.number,
            epoch: self.epoch,
            killer: Arc::clone(&self.killer),
            ledger: Arc::clone(&self.ledger),
            expect: (self.epoch > 0).then(|| Ledger {
                probe: self.probe,
                ..self.known.clone()
            }),
            checked: AtomicBool::new(false),
            script: Atom::new(VecDeque::new()),
            calls: AtomicU64::new(0),
            hold: AtomicBool::new(false),
            entered: AtomicBool::new(false),
            released: AtomicBool::new(false),
        });
        let facts = Arc::new(GateFacts::new(GateConfig {
            store: Arc::clone(&self.gates),
            policy: policy(self.plan)?,
            extract: match self.backend {
                Backend::Claude => {
                    Arc::new(nanocode::claude::durability::ClaudeExtract::new(vec![
                        TOOL.to_owned(),
                    ]))
                }
                Backend::Codex => Arc::new(nanocode_backend_codex::durability::CodexExtract::new(
                    false,
                    vec![TOOL.to_owned()],
                )),
            },
            tools: Arc::new(External),
            workspace: None,
        }));
        let runtime = runtime(self.backend, &wire, &facts, &id, self.dir)?;
        let prompted = self
            .known
            .acked
            .iter()
            .any(|(session, _)| *session == self.number);
        let opened = if self.known.created.contains(&self.number) {
            match runtime.open_session(&id).await {
                Ok(opened) => {
                    cover("native_reopened");
                    Ok(opened)
                }
                Err(_) if !prompted => {
                    cover("native_unprompted_respawned");
                    spawn(&runtime, self.backend, &id).await
                }
                Err(error) => {
                    wrong(
                        "D1",
                        &format!(
                            "session {id} holds acknowledged prompts and does not reopen: {error}"
                        ),
                    );
                    Err(error)
                }
            }
        } else {
            spawn(&runtime, self.backend, &id).await
        };
        let (agent, events) = opened.map_err(|error| format!("open {id}: {error}"))?;
        drop(events);
        if !self.known.created.contains(&self.number) {
            self.ledger.line(&format!("created {}", self.number));
        }
        if self.probe {
            return self.probe(&agent, &wire).await;
        }
        let turns = &self.plan.sessions[self.number].turns;
        for (turn, shape) in turns.iter().enumerate() {
            if !self.known.finished.contains(&(self.number, turn)) {
                self.turn(&agent, &wire, turn, shape.rounds, shape.steer)
                    .await?;
            }
        }
        agent
            .flush()
            .await
            .map_err(|error| format!("flush {id}: {error}"))
    }

    async fn turn(
        &self,
        agent: &nanocode::Agent,
        wire: &Arc<Wire>,
        turn: usize,
        rounds: u64,
        steer: bool,
    ) -> Result<(), String> {
        let session = self.number;
        let request = format!("s{session}-t{turn}");
        let prompt = prompt_text(session, turn);
        let acked = self.known.acked.contains(&(session, turn));
        if acked {
            cover("native_resubmitted");
        }
        wire.plan(rounds, steer);
        let started = match agent
            .prompt(PromptRequest::new(prompt).request_id(&request))
            .await
        {
            Ok(started) => started,
            Err(nanocode::NanocodeError::InvalidRequest(message))
                if acked && message.contains("already finished") =>
            {
                cover("native_terminal_resubmitted");
                self.ledger.line(&format!("finished {session} {turn}"));
                return Ok(());
            }
            Err(error) => return Err(format!("{request} prompt: {error}")),
        };
        if !acked {
            self.ledger.line(&format!("acked {session} {turn}"));
        }
        let control = started.control();
        let over = AtomicBool::new(false);
        let result = async {
            let result = started.result().await;
            over.store(true, Ordering::Release);
            result
        };
        let steerer = async {
            if !steer {
                return Ok(());
            }
            loop {
                if over.load(Ordering::Acquire) {
                    wire.released.store(true, Ordering::Release);
                    return Ok(());
                }
                if wire.entered.load(Ordering::Acquire) {
                    break;
                }
                nanocode_platform::sleep(POLL).await;
            }
            let steered = self.steer(agent, &control, turn).await;
            wire.released.store(true, Ordering::Release);
            steered
        };
        let (result, steered) = nanocode_sync::future::join(result, steerer).await;
        steered?;
        let text = result
            .map_err(|error| format!("{request} result: {error}"))?
            .final_message()
            .to_owned();
        if !text.starts_with("NATIVEANSWER-") {
            return Err(format!("{request} answered {text:?}"));
        }
        self.ledger.line(&format!("reply {session} {turn} {text}"));
        self.ledger.line(&format!("finished {session} {turn}"));
        self.killer.point(Point::Finished);
        Ok(())
    }

    async fn steer(
        &self,
        agent: &nanocode::Agent,
        control: &nanocode::TurnControl,
        turn: usize,
    ) -> Result<(), String> {
        let session = self.number;
        let id = format!("steer-s{session}-t{turn}");
        let text = steer_text(session, turn);
        let receipt = agent
            .steer_receipt(id.clone(), Prompt::new(text.clone()))
            .await
            .map_err(|error| format!("{id} receipt: {error}"))?;
        if receipt != nanocode::SteerReceiptStatus::Absent {
            cover("native_steer_kept");
            return Ok(());
        }
        control
            .steer_with_id(id.clone(), Prompt::new(text))
            .await
            .map_err(|error| format!("{id} steer: {error}"))?;
        if !self.known.steered.contains(&(session, turn)) {
            self.ledger.line(&format!("steer {session} {turn}"));
        }
        cover("native_steered");
        Ok(())
    }

    async fn probe(&self, agent: &nanocode::Agent, wire: &Arc<Wire>) -> Result<(), String> {
        wire.plan(0, false);
        agent
            .prompt(PromptRequest::new(PROBE_TEXT).request_id(PROBE))
            .await
            .map_err(|error| format!("probe prompt: {error}"))?
            .result()
            .await
            .map_err(|error| format!("probe result: {error}"))?;
        if !wire.checked.load(Ordering::Acquire) {
            return Err("the probe reached no model request".to_owned());
        }
        Ok(())
    }
}

pub fn main(args: &[String]) -> std::process::ExitCode {
    std::thread::spawn(|| {
        std::thread::sleep(STUCK);
        say("stuck");
        std::process::exit(3);
    });
    let parsed = (|| {
        let dir = PathBuf::from(args.first()?);
        let seed = args.get(1)?.parse::<u64>().ok()?;
        let epoch = args.get(2)?.parse::<u64>().ok()?;
        let probe = args.get(3)? == "probe";
        let at = match (args.get(4)?.as_str(), args.get(5)?.as_str()) {
            ("-", _) => None,
            (at, kill) => Some((at.parse::<u64>().ok()?, Kill::parse(kill)?)),
        };
        let mutation = match args.get(6)?.as_str() {
            "none" => None,
            name => Some(Mutation::parse(name)?),
        };
        Some((dir, seed, epoch, probe, at, mutation))
    })();
    let Some((dir, seed, epoch, probe, at, mutation)) = parsed else {
        say("error the child's arguments do not parse");
        return std::process::ExitCode::FAILURE;
    };
    if let Some(mutation) = mutation {
        mutation.install();
    }
    let runtime = match nanocode_executor::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            say(&format!("error runtime: {error}"));
            return std::process::ExitCode::FAILURE;
        }
    };
    let plan = Plan::draw(seed);
    match runtime.block_on(child(&dir, &plan, epoch, probe, at, mutation)) {
        Ok(()) => {
            say("done");
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            say(&format!("error {error}"));
            std::process::ExitCode::FAILURE
        }
    }
}

async fn child(
    dir: &Path,
    plan: &Plan,
    epoch: u64,
    probe: bool,
    at: Option<(u64, Kill)>,
    mutation: Option<Mutation>,
) -> Result<(), String> {
    let db = dir.join(DB);
    if epoch > 0 && mutation == Some(Mutation::WalDiscarded) {
        let _ = std::fs::remove_file(wal_path(&db));
        let _ = std::fs::remove_file(shm_path(&db));
    }
    let killer = Killer::new(&db, at);
    let synchronous = match plan.sync {
        Sync::Full => nanocode_store_sqlite::Synchronous::Full,
        Sync::Normal => nanocode_store_sqlite::Synchronous::Normal,
    };
    let ordered = mutation == Some(Mutation::OrderedAcknowledged);
    let host = Killing::open(&db, synchronous, Arc::clone(&killer), ordered)
        .map_err(|error| format!("open {}: {error}", db.display()))?;
    let gates: SharedGates = Arc::new(
        SqlGates::sole(host)
            .await
            .map_err(|error| format!("the sole gate store: {error}"))?,
    );
    let known = Ledger::read(dir);
    let ledger = Arc::new(Writer {
        path: dir.join(LEDGER),
    });
    let sessions: Vec<Session<'_>> = plan
        .sessions
        .iter()
        .enumerate()
        .filter(|(number, _)| !probe || known.created.contains(number))
        .map(|(number, session)| Session {
            number,
            backend: session.backend,
            plan,
            dir,
            gates: Arc::clone(&gates),
            killer: Arc::clone(&killer),
            ledger: Arc::clone(&ledger),
            known: &known,
            epoch,
            probe,
        })
        .collect();
    let results = nanocode_sync::join_in_order(sessions.iter().map(Session::run)).await;
    say(&format!("points {}", killer.reached()));
    results.into_iter().collect::<Result<Vec<()>, String>>()?;
    Ok(())
}

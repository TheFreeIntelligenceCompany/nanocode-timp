use std::sync::Arc;
use std::time::Instant;

use nanocode_bytes::Bytes;
use nanocode_durability_core::{
    BlockRef, Decision, DurableFold, EffectResult, Fact, FactLog, FactLogs, FoldError, Folded,
    Input, InputKind, Intent, IntentTarget, Marker, ModelOut, Outcome, OwnedFact, Seen, TurnStatus,
    commit_fact, fold_facts,
};
use nanocode_gatelog::{AtRisk, Codec, Dictionary, Level, MemoryGates, ThinkingRetention};
use nanocode_gates::{Extract, GateConfig, GateFacts, Messages, Policy, Tools, Window, Workspace};
use nanocode_tool_host::effects::EffectClass;
use nanocode_workspace_fs::{Batch, Blob, Digest, Entry, Failure, Manifest, PARENT_MODE, Store};
use serde::{Deserialize, Serialize};
use serde_json::json;
use serde_json::value::RawValue;
use std::collections::BTreeMap;

const SESSION: &str = "bench";
const SEEN_TURNS: u64 = 8;
const RESULT_LINES: usize = 60;
const SYSTEM_BYTES: usize = 4000;
const FILE_MODE: u32 = 0o644;
const VERSION: u64 = 1;
const DIRECTORY: &str = "src";

#[derive(Default, Serialize, Deserialize)]
struct Count {
    facts: u64,
}

impl DurableFold for Count {
    const FAMILY: &'static str = "count";
    const FORMAT: u32 = 1;
    type Decision = serde_json::Value;

    fn apply(&mut self, _seq: u64, _fact: Seen<'_, Self::Decision>) -> Result<(), FoldError> {
        self.facts += 1;
        Ok(())
    }

    fn request(&self) -> Result<Vec<u8>, FoldError> {
        Ok(self.facts.to_le_bytes().to_vec())
    }
}

struct Classes;

impl Tools for Classes {
    fn effect(&self, tool: &str) -> EffectClass {
        if tool == "Bash" {
            EffectClass::External
        } else {
            EffectClass::None
        }
    }

    fn reads(&self, tool: &str) -> bool {
        tool == "Read"
    }

    fn viewed(&self, _tool: &str, input: &[u8]) -> Option<String> {
        let input: serde_json::Value = serde_json::from_slice(input).ok()?;
        input.get("path")?.as_str().map(str::to_owned)
    }
}

fn file(turn: u64, shape: &Shape) -> String {
    format!("{turn}: {}", shape.result)
}

struct Files {
    manifest: Manifest,
    blobs: BTreeMap<Digest, Blob>,
}

impl Files {
    fn new(turns: u64, shape: &Shape) -> Self {
        let mut entries = BTreeMap::new();
        entries.insert(
            DIRECTORY.to_owned(),
            Entry::Dir {
                mode: PARENT_MODE,
                mtime_ns: 0,
            },
        );
        let mut blobs = BTreeMap::new();
        for turn in 0..turns {
            let blob = Blob::new(Bytes::from(file(turn, shape).into_bytes()));
            entries.insert(
                format!("{DIRECTORY}/{turn}.rs"),
                Entry::File {
                    digest: *blob.digest(),
                    size: blob.bytes().len() as u64,
                    mode: FILE_MODE,
                    mtime_ns: 0,
                    link: None,
                },
            );
            blobs.insert(*blob.digest(), blob);
        }
        Self {
            manifest: Manifest::from_entries(VERSION, entries).unwrap(),
            blobs,
        }
    }
}

impl Store for Files {
    fn load<'a>(
        &'a self,
        _workspace: &'a str,
    ) -> nanocode_durability_core::StoreFuture<'a, Result<Manifest, Failure>> {
        Box::pin(std::future::ready(Ok(self.manifest.clone())))
    }

    fn commit<'a>(
        &'a self,
        _workspace: &'a str,
        _batch: &'a Batch,
    ) -> nanocode_durability_core::StoreFuture<'a, Result<u64, Failure>> {
        Box::pin(std::future::ready(Ok(self.manifest.version())))
    }

    fn blob<'a>(
        &'a self,
        digest: &'a Digest,
    ) -> nanocode_durability_core::StoreFuture<'a, Result<Blob, Failure>> {
        let blob = self.blobs.get(digest).cloned().unwrap();
        Box::pin(std::future::ready(Ok(blob)))
    }
}

impl Workspace for Files {
    fn manifest(&self) -> Manifest {
        self.manifest.clone()
    }

    fn store(&self) -> &dyn Store {
        self
    }
}

fn raw(value: serde_json::Value) -> Box<RawValue> {
    serde_json::value::to_raw_value(&value).unwrap()
}

fn input(turn: &str, kind: InputKind, value: serde_json::Value) -> OwnedFact<serde_json::Value> {
    Fact::Input(Input {
        turn: turn.to_owned(),
        kind,
        value: raw(value),
        metadata: raw(json!(null)),
        hand: None,
        first: None,
        session_id: None,
        item_id: None,
    })
}

fn model_out(turn: &str, response: serde_json::Value) -> OwnedFact<serde_json::Value> {
    Fact::ModelOut(ModelOut {
        turn: turn.to_owned(),
        response: raw(response),
        content: None,
        duration_ns: None,
        attempt: None,
        time_to_first_event_ns: None,
        time_to_first_output_ns: None,
        replayed: false,
    })
}

fn status(turn: &str, status: TurnStatus) -> OwnedFact<serde_json::Value> {
    Fact::Marker(Marker::Status {
        turn: turn.to_owned(),
        status,
    })
}

struct Shape {
    tool: &'static str,
    result: String,
    template: serde_json::Value,
}

enum Writer {
    Turns,
    Backend,
}

fn turn_facts(turn: u64, shape: &Shape, every: u64) -> Vec<(Writer, OwnedFact<serde_json::Value>)> {
    let id = format!("t{turn}");
    let call = format!("toolu_{turn:08}");
    let mut facts = Vec::new();
    if turn == 0 {
        facts.push((
            Writer::Backend,
            Fact::Decision(Decision::Backend(shape.template.clone())),
        ));
    }
    facts.push((
        Writer::Turns,
        input(
            &id,
            InputKind::Prompt,
            json!({"text": format!("please look at file {turn}")}),
        ),
    ));
    facts.push((
        Writer::Backend,
        input(
            &id,
            InputKind::Harness,
            json!({"text": "<env>cwd: /work, git: clean</env>"}),
        ),
    ));
    facts.push((Writer::Backend, status(&id, TurnStatus::Running)));
    if every > 0 && turn > 0 && turn.is_multiple_of(every) {
        facts.push((
            Writer::Backend,
            Fact::Decision(Decision::Backend(json!({"compacting": {"retained": 0}}))),
        ));
        facts.push((
            Writer::Backend,
            model_out(
                &id,
                json!({"id": format!("msg_{turn}s"), "type": "message", "role": "assistant", "model": "m", "stop_reason": "end_turn", "usage": {"input_tokens": 9000, "output_tokens": 300}, "content": [{"type": "text", "text": format!("Summary through turn {turn}: the files looked fine and the tests passed.")}]}),
            ),
        ));
    }
    facts.push((
        Writer::Backend,
        model_out(
            &id,
            json!({"id": format!("msg_{turn}"), "type": "message", "role": "assistant", "model": "m", "stop_reason": "tool_use", "usage": {"input_tokens": 1000, "output_tokens": 40}, "content": [{"type": "text", "text": "Let me check."}, {"type": "tool_use", "id": call, "name": shape.tool, "input": {"path": format!("src/{turn}.rs")}}]}),
        ),
    ));
    if shape.tool == "Bash" {
        facts.push((
            Writer::Backend,
            Fact::Intent(Intent {
                turn: Some(id.clone()),
                call_id: call.clone(),
                tool: shape.tool.to_owned(),
                target: IntentTarget::ToolUse(BlockRef {
                    model_out: 0,
                    block: 1,
                }),
                cell: false,
            }),
        ));
    }
    facts.push((
        Writer::Backend,
        Fact::EffectResult(EffectResult {
            call_id: call,
            output: raw(json!({"content": file(turn, shape), "is_error": false})),
            duration_ns: None,
            status: None,
            tool: None,
            structured_result: None,
        }),
    ));
    facts.push((
        Writer::Backend,
        model_out(
            &id,
            json!({"id": format!("msg_{turn}b"), "type": "message", "role": "assistant", "model": "m", "stop_reason": "end_turn", "usage": {"input_tokens": 1100, "output_tokens": 12}, "content": [{"type": "text", "text": "It looks fine."}]}),
        ),
    ));
    facts.push((
        Writer::Turns,
        status(
            &id,
            TurnStatus::Finished {
                last: 0,
                outcome: Outcome::Completed,
                result: raw(json!({"text": "It looks fine."})),
                cost_usd: None,
            },
        ),
    ));
    facts
}

fn config(
    store: Arc<MemoryGates>,
    codec: Codec,
    workspace: Option<Arc<dyn Workspace>>,
) -> GateConfig {
    let extract: Arc<dyn Extract> = Arc::new(Messages::new(vec!["Read".into(), "Bash".into()]));
    GateConfig {
        store,
        policy: Policy {
            codec,
            at_risk: AtRisk::default(),
            seen: Window::Turns(SEEN_TURNS),
            thinking: ThinkingRetention::Session,
        },
        extract,
        tools: Arc::new(Classes),
        workspace,
    }
}

struct Run {
    commits: f64,
    bytes: f64,
    micros: f64,
    store: Arc<MemoryGates>,
}

async fn run(
    turns: u64,
    every: u64,
    shape: &Shape,
    codec: Codec,
    workspace: Option<Arc<dyn Workspace>>,
) -> Run {
    let store = Arc::new(MemoryGates::new());
    let facts = GateFacts::new(config(store.clone(), codec, workspace));
    let backend_log = facts.scoped(SESSION, true);
    let turns_log = facts.scoped(SESSION, true);
    let mut backend: Folded<Count> = fold_facts(&*backend_log).await.unwrap();
    let mut turn_log: Folded<Count> = fold_facts(&*turns_log).await.unwrap();
    let started = Instant::now();
    for turn in 0..turns {
        for (writer, mut fact) in turn_facts(turn, shape, every) {
            match writer {
                Writer::Turns => {
                    turn_log = commit_fact(&*turns_log, turn_log, fact).await.unwrap().0;
                }
                Writer::Backend => {
                    if let Fact::Intent(intent) = &mut fact
                        && let IntentTarget::ToolUse(block) = &mut intent.target
                    {
                        block.model_out = backend.seq();
                    }
                    backend = commit_fact(&*backend_log, backend, fact).await.unwrap().0;
                }
            }
        }
    }
    let micros = started.elapsed().as_secs_f64() * 1e6 / turns as f64;
    let meter = store.meter();
    Run {
        commits: meter.appends as f64 / turns as f64,
        bytes: (meter.gate_bytes + meter.chunk_bytes) as f64 / turns as f64,
        micros,
        store,
    }
}

struct Resumed {
    facts: usize,
    gates: u64,
    bytes: u64,
    millis: f64,
}

async fn resume(
    store: &MemoryGates,
    codec: Codec,
    workspace: Option<Arc<dyn Workspace>>,
) -> Resumed {
    let copy = Arc::new(store.copied());
    let facts = GateFacts::new(config(copy.clone(), codec, workspace));
    let log = facts.log(SESSION);
    let started = Instant::now();
    let replay = log.replay().await.unwrap();
    let millis = started.elapsed().as_secs_f64() * 1e3;
    let reads = copy.reads();
    Resumed {
        facts: replay.facts.len(),
        gates: reads.gates,
        bytes: reads.gate_bytes + reads.chunk_bytes,
        millis,
    }
}

fn numbers(flag: &str, default: &[u64]) -> Vec<u64> {
    let args: Vec<String> = std::env::args().collect();
    args.iter()
        .position(|arg| arg == flag)
        .and_then(|at| args.get(at + 1))
        .map_or_else(
            || default.to_vec(),
            |list| list.split(',').map(|n| n.parse().unwrap()).collect(),
        )
}

fn main() {
    let runtime = nanocode_executor::Runtime::new().unwrap();
    let turns = numbers("--turns", &[200, 800, 1600, 6400]);
    let every = numbers("--every", &[0, 100]);
    let rounds = numbers("--rounds", &[1])[0];
    let views = numbers("--workspace", &[0]);
    let template = json!({"system": "x".repeat(SYSTEM_BYTES), "tools": ["Read", "Bash"]});
    let result = "fn main() { println!(\"hello\"); }\n".repeat(RESULT_LINES);
    let codecs = [
        ("plain", Codec::Plain),
        (
            "zstd1",
            Codec::Zstd {
                level: Level::new(1).unwrap(),
                dictionary: Dictionary::NONE,
            },
        ),
    ];
    println!(
        "round codec tool  ws every turns commits/turn bytes/turn us/turn resume_facts resume_gates resume_bytes resume_ms"
    );
    runtime.block_on(async {
        for round in 0..rounds {
            for (name, codec) in codecs {
                for tool in ["Read", "Bash"] {
                    let shape = Shape {
                        tool,
                        result: result.clone(),
                        template: template.clone(),
                    };
                    for &every in &every {
                        for (&turns, &view) in turns
                            .iter()
                            .flat_map(|turns| views.iter().map(move |view| (turns, view)))
                        {
                            let workspace = (view == 1).then(|| {
                                Arc::new(Files::new(turns, &shape)) as Arc<dyn Workspace>
                            });
                            let ran = run(turns, every, &shape, codec, workspace.clone()).await;
                            let resumed = resume(&ran.store, codec, workspace).await;
                            println!(
                                "{round:5} {name:5} {tool:5} {view:2} {every:5} {turns:5} {:12.3} {:10.1} {:7.1} {:12} {:12} {:12} {:9.2}",
                                ran.commits,
                                ran.bytes,
                                ran.micros,
                                resumed.facts,
                                resumed.gates,
                                resumed.bytes,
                                resumed.millis
                            );
                        }
                    }
                }
            }
        }
    });
}

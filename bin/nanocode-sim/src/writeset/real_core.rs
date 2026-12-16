use nanocode_digest::blake3;
use nanocode_gatelog as gatelog;

use super::{
    Invariant, Run, disk,
    meter::TurnMeter,
    record::{self, HASH_BYTES, ID_BYTES, InputClass},
    render,
    resume::Live,
    store::{self, Appended, Chunk, Store},
    workload::{Call, Effect, Turn, Workload},
    world::{Owed, Recovery, World},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mutation {
    ChecksumSkipped,
    TornAccepted,
    EntryRewritten,
    ClosedThinkingWritten,
}

pub const ALL: [Mutation; 4] = [
    Mutation::ChecksumSkipped,
    Mutation::TornAccepted,
    Mutation::EntryRewritten,
    Mutation::ClosedThinkingWritten,
];

impl Mutation {
    pub const fn name(self) -> &'static str {
        self.crate_mutation().name()
    }

    pub const fn target(self) -> Invariant {
        match self {
            Self::ChecksumSkipped | Self::TornAccepted => Invariant::D10,
            Self::EntryRewritten | Self::ClosedThinkingWritten => Invariant::D6,
        }
    }

    const fn crate_mutation(self) -> gatelog::sim::Mutation {
        match self {
            Self::ChecksumSkipped => gatelog::sim::Mutation::ChecksumSkipped,
            Self::TornAccepted => gatelog::sim::Mutation::TornAccepted,
            Self::EntryRewritten => gatelog::sim::Mutation::EntryRewritten,
            Self::ClosedThinkingWritten => gatelog::sim::Mutation::ClosedThinkingWritten,
        }
    }
}

const TEMPLATE: &[u8] = b"write_set template v1";
const SESSION: &str = "write_set";
const UNKNOWN_OUTCOME: &[u8] =
    b"the outcome of this tool call is unknown: the process stopped after dispatching it and no receipt recovers it";
const CRASHES: (u64, u64) = (1, 6);
const DISPATCH_CRASH_PPM: u64 = 400_000;
const RESTART_CRASH_PPM: u64 = 200_000;
const RESTART_OPS: u64 = 2;
const REPLY_AND_COMPACTION_OPS: u64 = 2;

enum Stop {
    Crashed,
    Fenced,
    Writer(gatelog::WriterError),
    Live(gatelog::LiveError),
}

impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Crashed => f.write_str("crashed"),
            Self::Fenced => f.write_str("fenced"),
            Self::Writer(error) => write!(f, "{error}"),
            Self::Live(error) => write!(f, "{error}"),
        }
    }
}

impl From<gatelog::WriterError> for Stop {
    fn from(error: gatelog::WriterError) -> Self {
        Self::Writer(error)
    }
}

const fn class(class: InputClass) -> gatelog::InputClass {
    match class {
        InputClass::Prompt => gatelog::InputClass::Prompt,
        InputClass::Steer => gatelog::InputClass::Steer,
        InputClass::Edit => gatelog::InputClass::Edit,
        InputClass::Harness => gatelog::InputClass::Harness,
        InputClass::AgentMessage => gatelog::InputClass::AgentMessage,
    }
}

const fn effect(effect: Effect) -> gatelog::Effect {
    match effect {
        Effect::None => gatelog::Effect::None,
        Effect::Idempotent => gatelog::Effect::Idempotent,
        Effect::External => gatelog::Effect::External,
    }
}

fn thinks(entry: &record::Entry) -> bool {
    let record::Entry::Output { blocks, .. } = entry else {
        return false;
    };
    blocks.iter().any(|block| {
        matches!(
            block,
            record::Block::Thinking { .. } | record::Block::Redacted(_)
        )
    })
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8(bytes.to_vec()).expect("the workload writes ASCII")
}

fn blocks(call: &Call) -> (Vec<gatelog::Block>, usize) {
    let mut blocks = Vec::new();
    if let Some((thinking, signature)) = &call.thinking {
        blocks.push(gatelog::Block::Thinking {
            text: text(thinking),
            signature: signature.clone(),
        });
    }
    blocks.push(gatelog::Block::Text(text(&call.text)));
    let first = blocks.len();
    blocks.extend(call.tools.iter().map(|tool| gatelog::Block::ToolUse {
        id: text(&tool.id),
        tool: tool.tool,
        input: tool.input.clone(),
    }));
    (blocks, first)
}

fn external(call: &Call) -> bool {
    call.tools
        .iter()
        .any(|tool| tool.effect == Effect::External)
}

fn due(world: &mut World, store: &dyn Store) -> bool {
    let due = world.crash.is_some_and(|at| at <= store.meter().ops + 1);
    if due {
        world.crash = None;
    }
    due
}

struct Core {
    writer: gatelog::Writer,
    mirror: Live,
    written: u64,
    last: Option<gatelog::Kind>,
    dispatched: bool,
}

fn torn(run: &mut Run, bytes: &[u8]) {
    run.checked(Invariant::D10);
    let key = run.key;
    let cut = usize::try_from(run.rng.below(bytes.len() as u64)).expect("a record length fits");
    if gatelog::decode(key, &bytes[..cut]).is_ok() {
        run.fail(
            Invariant::D10,
            format!(
                "the decoder accepts a record torn at byte {cut} of {}",
                bytes.len()
            ),
        );
    }
    let mut flipped = bytes.to_vec();
    let last = bytes.len() - gatelog::CHECK_BYTES - 1;
    flipped[last] ^= 1;
    if gatelog::decode(key, &flipped).is_ok() {
        run.fail(
            Invariant::D10,
            format!("the decoder accepts a record with byte {last} flipped"),
        );
    }
}

fn ledger(run: &mut Run, world: &mut World, seq: u64, entries: &[record::Entry]) {
    for entry in entries {
        let record::Entry::Input { class, id, .. } = entry else {
            continue;
        };
        if *class == InputClass::Harness {
            continue;
        }
        world.ack(*id);
        run.checked(Invariant::D2);
        if let Some(first) = world.durable.get(id) {
            run.fail(
                Invariant::D2,
                format!("client input written twice, at seq {first} and seq {seq}"),
            );
            continue;
        }
        world.durable.insert(*id, seq);
    }
}

fn owed(run: &mut Run, world: &mut World, live: &gatelog::LiveContext) {
    let head = live.head();
    let at = |seq: u64| {
        live.iter()
            .filter(move |entry| entry.at.seq == seq)
            .map(|entry| entry.into_owned().entry)
    };
    for owed in std::mem::take(&mut world.owed) {
        run.checked(Invariant::D1);
        let (held, what) = match &owed {
            Owed::Ack(id) => (
                live.entries().iter().any(|entry| match &entry.entry {
                    gatelog::Entry::Input { id: at, .. } => at == id,
                    gatelog::Entry::Seen(ids) => ids.iter().any(|(_, seen)| seen == id),
                    _ => false,
                }),
                "an acknowledged input".to_owned(),
            ),
            Owed::Reply { seq, .. } => (
                *seq <= head.last
                    && at(*seq).any(|entry| matches!(entry, gatelog::Entry::Close(_))),
                format!("the reply the user saw at seq {seq}"),
            ),
            Owed::Effect { seq, tool } => (
                *seq <= head.last
                    && at(*seq).any(|entry| match entry {
                        gatelog::Entry::Output { blocks, .. } => blocks.iter().any(|block| {
                            matches!(block, gatelog::Block::ToolUse { id, .. } if id.as_bytes() == tool.as_slice())
                        }),
                        _ => false,
                    }),
                format!("an executed external effect gated at seq {seq}"),
            ),
        };
        if !held {
            run.fail(
                Invariant::D1,
                format!(
                    "{what} is not in the resumed live context after a crash (head {})",
                    head.last
                ),
            );
        }
    }
}

impl Core {
    fn recent(&self, window: usize) -> Vec<[u8; ID_BYTES]> {
        let mut ids: Vec<_> = self
            .mirror
            .entries
            .iter()
            .flat_map(|(_, entry)| match entry {
                record::Entry::Input { class, id, .. } if *class != InputClass::Harness => {
                    vec![*id]
                }
                record::Entry::Seen { ids, .. } => ids.clone(),
                _ => Vec::new(),
            })
            .collect();
        let skip = ids.len().saturating_sub(window);
        ids.drain(..skip);
        ids
    }

    fn crashed(&self, run: &mut Run, kind: gatelog::Kind) -> Stop {
        run.cover(match kind {
            gatelog::Kind::Effect => "crash_before_effect",
            gatelog::Kind::Reply => "crash_before_reply",
            gatelog::Kind::Compaction | gatelog::Kind::AtRisk => "crash_before_compaction",
        });
        match self.last {
            Some(gatelog::Kind::Effect) => run.cover("crash_after_effect"),
            Some(gatelog::Kind::Reply) => run.cover("crash_after_reply"),
            Some(gatelog::Kind::Compaction | gatelog::Kind::AtRisk) => {
                run.cover("crash_after_compaction");
            }
            None => {}
        }
        if self.dispatched {
            run.cover("crash_after_dispatch");
        }
        Stop::Crashed
    }

    fn commit(
        &mut self,
        run: &mut Run,
        store: &mut dyn Store,
        world: &mut World,
    ) -> Result<u64, Stop> {
        let gate = self
            .writer
            .sending()
            .cloned()
            .ok_or(Stop::Writer(gatelog::WriterError::NotSending))?;
        let head = self.writer.live().head();
        let seq = gate.header.seq;
        let kind = gate.header.kind;
        let compaction = kind == gatelog::Kind::Compaction;
        let chunks: Vec<Chunk> = gate
            .chunks
            .iter()
            .map(|row| Chunk {
                hash: row.hash,
                body: row.body.clone(),
            })
            .collect();
        let Some(decoded) = record::decode(&gate.bytes, run.key) else {
            run.fail(
                Invariant::D6,
                format!("the model decoder refuses the real gate {seq}"),
            );
            return Err(Stop::Fenced);
        };
        if gate.header.kind == gatelog::Kind::Reply
            && render::policy(run).retention == render::ThinkingRetention::Turn
        {
            run.checked(Invariant::D6);
            if decoded.entries.iter().any(thinks) {
                run.fail(
                    Invariant::D6,
                    format!("reply gate {seq} writes thinking that turn retention drops at close"),
                );
            }
        }
        if !compaction {
            self.written += decoded
                .entries
                .iter()
                .filter(|entry| !matches!(entry, record::Entry::Template { .. }))
                .count() as u64;
        }
        torn(run, &gate.bytes);
        run.meter.gate(&decoded, gate.bytes.len(), chunks.len());
        run.meter.chunked(&chunks);
        run.mix(&gate.bytes);
        loop {
            if due(world, store) {
                return Err(self.crashed(run, kind));
            }
            let Ok(appended) = store.append(head.epoch, seq, compaction, &gate.bytes, &chunks)
            else {
                return Err(self.crashed(run, kind));
            };
            match appended {
                Appended::Durable => break,
                Appended::Fenced => return Err(Stop::Fenced),
                Appended::Uncertain => {
                    if due(world, store) {
                        return Err(self.crashed(run, kind));
                    }
                    let Ok(stored) = store.head() else {
                        return Err(self.crashed(run, kind));
                    };
                    match stored {
                        Some(stored) if stored.epoch == head.epoch && stored.last == seq => break,
                        Some(stored) if stored.epoch == head.epoch && stored.last + 1 == seq => {}
                        Some(_) | None => return Err(Stop::Fenced),
                    }
                }
            }
        }
        let after = if head.deferred_base > 0 {
            head.after_log(kind, seq)
        } else {
            head.after(kind, seq)
        };
        self.writer.committed(after)?;
        run.meter.stored(
            store.meter(),
            store::Head {
                epoch: after.epoch,
                last: after.last,
                root: after.root,
            },
        );
        ledger(run, world, seq, &decoded.entries);
        self.last = Some(kind);
        self.dispatched = false;
        self.mirror.apply(seq, decoded);
        self.mirror
            .chunks
            .extend(chunks.into_iter().map(|chunk| (chunk.hash, chunk.body)));
        render::check(
            run,
            store,
            &mut self.mirror,
            &gate.bytes,
            &render::Workspace::new(),
        );
        Ok(seq)
    }

    fn turn(
        &mut self,
        run: &mut Run,
        store: &mut dyn Store,
        world: &mut World,
        workload: &Workload,
        turn: &Turn,
    ) -> Result<(), Stop> {
        if self.writer.live().seen(&turn.id) {
            let live = self.writer.live().entries().iter().any(
                |entry| matches!(&entry.entry, gatelog::Entry::Input { id, .. } if *id == turn.id),
            );
            run.cover(if live { "dedupe_live" } else { "dedupe_seen" });
            run.count("deduped", 1);
            world.ack(turn.id);
            return Ok(());
        }
        if self.mirror.plain > workload.compact_at {
            owed(run, world, self.writer.live());
            let digest = *blake3(TEMPLATE).as_bytes();
            let ordinal = self.writer.ordinal();
            let seen = self
                .recent(workload.seen_window)
                .into_iter()
                .map(|id| (ordinal, id))
                .collect();
            self.writer
                .compact(digest, &turn.summary, Vec::new(), (seen, Vec::new()), &[])?;
            self.commit(run, store, world)?;
            run.count("compactions", 1);
        }
        self.written = 0;
        let digest: [u8; HASH_BYTES] = *blake3(TEMPLATE).as_bytes();
        self.writer.template(digest)?;
        self.writer
            .input(class(turn.class), turn.id, &turn.prompt)?;
        for (at, harness) in turn.harness.iter().enumerate() {
            let mut id = turn.id;
            id[0] ^= u8::try_from(at + 1).expect("a few harness entries per turn");
            self.writer
                .input(gatelog::InputClass::Harness, id, harness)?;
        }
        self.calls(run, store, world, turn, 0)?;
        self.close(run, store, world, turn, true)
    }

    fn calls(
        &mut self,
        run: &mut Run,
        store: &mut dyn Store,
        world: &mut World,
        turn: &Turn,
        from: usize,
    ) -> Result<(), Stop> {
        for (call_at, call) in turn.calls.iter().enumerate().skip(from) {
            run.checked(Invariant::D3);
            if !matches!(
                self.writer.turn(),
                gatelog::Turn::Open | gatelog::Turn::Pending
            ) {
                run.fail(
                    Invariant::D3,
                    format!(
                        "model call {call_at} starts while the writer is {:?}",
                        self.writer.turn().state()
                    ),
                );
            }
            let (blocks, first) = blocks(call);
            let call_at = call_at as u64;
            self.writer.output(call_at, blocks, 0, true)?;
            if call.tools.is_empty() {
                continue;
            }
            let calls: Vec<gatelog::Call> = call
                .tools
                .iter()
                .enumerate()
                .map(|(at, tool)| gatelog::Call {
                    call: call_at,
                    block: (first + at) as u64,
                    effect: effect(tool.effect),
                })
                .collect();
            let gated = self.writer.batch(calls)?.is_some();
            let (keys, gate) = if gated {
                let gate = self.commit(run, store, world)?;
                (self.writer.dispatch()?, gate)
            } else {
                (Vec::new(), 0)
            };
            for (at, tool) in call.tools.iter().enumerate() {
                let block = (first + at) as u64;
                let key = keys
                    .iter()
                    .find(|(known, _)| {
                        known.block == block && known.effect == gatelog::Effect::External
                    })
                    .map(|(_, key)| *key);
                let output = match key {
                    Some(key) => {
                        let Ok(output) =
                            world.dispatch(run, key, gate, &tool.id, &tool.output, tool.receipt)
                        else {
                            run.cover("crash_in_batch");
                            return Err(Stop::Crashed);
                        };
                        self.dispatched = true;
                        output
                    }
                    None => tool.output.clone(),
                };
                self.writer
                    .result(call_at, block, gatelog::Status::Ok, &output)?;
            }
        }
        Ok(())
    }

    fn close(
        &mut self,
        run: &mut Run,
        store: &mut dyn Store,
        world: &mut World,
        turn: &Turn,
        fresh: bool,
    ) -> Result<(), Stop> {
        let number = self.writer.ordinal();
        self.writer.reply(gatelog::Outcome::Completed)?;
        let seq = self.commit(run, store, world)?;
        if fresh {
            let expected = 2
                + turn.harness.len() as u64
                + turn
                    .calls
                    .iter()
                    .map(|call| 1 + call.tools.len() as u64)
                    .sum::<u64>();
            run.checked(Invariant::D6);
            if self.written != expected {
                run.fail(
                    Invariant::D6,
                    format!(
                        "turn wrote {} entries where its inputs, outputs, results and close are {expected}",
                        self.written
                    ),
                );
            }
        }
        world.reply(turn.id, seq);
        self.writer.published()?;
        run.meter.turns.push(TurnMeter {
            turn: number,
            batches: turn.calls.iter().filter(|call| external(call)).count() as u64,
            crashed: !fresh || world.touched.contains(&number),
        });
        Ok(())
    }

    fn resume(
        &mut self,
        run: &mut Run,
        store: &mut dyn Store,
        world: &mut World,
        workload: &Workload,
    ) -> Result<(), Stop> {
        let (seq, unresolved) = match self.writer.turn() {
            gatelog::Turn::Open => return Ok(()),
            gatelog::Turn::Reconciling { seq, unresolved } => (*seq, unresolved.clone()),
            _ => (0, Vec::new()),
        };
        let number = self.writer.ordinal();
        let region: Vec<gatelog::Entry> = self
            .writer
            .live()
            .turn_entries(number)
            .map(|entry| entry.into_owned().entry)
            .collect();
        let open = region.iter().find_map(|entry| match entry {
            gatelog::Entry::Input { class, id, .. } if *class != gatelog::InputClass::Harness => {
                Some(*id)
            }
            _ => None,
        });
        let next = region
            .iter()
            .filter_map(|entry| match entry {
                gatelog::Entry::Output { call, .. } => Some(*call + 1),
                _ => None,
            })
            .max()
            .unwrap_or_default();
        let Some(turn) = open.and_then(|id| workload.turns.iter().find(|turn| turn.id == id))
        else {
            run.fail(
                Invariant::D1,
                format!("the open turn {number} holds no known client input"),
            );
            return Ok(());
        };
        run.cover("resume_open_turn");
        for (call, block) in unresolved {
            self.reconcile(run, world, turn, seq, call, block)?;
        }
        let next = usize::try_from(next).expect("a call index fits");
        self.calls(run, store, world, turn, next)?;
        self.close(run, store, world, turn, false)
    }

    fn reconcile(
        &mut self,
        run: &mut Run,
        world: &mut World,
        turn: &Turn,
        seq: u64,
        call: u64,
        block: u64,
    ) -> Result<(), Stop> {
        let tool = usize::try_from(call)
            .ok()
            .and_then(|at| turn.calls.get(at))
            .and_then(|model| {
                let (_, first) = blocks(model);
                usize::try_from(block)
                    .ok()
                    .and_then(|block| block.checked_sub(first))
                    .and_then(|at| model.tools.get(at))
            });
        let Some(tool) = tool else {
            run.fail(
                Invariant::D3,
                format!("the open tool use at call {call} block {block} matches no tool"),
            );
            return Ok(());
        };
        let (status, bytes) = if tool.effect == Effect::External {
            let Some(key) = self.writer.recovery_key(call, block) else {
                run.fail(
                    Invariant::D3,
                    format!("the writer gives no recovery key for call {call} block {block}"),
                );
                return Ok(());
            };
            match world.recover(run, &key) {
                Recovery::Recovered(bytes) => (gatelog::Status::Ok, bytes),
                Recovery::NotDispatched => {
                    let Ok(output) =
                        world.dispatch(run, key, seq, &tool.id, &tool.output, tool.receipt)
                    else {
                        run.cover("crash_in_reconcile");
                        return Err(Stop::Crashed);
                    };
                    self.dispatched = true;
                    (gatelog::Status::Ok, output)
                }
                Recovery::Unknown => (gatelog::Status::Unknown, UNKNOWN_OUTCOME.to_vec()),
            }
        } else {
            run.cover("resume_rerun_read");
            (gatelog::Status::Ok, tool.output.clone())
        };
        self.writer.result(call, block, status, &bytes)?;
        Ok(())
    }
}

fn open(run: &mut Run, store: &mut dyn Store, world: &mut World) -> Result<Core, Stop> {
    if due(world, store) {
        run.cover("crash_in_claim");
        return Err(Stop::Crashed);
    }
    let Ok(claimed) = store.claim() else {
        run.cover("crash_in_claim");
        return Err(Stop::Crashed);
    };
    let session = gatelog::Session::new(SESSION);
    run.key = session.key();
    let mut resume = gatelog::Resume::new(session.key());
    let mut mirror = Live::default();
    if due(world, store) {
        run.cover("crash_in_resume");
        return Err(Stop::Crashed);
    }
    let Ok(before) = store.head() else {
        run.cover("crash_in_resume");
        return Err(Stop::Crashed);
    };
    let before = before.unwrap_or_default();
    let started = before.last > 0;
    if started {
        let _ = gatelog::LiveSink::head(
            &mut resume,
            gatelog::Head {
                epoch: claimed.epoch,
                last: before.last,
                root: before.root,
                deferred_base: 0,
            },
        );
    }
    let mut failed = None;
    let key = run.key;
    let stored = store.live(&mut |seq, bytes| {
        if gatelog::LiveSink::gate(&mut resume, seq, bytes).is_err() {
            failed.get_or_insert(seq);
        }
        if let Some(gate) = record::decode(bytes, key) {
            mirror.apply(seq, gate);
        }
    });
    let Ok(stored) = stored else {
        run.cover("crash_in_resume");
        return Err(Stop::Crashed);
    };
    if disk::bodies(store, &mut mirror).is_err() {
        run.cover("crash_in_resume");
        return Err(Stop::Crashed);
    }
    if let Some(seq) = failed {
        run.fail(
            Invariant::D10,
            format!("the real decoder refused gate {seq} on resume"),
        );
    }
    let head = gatelog::Head {
        epoch: claimed.epoch,
        last: stored.last,
        root: stored.root,
        deferred_base: 0,
    };
    let live = if started {
        resume.finish(head).map_err(Stop::Live)?
    } else {
        gatelog::LiveContext::new(head)
    };
    let thinking = match render::policy(run).retention {
        render::ThinkingRetention::Session => gatelog::ThinkingRetention::Session,
        render::ThinkingRetention::Turn => gatelog::ThinkingRetention::Turn,
    };
    let writer = gatelog::Writer::new(
        session,
        live,
        gatelog::Codec::Plain,
        gatelog::AtRisk::default(),
    )
    .with_thinking(thinking);
    Ok(Core {
        writer,
        mirror,
        written: 0,
        last: None,
        dispatched: false,
    })
}

fn settle(run: &mut Run, store: &dyn Store, world: &mut World) {
    let mut fork = store.fork();
    fork.crash();
    match open(run, fork.as_mut(), &mut World::default()) {
        Ok(core) => owed(run, world, core.writer.live()),
        Err(stop) => run.fail(
            Invariant::D1,
            format!("a resume read stopped ({stop}) with no fault armed"),
        ),
    }
}

fn arm(run: &mut Run, store: &dyn Store, world: &mut World, turn: &Turn) {
    let tools = turn
        .calls
        .iter()
        .flat_map(|call| &call.tools)
        .filter(|tool| tool.effect == Effect::External)
        .count() as u64;
    if tools > 0 && run.rng.chance(DISPATCH_CRASH_PPM) {
        world.armed = Some(run.rng.range(1, tools));
        return;
    }
    let batches = turn.calls.iter().filter(|call| external(call)).count() as u64;
    let ops = store.meter().ops;
    world.crash = Some(ops + run.rng.range(1, batches + REPLY_AND_COMPACTION_OPS));
}

fn restart(
    run: &mut Run,
    store: &mut dyn Store,
    world: &mut World,
    workload: &Workload,
) -> Option<Core> {
    loop {
        store.crash();
        world.armed = None;
        world.crash = None;
        run.count("restarts", 1);
        if run.rng.chance(RESTART_CRASH_PPM) {
            let ops = store.meter().ops;
            world.crash = Some(ops + run.rng.range(1, RESTART_OPS));
        } else if run.rng.chance(RESTART_CRASH_PPM) {
            world.armed = Some(1);
        }
        let stop = match open(run, store, world) {
            Ok(mut core) => {
                world.crash = None;
                owed(run, world, core.writer.live());
                let last = core.writer.live().head().last;
                world.durable.retain(|_, seq| *seq <= last);
                let number = core.writer.ordinal();
                match core.resume(run, store, world, workload) {
                    Ok(()) => return Some(core),
                    Err(stop) => {
                        world.touched.insert(number);
                        stop
                    }
                }
            }
            Err(stop) => stop,
        };
        if !matches!(stop, Stop::Crashed) {
            run.fail(
                Invariant::D1,
                format!("a restarted writer stopped ({stop}) with no other writer"),
            );
            return None;
        }
    }
}

pub fn drive(run: &mut Run, workload: &Workload) {
    let mutation = ALL
        .into_iter()
        .find(|mutation| run.is(super::WriteSetMutation::Core(*mutation)))
        .map_or(gatelog::sim::Mutation::None, Mutation::crate_mutation);
    let mut store = store::open(run.shape, run.args.mutation, run.seed);
    drive_on(run, workload, store.as_mut(), mutation);
}

pub fn drive_on(
    run: &mut Run,
    workload: &Workload,
    store: &mut dyn Store,
    mutation: gatelog::sim::Mutation,
) {
    gatelog::sim::mutate(mutation);
    let mut world = World::default();
    let mut core = match open(run, store, &mut world) {
        Ok(core) => core,
        Err(stop) => {
            run.fail(Invariant::D1, format!("the first open stopped: {stop}"));
            gatelog::sim::mutate(gatelog::sim::Mutation::None);
            return;
        }
    };
    let crashes = run.rng.range(CRASHES.0, CRASHES.1);
    let mut plan: Vec<usize> = (0..crashes)
        .map(|_| run.rng.pick(workload.sends.len()))
        .collect();
    let mut at = 0;
    while let Some(&index) = workload.sends.get(at) {
        let turn = &workload.turns[index];
        if let Some(planned) = plan.iter().position(|&send| send == at) {
            plan.swap_remove(planned);
            arm(run, store, &mut world, turn);
        }
        let number = core.writer.ordinal();
        match core.turn(run, store, &mut world, workload, turn) {
            Ok(()) => {
                world.crash = None;
                world.armed = None;
                at += 1;
                continue;
            }
            Err(Stop::Crashed) => run.meter.attempted(store.meter()),
            Err(stop) => {
                run.fail(
                    Invariant::D1,
                    format!("a turn stopped ({stop}) with only crashes armed"),
                );
                break;
            }
        }
        world.touched.insert(number);
        let Some(next) = restart(run, store, &mut world, workload) else {
            break;
        };
        core = next;
        if world.acked.contains(&turn.id) {
            at += 1;
        }
    }
    settle(run, store, &mut world);
    gatelog::sim::mutate(gatelog::sim::Mutation::None);
    run.count("replies", world.replied.len() as u64);
    run.count("acks", world.acked.len() as u64);
    run.count("effects", world.effects.values().sum());
    run.meter.store = store.meter();
    store::audit(run, store);
}

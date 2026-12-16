use super::{
    Invariant, Run,
    meter::{GateMeter, ResumeMeter, TurnMeter},
    record::{ENTRY_ENVELOPE_MAX, GATE_ENVELOPE_MAX, HASH_BYTES},
    store::StoreMeter,
    workload::{Call, Effect, Recording, Tool, Turn, Workload},
};

pub const FAILING: [Invariant; 4] = [Invariant::D6, Invariant::D7, Invariant::D8, Invariant::D9];

const BENCHMARK_COMMITS_PER_TURN: u64 = 9;
const FACT_ENVELOPE_BYTES: u64 = 404;
const EVENT_BYTES: u64 = 134;
const INTENT_BYTES: u64 = 200;
const REQUEST_TEMPLATE_BYTES: u64 = 310;
const POOL_MESSAGE_ENVELOPE_BYTES: u64 = 1_035;
const JOURNAL_HEAD_BYTES: u64 = 2_440;
const JOURNAL_BLOOM_BYTES_PER_TURN: u64 = 3;
const BOOKKEEPING_BYTES: u64 = 540;
const BOOKKEEPING_BYTES_PER_TURN: u64 = 92;
const RETIRED_BYTES_PER_TURN: u64 = 97;
const SNAPSHOT_ROWS: u64 = 64;
const SNAPSHOT_TAIL_FACTOR: u64 = 2;
const FOLD_CACHE_FACTOR: u64 = 2;
const ROW_BYTES: u64 = 8 << 10;
const CDC_MAX_BYTES: u64 = 32 << 10;

#[derive(Default)]
struct Commit {
    plain: u64,
    must: u64,
    entries: u64,
    derivable: u64,
    rows: u64,
    reply: bool,
}

impl Commit {
    const fn must(&mut self, bytes: u64) {
        self.plain += bytes;
        self.must += bytes;
        self.entries += 1;
    }

    const fn derived(&mut self, bytes: u64) {
        self.plain += bytes;
        self.entries += 1;
        self.derivable += 1;
    }

    const fn fact(&mut self, bytes: u64) {
        self.must(bytes);
        self.derived(FACT_ENVELOPE_BYTES);
    }
}

#[derive(Default)]
struct Today {
    turn: u64,
    seq: u64,
    history: u64,
    tail_rows: u64,
    tail_bytes: u64,
    open_row: u64,
    snapshot: u64,
    cached: u64,
    uncached: u64,
    pool: u64,
    messages: u64,
    context: u64,
    store: StoreMeter,
}

fn len(bytes: &[u8]) -> u64 {
    bytes.len() as u64
}

fn side_effecting(call: &Call) -> bool {
    call.tools
        .iter()
        .any(|tool| tool.effect == Effect::External)
}

fn must_keep(tool: &Tool) -> bool {
    tool.effect != Effect::None || tool.recording == Recording::Recorded
}

fn output(call: &Call) -> u64 {
    len(&call.text)
        + call
            .thinking
            .as_ref()
            .map_or(0, |(thinking, signature)| len(thinking) + len(signature))
        + call
            .tools
            .iter()
            .map(|tool| len(&tool.id) + len(&tool.input))
            .sum::<u64>()
}

impl Today {
    fn commit(&mut self, run: &mut Run, mut commit: Commit) {
        let records = commit.plain;
        self.history += records;
        self.uncached += records;
        self.tail_rows += 1;
        self.tail_bytes += records;
        commit.rows += 1;
        if self.open_row > 0 {
            commit.derived(self.open_row);
        }
        self.open_row += records;
        if self.open_row > ROW_BYTES {
            self.open_row = 0;
        }
        commit.derived(
            (BOOKKEEPING_BYTES + BOOKKEEPING_BYTES_PER_TURN * self.turn)
                / BENCHMARK_COMMITS_PER_TURN,
        );
        if self.tail_rows > SNAPSHOT_TAIL_FACTOR * SNAPSHOT_ROWS {
            if self.snapshot > 0 {
                commit.derived(self.snapshot);
                commit.rows += 1;
            }
            self.snapshot = self.history + RETIRED_BYTES_PER_TURN * self.turn;
            commit.derived(self.snapshot);
            commit.rows += self.snapshot.div_ceil(ROW_BYTES);
            self.tail_rows = 0;
            self.tail_bytes = 0;
        }
        if self.uncached > FOLD_CACHE_FACTOR * self.cached {
            commit.derived(self.history);
            commit.rows += 1;
            self.cached = self.history;
            self.uncached = 0;
        }
        self.seq += 1;
        self.store.ops += 1;
        self.store.round_trips += 1;
        self.store.statements += commit.rows;
        self.store.rows += commit.rows;
        self.store.written += commit.plain;
        self.store.disk += commit.plain;
        run.mix(
            &[commit.plain, commit.must, commit.entries, commit.rows]
                .map(u64::to_le_bytes)
                .concat(),
        );
        run.meter.gates.push(GateMeter {
            turn: self.turn,
            reply: commit.reply,
            plain: commit.plain,
            must: commit.must,
            entries: commit.entries,
            derivable: commit.derivable,
            allowance: GATE_ENVELOPE_MAX as u64 + ENTRY_ENVELOPE_MAX as u64 * commit.entries,
            compaction: false,
            put: commit.plain,
            rows: commit.rows,
            seq: self.seq,
            durable: true,
            ..GateMeter::default()
        });
    }

    fn journal(&mut self, run: &mut Run) {
        let mut commit = Commit::default();
        commit.derived(JOURNAL_HEAD_BYTES + JOURNAL_BLOOM_BYTES_PER_TURN * self.turn);
        self.commit(run, commit);
    }

    fn pooled(&mut self, commit: &mut Commit, content: u64) {
        commit.derived(content + POOL_MESSAGE_ENVELOPE_BYTES);
        self.pool += content + POOL_MESSAGE_ENVELOPE_BYTES;
        self.messages += 1;
    }

    fn turn(&mut self, run: &mut Run, workload: &Workload, turn: &Turn) {
        let mut admission = Commit::default();
        admission.fact(len(&turn.prompt));
        for harness in &turn.harness {
            admission.fact(len(harness));
        }
        admission.derived(EVENT_BYTES);
        self.commit(run, admission);
        let mut pending =
            len(&turn.prompt) + turn.harness.iter().map(|harness| len(harness)).sum::<u64>();
        self.context += pending;
        let mut batches = 0;
        for (at, call) in turn.calls.iter().enumerate() {
            let mut progress = Commit::default();
            progress.derived(REQUEST_TEMPLATE_BYTES);
            self.pooled(&mut progress, pending);
            progress.fact(output(call));
            if at == 0 {
                progress.derived(EVENT_BYTES);
            }
            self.commit(run, progress);
            self.context += output(call);
            pending = output(call);
            self.journal(run);
            if call.tools.is_empty() {
                continue;
            }
            batches += u64::from(side_effecting(call));
            let mut intent = Commit::default();
            for _ in &call.tools {
                intent.derived(INTENT_BYTES);
            }
            self.commit(run, intent);
            let mut results = Commit::default();
            for tool in &call.tools {
                if must_keep(tool) {
                    results.fact(len(&tool.output));
                } else {
                    results.derived(len(&tool.output));
                    results.derived(FACT_ENVELOPE_BYTES);
                }
                results.derived(EVENT_BYTES);
            }
            self.commit(run, results);
            pending = call.tools.iter().map(|tool| len(&tool.output)).sum();
            self.context += pending;
        }
        self.journal(run);
        let mut finish = Commit {
            reply: true,
            ..Commit::default()
        };
        finish.derived(EVENT_BYTES);
        finish.derived(EVENT_BYTES);
        finish.derived(turn.calls.last().map_or(0, |call| len(&call.text)));
        self.commit(run, finish);
        run.meter.turns.push(TurnMeter {
            turn: self.turn,
            batches,
            crashed: false,
        });
        if self.context > workload.compact_at {
            self.context = len(&turn.summary);
        }
        self.resume(run);
        self.turn += 1;
    }

    fn resume(&mut self, run: &mut Run) {
        let read = self.snapshot + self.tail_bytes + self.cached + JOURNAL_HEAD_BYTES + self.pool;
        self.store.read += read;
        run.meter.resumes.push(ResumeMeter {
            read,
            live: self.context,
            envelope: GATE_ENVELOPE_MAX as u64,
            peak: read,
            bound: CDC_MAX_BYTES + HASH_BYTES as u64 * self.messages,
        });
    }
}

pub fn drive(run: &mut Run, workload: &Workload) {
    let mut today = Today::default();
    for turn in &workload.turns {
        today.turn(run, workload, turn);
    }
    run.meter.store = today.store;
    run.count("current_turns", workload.turns.len() as u64);
}

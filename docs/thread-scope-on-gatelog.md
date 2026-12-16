# Thread-scope on the gate log

This document decides each capability that thread_scope needs and the gate log
lacks, for the purpose of deleting the OneLog-based turn-log writer (#1397).

## Background

Thread-scope (`crates/runtime/agent/src/thread_scope/`) is the layer that
manages wakes, holds, the payload state store, turns and cell journals for
Pyramid's thread sessions.  It runs on top of a `ThreadLog` backed by OneLog
(the turn-log writer).  The gate log (`crates/runtime/agent/src/gate_log.rs`,
backed by `GateFactLog` / `GateSession` in `crates/runtime/gates/`) already
runs turns and cell journals (`GateCells`) without OneLog -- Durable Objects
and the nanocode CLI's gate-log sessions use it today.

The sims in `bin/nanocode-sim/src/thread*.rs` exercise thread-scope against
OneLog.  To delete the writer, every sim must either run on the gate log or be
removed with its production code.  The sims that cannot run today are:

  handover, flips, flips/children, threadgrowth, threadholds, threadsessions,
  threadstore, threadwarm, threadwarm/cells, cells, threadjournals,
  threadopens, threadturns, threadwakes, wakes

## Missing capabilities

### 1. Wakes (arm / disarm / hear / fire / wake / due_wakes / next_due / index_wakes)

| Product caller | Uses wakes? | Gate-log session? |
|---|---|---|
| Pyramid main (threads) | Yes - ThreadWakes via thread_scope | Yes (migrating) |
| Pyramid #6980 gatelog_log | Yes - GateWakes persisted in gate KV | Yes |
| nanocode-ts DO / Vercel | No (wakes go through Pyramid API) | Yes |
| nanocode CLI / agent-host | No | Yes |

**Decision: IMPLEMENT** in nanocode upstream.  Pyramid already has a working
GateWakes / GateHolds implementation in #6980 that persists wakes as serialised
state in the gate store's KV (record) slot.  Upstream this into
`crates/runtime/agent/src/gate_log.rs` so Pyramid deletes its copy.  The
implementation stores `BTreeMap<String, ArmedWake>` as a gate-store record,
read on open and written on every mutation, with an optional `WakeRider` for
the foreign-host index.

Sims unblocked: threadwakes, wakes, threadwarm (partial), threadopens (partial).

### 2. Hold ledger (HoldLedger / EffectGate / RemoteBarrier)

| Product caller | Uses holds? | Gate-log session? |
|---|---|---|
| Pyramid main (threads) | Yes - ThreadHolds | Yes (migrating) |
| Pyramid #6980 gatelog_log | Yes - GateHolds persisted in gate KV | Yes |
| nanocode-ts DO / Vercel | Partial (effect gate, no held calls) | Yes |
| nanocode CLI / agent-host | Partial (effect gate through GateEffects) | Yes |

**Decision: IMPLEMENT** in nanocode upstream.  GateEffects in
`crates/runtime/gates/src/effects.rs` already gates effects through the fact
log's intent/result tracking.  What's missing is the hold/resolve/release
cycle (held approval cards) and the RemoteBarrier (flush-and-carry for
co-located writes).  Upstream Pyramid's GateHolds: store
`BTreeMap<String, Hold>` as a gate-store record, implement `HoldLedger` and
`RemoteBarrier` traits.

Sims unblocked: threadholds, holds.

### 3. Payload StateStore (peek / replace / commit with payload + records)

| Product caller | Uses payload store? | Gate-log session? |
|---|---|---|
| Pyramid main | Yes - ThreadStore | Migrating |
| nanocode-ts DO | Yes - ThreadStore | Migrating |
| nanocode CLI / agent-host | No (uses GateStateStore, facts-only) | Yes |

**Decision: RETIRE from gate-log path.**  The gate log's design is facts-only:
the `GateStateStore` explicitly returns `facts_only()` on replace.  Durable
state payloads (tool state, conversation state) are written as facts and
checkpointed via compaction snapshots -- there is no separate row store.  The
threadstore sim compares OneLogStore against ThreadStore; on the gate log it
should instead check that `GateStateStore.peek()` returns `EMPTY` and
`replace()` returns `facts_only()`, confirming the contract.  The threadstore
sim was already ported in 04a9d87 (and reverted in b1f2283 because the oracle
was trivial); re-port it with a real GateFactLog-backed oracle that checks
fact-log consistency instead of payload parity.

Sims affected: threadstore (re-port without payload parity).

### 4. Fold reads (read(|fold| fold.cells() / open_calls()))

| Product caller | Uses fold reads? | Gate-log session? |
|---|---|---|
| Pyramid (cell journals) | Yes | Yes |
| nanocode-ts DO | Yes | Yes |
| nanocode CLI | No | Yes |

**Decision: ALREADY IMPLEMENTED** via GateLog::journals() / GateCells.  The
gate log exposes CellJournalSink through GateLog::sink() and CellJournals via
GateLog::journals().  The fold.cells() / open_calls() reads translate to
GateCells' in-memory state.  No new code needed; the sims need to use
`open_gate_with_cells()` from thread_scope_sim.

Sims affected: threadjournals, cells (use gate cells instead of fold reads).

### 5. submit_buffered / retry / settle_intents

| Product caller | Uses buffered submit? | Gate-log session? |
|---|---|---|
| Pyramid main | Yes (via ThreadTurns) | Migrating |
| nanocode CLI | No (direct fact append) | Yes |
| nanocode-ts DO | No (direct fact append) | Yes |

**Decision: RETIRE.**  The gate log's turn management (GateLog::submit /
start / finish) writes facts directly through GateFactLog::append_at_tip.
There is no buffering layer -- facts are gated immediately.  The
submit_buffered / retry / settle_intents API is OneLog-specific (it manages
the turn-log writer's staged records and flush cycle).  On the gate log,
intents are tracked by GateEffects and settled by effect results.

Sims affected: threadturns (port to use GateLog's submit/start/finish).

### 6. OneLogOver adoption

**Decision: RETIRE.**  OneLogOver manages migrating sessions between OneLog
instances during handover.  The gate log uses GateSession with its own
claim / fence / compaction cycle -- there is no "over" migration.  Session
handover on the gate log is handled by re-claiming the gate store's session
row and replaying gates.

Sims affected: handover, flips (remove OneLogOver paths from gate-log sims;
test gate-session re-claim instead).

### 7. LogHost for Scopes<ThreadFold>

**Decision: RETIRE from gate-log path.**  LogHost is the OneLog/ThreadLog
trait that the scope system uses to manage ThreadFold (the OneLog's in-memory
fold of turn-log records).  The gate log has no ThreadFold -- it replays facts
from the gate store into GateFactLog's in-memory state.  The scope system's
gate-log integration uses GateFactLog directly.

Sims affected: threadgrowth, threadsessions (port to scope + GateFactLog).

### 8. GateCells' Actor deadlock under sim executor

The sim executor (`drive()` in threadscope.rs) is a synchronous
single-threaded poller that advances virtual time.  `Actor::spawn()` creates
a tokio task that processes jobs sequentially.  When `drive()` polls a future
that calls `Actor::run()`, the oneshot receiver waits for the actor task to
process the job -- but the actor task runs on the same tokio runtime that
`drive()` doesn't pump.  Result: "deadline: a save waits with no timer left
to fire".

**Decision: IMPLEMENT** a sim-compatible `GateCells` path.  Add
`GateCells::new_sync()` that uses a `Mutex<Held>` instead of `Actor<Held>`,
processing jobs inline when `with()` is called.  The sim helpers
(`open_gate_with_cells()`) use the sync variant.  Production code continues
using the async Actor path.

This is the **first fix** because it blocks all sims that use cell journals
through the gate log.

## Implementation order

1. **GateCells sync path** -- unblocks all gate-log sims with cells
2. **GateWakes** -- unblocks threadwakes, wakes, and partially threadwarm/threadopens
3. **GateHolds** -- unblocks threadholds, holds
4. **Re-port threadstore** -- with fact-log-backed oracle
5. **Port threadturns** -- to GateLog submit/start/finish
6. **Port remaining sims** -- threadjournals, cells, threadgrowth, threadsessions, handover, flips

Each is a separate commit pushed to master.

## Deletions enabled

Once all sims pass on the gate log:

- Delete `crates/runtime/agent/src/one_log/` (the OneLog writer)
- Delete `crates/runtime/agent/src/thread_scope/` (or reduce to gate-log-only)
- Remove from cfo.sh: the append scenario (already disabled in 773efe5, re-enabled in 2798c74 -- delete the line)
- Pyramid deletes its GateWakes / GateHolds copy from #6980
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use nanocode_durability_core::{
    Settle, Sql, SqlAccess, SqlParam, SqlQuery, SqlRow, SqlSink, SqlStatement, StoreError,
    StoreFuture,
};
use nanocode_gatelog::{
    self as gatelog, Accepted, AtRisk, Block, Call, ChunkKey, Codec, Committed, Effect, Entry,
    GateStore, Hash, Head, InputClass, Kind, Outcome, Status, ThinkingRetention,
};
use nanocode_gates::{Batch, GateSession, GatesError, Policy, Recovery, Window};
use nanocode_sync::{Slot, block_on};

use super::{Invariant, Run, workload::Workload};
use crate::rng::Rng;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mutation {
    DuplicateCommitted,
    UncertainRetried,
    LiveErrorMasked,
    ClaimUnchecked,
    StaleClaimed,
    SoleLiveTip,
    TemplateMarkIgnored,
    RootWrittenEveryGate,
    AtRiskRoundsIgnored,
    AtRiskCancelDropsCost,
    DeltaCheckSkipped,
    DeltaKeyframeSkipped,
    DeltaCompactionChained,
    SpillUnprobed,
    TemplateDictUnshipped,
    RowsKept,
}

pub const ALL: [Mutation; 16] = [
    Mutation::DuplicateCommitted,
    Mutation::UncertainRetried,
    Mutation::LiveErrorMasked,
    Mutation::ClaimUnchecked,
    Mutation::StaleClaimed,
    Mutation::SoleLiveTip,
    Mutation::TemplateMarkIgnored,
    Mutation::RootWrittenEveryGate,
    Mutation::AtRiskRoundsIgnored,
    Mutation::AtRiskCancelDropsCost,
    Mutation::DeltaCheckSkipped,
    Mutation::DeltaKeyframeSkipped,
    Mutation::DeltaCompactionChained,
    Mutation::SpillUnprobed,
    Mutation::TemplateDictUnshipped,
    Mutation::RowsKept,
];

pub const COVERAGE: &[&str] = &[
    "sqlite_fenced",
    "sqlite_sole",
    "sqlite_text",
    "sqlite_binary",
    "sqlite_chunked",
    "sqlite_spilled",
    "sqlite_compacted",
    "sqlite_rows_retired",
    "sqlite_fault_before",
    "sqlite_fault_unadmitted",
    "sqlite_fault_within",
    "sqlite_fault_after",
    "sqlite_tip_lost",
    "sqlite_claim_lost",
    "sqlite_live_lost",
    "sqlite_resolved_committed",
    "sqlite_resolved_retry",
    "sqlite_head_read",
    "sqlite_duplicate_id",
    "sqlite_cas_lost",
    "sqlite_fenced_stopped",
    "sqlite_reconciled",
    "sqlite_reopened",
    "sqlite_template_sealed",
    "sqlite_gate_single_row",
    "sqlite_sole_ordered_meta",
    "sqlite_reply_resent",
    "sqlite_batch_reopened",
    "sqlite_at_risk_rounds",
    "sqlite_at_risk_busy",
];

impl Mutation {
    pub const fn name(self) -> &'static str {
        match self {
            Self::LiveErrorMasked | Self::ClaimUnchecked | Self::StaleClaimed => {
                self.gates_mutation().name()
            }
            Self::RootWrittenEveryGate => "sqlite_root_written_every_gate",
            _ => self.crate_mutation().name(),
        }
    }

    pub const fn target(self) -> Invariant {
        match self {
            Self::DuplicateCommitted
            | Self::LiveErrorMasked
            | Self::SoleLiveTip
            | Self::TemplateMarkIgnored
            | Self::AtRiskRoundsIgnored
            | Self::AtRiskCancelDropsCost
            | Self::DeltaCheckSkipped
            | Self::DeltaKeyframeSkipped
            | Self::DeltaCompactionChained
            | Self::SpillUnprobed
            | Self::TemplateDictUnshipped => Invariant::D1,
            Self::ClaimUnchecked | Self::StaleClaimed => Invariant::D4,
            Self::UncertainRetried => Invariant::D3,
            Self::RootWrittenEveryGate | Self::RowsKept => Invariant::D6,
        }
    }

    const fn crate_mutation(self) -> gatelog::sim::Mutation {
        match self {
            Self::DuplicateCommitted => gatelog::sim::Mutation::SqliteDuplicateCommitted,
            Self::UncertainRetried => gatelog::sim::Mutation::SqliteUncertainRetried,
            Self::SoleLiveTip => gatelog::sim::Mutation::SoleLiveTip,
            Self::TemplateMarkIgnored => gatelog::sim::Mutation::TemplateMarkIgnored,
            Self::AtRiskRoundsIgnored => gatelog::sim::Mutation::AtRiskRoundsIgnored,
            Self::AtRiskCancelDropsCost => gatelog::sim::Mutation::AtRiskCancelDropsCost,
            Self::DeltaCheckSkipped => gatelog::sim::Mutation::DeltaCheckSkipped,
            Self::DeltaKeyframeSkipped => gatelog::sim::Mutation::DeltaKeyframeSkipped,
            Self::DeltaCompactionChained => gatelog::sim::Mutation::DeltaCompactionChained,
            Self::SpillUnprobed => gatelog::sim::Mutation::SpillUnprobed,
            Self::TemplateDictUnshipped => gatelog::sim::Mutation::TemplateDictUnshipped,
            Self::RowsKept => gatelog::sim::Mutation::CompactionRowsKept,
            Self::LiveErrorMasked
            | Self::ClaimUnchecked
            | Self::StaleClaimed
            | Self::RootWrittenEveryGate => gatelog::sim::Mutation::None,
        }
    }

    const fn gates_mutation(self) -> nanocode_gates::sim::Mutation {
        match self {
            Self::LiveErrorMasked => nanocode_gates::sim::Mutation::LiveErrorMasked,
            Self::ClaimUnchecked => nanocode_gates::sim::Mutation::ClaimUnchecked,
            Self::StaleClaimed => nanocode_gates::sim::Mutation::StaleClaimed,
            _ => nanocode_gates::sim::Mutation::None,
        }
    }
}

const SESSION: &str = "write_set_sqlite";
const SPAN: i64 = 1 << u32::BITS;
const CHECK_TAIL: i64 = -(gatelog::CHECK_BYTES as i64);
const SEEN_TURNS: u64 = 4;
const TURNS_MIN: u64 = 8;
const TURNS_MAX: u64 = 20;
const DELTA_TURNS_MIN: u64 = 40;
const DELTA_TURNS_MAX: u64 = 90;
const WRITERS: usize = 2;
const LAYOUT_ODDS: u64 = 2;
const BINARY_ODDS: u64 = 2;
const SPILL_ODDS: u64 = 2;
const STAY_ODDS: u64 = 2;
const FAULT_ODDS: u64 = 3;
const TIP_ODDS: u64 = 4;
const OPEN_ODDS: u64 = 3;
const TOOL_ODDS: u64 = 2;
const COMPACT_ODDS: u64 = 5;
const CRASH_ODDS: u64 = 6;
const ROW_LIMIT: u64 = 2 * gatelog::CHUNK_MAX as u64;
const RESULT_MAX: u64 = 2 * ROW_LIMIT;
const FAULTS_PER_GATE: u64 = 2;
const SENDS_MAX: u64 = FAULTS_PER_GATE + 1;
const GATES_PER_TURN: u64 = 2;
const ATTEMPTS_MAX: u64 = GATES_PER_TURN * SENDS_MAX;
const OPENS_MAX: u64 = 2;
const TEMPLATE_BODY: &[u8] = br#"{"model":"write_set","max_tokens":4096,"system":[{"type":"text","text":"write_set sqlite template: answer each gated prompt, call the gated tool when asked, and answer each gated prompt again once the gated tool replies"}],"tools":[{"name":"exec","description":"run the gated tool for the write set","input_schema":{"type":"object","properties":{"command":{"type":"string","description":"the gated command"}},"required":["command"]}},{"name":"look","description":"look at the gated tool's output for the write set","input_schema":{"type":"object","properties":{"path":{"type":"string","description":"the gated path"}},"required":["path"]}}]}"#;
const UNIQUE_GATE: &str = "UNIQUE constraint failed: mws_gate.id";
const UNIQUE_SPILL: &str = "UNIQUE constraint failed: mws_spill.gate, mws_spill.piece";
const TOO_BIG: &str = "string or blob too big";
const DROPPED: &str = "the sim SQLite connection dropped before the batch was sent";
const RESTARTED: &str = "the sim SQLite host restarted inside the transaction";
const REPLY_LOST: &str = "the sim SQLite reply was lost after the commit";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    Fenced,
    Sole,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    Before,
    Unadmitted,
    Within,
    After,
}

impl Fault {
    const ALL: [Self; 4] = [Self::Before, Self::Unadmitted, Self::Within, Self::After];

    const fn point(self) -> &'static str {
        match self {
            Self::Before => "sqlite_fault_before",
            Self::Unadmitted => "sqlite_fault_unadmitted",
            Self::Within => "sqlite_fault_within",
            Self::After => "sqlite_fault_after",
        }
    }
}

#[derive(Clone)]
struct Root {
    slot: i64,
    root: i64,
    id: String,
}

#[derive(Clone)]
struct GateRow {
    body: Arc<[u8]>,
    chunks: Option<Arc<[u8]>>,
    root: Option<i64>,
}

#[derive(Clone, Default)]
struct Tables {
    formats: BTreeMap<String, String>,
    roots: BTreeMap<i64, Root>,
    gates: BTreeMap<i64, GateRow>,
    spill: BTreeMap<(i64, i64), Arc<[u8]>>,
    spill_table: bool,
    root_column: bool,
    templates: BTreeMap<Vec<u8>, Arc<[u8]>>,
}

#[derive(Clone, Debug)]
struct Sent {
    body: Vec<u8>,
    packed: Vec<u8>,
}

#[derive(Default)]
struct Trace {
    gate: Option<Fault>,
    tip_lost: bool,
    claim_lost: bool,
    live_lost: bool,
    unresolved: Option<u64>,
    writes: u64,
    sent: BTreeMap<u64, Sent>,
    last: Option<u64>,
    faulted: BTreeMap<u64, Fault>,
    blind: Vec<u64>,
}

enum Cell {
    Int(i64),
    Text(String),
    Blob(Arc<[u8]>),
    Null,
}

impl Cell {
    fn text(&self) -> Option<String> {
        match self {
            Self::Int(value) => Some(value.to_string()),
            Self::Text(text) => Some(text.clone()),
            Self::Blob(bytes) => Some(bytes.iter().map(|byte| format!("{byte:02X}")).collect()),
            Self::Null => None,
        }
    }

    fn binary(&self) -> Option<Vec<u8>> {
        match self {
            Self::Int(value) => Some(value.to_string().into_bytes()),
            Self::Text(text) => Some(text.clone().into_bytes()),
            Self::Blob(bytes) => Some(bytes.to_vec()),
            Self::Null => None,
        }
    }
}

#[derive(Clone, Copy)]
enum Params<'p> {
    Text(&'p [&'p str]),
    Typed(&'p [SqlParam<'p>]),
}

fn unhex(text: &str) -> Vec<u8> {
    text.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            u8::from_str_radix(std::str::from_utf8(pair).expect("hex is ASCII"), 16)
                .expect("SqlGates sends hex")
        })
        .collect()
}

impl Params<'_> {
    fn int(self, at: usize) -> i64 {
        match self {
            Self::Text(params) => params[at].parse().expect("SqlGates sends integers"),
            Self::Typed(params) => match params[at] {
                SqlParam::Int(value) => value,
                other => panic!("SqlGates sent {other:?} for an integer"),
            },
        }
    }

    fn text(self, at: usize) -> String {
        match self {
            Self::Text(params) => params[at].to_owned(),
            Self::Typed(params) => match params[at] {
                SqlParam::Text(text) => text.to_owned(),
                other => panic!("SqlGates sent {other:?} for text"),
            },
        }
    }

    fn blob(self, at: usize) -> Vec<u8> {
        match self {
            Self::Text(params) => unhex(params[at]),
            Self::Typed(params) => match params[at] {
                SqlParam::Bytes(bytes) => bytes.to_vec(),
                other => panic!("SqlGates sent {other:?} for a blob"),
            },
        }
    }

    fn size(self) -> u64 {
        match self {
            Self::Text(params) => params.iter().map(|param| param.len() as u64).sum(),
            Self::Typed(params) => params
                .iter()
                .map(|param| match param {
                    SqlParam::Int(value) => value.to_string().len() as u64,
                    SqlParam::Text(text) => text.len() as u64,
                    SqlParam::Bytes(bytes) => bytes.len() as u64,
                    SqlParam::BytesArray(values) => {
                        values.iter().map(|value| value.len() as u64).sum()
                    }
                })
                .sum(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Statement {
    Create,
    CreateSpill,
    SpillPresent,
    RootPresent,
    AddRoot,
    ReadFormat,
    FormatAbsent,
    WriteFormat,
    Enrol,
    EnrolReturning,
    Gate,
    SoleGate,
    Spill,
    SoleSpill,
    Head,
    Chunked,
    Spilled,
    Live,
    LiveIfNoSnap,
    LiveAfter,
    LiveRange,
    GatesAfter,
    LiveTip,
    Template,
    PutTemplate,
    RetireGates,
    RetireSpill,
    RetireGatesBelow,
    RetireSpillBelow,
    RetireSpilled,
    RetireSpilledBelow,
}

impl Statement {
    fn of(sql: &str) -> Self {
        let kind = if sql.starts_with("DELETE FROM mws_gate WHERE id IN (SELECT s.gate FROM mws_spill") {
            Self::RetireSpilledBelow
        } else if sql.starts_with("DELETE FROM mws_gate WHERE id IN") {
            Self::RetireSpilled
        } else if sql.starts_with("DELETE FROM mws_gate WHERE id >= CAST(?1") {
            Self::RetireGatesBelow
        } else if sql.starts_with("DELETE FROM mws_spill WHERE gate >= CAST(?1") {
            Self::RetireSpillBelow
        } else if sql.starts_with("DELETE FROM mws_gate") {
            Self::RetireGates
        } else if sql.starts_with("DELETE FROM mws_spill") {
            Self::RetireSpill
        } else if sql.starts_with("CREATE TABLE") && sql.contains("mws_spill") {
            Self::CreateSpill
        } else if sql.starts_with("CREATE TABLE") {
            Self::Create
        } else if sql.contains("FROM sqlite_master") && sql.contains("'mws_gate'") {
            Self::RootPresent
        } else if sql.starts_with("ALTER TABLE mws_gate ADD COLUMN root") {
            Self::AddRoot
        } else if sql.contains("FROM sqlite_master") {
            Self::SpillPresent
        } else if sql.starts_with("SELECT CAST(version AS TEXT) FROM nanocode_formats") {
            Self::ReadFormat
        } else if sql.starts_with("SELECT json(CASE WHEN EXISTS (SELECT 1 FROM nanocode_formats") {
            Self::FormatAbsent
        } else if sql.starts_with("INSERT INTO nanocode_formats") {
            Self::WriteFormat
        } else if sql.starts_with("INSERT INTO mws_root") && sql.contains("RETURNING") {
            Self::EnrolReturning
        } else if sql.starts_with("INSERT INTO mws_root") {
            Self::Enrol
        } else if sql.starts_with("INSERT INTO mws_gate (id, body, chunks, root) SELECT") {
            Self::Gate
        } else if sql.starts_with("INSERT INTO mws_gate (id, body, chunks, root) VALUES") {
            Self::SoleGate
        } else if sql.starts_with("INSERT INTO mws_spill (gate, piece, body) SELECT") {
            Self::Spill
        } else if sql.starts_with("INSERT INTO mws_spill (gate, piece, body) VALUES") {
            Self::SoleSpill
        } else if sql.starts_with("SELECT CAST(coalesce(g.root, m.root)") {
            Self::Head
        } else if sql.contains("json_each") && sql.contains("mws_spill") {
            Self::Spilled
        } else if sql.contains("json_each") && sql.contains("g.chunks") {
            Self::Chunked
        } else if sql.starts_with("SELECT CAST(g.id - m.slot") && sql.ends_with("DESC LIMIT 1") {
            Self::LiveTip
        } else if sql.starts_with("SELECT CAST(g.id - m.slot")
            && sql.contains("m.root), CAST(?3")
        {
            if sql.contains("?4") {
                Self::LiveRange
            } else {
                Self::LiveAfter
            }
        } else if sql.starts_with("SELECT CAST(g.id - m.slot") && sql.contains("?4") {
            Self::GatesAfter
        } else if sql.starts_with("SELECT CAST(g.id - m.slot") && sql.contains("NOT EXISTS (SELECT 1 FROM mws_template") {
            Self::LiveIfNoSnap
        } else if sql.starts_with("SELECT CAST(g.id - m.slot") {
            Self::Live
        } else if sql.contains("FROM mws_template WHERE digest") {
            Self::Template
        } else if sql.starts_with("INSERT INTO mws_template") {
            Self::PutTemplate
        } else {
            panic!("the sim SQLite has no statement {sql}");
        };
        kind
    }

    const fn blobs(self) -> bool {
        matches!(
            self,
            Self::Gate
                | Self::SoleGate
                | Self::Spill
                | Self::SoleSpill
                | Self::Head
                | Self::Chunked
                | Self::Spilled
                | Self::Live
                | Self::LiveAfter
                | Self::LiveRange
                | Self::GatesAfter
                | Self::LiveTip
                | Self::Template
                | Self::PutTemplate
        )
    }

    const fn writes(self) -> bool {
        self.writes_rows()
            || matches!(
                self,
                Self::WriteFormat | Self::Enrol
            )
    }

    const fn writes_rows(self) -> bool {
        matches!(
            self,
            Self::Gate
                | Self::SoleGate
                | Self::Spill
                | Self::SoleSpill
                | Self::PutTemplate
                | Self::RetireGates
                | Self::RetireSpill
                | Self::RetireGatesBelow
                | Self::RetireSpillBelow
                | Self::RetireSpilled
                | Self::RetireSpilledBelow
        )
    }
}

fn list(text: &str) -> Vec<i64> {
    text.strip_prefix('[')
        .and_then(|text| text.strip_suffix(']'))
        .expect("SqlGates sends a JSON list")
        .split(',')
        .filter(|value| !value.is_empty())
        .map(|value| value.parse().expect("a JSON integer"))
        .collect()
}

impl Tables {
    fn root_of(&self, root: &Root) -> i64 {
        let base = root.slot * SPAN;
        self.gates
            .range(base..base + SPAN)
            .next_back()
            .and_then(|(_, gate)| gate.root)
            .unwrap_or(root.root)
    }

    fn last(&self, slot: i64) -> i64 {
        self.gates
            .range(slot * SPAN..(slot + 1) * SPAN)
            .next_back()
            .map_or(slot * SPAN, |(id, _)| *id)
    }

    fn next(&self, key: i64, at: i64) -> Option<i64> {
        let root = self.roots.get(&key)?;
        (self.last(root.slot) == root.slot * SPAN + at - 1).then_some(root.slot)
    }

    fn insert_gate(
        &mut self,
        id: i64,
        body: Vec<u8>,
        inline: Vec<u8>,
        root: i64,
    ) -> Result<(), StoreError> {
        if self.gates.contains_key(&id) {
            return Err(StoreError::Backend(UNIQUE_GATE.to_owned()));
        }
        let chunks = (!inline.is_empty()).then(|| Arc::from(inline));
        self.gates.insert(
            id,
            GateRow {
                body: Arc::from(body),
                chunks,
                root: Some(root),
            },
        );
        Ok(())
    }

    fn inline_bytes(gate: &GateRow) -> i64 {
        let bytes = gate.body.len() + gate.chunks.as_ref().map_or(0, |chunks| chunks.len());
        i64::try_from(bytes).unwrap_or(i64::MAX)
    }

    fn pieces(&self, id: i64) -> i64 {
        let pieces = self.spill.range((id, i64::MIN)..=(id, i64::MAX)).count();
        i64::try_from(pieces).unwrap_or(i64::MAX)
    }

    fn stored_bytes(&self, id: i64) -> i64 {
        let Some(gate) = self.gates.get(&id) else {
            return 0;
        };
        let pieces: usize = self
            .spill
            .range((id, i64::MIN)..=(id, i64::MAX))
            .map(|(_, body)| body.len())
            .sum();
        Self::inline_bytes(gate).saturating_add(i64::try_from(pieces).unwrap_or(i64::MAX))
    }

    fn insert_piece(&mut self, gate: i64, piece: i64, body: Vec<u8>) -> Result<(), StoreError> {
        if self.spill.contains_key(&(gate, piece)) {
            return Err(StoreError::Backend(UNIQUE_SPILL.to_owned()));
        }
        self.spill.insert((gate, piece), Arc::from(body));
        Ok(())
    }

    fn exec(
        &mut self,
        kind: Statement,
        params: Params<'_>,
        points: &mut BTreeSet<&'static str>,
    ) -> Result<Vec<Vec<Cell>>, StoreError> {
        let span = |at: usize| {
            assert_eq!(
                params.int(at),
                SPAN,
                "SqlGates spans a session's ids by its sequence"
            );
        };
        match kind {
            Statement::Create => Ok(Vec::new()),
            Statement::CreateSpill => {
                self.spill_table = true;
                Ok(Vec::new())
            }
            Statement::SpillPresent => Ok(vec![vec![Cell::Text(
                u8::from(self.spill_table).to_string(),
            )]]),
            Statement::RootPresent => Ok(vec![vec![Cell::Text(
                u8::from(self.root_column).to_string(),
            )]]),
            Statement::AddRoot if self.root_column => Err(StoreError::Backend(
                "duplicate column name: root".to_owned(),
            )),
            Statement::AddRoot => {
                self.root_column = true;
                Ok(Vec::new())
            }
            Statement::Spill
            | Statement::SoleSpill
            | Statement::Spilled
            | Statement::RetireSpill
            | Statement::RetireSpillBelow
            | Statement::RetireSpilled
            | Statement::RetireSpilledBelow
                if !self.spill_table =>
            {
                Err(StoreError::Backend("no such table: mws_spill".to_owned()))
            }
            Statement::ReadFormat => Ok(self
                .formats
                .get(&params.text(0))
                .map(|version| vec![vec![Cell::Text(version.clone())]])
                .unwrap_or_default()),
            Statement::FormatAbsent if self.formats.contains_key(&params.text(0)) => {
                Err(StoreError::Backend("malformed JSON".to_owned()))
            }
            Statement::FormatAbsent => Ok(vec![vec![Cell::Text("null".to_owned())]]),
            Statement::WriteFormat => {
                self.formats.insert(params.text(0), params.text(1));
                Ok(Vec::new())
            }
            Statement::Enrol | Statement::EnrolReturning => {
                let key = params.int(0);
                let mut inserted = None;
                if !self.roots.contains_key(&key) {
                    let slot = self.roots.values().map(|root| root.slot).max().unwrap_or(0) + 1;
                    self.roots.insert(
                        key,
                        Root {
                            slot,
                            root: 0,
                            id: params.text(1),
                        },
                    );
                    inserted = Some(slot);
                }
                if kind == Statement::EnrolReturning
                    && let Some(slot) = inserted
                {
                    Ok(vec![vec![Cell::Int(slot)]])
                } else {
                    Ok(Vec::new())
                }
            }
            Statement::RetireGates
            | Statement::RetireSpill
            | Statement::RetireSpilled
            | Statement::RetireGatesBelow
            | Statement::RetireSpillBelow
            | Statement::RetireSpilledBelow => {
                let below = matches!(
                    kind,
                    Statement::RetireGatesBelow
                        | Statement::RetireSpillBelow
                        | Statement::RetireSpilledBelow
                );
                let (from, to) = if below {
                    (params.int(0), params.int(1))
                } else {
                    span(1);
                    let Some(root) = self.roots.get(&params.int(0)) else {
                        return Ok(Vec::new());
                    };
                    (
                        root.slot * SPAN + params.int(2),
                        root.slot * SPAN + self.root_of(root),
                    )
                };
                let to = to.max(from);
                if matches!(kind, Statement::RetireSpill | Statement::RetireSpillBelow) {
                    let gates = &self.gates;
                    self.spill.retain(|(gate, _), _| {
                        *gate < from || *gate >= to || gates.contains_key(gate)
                    });
                    return Ok(Vec::new());
                }
                let bytes = params.int(if below { 2 } else { 3 });
                let spilled = matches!(kind, Statement::RetireSpilled | Statement::RetireSpilledBelow);
                let retired: Vec<i64> = self
                    .gates
                    .range(from..to)
                    .map(|(id, _)| *id)
                    .filter(|id| {
                        let pieces = self.pieces(*id);
                        (pieces > 0) == spilled
                            && self.stored_bytes(*id) >= bytes.saturating_mul(pieces + 1)
                    })
                    .collect();
                if !retired.is_empty() {
                    points.insert("sqlite_rows_retired");
                }
                for id in retired {
                    self.gates.remove(&id);
                }
                Ok(Vec::new())
            }
            Statement::Gate => {
                span(1);
                let (key, at) = (params.int(0), params.int(2));
                let Some(slot) = self.next(key, at) else {
                    points.insert("sqlite_cas_lost");
                    return Ok(Vec::new());
                };
                let id = slot * SPAN + at;
                self.insert_gate(id, params.blob(3), params.blob(4), params.int(5))?;
                Ok(vec![vec![Cell::Text(id.to_string())]])
            }
            Statement::SoleGate => {
                let id = params.int(0);
                let end = (id / SPAN + 1) * SPAN;
                if self.gates.range(id + 1..end).next().is_some() {
                    points.insert("sqlite_duplicate_id");
                    return Err(StoreError::Backend(
                        "NOT NULL constraint failed: mws_gate.body".to_owned(),
                    ));
                }
                let answer = self.insert_gate(id, params.blob(1), params.blob(2), params.int(3));
                if answer.is_err() {
                    points.insert("sqlite_duplicate_id");
                }
                answer.map(|()| Vec::new())
            }
            Statement::Spill => {
                span(1);
                let (key, at) = (params.int(0), params.int(2));
                if let Some(slot) = self.next(key, at) {
                    self.insert_piece(slot * SPAN + at, params.int(3), params.blob(4))?;
                }
                Ok(Vec::new())
            }
            Statement::SoleSpill => {
                let answer = self.insert_piece(params.int(0), params.int(1), params.blob(2));
                if answer.is_err() {
                    points.insert("sqlite_duplicate_id");
                }
                answer.map(|()| Vec::new())
            }
            Statement::Head => {
                span(1);
                assert_eq!(
                    params.int(2),
                    CHECK_TAIL,
                    "SqlGates reads a gate's check as its tail"
                );
                let Some(root) = self.roots.get(&params.int(0)) else {
                    return Ok(Vec::new());
                };
                let last = self.last(root.slot);
                let check = self.gates.get(&last).map_or(Cell::Null, |gate| {
                    let tail = gate.body.len() - gatelog::CHECK_BYTES;
                    Cell::Blob(Arc::from(&gate.body[tail..]))
                });
                Ok(vec![vec![
                    Cell::Int(self.root_of(root)),
                    Cell::Int(last - root.slot * SPAN),
                    check,
                    Cell::Text(root.id.clone()),
                    Cell::Int(root.slot),
                ]])
            }
            Statement::Live
            | Statement::LiveIfNoSnap
            | Statement::LiveAfter
            | Statement::LiveRange
            | Statement::GatesAfter
            | Statement::LiveTip => {
                span(1);
                if kind == Statement::LiveIfNoSnap
                    && self.templates.contains_key(params.blob(2).as_slice())
                {
                    return Ok(Vec::new());
                }
                let Some(root) = self.roots.get(&params.int(0)) else {
                    return Ok(Vec::new());
                };
                let base = root.slot * SPAN;
                let floor = self.root_of(root).max(1);
                let (from, until) = match kind {
                    Statement::LiveAfter => (floor.max(params.int(2) + 1), SPAN - 1),
                    Statement::LiveRange | Statement::GatesAfter => {
                        (floor.max(params.int(2) + 1), params.int(3))
                    }
                    _ => (floor, SPAN - 1),
                };
                let until = until.min(SPAN - 1).max(from - 1);
                let rows = self
                    .gates
                    .range(base + from..base + until + 1)
                    .map(|(id, gate)| vec![Cell::Int(id - base), Cell::Blob(gate.body.clone())]);
                Ok(if kind == Statement::LiveTip {
                    rows.last().into_iter().collect()
                } else {
                    rows.collect()
                })
            }
            Statement::Chunked => {
                span(1);
                let Some(root) = self.roots.get(&params.int(0)) else {
                    return Ok(Vec::new());
                };
                let base = root.slot * SPAN;
                let mut rows: Vec<(i64, Arc<[u8]>)> = list(&params.text(2))
                    .into_iter()
                    .filter_map(|seq| {
                        let chunks = self.gates.get(&(base + seq))?.chunks.clone()?;
                        Some((seq, chunks))
                    })
                    .collect();
                rows.sort_by_key(|(seq, _)| *seq);
                Ok(rows
                    .into_iter()
                    .map(|(seq, chunks)| vec![Cell::Int(seq), Cell::Blob(chunks)])
                    .collect())
            }
            Statement::Spilled => {
                span(1);
                let Some(root) = self.roots.get(&params.int(0)) else {
                    return Ok(Vec::new());
                };
                let base = root.slot * SPAN;
                let mut rows: Vec<(i64, i64, Arc<[u8]>)> = Vec::new();
                for seq in list(&params.text(2)) {
                    rows.extend(
                        self.spill
                            .range((base + seq, i64::MIN)..=(base + seq, i64::MAX))
                            .map(|((_, piece), body)| (seq, *piece, body.clone())),
                    );
                }
                rows.sort_by_key(|(seq, piece, _)| (*seq, *piece));
                Ok(rows
                    .into_iter()
                    .map(|(seq, _, body)| vec![Cell::Int(seq), Cell::Blob(body)])
                    .collect())
            }
            Statement::Template => Ok(self
                .templates
                .get(&params.blob(0))
                .map(|body| vec![vec![Cell::Blob(body.clone())]])
                .unwrap_or_default()),
            Statement::PutTemplate => {
                self.templates
                    .entry(params.blob(0))
                    .or_insert_with(|| Arc::from(params.blob(1)));
                Ok(Vec::new())
            }
        }
    }
}

struct State {
    tables: Tables,
    traces: Vec<Trace>,
    rng: Rng,
    sole: bool,
    binary: bool,
    limit: Option<u64>,
    key: u64,
    root_written_every_gate: bool,
    points: BTreeSet<&'static str>,
    oversized: Vec<String>,
    write_amp: Vec<String>,
    written: u64,
}

impl State {
    fn gate_of(&self, statements: &[(&'static str, Params<'_>)]) -> (u64, Kind, Sent) {
        let mut body = None;
        let mut inline = Vec::new();
        let mut pieces = Vec::new();
        let mut sole = None;
        for (sql, params) in statements {
            match Statement::of(sql) {
                Statement::Gate => {
                    body = Some(params.blob(3));
                    inline = params.blob(4);
                }
                Statement::SoleGate => {
                    sole = Some(params.int(0));
                    body = Some(params.blob(1));
                    inline = params.blob(2);
                }
                Statement::Spill => pieces.push((params.int(3), params.blob(4))),
                Statement::SoleSpill => pieces.push((params.int(1), params.blob(2))),
                _ => {}
            }
        }
        let mut body = body.expect("a gate batch inserts its gate");
        if let Some(id) = sole
            && gatelog::decode(self.key, &body).is_err()
        {
            let base = id - id.rem_euclid(SPAN);
            let seq = |at: i64| u64::try_from(at - base).expect("a positive seq");
            let held: Vec<(u64, &[u8])> = self
                .tables
                .gates
                .range(base..id)
                .map(|(at, gate)| (seq(*at), &*gate.body))
                .chain(std::iter::once((seq(id), body.as_slice())))
                .collect();
            if let Some(Ok(rebuilt)) = gatelog::rebuild_gate_rows(self.key, &held).pop() {
                body = rebuilt;
            }
        }
        pieces.sort_by_key(|(piece, _)| *piece);
        let packed = if inline.is_empty() {
            pieces.into_iter().flat_map(|(_, piece)| piece).collect()
        } else {
            inline
        };
        let header = gatelog::decode(self.key, &body)
            .expect("SqlGates sends gates the wire decodes")
            .header;
        (header.seq, header.kind, Sent { body, packed })
    }

    fn batch(
        &mut self,
        conn: usize,
        operation: &str,
        settle: Option<Settle>,
        statements: &[(&'static str, Params<'_>)],
    ) -> Result<Vec<Vec<Vec<Cell>>>, StoreError> {
        let gate = matches!(operation, "mws_gate" | "mws_claim_gate").then(|| self.gate_of(statements));
        if operation == "mws_gate"
            && let Some((seq, kind, _)) = &gate
            && *kind != Kind::Compaction
        {
            let mut root_writes = statements
                .iter()
                .filter(|(sql, _)| sql.starts_with("UPDATE mws_root"))
                .count();
            if self.root_written_every_gate {
                root_writes += 1;
            }
            let spills = statements
                .iter()
                .filter(|(sql, _)| {
                    matches!(Statement::of(sql), Statement::Spill | Statement::SoleSpill)
                })
                .count();
            let templates = statements
                .iter()
                .filter(|(sql, _)| matches!(Statement::of(sql), Statement::PutTemplate))
                .count();
            let writes = statements
                .iter()
                .filter(|(sql, _)| Statement::of(sql).writes())
                .count()
                + usize::from(self.root_written_every_gate);
            if root_writes > 0 {
                self.write_amp.push(format!(
                    "non-compaction gate {seq} wrote mws_root {root_writes} times"
                ));
            } else if spills == 0 && writes != 1 + templates {
                self.write_amp.push(format!(
                    "unspilled non-compaction gate {seq} ran {writes} write statements instead of {}",
                    1 + templates
                ));
            } else {
                self.points.insert("sqlite_gate_single_row");
            }
        }
        if let Some(settle) = settle {
            let expected = if self.sole {
                Settle::Ordered
            } else {
                Settle::Durable
            };
            match operation {
                "mws_gate" | "mws_claim_gate" if settle != Settle::Durable => {
                    self.write_amp
                        .push("mws_gate did not request Settle::Durable".to_owned());
                }
                "mws_claim_gate" if self.sole => {
                    self.points.insert("sqlite_sole_ordered_meta");
                }
                "mws_claim" | "mws_put_template" | "mws_put_snapshot" => {
                    if settle != expected {
                        self.write_amp.push(format!(
                            "{operation} requested {settle:?} instead of {expected:?}"
                        ));
                    } else if self.sole {
                        self.points.insert("sqlite_sole_ordered_meta");
                    }
                }
                _ => {}
            }
        }
        let trace = &mut self.traces[conn];
        if matches!(operation, "mws_tip" | "mws_claim" | "mws_live" | "mws_open_live")
            && trace.unresolved.take().is_some()
        {
            self.points.insert("sqlite_head_read");
        }
        let fault = match operation {
            "mws_claim_gate" if std::mem::take(&mut trace.claim_lost) => {
                self.points.insert("sqlite_claim_lost");
                Some(Fault::Before)
            }
            "mws_gate" | "mws_claim_gate" => trace.gate.take(),
            "mws_tip" if std::mem::take(&mut trace.tip_lost) => {
                self.points.insert("sqlite_tip_lost");
                Some(Fault::Before)
            }
            "mws_claim" if std::mem::take(&mut trace.claim_lost) => {
                self.points.insert("sqlite_claim_lost");
                Some(Fault::After)
            }
            "mws_live" | "mws_open_live" if std::mem::take(&mut trace.live_lost) => {
                self.points.insert("sqlite_live_lost");
                Some(Fault::Before)
            }
            _ => None,
        };
        let seq = gate.as_ref().map(|(seq, _, _)| *seq);
        if let Some((seq, _, sent)) = gate {
            trace.writes += 1;
            if trace.unresolved == Some(seq) {
                trace.blind.push(seq);
            }
            trace.unresolved = None;
            trace.sent.insert(seq, sent);
            trace.last = Some(seq);
            if let Some(fault) = fault {
                trace.faulted.insert(seq, fault);
                self.points.insert(fault.point());
            }
        }
        let uncertain = |state: &mut Self, error: StoreError| {
            state.traces[conn].unresolved = seq;
            Err(error)
        };
        match fault {
            Some(Fault::Before) => return uncertain(self, StoreError::Backend(DROPPED.to_owned())),
            Some(Fault::Unadmitted) => {
                return Err(StoreError::Unadmitted {
                    capacity: 1,
                    admit_ms: 0,
                });
            }
            _ => {}
        }
        let within = (fault == Some(Fault::Within)).then(|| self.rng.pick(statements.len()));
        let mut staged = self.tables.clone();
        let mut results = Vec::with_capacity(statements.len());
        for (at, (sql, params)) in statements.iter().enumerate() {
            if within == Some(at) {
                return uncertain(self, StoreError::Backend(RESTARTED.to_owned()));
            }
            let kind = Statement::of(sql);
            if kind.blobs() {
                assert_eq!(
                    sql.contains("hex("),
                    !self.binary,
                    "SqlGates sends hex statements only to a text host"
                );
            }
            if kind.writes_rows()
                && let Some(limit) = self.limit
                && params.size() > limit
            {
                self.oversized.push(format!(
                    "{operation} sent a {kind:?} row of {} bytes over the host's {limit}",
                    params.size()
                ));
                return uncertain(self, StoreError::Backend(TOO_BIG.to_owned()));
            }
            match staged.exec(kind, *params, &mut self.points) {
                Ok(rows) => results.push(rows),
                Err(error) => return uncertain(self, error),
            }
        }
        self.tables = staged;
        self.written += statements
            .iter()
            .filter(|(sql, _)| Statement::of(sql).writes())
            .count() as u64;
        if fault == Some(Fault::After) {
            return uncertain(self, StoreError::Backend(REPLY_LOST.to_owned()));
        }
        Ok(results)
    }
}

struct SimDb {
    state: Slot<State>,
}

impl SimDb {
    fn with<T>(&self, call: impl FnOnce(&mut State) -> T) -> T {
        let mut state = self
            .state
            .take()
            .expect("the sim SQLite state is home between batches");
        let answer = call(&mut state);
        self.state.put(state);
        answer
    }
}

struct Conn {
    db: Arc<SimDb>,
    id: usize,
}

struct BinaryConn(Conn);

impl Sql for Conn {
    fn transaction<'a>(
        &'a self,
        operation: &'static str,
        statements: &'a [SqlStatement<'a>],
    ) -> StoreFuture<'a, Result<Vec<Vec<SqlRow>>, StoreError>> {
        Box::pin(async move {
            let statements: Vec<(&'static str, Params<'_>)> = statements
                .iter()
                .map(|statement| (statement.sql, Params::Text(&statement.params)))
                .collect();
            let results = self
                .db
                .with(|state| state.batch(self.id, operation, None, &statements))?;
            Ok(results
                .iter()
                .map(|rows| {
                    rows.iter()
                        .map(|row| row.iter().map(Cell::text).collect())
                        .collect()
                })
                .collect())
        })
    }

    fn call_bound(&self) -> Option<Duration> {
        None
    }

    fn row_bytes_max(&self) -> Option<u64> {
        self.db.with(|state| state.limit)
    }
}

impl Sql for BinaryConn {
    fn transaction<'a>(
        &'a self,
        operation: &'static str,
        statements: &'a [SqlStatement<'a>],
    ) -> StoreFuture<'a, Result<Vec<Vec<SqlRow>>, StoreError>> {
        self.0.transaction(operation, statements)
    }

    fn call_bound(&self) -> Option<Duration> {
        None
    }

    fn row_bytes_max(&self) -> Option<u64> {
        self.0.row_bytes_max()
    }

    fn binary_rows(&self) -> bool {
        true
    }

    fn stream<'a>(
        &'a self,
        _access: SqlAccess,
        settle: Settle,
        operation: &'static str,
        statements: &'a [SqlQuery<'a>],
        sink: &'a mut dyn SqlSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let typed: Vec<(&'static str, Params<'_>)> = statements
                .iter()
                .map(|statement| (statement.sql, Params::Typed(&statement.params)))
                .collect();
            let results = self
                .0
                .db
                .with(|state| state.batch(self.0.id, operation, Some(settle), &typed))?;
            for (statement, rows) in results.iter().enumerate() {
                for row in rows {
                    let cells: Vec<Option<Vec<u8>>> = row.iter().map(Cell::binary).collect();
                    let columns: Vec<Option<&[u8]>> = cells.iter().map(Option::as_deref).collect();
                    sink.row(statement, &columns)?;
                }
            }
            Ok(())
        })
    }
}

struct Collect(Vec<(u64, Vec<u8>)>, Option<Head>);

impl gatelog::LiveSink for Collect {
    fn head(&mut self, head: Head) -> Result<(), StoreError> {
        self.1 = Some(head);
        Ok(())
    }

    fn gate(&mut self, seq: u64, record: &[u8]) -> Result<(), StoreError> {
        self.0.push((seq, record.to_vec()));
        Ok(())
    }
}

struct Bodies(Vec<(ChunkKey, Vec<u8>)>);

impl gatelog::ChunkSink for Bodies {
    fn chunk(&mut self, key: ChunkKey, body: &[u8]) -> Result<(), StoreError> {
        self.0.push((key, body.to_vec()));
        Ok(())
    }
}

struct Plan {
    id: gatelog::ClientId,
    prompt: Vec<u8>,
    tool: bool,
    result: Vec<u8>,
}

fn bytes(rng: &mut Rng, len: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(usize::try_from(len).expect("a length fits in usize"));
    while (out.len() as u64) < len {
        out.extend_from_slice(&rng.draw().to_le_bytes());
    }
    out.truncate(usize::try_from(len).expect("a length fits in usize"));
    out
}

impl Plan {
    fn new(rng: &mut Rng, turn: u64) -> Self {
        let mut id = [0; gatelog::ID_BYTES];
        id.copy_from_slice(&bytes(rng, gatelog::ID_BYTES as u64));
        let tool = rng.below(TOOL_ODDS) == 0;
        let inline = gatelog::INLINE_MAX as u64;
        let whole = gatelog::WHOLE_MAX as u64;
        let len = match rng.below(3) {
            0 => rng.below(inline),
            1 => rng.range(inline, whole),
            _ => rng.range(whole + 1, RESULT_MAX),
        };
        Self {
            id,
            prompt: format!("turn {turn}").into_bytes(),
            tool,
            result: bytes(rng, len),
        }
    }
}

enum Settled {
    Committed(Committed),
    Fenced,
    Lost,
}

enum Step {
    Done,
    Again,
}

struct Writer {
    conn: usize,
    store: Arc<gatelog::SqlGates<dyn Sql>>,
    session: GateSession,
}

struct Sim<'r> {
    run: &'r mut Run,
    db: Arc<SimDb>,
    layout: Layout,
    binary: bool,
    session: gatelog::Session,
    rng: Rng,
    writers: Vec<Option<Writer>>,
    acked: BTreeMap<u64, Sent>,
    template: Hash,
    fenced: u64,
    restarts: u64,
}

const POLICY: Policy = Policy {
    codec: Codec::Plain,
    at_risk: AtRisk { max: None },
    seen: Window::Turns(SEEN_TURNS),
    thinking: ThinkingRetention::Session,
};

impl Sim<'_> {
    fn connect(&self) -> usize {
        self.db.with(|state| {
            state.traces.push(Trace::default());
            state.traces.len() - 1
        })
    }

    fn open(&mut self, w: usize) -> bool {
        self.writers[w] = None;
        for attempt in 0..OPENS_MAX {
            let conn = self.connect();
            let faulted = attempt == 0 && self.rng.below(OPEN_ODDS) == 0;
            if faulted {
                let claim = self.rng.below(2) == 0;
                self.db.with(|state| {
                    let trace = &mut state.traces[conn];
                    trace.claim_lost = claim;
                    trace.live_lost = !claim;
                });
            }
            let host = Conn {
                db: Arc::clone(&self.db),
                id: conn,
            };
            let sql: Arc<dyn Sql> = if self.binary {
                Arc::new(BinaryConn(host))
            } else {
                Arc::new(host)
            };
            let gates = match self.layout {
                Layout::Fenced => gatelog::SqlGates::reader(sql),
                Layout::Sole => block_on(gatelog::SqlGates::sole(sql)),
            }
            .expect("the sim SQLite takes the gate log schema");
            let store = Arc::new(gates);
            match block_on(GateSession::open(
                Arc::clone(&store) as Arc<dyn GateStore>,
                self.session.clone(),
                POLICY,
            )) {
                Ok(session) => {
                    self.writers[w] = Some(Writer {
                        conn,
                        store,
                        session,
                    });
                    self.durable(w);
                    return true;
                }
                Err(GatesError::Store(_)) if faulted => {}
                Err(error) if faulted => {
                    self.run.fail(
                        Invariant::D1,
                        format!("a writer's failed store read surfaced as {error} instead of the store error"),
                    );
                    return false;
                }
                Err(error) => {
                    self.run
                        .fail(Invariant::D1, format!("a writer failed to reopen: {error}"));
                    return false;
                }
            }
        }
        self.run.fail(
            Invariant::D1,
            format!("a writer did not reopen in {OPENS_MAX} tries"),
        );
        false
    }

    fn restart(&mut self, w: usize) {
        self.restarts += 1;
        self.run.cover("sqlite_reopened");
        self.open(w);
    }

    fn writer(&mut self, w: usize) -> &mut Writer {
        self.writers[w].as_mut().expect("an open writer")
    }

    fn rows(&self) -> Vec<(u64, GateRow)> {
        let key = i64::from_ne_bytes(self.session.key().to_ne_bytes());
        self.db.with(|state| {
            let Some(root) = state.tables.roots.get(&key) else {
                return Vec::new();
            };
            let base = root.slot * SPAN;
            let raw: Vec<(u64, GateRow)> = state
                .tables
                .gates
                .range(base + state.tables.root_of(root).max(1)..base + SPAN)
                .map(|(id, gate)| {
                    (
                        u64::try_from(id - base).expect("a positive seq"),
                        gate.clone(),
                    )
                })
                .collect();
            let bodies: Vec<(u64, &[u8])> =
                raw.iter().map(|(seq, gate)| (*seq, &*gate.body)).collect();
            let rebuilt = gatelog::rebuild_gate_rows(self.session.key(), &bodies);
            raw.iter()
                .zip(rebuilt)
                .map(|((seq, gate), rebuilt)| {
                    let body = rebuilt.map_or_else(|_| Arc::clone(&gate.body), Arc::from);
                    (
                        *seq,
                        GateRow {
                            body,
                            chunks: gate.chunks.clone(),
                            root: gate.root,
                        },
                    )
                })
                .collect()
        })
    }

    fn stored(&self, seq: u64) -> Option<Arc<[u8]>> {
        self.rows()
            .into_iter()
            .find(|(at, _)| *at == seq)
            .map(|(_, gate)| gate.body)
    }

    fn durable(&mut self, w: usize) {
        let rows = self.rows();
        let key = self.session.key();
        let mut ids = BTreeSet::new();
        self.run.checked(Invariant::D4);
        self.run.checked(Invariant::D2);
        let enrolled = i64::from_ne_bytes(key.to_ne_bytes());
        let floor = self.db.with(|state| {
            state
                .tables
                .roots
                .get(&enrolled)
                .map_or(1, |root| u64::try_from(state.tables.root_of(root).max(1)).expect("a positive root"))
        });
        let index = |seq: u64| {
            seq.checked_sub(floor)
                .and_then(|at| rows.get(usize::try_from(at).ok()?))
        };
        self.run.checked(Invariant::D6);
        let kept = self.db.with(|state| {
            let tables = &state.tables;
            let root = tables.roots.get(&enrolled)?;
            let base = root.slot * SPAN;
            tables
                .gates
                .range(base..base + tables.root_of(root))
                .map(|(id, _)| (*id - base, tables.stored_bytes(*id), tables.pieces(*id)))
                .find(|(_, bytes, pieces)| {
                    *bytes >= gatelog::RETIRED_GATE_BYTES.saturating_mul(pieces + 1)
                })
        });
        if let Some((seq, bytes, pieces)) = kept {
            self.run.fail(
                Invariant::D6,
                format!(
                    "the store still holds gate {seq} of {bytes} bytes in {} rows below the compaction root {floor}",
                    pieces + 1
                ),
            );
            return;
        }
        for (at, (seq, gate)) in rows.iter().enumerate() {
            let expected = floor + at as u64;
            let decoded = match gatelog::decode(key, &gate.body) {
                Ok(decoded) => decoded,
                Err(error) => {
                    self.run.fail(
                        Invariant::D4,
                        format!("gate {seq} does not decode: {error}"),
                    );
                    return;
                }
            };
            if *seq != expected || decoded.header.seq != *seq {
                self.run.fail(
                    Invariant::D4,
                    format!(
                        "the stored gates run {expected} then row {seq} holding gate {}",
                        decoded.header.seq
                    ),
                );
                return;
            }
            for entry in &decoded.entries {
                if let Entry::Input { id, .. } = entry
                    && !ids.insert(*id)
                {
                    self.run.fail(
                        Invariant::D2,
                        format!("gate {seq} stores an input a gate before it already holds"),
                    );
                }
            }
        }
        self.run.checked(Invariant::D1);
        for (seq, sent) in self.acked.range(floor..) {
            let held = index(*seq);
            if held.is_none_or(|(_, gate)| *gate.body != sent.body[..]) {
                self.run.fail(
                    Invariant::D1,
                    format!(
                        "gate {seq} was acknowledged durable but a reopen finds {}",
                        if held.is_some() {
                            "another gate there"
                        } else {
                            "no gate"
                        }
                    ),
                );
            }
        }
        let unclaimed = self
            .db
            .with(|state| !state.tables.roots.contains_key(&enrolled));
        if rows.is_empty() && unclaimed {
            return;
        }
        let store = Arc::clone(&self.writer(w).store);
        let session = self.session.clone();
        let mut live = Collect(Vec::new(), None);
        let head = match block_on(store.live(&session, &mut live)) {
            Ok(head) => head,
            Err(error) => {
                self.run.fail(
                    Invariant::D1,
                    format!("the live gates do not read: {error}"),
                );
                return;
            }
        };
        let tip = rows.last().map_or(0, |(seq, _)| *seq);
        let first = head.first();
        let matches = head.last == tip
            && live.0.len() as u64 == tip + 1 - first.min(tip + 1)
            && live.0.iter().zip(first..).all(|((seq, bytes), want)| {
                *seq == want && index(want).is_some_and(|(_, gate)| *gate.body == bytes[..])
            });
        if !matches {
            self.run.fail(
                Invariant::D1,
                format!(
                    "a reopen reads {} live gates to {} from {first} over {tip} stored",
                    live.0.len(),
                    head.last
                ),
            );
            return;
        }
        if gatelog::formats::gate_deltas_written() && tip > 0 {
            let after = self.rng.below(tip);
            let limit = 1 + self.rng.below(2 * gatelog::KEYFRAME_EVERY);
            let mut history = Collect(Vec::new(), None);
            let mut later = Collect(Vec::new(), None);
            let read = block_on(store.gates_after(&session, after, limit, &mut history))
                .and_then(|_| block_on(store.live_after(&session, after, &mut later)));
            let same = |got: &[(u64, Vec<u8>)]| {
                got.iter().all(|(seq, bytes)| {
                    *seq > after && index(*seq).is_some_and(|(_, gate)| *gate.body == bytes[..])
                })
            };
            if read.is_err() || history.0.is_empty() || !same(&history.0) || !same(&later.0) {
                self.run.fail(
                    Invariant::D1,
                    format!(
                        "the gates after {after} read {} history and {} live gates over {tip} stored: {read:?}",
                        history.0.len(),
                        later.0.len()
                    ),
                );
                return;
            }
        }
        if head.root > 0 {
            let root = index(head.root).and_then(|(_, gate)| gatelog::decode(key, &gate.body).ok());
            if root.is_none_or(|root| root.header.kind != Kind::Compaction) {
                self.run.fail(
                    Invariant::D1,
                    format!("the root {} is not a stored compaction gate", head.root),
                );
            }
        }
        for (seq, sent) in self.acked.range(first..) {
            if sent.packed.is_empty() {
                continue;
            }
            let Ok(rows) = gatelog::unpack_chunks(&sent.packed) else {
                self.run.fail(
                    Invariant::D1,
                    format!("gate {seq} sent chunks that do not unpack"),
                );
                continue;
            };
            let keys: Vec<ChunkKey> = rows
                .iter()
                .enumerate()
                .map(|(ord, (hash, _))| ChunkKey {
                    seq: *seq,
                    ord: u32::try_from(ord).expect("a chunk ordinal fits"),
                    hash: *hash,
                })
                .collect();
            let mut bodies = Bodies(Vec::new());
            let read = block_on(store.chunks(&session, &keys, &mut bodies));
            let same = read.is_ok()
                && bodies.0.len() == rows.len()
                && bodies
                    .0
                    .iter()
                    .zip(&rows)
                    .all(|((_, got), (_, want))| got[..] == want[..]);
            if !same {
                self.run.fail(
                    Invariant::D1,
                    format!(
                        "gate {seq}'s {} chunks do not read back: {read:?}",
                        rows.len()
                    ),
                );
            }
        }
    }

    fn arm(&mut self, w: usize) {
        let conn = self.writer(w).conn;
        let fault =
            (self.rng.below(FAULT_ODDS) == 0).then(|| Fault::ALL[self.rng.pick(Fault::ALL.len())]);
        let tip = self.rng.below(TIP_ODDS) == 0;
        self.db.with(|state| {
            let trace = &mut state.traces[conn];
            trace.gate = fault;
            trace.tip_lost |= tip;
        });
    }

    fn acked(&mut self, w: usize, seq: u64) {
        let conn = self.writer(w).conn;
        let (sent, faulted) = self.db.with(|state| {
            let trace = &state.traces[conn];
            (
                trace.sent.get(&seq).cloned(),
                trace.faulted.get(&seq).copied(),
            )
        });
        self.run.checked(Invariant::D1);
        let Some(sent) = sent else {
            self.run.fail(
                Invariant::D1,
                format!("gate {seq} was acknowledged but never sent"),
            );
            return;
        };
        if self
            .stored(seq)
            .is_none_or(|stored| *stored != sent.body[..])
        {
            self.run.fail(
                Invariant::D1,
                format!(
                    "gate {seq} was acknowledged durable but the table holds another gate or none"
                ),
            );
        }
        match faulted {
            Some(Fault::After) => self.run.cover("sqlite_resolved_committed"),
            Some(_) => self.run.cover("sqlite_resolved_retry"),
            None => {}
        }
        if !sent.packed.is_empty() {
            self.run.cover("sqlite_chunked");
        }
        self.run.checked(Invariant::D4);
        if let Some(earlier) = self.acked.get(&seq)
            && earlier.body != sent.body
        {
            self.run.fail(
                Invariant::D4,
                format!("two writers acknowledged different gates at {seq}"),
            );
        }
        self.acked.insert(seq, sent);
    }

    fn fenced(&mut self, w: usize) {
        self.fenced += 1;
        self.run.checked(Invariant::D4);
        self.run.checked(Invariant::D3);
        let conn = self.writer(w).conn;
        let (writes, last) = self.db.with(|state| {
            let trace = &state.traces[conn];
            (
                trace.writes,
                trace
                    .last
                    .and_then(|seq| Some((seq, trace.sent.get(&seq)?.body.clone()))),
            )
        });
        if let Some((seq, body)) = last
            && self.stored(seq).is_some_and(|stored| *stored == body[..])
        {
            self.run.fail(
                Invariant::D3,
                format!("gate {seq} landed but its writer was answered fenced"),
            );
        }
        let id = [0xff; gatelog::ID_BYTES];
        let session = &mut self.writer(w).session;
        let stopped = session.fenced().is_some()
            && matches!(
                session.input(InputClass::Prompt, id, b"after the fence"),
                Err(GatesError::Fenced(_))
            )
            && matches!(block_on(session.flush()), Err(GatesError::Fenced(_)));
        let after = self.db.with(|state| state.traces[conn].writes);
        if stopped && after == writes {
            self.run.cover("sqlite_fenced_stopped");
        } else {
            self.run.fail(
                Invariant::D4,
                format!(
                    "a fenced writer kept writing: {} more gate batches",
                    after - writes
                ),
            );
        }
        self.restart(w);
    }

    fn settle(&mut self, w: usize, mut error: GatesError) -> Settled {
        for _ in 0..SENDS_MAX {
            match error {
                GatesError::Fenced(_) => {
                    self.fenced(w);
                    return Settled::Fenced;
                }
                GatesError::Uncommitted => {
                    self.restart(w);
                    return Settled::Lost;
                }
                GatesError::Store(_) => {}
                other => {
                    self.run
                        .fail(Invariant::D1, format!("a gate failed outright: {other}"));
                    self.restart(w);
                    return Settled::Lost;
                }
            }
            match block_on(self.writer(w).session.flush()) {
                Ok(committed) => return Settled::Committed(committed),
                Err(next) => error = next,
            }
        }
        self.run.fail(
            Invariant::D3,
            format!("a gate did not resolve in {SENDS_MAX} sends"),
        );
        self.restart(w);
        Settled::Lost
    }

    fn reply(&mut self, w: usize) -> Step {
        self.arm(w);
        let mut replied = block_on(self.writer(w).session.reply(Outcome::Completed));
        for _ in 0..SENDS_MAX {
            if !matches!(replied, Err(GatesError::Uncommitted)) {
                break;
            }
            self.run.cover("sqlite_reply_resent");
            replied = block_on(self.writer(w).session.reply(Outcome::Completed));
        }
        let committed = match replied {
            Ok(committed) => committed,
            Err(error) => match self.settle(w, error) {
                Settled::Committed(committed) => committed,
                Settled::Fenced | Settled::Lost => return Step::Again,
            },
        };
        self.acked(w, committed.head.last);
        match self.writer(w).session.published() {
            Ok(()) => Step::Done,
            Err(error) => {
                self.run.fail(
                    Invariant::D1,
                    format!("a replied turn does not close: {error}"),
                );
                self.restart(w);
                Step::Again
            }
        }
    }

    fn turn(&mut self, w: usize, plan: &Plan) -> Result<Step, GatesError> {
        let template = self.template;
        let unresolved = self.writer(w).session.unresolved()?;
        if !unresolved.is_empty() {
            self.run.cover("sqlite_reconciled");
            let session = &mut self.writer(w).session;
            for open in unresolved {
                session.recovered(
                    open,
                    Recovery::Recovered {
                        status: Status::Ok,
                        bytes: plan.result.clone(),
                    },
                )?;
            }
            block_on(session.output(1, vec![Block::Text("done".to_owned())], 0, true))?;
            return Ok(self.reply(w));
        }
        let session = &mut self.writer(w).session;
        if session.input(InputClass::Prompt, plan.id, &plan.prompt)? == Accepted::Duplicate {
            return Ok(Step::Done);
        }
        block_on(session.template(template, TEMPLATE_BODY))?;
        if !plan.tool {
            block_on(session.output(0, vec![Block::Text("answer".to_owned())], 0, true))?;
            return Ok(self.reply(w));
        }
        let call = Block::ToolUse {
            id: "call".to_owned(),
            tool: 0,
            input: b"{}".to_vec(),
        };
        block_on(session.output(0, vec![call], 0, true))?;
        self.arm(w);
        let calls = vec![Call {
            call: 0,
            block: 0,
            effect: Effect::External,
        }];
        match block_on(self.writer(w).session.batch(calls)) {
            Ok(Batch::Gated { head, .. }) => self.acked(w, head.last),
            Ok(Batch::Ungated) => {
                self.run
                    .fail(Invariant::D1, "an external call ran ungated".to_owned());
                return Ok(Step::Done);
            }
            Err(error) => {
                if matches!(error, GatesError::Uncommitted) {
                    self.run.cover("sqlite_batch_reopened");
                }
                if let Settled::Committed(committed) = self.settle(w, error) {
                    self.acked(w, committed.head.last);
                    self.restart(w);
                }
                return Ok(Step::Again);
            }
        }
        let session = &mut self.writer(w).session;
        session.result(0, 0, Status::Ok, &plan.result)?;
        block_on(session.output(1, vec![Block::Text("done".to_owned())], 0, true))?;
        Ok(self.reply(w))
    }

    fn compact(&mut self, w: usize) {
        self.arm(w);
        let template = self.template;
        let committed = match block_on(self.writer(w).session.compact(
            template,
            b"summary",
            Vec::new(),
        )) {
            Ok(committed) => committed,
            Err(error) => match self.settle(w, error) {
                Settled::Committed(committed) => committed,
                Settled::Fenced | Settled::Lost => return,
            },
        };
        self.run.cover("sqlite_compacted");
        self.acked(w, committed.head.last);
    }

    fn drive(&mut self, writers: usize) {
        for w in 0..writers {
            if !self.open(w) {
                return;
            }
        }
        let turns = if gatelog::formats::gate_deltas_written() {
            self.rng.range(DELTA_TURNS_MIN, DELTA_TURNS_MAX)
        } else {
            self.rng.range(TURNS_MIN, TURNS_MAX)
        };
        let mut w = 0;
        for turn in 0..turns {
            let plan = Plan::new(&mut self.rng, turn);
            if self.rng.below(STAY_ODDS) == 0 {
                w = self.rng.pick(writers);
            }
            let mut attempts = 0;
            loop {
                if self.writers[w].is_none() && !self.open(w) {
                    return;
                }
                match self.turn(w, &plan) {
                    Ok(Step::Done) => break,
                    Ok(Step::Again) => {}
                    Err(error) => {
                        self.run
                            .fail(Invariant::D1, format!("turn {turn} stopped: {error}"));
                        self.restart(w);
                    }
                }
                attempts += 1;
                if attempts > ATTEMPTS_MAX {
                    self.run.fail(
                        Invariant::D1,
                        format!("turn {turn} did not close in {ATTEMPTS_MAX} attempts"),
                    );
                    return;
                }
            }
            if self.rng.below(COMPACT_ODDS) == 0 {
                self.compact(w);
            }
            if self.rng.below(CRASH_ODDS) == 0 {
                self.restart(w);
            }
        }
        self.restart(w);
    }
}

fn templated(run: &mut Run, db: &Arc<SimDb>, layout: Layout, binary: bool) {
    let digest = gatelog::hash(TEMPLATE_BODY);
    let Some(stored) = db.with(|state| state.tables.templates.get(digest.as_slice()).cloned())
    else {
        return;
    };
    run.checked(Invariant::D1);
    let raw = stored.as_ref() == TEMPLATE_BODY;
    if raw {
        run.fail(
            Invariant::D1,
            format!(
                "a template is stored as {} bytes of a {}-byte body, not sealed",
                stored.len(),
                TEMPLATE_BODY.len()
            ),
        );
    } else {
        run.cover("sqlite_template_sealed");
    }
    let id = db.with(|state| {
        state.traces.push(Trace::default());
        state.traces.len() - 1
    });
    let host = Conn {
        db: Arc::clone(db),
        id,
    };
    let sql: Arc<dyn Sql> = if binary {
        Arc::new(BinaryConn(host))
    } else {
        Arc::new(host)
    };
    let read = match layout {
        Layout::Fenced => gatelog::SqlGates::reader(sql),
        Layout::Sole => block_on(gatelog::SqlGates::sole(sql)),
    }
    .map_err(|error| error.to_string())
    .and_then(|gates| block_on(gates.template(&digest)).map_err(|error| error.to_string()));
    match read {
        Ok(Some(body)) if body == TEMPLATE_BODY => {}
        other => run.fail(
            Invariant::D1,
            format!(
                "the stored template reads back as {:?}, not its {}-byte body",
                other.map(|body| body.map(|body| body.len())),
                TEMPLATE_BODY.len()
            ),
        ),
    }
}

fn claims(run: &mut Run, layout: Layout, binary: bool, limit: Option<u64>) {
    let label = "write_set_sqlite_claims";
    let db = Arc::new(SimDb {
        state: Slot::new(Some(State {
            tables: Tables::default(),
            traces: Vec::new(),
            rng: Rng::derive(run.seed, label),
            sole: layout == Layout::Sole,
            binary,
            limit,
            key: gatelog::Session::new(label).key(),
            root_written_every_gate: false,
            points: BTreeSet::new(),
            oversized: Vec::new(),
            write_amp: Vec::new(),
            written: 0,
        })),
    });
    let open = || -> Arc<dyn GateStore> {
        let id = db.with(|state| {
            state.traces.push(Trace::default());
            state.traces.len() - 1
        });
        let host = Conn {
            db: Arc::clone(&db),
            id,
        };
        let sql: Arc<dyn Sql> = if binary {
            Arc::new(BinaryConn(host))
        } else {
            Arc::new(host)
        };
        let gates = match layout {
            Layout::Fenced => gatelog::SqlGates::reader(sql),
            Layout::Sole => block_on(gatelog::SqlGates::sole(sql)),
        };
        Arc::new(gates.expect("the sim SQLite takes the gate log schema"))
    };
    let default = open();
    run.checked(Invariant::D1);
    if layout == Layout::Sole && !default.keeps_snapshots() {
        run.fail(
            Invariant::D1,
            format!(
                "a sole-writer SQL gate store keeps no fold snapshots while every writer writes {}",
                gatelog::formats::SNAPSHOT_FAMILY
            ),
        );
    }
    super::claims::check(run, label, &open, &|| db.with(|state| state.written));
    let memory = Arc::new(gatelog::MemoryGates::new());
    super::claims::check(
        run,
        "write_set_memory_claims",
        &|| Arc::clone(&memory) as Arc<dyn GateStore>,
        &|| {
            let meter = memory.meter();
            meter.appends + meter.chunk_rows + meter.templates
        },
    );
}

pub fn drive(run: &mut Run, _workload: &Workload) {
    let picked = ALL
        .into_iter()
        .find(|mutation| run.is(super::WriteSetMutation::Sqlite(*mutation)));
    let mutation = picked.map_or(gatelog::sim::Mutation::None, Mutation::crate_mutation);
    let gates = picked.map_or(
        nanocode_gates::sim::Mutation::None,
        Mutation::gates_mutation,
    );
    let mut rng = Rng::derive(run.seed, "write_set_sqlite");
    let layout = if rng.below(LAYOUT_ODDS) == 0 && !gatelog::formats::gate_deltas_written() {
        Layout::Fenced
    } else {
        Layout::Sole
    };
    let binary = rng.below(BINARY_ODDS) == 0;
    let limit = (rng.below(SPILL_ODDS) == 0).then_some(ROW_LIMIT);
    let writers = WRITERS;
    let session = gatelog::Session::new(SESSION);
    let db = Arc::new(SimDb {
        state: Slot::new(Some(State {
            tables: Tables::default(),
            traces: Vec::new(),
            rng: Rng::derive(run.seed, "write_set_sqlite_host"),
            sole: layout == Layout::Sole,
            binary,
            limit,
            key: session.key(),
            root_written_every_gate: picked == Some(Mutation::RootWrittenEveryGate),
            points: BTreeSet::new(),
            oversized: Vec::new(),
            write_amp: Vec::new(),
            written: 0,
        })),
    });
    run.cover(match layout {
        Layout::Fenced => "sqlite_fenced",
        Layout::Sole => "sqlite_sole",
    });
    run.cover(if binary {
        "sqlite_binary"
    } else {
        "sqlite_text"
    });
    gatelog::sim::mutate(mutation);
    nanocode_gates::sim::mutate(gates);
    claims(run, layout, binary, limit);
    let mut sim = Sim {
        run,
        db: Arc::clone(&db),
        layout,
        binary,
        session,
        rng,
        writers: (0..writers).map(|_| None).collect(),
        acked: BTreeMap::new(),
        template: gatelog::hash(TEMPLATE_BODY),
        fenced: 0,
        restarts: 0,
    };
    sim.drive(writers);
    let (acked, fenced, restarts) = (sim.acked.len() as u64, sim.fenced, sim.restarts);
    drop(sim);
    templated(run, &db, layout, binary);
    if let Err(error) = block_on(check_at_risk_and_busy_dst(run)) {
        run.fail(Invariant::D1, error);
    }
    gatelog::sim::mutate(gatelog::sim::Mutation::None);
    nanocode_gates::sim::mutate(nanocode_gates::sim::Mutation::None);
    let (points, oversized, write_amp, blind, spilled, bodies) = db.with(|state| {
        (
            std::mem::take(&mut state.points),
            std::mem::take(&mut state.oversized),
            std::mem::take(&mut state.write_amp),
            state
                .traces
                .iter()
                .flat_map(|trace| trace.blind.clone())
                .collect::<Vec<_>>(),
            state.tables.spill.len() as u64,
            state
                .tables
                .gates
                .values()
                .map(|gate| gate.body.clone())
                .collect::<Vec<_>>(),
        )
    });
    for point in points {
        run.cover(point);
    }
    if spilled > 0 {
        run.cover("sqlite_spilled");
    }
    run.checked(Invariant::D1);
    for message in oversized {
        run.fail(Invariant::D1, message);
    }
    run.checked(Invariant::D6);
    for message in write_amp {
        run.fail(Invariant::D6, message);
    }
    run.checked(Invariant::D3);
    for seq in blind {
        run.fail(
            Invariant::D3,
            format!("gate {seq} was sent again after an uncertain answer without reading the head"),
        );
    }
    for body in &bodies {
        run.mix(body);
    }
    run.count("sqlite_gates", bodies.len() as u64);
    run.count("sqlite_acked", acked);
    run.count("sqlite_fenced", fenced);
    run.count("sqlite_restarts", restarts);
    run.count("sqlite_spill_rows", spilled);
}

struct BusyGateSql {
    inner: Arc<super::Lite>,
    busy_left: std::sync::atomic::AtomicU32,
}

impl BusyGateSql {
    fn new(inner: Arc<super::Lite>, busy_count: u32) -> Self {
        Self {
            inner,
            busy_left: std::sync::atomic::AtomicU32::new(busy_count),
        }
    }

    fn arm(&self, busy_count: u32) {
        self.busy_left
            .store(busy_count, std::sync::atomic::Ordering::SeqCst);
    }
}

impl nanocode_durability::Sql for BusyGateSql {
    fn dialect(&self) -> nanocode_durability::SqlDialect {
        self.inner.dialect()
    }

    fn call_bound(&self) -> Option<nanocode_platform::Duration> {
        self.inner.call_bound()
    }

    fn transaction<'a>(
        &'a self,
        tag: &'static str,
        statements: &'a [nanocode_durability::SqlStatement<'a>],
    ) -> nanocode_durability::StoreFuture<
        'a,
        Result<Vec<Vec<Vec<Option<String>>>>, nanocode_durability::StoreError>,
    > {
        Box::pin(async move {
            let is_write = statements.iter().any(|s| {
                let q = s.sql.trim_start();
                q.starts_with("INSERT") || q.starts_with("UPDATE") || q.starts_with("DELETE")
            });
            if is_write {
                let prev = self.busy_left.try_update(
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                    |n| if n > 0 { Some(n - 1) } else { None },
                );
                if prev.is_ok() {
                    return Err(nanocode_durability::StoreError::Backend(
                        "SQLITE_BUSY: simulated fsync stall".to_owned(),
                    ));
                }
            }
            self.inner.transaction(tag, statements).await
        })
    }
}

struct GateCountingSink {
    gates: Vec<(u64, gatelog::Kind, usize)>,
    key: u64,
}

impl gatelog::LiveSink for GateCountingSink {
    fn head(&mut self, _head: gatelog::Head) -> Result<(), nanocode_durability::StoreError> {
        Ok(())
    }

    fn gate(&mut self, seq: u64, record: &[u8]) -> Result<(), nanocode_durability::StoreError> {
        let decoded = gatelog::decode(self.key, record).map_err(|err| {
            nanocode_durability::StoreError::Backend(format!("decode gate seq {seq}: {err}"))
        })?;
        self.gates
            .push((seq, decoded.header.kind, decoded.entries.len()));
        Ok(())
    }

    fn chunk(
        &mut self,
        _key: gatelog::ChunkKey,
        _body: &[u8],
    ) -> Result<(), nanocode_durability::StoreError> {
        Ok(())
    }

    fn template(
        &mut self,
        _digest: gatelog::Hash,
        _body: &[u8],
    ) -> Result<(), nanocode_durability::StoreError> {
        Ok(())
    }
}

async fn check_at_risk_and_busy_dst(run: &mut Run) -> Result<(), String> {
    let seed = run.seed;
    let mut rng = Rng::derive(seed, "sqlite_at_risk_busy");
    let lite = super::Lite::open().map_err(|e| format!("open lite: {e}"))?;
    let sql = Arc::new(BusyGateSql::new(lite, 0));
    let gates = gatelog::SqlGates::sole(sql.clone())
        .await
        .map_err(|e| format!("open SqlGates: {e}"))?;

    let codec = if (seed & 1) == 0 {
        gatelog::Codec::Zstd {
            level: gatelog::Level::new(3).expect("zstd level"),
            dictionary: gatelog::Dictionary::GATELOG_V1,
        }
    } else {
        gatelog::Codec::Plain
    };

    let sess_rounds = format!("sqlite-at-risk-rounds-{seed}");
    let session_rounds = gatelog::Session::new(&sess_rounds);
    let mut head_rounds = gatelog::GateStore::claim(&gates, &session_rounds)
        .await
        .map_err(|e| format!("claim rounds: {e}"))?;
    let mut writer = gatelog::Writer::new(
        session_rounds.clone(),
        gatelog::LiveContext::new(head_rounds),
        codec,
        gatelog::AtRisk::STANDARD,
    );
    writer
        .retable(&["read".to_owned(), "grep".to_owned()], |_, _, _| {
            Err("unused".to_owned())
        })
        .map_err(|e| format!("retable rounds: {e:?}"))?;
    writer
        .input(gatelog::InputClass::Prompt, [1u8; 16], b"read chain")
        .map_err(|e| format!("input rounds: {e:?}"))?;

    let total_rounds = 4 + rng.below(6);
    let mut at_risk_flushes = 0u64;
    let mut seq_before_crash = 0u64;
    let mut call_no = 0u64;

    for round in 1..=total_rounds {
        let needs_flush = writer
            .output(
                call_no,
                vec![gatelog::Block::ToolUse {
                    id: format!("c-{round}"),
                    tool: round % 2,
                    input: serde_json::json!({ "r": round }).to_string().into_bytes(),
                }],
                400,
                false,
            )
            .map_err(|e| format!("output rounds: {e:?}"))?;
        writer
            .result(
                call_no,
                0,
                gatelog::Status::Ok,
                format!("read-result-{round}").as_bytes(),
            )
            .map_err(|e| format!("result rounds: {e:?}"))?;
        call_no += 1;

        let expected_flush = round % gatelog::DEFAULT_AT_RISK_ROUNDS == 0;
        if needs_flush != expected_flush {
            return Err(format!(
                "at_risk round={round} expected_flush={expected_flush} got={needs_flush}"
            ));
        }

        if needs_flush {
            at_risk_flushes += 1;
            if round == gatelog::DEFAULT_AT_RISK_ROUNDS {
                sql.arm(1);
            }
            let mut committed = false;
            for _ in 0..3 {
                let encoded = writer
                    .at_risk()
                    .map_err(|e| format!("encode at_risk: {e:?}"))?;
                match gatelog::GateStore::append(&gates, &session_rounds, head_rounds, encoded)
                    .await
                {
                    Ok(head) => {
                        head_rounds = head;
                        writer
                            .committed(head)
                            .map_err(|e| format!("commit at_risk head: {e:?}"))?;
                        seq_before_crash = head.last;
                        committed = true;
                        break;
                    }
                    Err(_) => {
                        run.cover("sqlite_at_risk_busy");
                        writer
                            .cancel_sending()
                            .map_err(|e| format!("cancel_sending after SQLITE_BUSY: {e:?}"))?;
                    }
                }
            }
            if !committed {
                return Err("at_risk retry after SQLITE_BUSY never committed".to_owned());
            }

            let mut reader = GateCountingSink {
                gates: Vec::new(),
                key: session_rounds.key(),
            };
            gatelog::GateStore::gates_after(&gates, &session_rounds, 0, 64, &mut reader)
                .await
                .map_err(|e| format!("concurrent reader gates_after failed: {e}"))?;
            if reader.gates.len() as u64 != seq_before_crash {
                return Err(format!(
                    "reader saw {} gates after at_risk commit seq {}",
                    reader.gates.len(),
                    seq_before_crash
                ));
            }
            let Some(&(last_seq, last_kind, last_entries)) = reader.gates.last() else {
                return Err("concurrent reader saw no gates after at_risk commit".to_owned());
            };
            if last_seq != seq_before_crash || last_kind != gatelog::Kind::AtRisk {
                return Err(format!(
                    "expected Kind::AtRisk at seq {seq_before_crash}, got seq={last_seq} kind={last_kind:?}"
                ));
            }
            if last_entries < 2 {
                return Err(format!(
                    "at_risk gate seq {seq_before_crash} lost entries: got {last_entries}"
                ));
            }
        }
    }

    let _ = writer
        .output(
            call_no,
            vec![gatelog::Block::Text("chain done".to_owned())],
            200,
            true,
        )
        .map_err(|e| format!("output final: {e:?}"))?;
    let reply = writer
        .reply(gatelog::Outcome::Completed)
        .map_err(|e| format!("encode reply: {e:?}"))?;
    let final_head = gatelog::GateStore::append(&gates, &session_rounds, head_rounds, reply)
        .await
        .map_err(|e| format!("append reply: {e:?}"))?;
    writer
        .committed(final_head)
        .map_err(|e| format!("commit final reply: {e:?}"))?;
    writer
        .published()
        .map_err(|e| format!("publish final reply: {e:?}"))?;

    let expected_flushes = total_rounds / gatelog::DEFAULT_AT_RISK_ROUNDS;
    if at_risk_flushes != expected_flushes || final_head.last != expected_flushes + 1 {
        return Err(format!(
            "at_risk flush count mismatch: flushes={at_risk_flushes} expected={expected_flushes} last={}",
            final_head.last
        ));
    }
    let mut full_reader = GateCountingSink {
        gates: Vec::new(),
        key: session_rounds.key(),
    };
    gatelog::GateStore::gates_after(&gates, &session_rounds, 0, 64, &mut full_reader)
        .await
        .map_err(|e| format!("post-reply gates_after failed: {e}"))?;
    let recovered_at_risk = full_reader
        .gates
        .iter()
        .filter(|(_, kind, _)| *kind == gatelog::Kind::AtRisk)
        .count() as u64;
    let recovered_reply = full_reader
        .gates
        .iter()
        .filter(|(_, kind, _)| *kind == gatelog::Kind::Reply)
        .count() as u64;
    if recovered_at_risk != expected_flushes || recovered_reply != 1 {
        return Err(format!(
            "recovered gate kind mismatch: at_risk={recovered_at_risk} (expected {expected_flushes}), reply={recovered_reply} (expected 1)"
        ));
    }
    run.cover("sqlite_at_risk_rounds");

    let sess_cost = format!("sqlite-at-risk-cost-{seed}");
    let session_cost = gatelog::Session::new(&sess_cost);
    let head_cost = gatelog::GateStore::claim(&gates, &session_cost)
        .await
        .map_err(|e| format!("claim cost: {e}"))?;
    let mut cost_writer = gatelog::Writer::new(
        session_cost.clone(),
        gatelog::LiveContext::new(head_cost),
        codec,
        gatelog::AtRisk::STANDARD,
    );
    cost_writer
        .input(gatelog::InputClass::Prompt, [2u8; 16], b"heavy cost")
        .map_err(|e| format!("input cost: {e:?}"))?;
    let hit_cost = cost_writer
        .output(
            0,
            vec![gatelog::Block::Text("expensive".to_owned())],
            gatelog::DEFAULT_AT_RISK_TOKENS + 500,
            true,
        )
        .map_err(|e| format!("output cost: {e:?}"))?;
    if !hit_cost {
        return Err("expected token threshold to trigger at_risk on round 1".to_owned());
    }
    sql.arm(1);
    let encoded = cost_writer
        .at_risk()
        .map_err(|e| format!("encode cost at_risk: {e:?}"))?;
    if gatelog::GateStore::append(&gates, &session_cost, head_cost, encoded)
        .await
        .is_ok()
    {
        return Err("expected injected SQLITE_BUSY on cost checkpoint".to_owned());
    }
    cost_writer
        .cancel_sending()
        .map_err(|e| format!("cancel_sending cost checkpoint: {e:?}"))?;
    let still_exceeded = cost_writer
        .output(
            1,
            vec![gatelog::Block::Text("tiny followup".to_owned())],
            10,
            true,
        )
        .map_err(|e| format!("output followup: {e:?}"))?;
    if !still_exceeded {
        return Err("cancel_sending lost pending token cost for at_risk checkpoint".to_owned());
    }
    let cost_encoded = cost_writer
        .at_risk()
        .map_err(|e| format!("encode retried cost at_risk: {e:?}"))?;
    let cost_committed_head =
        gatelog::GateStore::append(&gates, &session_cost, head_cost, cost_encoded)
            .await
            .map_err(|e| format!("append retried cost at_risk: {e:?}"))?;
    cost_writer
        .committed(cost_committed_head)
        .map_err(|e| format!("commit retried cost at_risk: {e:?}"))?;
    let mut cost_reader = GateCountingSink {
        gates: Vec::new(),
        key: session_cost.key(),
    };
    gatelog::GateStore::gates_after(&gates, &session_cost, 0, 16, &mut cost_reader)
        .await
        .map_err(|e| format!("read back cost at_risk: {e}"))?;
    if cost_reader.gates.len() != 1 || cost_reader.gates[0].1 != gatelog::Kind::AtRisk {
        return Err(format!(
            "expected 1 Kind::AtRisk gate for cost session, got {:?}",
            cost_reader.gates
        ));
    }

    let sess_disabled = format!("sqlite-at-risk-disabled-{seed}");
    let session_disabled = gatelog::Session::new(&sess_disabled);
    let head_dis = gatelog::GateStore::claim(&gates, &session_disabled)
        .await
        .map_err(|e| format!("claim disabled: {e}"))?;
    let mut dis_writer = gatelog::Writer::new(
        session_disabled,
        gatelog::LiveContext::new(head_dis),
        codec,
        gatelog::AtRisk::DISABLED,
    );
    dis_writer
        .input(gatelog::InputClass::Prompt, [3u8; 16], b"disabled")
        .map_err(|e| format!("input disabled: {e:?}"))?;
    for r in 0..6u64 {
        if dis_writer
            .output(
                r,
                vec![gatelog::Block::Text(format!("r{r}"))],
                gatelog::DEFAULT_AT_RISK_TOKENS * 2,
                false,
            )
            .map_err(|e| format!("output disabled: {e:?}"))?
        {
            return Err("AtRisk::DISABLED unexpectedly triggered checkpoint".to_owned());
        }
    }

    Ok(())
}

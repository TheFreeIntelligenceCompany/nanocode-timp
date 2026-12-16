use std::collections::{BTreeMap, BTreeSet};

use nanocode_gatelog::{
    Codec, Content, Entry, Header, Kind as GateKind, ValueKind,
    decode as gate_decode, encode as gate_encode,
};

use crate::dlog::{
    Appended, Decision, EventId, Kind, LiveSeqs, Log, Point, Protections, RESTART_CAP,
    RESTART_SEQ_GAP, Record, ScopeState, TurnDurability, decode, encode,
};

const SESSION_KEY: u64 = 0x6761_7465_6c6f_6773;

fn encode_body(records: &[Record]) -> String {
    let text = encode(records);
    let entries = vec![Entry::Value {
        what: ValueKind::Id,
        bytes: text.as_bytes().to_vec(),
    }];
    let header = Header {
        kind: GateKind::Effect,
        epoch: 1,
        seq: 1,
        turn: 0,
    };
    let encoded = gate_encode(SESSION_KEY, header, &entries, Vec::new(), Codec::Plain)
        .unwrap_or_else(|error| panic!("gate encoding failed: {error}"));
    nanocode_sys::base64::STANDARD_NO_PAD
        .encode(&encoded.bytes)
}

fn encode_snapshot(snapshot: &str) -> String {
    let entries = vec![
        Entry::Summary(Content::Inline(snapshot.as_bytes().to_vec())),
    ];
    let header = Header {
        kind: GateKind::Compaction,
        epoch: 1,
        seq: 1,
        turn: 0,
    };
    let encoded = gate_encode(SESSION_KEY, header, &entries, Vec::new(), Codec::Plain)
        .unwrap_or_else(|error| panic!("snapshot gate encoding failed: {error}"));
    format!(
        "S{}",
        nanocode_sys::base64::STANDARD_NO_PAD.encode(&encoded.bytes)
    )
}

pub fn decode_body(body: &str) -> Vec<Record> {
    if body.starts_with('S') {
        return Vec::new();
    }
    let bytes = nanocode_sys::base64::STANDARD_NO_PAD
        .decode(body.as_bytes())
        .unwrap_or_else(|error| panic!("base64 decode failed: {error}"));
    let decoded = gate_decode(SESSION_KEY, &bytes)
        .unwrap_or_else(|error| panic!("gate decoding failed: {error}"));
    let mut records = Vec::new();
    for entry in &decoded.entries {
        if let Entry::Value { bytes, .. } = entry {
            if let Ok(text) = std::str::from_utf8(bytes) {
                records.extend(decode(text));
            }
        }
    }
    records
}

fn decode_snapshot(body: &str) -> Option<String> {
    if !body.starts_with('S') {
        return None;
    }
    let bytes = nanocode_sys::base64::STANDARD_NO_PAD
        .decode(body[1..].as_bytes())
        .unwrap_or_else(|error| panic!("snapshot base64 decode failed: {error}"));
    let decoded = gate_decode(SESSION_KEY, &bytes)
        .unwrap_or_else(|error| panic!("snapshot gate decoding failed: {error}"));
    for entry in &decoded.entries {
        if let Entry::Summary(Content::Inline(body)) = entry {
            return std::str::from_utf8(body).ok().map(str::to_owned);
        }
    }
    None
}

#[derive(Default)]
struct Written {
    since_snapshot: u64,
    snapshot: Option<u64>,
}

fn len(body: &str) -> u64 {
    u64::try_from(body.len()).expect("a body length fits in u64")
}

pub struct GateLogPolicy {
    buffered: BTreeMap<String, Vec<Record>>,
    pending: BTreeMap<String, u64>,
    protections: Protections,
    seals: bool,
    unsealed: BTreeSet<String>,
    written: BTreeMap<String, Written>,
}

impl GateLogPolicy {
    pub const fn new(protections: Protections, seals: bool) -> Self {
        Self {
            buffered: BTreeMap::new(),
            pending: BTreeMap::new(),
            protections,
            seals,
            unsealed: BTreeSet::new(),
            written: BTreeMap::new(),
        }
    }
}

impl TurnDurability for GateLogPolicy {
    fn event_id(&mut self, scope: &str, state: &mut ScopeState) -> Option<EventId> {
        if self.protections.live_seqs == LiveSeqs::Temporary {
            return None;
        }
        if self.pending.contains_key(scope) {
            self.unsealed.insert(scope.to_owned());
        }
        let id = (0, state.next_event);
        state.next_event += 1;
        Some(id)
    }

    fn load(&mut self, log: &mut dyn Log, scope: &str) -> ScopeState {
        let scan = log.scan(scope);
        let mut written = Written::default();
        let mut state = scan.snap.as_ref().and_then(|snap| {
            decode_snapshot(&snap.body).map(|text| {
                written.snapshot = Some(len(&text));
                ScopeState::restore(&text)
            })
        }).unwrap_or_default();
        for row in &scan.rows {
            let records = decode_body(&row.body);
            if !records.is_empty() {
                let text = encode(&records);
                written.since_snapshot += len(&text);
                state.apply_row(row.seq, &records);
            }
        }
        if matches!(self.protections.live_seqs, LiveSeqs::Floor | LiveSeqs::Gap) {
            state.next_event = state.next_event.max(state.floor) + RESTART_SEQ_GAP;
        }
        if self.protections.live_seqs == LiveSeqs::Floor {
            self.pending.insert(scope.to_owned(), state.next_event);
        }
        self.written.insert(scope.to_owned(), written);
        state
    }

    fn point(
        &mut self,
        log: &mut dyn Log,
        scope: &str,
        point: Point,
        state: &mut ScopeState,
    ) -> Option<Appended> {
        let floor = self.pending.get(scope).copied().filter(|_| self.seals);
        let writes = match point {
            Point::Seal => floor.is_some(),
            _ => self.protections.writes(point, state.restarts > 0),
        };
        let kind = if point != Point::Seal && !self.protections.writes(point, false) {
            Kind::Progress
        } else {
            point.kind()
        };
        if !writes {
            return None;
        }
        let mut records = self.buffered.remove(scope).unwrap_or_default();
        if let Some(seq) = floor {
            records.push(Record::Floor { seq });
            self.pending.remove(scope);
            self.unsealed.remove(scope);
        }
        if records.is_empty() {
            return None;
        }
        let body = encode_body(&records);
        let body_len = len(&body);
        let seq = log.append(scope, body);
        let mut events = Vec::new();
        let unnumbered = state.events.iter().filter(|(id, _)| id.is_none()).count();
        let mut index = 0;
        for record in &records {
            if let Record::Event { id, text } = record {
                if id.is_none() {
                    events.push(((seq, index), text.clone()));
                }
                index += 1;
            }
        }
        let first = state.events.len() - unnumbered;
        for (slot, (id, _)) in state.events[first..].iter_mut().zip(&events) {
            *slot = (Some(*id), slot.1.clone());
        }
        state.count_row(&records);
        let written = self.written.entry(scope.to_owned()).or_default();
        written.since_snapshot += body_len;
        let mut snapshot = false;
        if self.protections.snapshot {
            let snap = state.snapshot();
            let cold = written.snapshot.unwrap_or(0) + written.since_snapshot;
            if cold > 2 * len(&snap) {
                written.snapshot = Some(len(&snap));
                written.since_snapshot = 0;
                log.snapshot(scope, seq, encode_snapshot(&snap));
                snapshot = true;
            }
        }
        Some(Appended {
            events,
            kind,
            parts: 0,
            seq,
            snapshot,
        })
    }

    fn record(&mut self, scope: &str, record: Record) {
        self.buffered
            .entry(scope.to_owned())
            .or_default()
            .push(record);
    }

    fn restart(&mut self, _scope: &str, state: &ScopeState) -> Decision {
        if !self.protections.restart {
            return Decision::Resume(None);
        }
        if state.restarts >= RESTART_CAP {
            return Decision::Fail;
        }
        Decision::Resume(Some(Record::Restart {
            attempt: state.restarts + 1,
            floor: state.next_event,
        }))
    }

    fn unsealed(&mut self) -> Vec<String> {
        std::mem::take(&mut self.unsealed).into_iter().collect()
    }
}

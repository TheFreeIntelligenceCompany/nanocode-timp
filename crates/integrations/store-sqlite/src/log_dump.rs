use std::{
    collections::BTreeMap,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
};

use nanocode_durability_core::{Sql, SqlAccess, SqlStatement, StoreError};
use nanocode_gatelog::{
    Block, ChunkKey, ChunkRow, ChunkSink, Content, Decoded, Entry, GateStore, Hash, Head,
    InputClass, Kind, LiveSink, Outcome, Session, SqlGates, Status, ValueKind, chunk_body, decode,
};
use crate::{DEFAULT_BUSY, Sqlite, Synchronous};
use serde_json::{Value, json};

#[derive(Clone, Debug)]
pub struct DumpOptions {
    pub db: PathBuf,
    pub session: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DumpStats {
    pub sessions: u64,
    pub gates: u64,
    pub entries: u64,
}

pub async fn dump_jsonl(
    options: &DumpOptions,
    out: &mut (dyn Write + Send),
) -> Result<DumpStats, StoreError> {
    if !options.db.is_file() {
        return Err(StoreError::Backend(format!(
            "gate log database does not exist: {}",
            options.db.display()
        )));
    }
    let host = Arc::new(Sqlite::waiting(
        &options.db,
        Synchronous::Normal,
        DEFAULT_BUSY,
    )?);
    let outcome = dump_from_host(&host, options.session.as_deref(), out).await;
    let close = host.close().await;
    let stats = outcome?;
    close?;
    Ok(stats)
}

async fn dump_from_host(
    host: &Arc<Sqlite>,
    session_filter: Option<&str>,
    out: &mut (dyn Write + Send),
) -> Result<DumpStats, StoreError> {
    let sessions = select_sessions(host, session_filter).await?;
    let gates = SqlGates::reader(Arc::clone(host))?;
    gates.carry_roots().await?;
    let mut stats = DumpStats::default();
    for session_id in sessions {
        let count = dump_session(&gates, &session_id, out).await?;
        stats.sessions = stats.sessions.saturating_add(1);
        stats.gates = stats.gates.saturating_add(count.0);
        stats.entries = stats.entries.saturating_add(count.1);
    }
    out.flush()
        .map_err(|error| StoreError::Backend(format!("flush stdout: {error}")))?;
    Ok(stats)
}

async fn select_sessions(
    host: &Arc<Sqlite>,
    filter: Option<&str>,
) -> Result<Vec<String>, StoreError> {
    let stmt = [SqlStatement {
        sql: "SELECT id FROM mws_root ORDER BY slot",
        params: Vec::new(),
    }];
    let rows = host.run(SqlAccess::Read, "log_dump_sessions", &stmt).await?;
    let all: Vec<String> = rows
        .into_iter()
        .flatten()
        .filter_map(|row| row.into_iter().next().flatten())
        .collect();
    let Some(query) = filter else {
        return Ok(all);
    };
    if let Some(exact) = all.iter().find(|id| id.as_str() == query) {
        return Ok(vec![exact.clone()]);
    }
    let prefixed: Vec<String> = all
        .into_iter()
        .filter(|id| id.starts_with(query))
        .collect();
    match prefixed.len() {
        0 => Err(StoreError::Backend(format!(
            "session '{query}' was not found in the gate log"
        ))),
        1 => Ok(prefixed),
        count => Err(StoreError::Backend(format!(
            "session prefix '{query}' matched {count} sessions"
        ))),
    }
}

struct GateCollector {
    session_key: u64,
    gates: Vec<Decoded>,
    chunks: BTreeMap<Hash, Vec<u8>>,
}

impl LiveSink for GateCollector {
    fn head(&mut self, _head: Head) -> Result<(), StoreError> {
        Ok(())
    }

    fn gate(&mut self, _seq: u64, record: &[u8]) -> Result<(), StoreError> {
        let decoded = decode(self.session_key, record)
            .map_err(|error| StoreError::Backend(format!("decode gate: {error}")))?;
        self.gates.push(decoded);
        Ok(())
    }

    fn chunk(&mut self, key: ChunkKey, body: &[u8]) -> Result<(), StoreError> {
        self.chunks.insert(key.hash, body.to_vec());
        Ok(())
    }
}

struct ChunkCollector {
    chunks: BTreeMap<Hash, Vec<u8>>,
}

impl ChunkSink for ChunkCollector {
    fn chunk(&mut self, key: ChunkKey, body: &[u8]) -> Result<(), StoreError> {
        self.chunks.insert(key.hash, body.to_vec());
        Ok(())
    }
}

async fn dump_session(
    gates: &SqlGates<Sqlite>,
    session_id: &str,
    out: &mut (dyn Write + Send),
) -> Result<(u64, u64), StoreError> {
    const DUMP_BATCH: u64 = 64;
    let session = Session::new(session_id);
    let mut resolved: BTreeMap<(u64, u64), Vec<u8>> = BTreeMap::new();
    let mut tools: Vec<String> = Vec::new();
    let mut total_gates = 0_u64;
    let mut total_entries = 0_u64;
    let mut after = 0_u64;
    loop {
        let mut collector = GateCollector {
            session_key: session.key(),
            gates: Vec::new(),
            chunks: BTreeMap::new(),
        };
        gates
            .gates_after(&session, after, DUMP_BATCH, &mut collector)
            .await?;
        let Some(first) = collector.gates.first().map(|gate| gate.header.seq) else {
            break;
        };
        let missing = collect_missing_chunks(&collector.gates, &collector.chunks);
        if !missing.is_empty() {
            let mut fetched = ChunkCollector {
                chunks: std::mem::take(&mut collector.chunks),
            };
            if let Err(error) = gates.chunks(&session, &missing, &mut fetched).await {
                match gates.tip(&session).await? {
                    Some(tip) if tip.head.root > first => {
                        after = tip.head.root - 1;
                        continue;
                    }
                    _ => return Err(error),
                }
            }
            collector.chunks = fetched.chunks;
        }
        for gate in &collector.gates {
            after = after.max(gate.header.seq);
        }
        let (g, e) = write_session_entries(
            session_id,
            &collector.gates,
            &collector.chunks,
            &mut resolved,
            &mut tools,
            out,
        )?;
        total_gates = total_gates.saturating_add(g);
        total_entries = total_entries.saturating_add(e);
    }
    Ok((total_gates, total_entries))
}

fn collect_missing_chunks(
    gates: &[Decoded],
    loaded: &BTreeMap<Hash, Vec<u8>>,
) -> Vec<ChunkKey> {
    let mut keys = Vec::new();
    for gate in gates {
        let mut ord = 0_u32;
        for entry in &gate.entries {
            let Some(Content::Chunks { chunks, .. }) = entry.content() else {
                continue;
            };
            for chunk in chunks {
                if !loaded.contains_key(&chunk.hash) {
                    keys.push(ChunkKey {
                        seq: gate.header.seq,
                        ord,
                        hash: chunk.hash,
                    });
                }
                ord = ord.saturating_add(1);
            }
        }
    }
    keys
}

fn write_session_entries(
    session_id: &str,
    gates: &[Decoded],
    chunks: &BTreeMap<Hash, Vec<u8>>,
    resolved: &mut BTreeMap<(u64, u64), Vec<u8>>,
    tools: &mut Vec<String>,
    out: &mut dyn Write,
) -> Result<(u64, u64), StoreError> {
    let mut gate_count = 0_u64;
    let mut entry_count = 0_u64;
    for gate in gates {
        gate_count = gate_count.saturating_add(1);
        for (idx, entry) in gate.entries.iter().enumerate() {
            let entry_index = idx as u64;
            if let Entry::Tools(names) = entry {
                *tools = names.clone();
            }
            let payload = format_entry(
                gate.header.seq,
                entry_index,
                gate.compressed,
                entry,
                chunks,
                resolved,
                tools,
            );
            let line = json!({
                "session": session_id,
                "seq": gate.header.seq,
                "epoch": gate.header.epoch,
                "turn": gate.header.turn,
                "gate_kind": gate_kind_name(gate.header.kind),
                "entry_index": entry_index,
                "kind": entry_kind_name(entry),
                "entry": payload,
            });
            serde_json::to_writer(&mut *out, &line)
                .map_err(|error| StoreError::Backend(format!("write jsonl: {error}")))?;
            out.write_all(b"\n")
                .map_err(|error| StoreError::Backend(format!("write newline: {error}")))?;
            entry_count = entry_count.saturating_add(1);
        }
    }
    Ok((gate_count, entry_count))
}

fn format_entry(
    seq: u64,
    entry_index: u64,
    compressed: Option<u64>,
    entry: &Entry,
    chunks: &BTreeMap<Hash, Vec<u8>>,
    resolved: &mut BTreeMap<(u64, u64), Vec<u8>>,
    tools: &[String],
) -> Value {
    match entry {
        Entry::Input { class, id, content } => json!({
            "class": input_class_name(*class),
            "id": hex_bytes(id),
            "content": format_content(seq, entry_index, compressed, content, chunks, resolved),
        }),
        Entry::Output { call, blocks } => json!({
            "call": call,
            "blocks": blocks.iter().map(|block| format_block(block, tools)).collect::<Vec<_>>(),
        }),
        Entry::Result {
            call,
            block,
            status,
            content,
        } => json!({
            "call": call,
            "block": block,
            "status": status_name(*status),
            "content": format_content(seq, entry_index, compressed, content, chunks, resolved),
        }),
        Entry::Template(digest) => json!({ "digest": hex_bytes(digest) }),
        Entry::Value { what, bytes } => json!({
            "what": value_kind_name(*what),
            "value": format_bytes(bytes),
        }),
        Entry::Summary(content) => json!({
            "content": format_content(seq, entry_index, compressed, content, chunks, resolved),
        }),
        Entry::Seen(ids) => json!({
            "seen": ids
                .iter()
                .map(|(turn, id)| json!({ "turn": turn, "id": hex_bytes(id) }))
                .collect::<Vec<_>>(),
        }),
        Entry::Close(outcome) => json!({ "outcome": outcome_name(*outcome) }),
        Entry::Tools(names) => json!({ "tools": names }),
    }
}

fn format_content(
    seq: u64,
    entry_index: u64,
    compressed: Option<u64>,
    content: &Content,
    chunks: &BTreeMap<Hash, Vec<u8>>,
    resolved: &mut BTreeMap<(u64, u64), Vec<u8>>,
) -> Value {
    match content {
        Content::Inline(bytes) => {
            resolved.insert((seq, entry_index), bytes.clone());
            format_bytes(bytes)
        }
        Content::Chunks { total, chunks: refs } => {
            let mut combined = Vec::with_capacity((*total).min(16 * 1024 * 1024) as usize);
            let mut complete = true;
            for chunk in refs {
                match chunks.get(&chunk.hash) {
                    Some(body) => {
                        let row = ChunkRow {
                            hash: chunk.hash,
                            body: body.clone(),
                        };
                        match chunk_body(&row, compressed) {
                            Ok(plain) => combined.extend_from_slice(&plain),
                            Err(_) => complete = false,
                        }
                    }
                    None => complete = false,
                }
            }
            if complete {
                resolved.insert((seq, entry_index), combined.clone());
                format_bytes(&combined)
            } else {
                json!({ "missing_chunks": true, "total_bytes": total })
            }
        }
        Content::Same {
            seq: ref_seq,
            entry: ref_entry,
        } => match resolved.get(&(*ref_seq, *ref_entry)) {
            Some(bytes) => format_bytes(bytes),
            None => json!({ "same_as": { "seq": ref_seq, "entry": ref_entry } }),
        },
        Content::Workspace {
            manifest,
            path,
            hash,
            len,
        } => json!({
            "workspace": {
                "manifest": hex_bytes(manifest),
                "path": path,
                "hash": hex_bytes(hash),
                "len": len,
            }
        }),
    }
}

fn format_block(block: &Block, tools: &[String]) -> Value {
    match block {
        Block::Text(text) => json!({ "type": "text", "text": text }),
        Block::ToolUse { id, tool, input } => {
            let name = tools.get(*tool as usize).cloned();
            let parsed = serde_json::from_slice::<Value>(input)
                .unwrap_or_else(|_| format_bytes(input));
            json!({
                "type": "tool_use",
                "id": id,
                "tool": name,
                "tool_index": tool,
                "input": parsed,
            })
        }
        Block::Thinking { text, signature } => json!({
            "type": "thinking",
            "text": text,
            "signature_bytes": signature.len(),
        }),
        Block::Redacted(bytes) => json!({ "type": "redacted", "bytes": bytes.len() }),
        Block::Native(bytes) => json!({ "type": "native", "value": format_bytes(bytes) }),
        Block::Retrieve(bytes) => json!({ "type": "retrieve", "value": format_bytes(bytes) }),
    }
}

fn format_bytes(bytes: &[u8]) -> Value {
    match std::str::from_utf8(bytes) {
        Ok(text) => Value::String(text.to_owned()),
        Err(_) => json!({ "hex": hex_bytes(bytes), "len": bytes.len() }),
    }
}

fn hex_bytes(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 15)]));
    }
    out
}

pub fn resolve_db_and_session(
    home: &Path,
    target: Option<&str>,
    session: Option<String>,
) -> DumpOptions {
    let default_db = home.join(crate::GATES);
    let Some(target) = target else {
        return DumpOptions {
            db: default_db,
            session,
        };
    };
    let candidate = PathBuf::from(target);
    if candidate.is_file() {
        return DumpOptions {
            db: candidate,
            session,
        };
    }
    if candidate.is_dir() && candidate.join(crate::GATES).is_file() {
        return DumpOptions {
            db: candidate.join(crate::GATES),
            session,
        };
    }
    DumpOptions {
        db: default_db,
        session: session.or_else(|| Some(target.to_owned())),
    }
}

const fn gate_kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Effect => "effect",
        Kind::Reply => "reply",
        Kind::Compaction => "compaction",
        Kind::AtRisk => "at_risk",
    }
}

const fn entry_kind_name(entry: &Entry) -> &'static str {
    match entry {
        Entry::Input { .. } => "input",
        Entry::Output { .. } => "output",
        Entry::Result { .. } => "result",
        Entry::Template(_) => "template",
        Entry::Value { .. } => "value",
        Entry::Summary(_) => "summary",
        Entry::Seen(_) => "seen",
        Entry::Close(_) => "close",
        Entry::Tools(_) => "tools",
    }
}

const fn input_class_name(class: InputClass) -> &'static str {
    match class {
        InputClass::Prompt => "prompt",
        InputClass::Steer => "steer",
        InputClass::Edit => "edit",
        InputClass::Harness => "harness",
        InputClass::AgentMessage => "agent_message",
    }
}

const fn status_name(status: Status) -> &'static str {
    match status {
        Status::Ok => "ok",
        Status::Error => "error",
        Status::Unknown => "unknown",
        Status::NotRun => "not_run",
    }
}

const fn value_kind_name(kind: ValueKind) -> &'static str {
    match kind {
        ValueKind::Time => "time",
        ValueKind::Id => "id",
        ValueKind::Route => "route",
        ValueKind::ContextNotice => "context_notice",
        ValueKind::TurnCost => "turn_cost",
    }
}

const fn outcome_name(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Completed => "completed",
        Outcome::Failed => "failed",
        Outcome::Cancelled => "cancelled",
        Outcome::Interrupted => "interrupted",
    }
}

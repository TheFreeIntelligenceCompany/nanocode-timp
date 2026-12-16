use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use nanocode_digest::blake3;
use nanocode_durability_core::{
    Settle, Sql, SqlAccess, SqlDialect, SqlParam, SqlQuery, SqlRow, SqlSink, SqlStatement,
    StoreError, StoreFuture,
};
use nanocode_gatelog::{
    self as gatelog, AtRisk, Block, Call, ChunkKey, ChunkSink, Codec, Content, Dictionary, Effect,
    Encoded, Entry, GateError, GateStore, Hash, Head, InputClass, Level, LiveSink, MemoryGates,
    Outcome, Session, Status, ThinkingRetention, Tip, ValueKind,
};
use nanocode_gates::{GateSession, Policy, Window};
use nanocode_sync::{Atom, block_on};
use serde::{Deserialize, Serialize};

use super::{Family, filler};
use crate::writeset::real_shard::GoldenShard;

pub(super) const FAMILY: Family = Family {
    name: gatelog::formats::FAMILY,
    versions,
    write,
    read,
};

pub(super) const LOG: Family = Family {
    name: gatelog::formats::LOG_FAMILY,
    versions: log_versions,
    write: log_write,
    read: log_read,
};

const SESSIONS: [(&str, Coding); 2] = [
    ("golden-gatelog-plain", Coding::Plain),
    ("golden-gatelog-zstd", Coding::Zstd),
];
const ZSTD_LEVEL: i32 = 3;
const SEEN_TURNS: u64 = 4;
const TURNS: u64 = 11;
const COMPACT_AFTER: u64 = 5;
const WIDE_RESULT_TURN: u64 = 7;
const WIDE_PROMPT_TURN: u64 = 8;
const WIDE_BYTES: usize = gatelog::WHOLE_MAX + 2 * gatelog::CHUNK_MIN;
const SAME_BYTES: usize = 2 * gatelog::INLINE_MAX;
const SAME_EVERY: u64 = 3;
const TEMPLATE_EVERY: u64 = 4;
const VALUE_EVERY: u64 = 3;
const TEMPLATE_BODY: &[u8] = b"golden gatelog template";
const SUMMARY: &[u8] = b"golden gatelog summary of the turns before the compaction";
const READ_ONLY: &str = "a frozen gate log image is read only";

#[derive(Clone, Copy)]
enum Coding {
    Plain,
    Zstd,
}

impl Coding {
    fn codec(self) -> Result<Codec, String> {
        Ok(match self {
            Self::Plain => Codec::Plain,
            Self::Zstd => Codec::Zstd {
                level: Level::new(ZSTD_LEVEL).ok_or("zstd takes level 3")?,
                dictionary: Dictionary::NONE,
            },
        })
    }
}

fn released(releases: Vec<(u8, Option<&'static str>)>) -> Vec<String> {
    releases
        .into_iter()
        .filter(|(_, release)| release.is_some())
        .map(|(format, _)| format.to_string())
        .collect()
}

fn versions() -> Vec<String> {
    released(gatelog::formats::releases())
}

fn log_versions() -> Vec<String> {
    released(gatelog::formats::log_releases())
}

fn failed(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn digest(bytes: &[u8]) -> String {
    blake3(bytes).to_hex().as_str().to_owned()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Result<Vec<u8>, String> {
    if !text.len().is_multiple_of(2) {
        return Err(format!("{text} has an odd number of hex digits"));
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).map_err(failed))
        .collect()
}

fn policy(coding: Coding) -> Result<Policy, String> {
    Ok(Policy {
        codec: coding.codec()?,
        at_risk: AtRisk { max: None },
        seen: Window::Turns(SEEN_TURNS),
        thinking: ThinkingRetention::Session,
    })
}

fn client(name: &str, number: u64) -> gatelog::ClientId {
    let mut id = [0; gatelog::ID_BYTES];
    id.copy_from_slice(
        &blake3(format!("{name} {number}").as_bytes()).as_bytes()[..gatelog::ID_BYTES],
    );
    id
}

fn wide(number: u64, label: &str, bytes: usize) -> Vec<u8> {
    filler(number, label, bytes).into_bytes()
}

const fn class(turn: u64) -> InputClass {
    match turn % 6 {
        2 => InputClass::Harness,
        4 => InputClass::AgentMessage,
        _ => InputClass::Prompt,
    }
}

async fn session_written(
    store: Arc<dyn GateStore>,
    name: &str,
    coding: Coding,
    tabled: bool,
) -> Result<(), String> {
    let mut session = GateSession::open(store, Session::new(name), policy(coding)?)
        .await
        .map_err(failed)?;
    if tabled {
        let names = TOOL_TABLE.map(str::to_owned).to_vec();
        session
            .tool_table(&nanocode_gates::Messages::new(names))
            .map_err(failed)?;
    }
    let template = gatelog::hash(TEMPLATE_BODY);
    for turn in 0..TURNS {
        let prompt = if turn == WIDE_PROMPT_TURN {
            wide(WIDE_RESULT_TURN, "golden gatelog wide", WIDE_BYTES)
        } else {
            format!("golden gatelog prompt {turn}").into_bytes()
        };
        session
            .input(class(turn), client(name, turn), &prompt)
            .map_err(failed)?;
        if turn % TEMPLATE_EVERY == 0 {
            session
                .template(template, TEMPLATE_BODY)
                .await
                .map_err(failed)?;
        }
        if turn % VALUE_EVERY == 1 {
            session
                .value(ValueKind::Time, (turn * 1_000).to_be_bytes().to_vec())
                .map_err(failed)?;
        }
        let mut blocks = Vec::new();
        if turn % 2 == 0 {
            blocks.push(Block::Thinking {
                text: format!("golden gatelog thinking {turn}"),
                signature: client(name, turn + TURNS).to_vec(),
            });
        }
        blocks.push(Block::Text(format!("golden gatelog answer {turn}")));
        let tool = turn % 3 != 2;
        if tool {
            blocks.push(Block::ToolUse {
                id: format!("call-{turn}"),
                tool: turn % 2,
                input: format!("{{\"turn\":{turn}}}").into_bytes(),
            });
        }
        let block = (blocks.len() - 1) as u64;
        session.output(0, blocks, 0, true).await.map_err(failed)?;
        if tool {
            session
                .batch(vec![Call {
                    call: 0,
                    block,
                    effect: Effect::External,
                }])
                .await
                .map_err(failed)?;
            if turn + 1 == TURNS {
                return Ok(());
            }
            let (status, result) = if turn == WIDE_RESULT_TURN {
                (
                    Status::Ok,
                    wide(WIDE_RESULT_TURN, "golden gatelog wide", WIDE_BYTES),
                )
            } else if turn % SAME_EVERY == 0 {
                (Status::Ok, wide(0, "golden gatelog same", SAME_BYTES))
            } else {
                (
                    Status::Error,
                    format!("golden gatelog tool error {turn}").into_bytes(),
                )
            };
            session.result(0, block, status, &result).map_err(failed)?;
        }
        session
            .output(
                1,
                vec![Block::Text(format!("golden gatelog done {turn}"))],
                0,
                true,
            )
            .await
            .map_err(failed)?;
        session.reply(Outcome::Completed).await.map_err(failed)?;
        session.published().map_err(failed)?;
        if turn == COMPACT_AFTER {
            session
                .compact(template, SUMMARY, Vec::new())
                .await
                .map_err(failed)?;
        }
    }
    Ok(())
}

fn sessions_written(store: &Arc<dyn GateStore>) -> Result<(), String> {
    for (name, coding) in SESSIONS {
        block_on(session_written(Arc::clone(store), name, coding, false))?;
    }
    Ok(())
}

const TOOL_TABLE: [&str; 2] = ["golden_read", "golden_write"];

fn sessions_tabled(store: &Arc<dyn GateStore>) -> Result<(), String> {
    SESSIONS.iter().try_for_each(|(name, coding)| {
        block_on(session_written(Arc::clone(store), name, *coding, true))
    })
}

struct Chunks(Vec<(ChunkKey, Vec<u8>)>);

impl ChunkSink for Chunks {
    fn chunk(&mut self, key: ChunkKey, body: &[u8]) -> Result<(), StoreError> {
        self.0.push((key, body.to_vec()));
        Ok(())
    }
}

fn content(content: &Content) -> String {
    match content {
        Content::Inline(bytes) => format!("inline {} {}", bytes.len(), digest(bytes)),
        Content::Chunks { total, chunks } => format!(
            "chunks {total} {}",
            chunks
                .iter()
                .map(|chunk| format!("{}:{}", hex(&chunk.hash), chunk.len))
                .collect::<Vec<_>>()
                .join(" ")
        ),
        Content::Same { seq, entry } => format!("same {seq}.{entry}"),
        Content::Workspace {
            manifest,
            path,
            hash,
            len,
        } => format!("workspace {} {path} {} {len}", hex(manifest), hex(hash)),
    }
}

fn block(block: &Block) -> String {
    match block {
        Block::Text(text) => format!("text {} {}", text.len(), digest(text.as_bytes())),
        Block::ToolUse { id, tool, input } => {
            format!("tool_use {id} {tool} {} {}", input.len(), digest(input))
        }
        Block::Thinking { text, signature } => format!(
            "thinking {} {} {}",
            text.len(),
            digest(text.as_bytes()),
            hex(signature)
        ),
        Block::Redacted(bytes) => format!("redacted {} {}", bytes.len(), digest(bytes)),
        Block::Native(bytes) => format!("native {} {}", bytes.len(), digest(bytes)),
        Block::Retrieve(bytes) => format!("retrieve {} {}", bytes.len(), digest(bytes)),
    }
}

fn entry(entry: &Entry) -> String {
    match entry {
        Entry::Input {
            class,
            id,
            content: body,
        } => format!("input {class:?} {} {}", hex(id), content(body)),
        Entry::Output { call, blocks } => format!(
            "output {call} [{}]",
            blocks.iter().map(block).collect::<Vec<_>>().join(", ")
        ),
        Entry::Result {
            call,
            block,
            status,
            content: body,
        } => format!("result {call}.{block} {status:?} {}", content(body)),
        Entry::Template(digest) => format!("template {}", hex(digest)),
        Entry::Value { what, bytes } => format!("value {what:?} {}", hex(bytes)),
        Entry::Summary(body) => format!("summary {}", content(body)),
        Entry::Seen(ids) => format!(
            "seen {}",
            ids.iter()
                .map(|(turn, id)| format!("{turn}:{}", hex(id)))
                .collect::<Vec<_>>()
                .join(" ")
        ),
        Entry::Close(outcome) => format!("close {outcome:?}"),
        Entry::Tools(names) => format!("tools {}", names.join(" ")),
    }
}

async fn session_read(
    store: Arc<dyn GateStore>,
    name: &str,
    coding: Coding,
    lines: &mut Vec<String>,
) -> Result<(), String> {
    let session = GateSession::read(Arc::clone(&store), Session::new(name), policy(coding)?)
        .await
        .map_err(failed)?;
    let live = session.live().map_err(failed)?;
    let head = live.head();
    lines.push(format!(
        "session {name} epoch {} last {} root {}",
        head.epoch, head.last, head.root
    ));
    for gate in live.gates().iter() {
        lines.push(format!(
            "gate {} {:?} epoch {} turn {} compressed {:?}",
            gate.seq, gate.kind, gate.epoch, gate.turn, gate.compressed
        ));
    }
    let mut keys = BTreeSet::new();
    let mut templates = BTreeSet::new();
    for live_entry in live.entries() {
        lines.push(format!(
            "entry {}.{} turn {} {}",
            live_entry.at.seq,
            live_entry.at.entry,
            live_entry.turn,
            entry(&live_entry.entry)
        ));
        if let Some(Content::Chunks { chunks, .. }) = live_entry.entry.content() {
            for chunk in chunks {
                keys.insert(
                    live.chunk(&chunk.hash).ok_or_else(|| {
                        format!("{name} has no chunk row for {}", hex(&chunk.hash))
                    })?,
                );
            }
        }
        if let Entry::Template(digest) = &live_entry.entry {
            templates.insert(*digest);
        }
    }
    templates.extend(live.template());
    lines.push(format!(
        "open {:?} seen {} template {}",
        live.open_calls(),
        live.seen_ids().len(),
        live.template()
            .map_or_else(|| "none".to_owned(), |digest| hex(&digest))
    ));
    let keys: Vec<ChunkKey> = keys.into_iter().collect();
    let mut chunks = Chunks(Vec::new());
    session.chunks(&keys, &mut chunks).await.map_err(failed)?;
    for (key, body) in chunks.0 {
        lines.push(format!(
            "chunk {}.{} {} stored {} {}",
            key.seq,
            key.ord,
            hex(&key.hash),
            body.len(),
            digest(&body)
        ));
    }
    for template in templates {
        let body = store
            .template(&template)
            .await
            .map_err(failed)?
            .ok_or_else(|| format!("{name} names template {} with no body", hex(&template)))?;
        lines.push(format!(
            "template_body {} {} {}",
            hex(&template),
            body.len(),
            digest(&body)
        ));
    }
    Ok(())
}

fn reading(family: &str, version: &str, store: &Arc<dyn GateStore>) -> Result<String, String> {
    let mut lines = vec![format!("{family} {version}")];
    for (name, coding) in SESSIONS {
        block_on(session_read(Arc::clone(store), name, coding, &mut lines))?;
    }
    Ok(lines.join("\n") + "\n")
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct FrozenGate {
    seq: u64,
    body: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct FrozenChunk {
    seq: u64,
    ord: u32,
    hash: String,
    body: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct FrozenSession {
    id: String,
    epoch: u64,
    last: u64,
    root: u64,
    gates: Vec<FrozenGate>,
    chunks: Vec<FrozenChunk>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct FrozenTemplate {
    digest: String,
    body: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Image {
    sessions: Vec<FrozenSession>,
    templates: Vec<FrozenTemplate>,
}

fn template_kept(image: &mut Image, digest: &Hash, body: &[u8]) {
    let digest = hex(digest);
    if !image.templates.iter().any(|known| known.digest == digest) {
        image.templates.push(FrozenTemplate {
            digest,
            body: hex(body),
        });
    }
}

struct Capture {
    inner: MemoryGates,
    image: Atom<Image>,
}

impl Capture {
    fn kept(&self, session: &Session, head: Head, gate: &Encoded, uploads: &[(Hash, &[u8])]) {
        self.image.update(|image| {
            for (digest, body) in uploads {
                template_kept(image, digest, body);
            }
            let at = match image
                .sessions
                .iter()
                .position(|known| known.id == session.id())
            {
                Some(at) => at,
                None => {
                    image.sessions.push(FrozenSession {
                        id: session.id().to_owned(),
                        ..FrozenSession::default()
                    });
                    image.sessions.len() - 1
                }
            };
            let frozen = &mut image.sessions[at];
            frozen.epoch = head.epoch;
            frozen.last = head.last;
            frozen.root = head.root;
            frozen.gates.push(FrozenGate {
                seq: gate.header.seq,
                body: hex(&gate.bytes),
            });
            for (ord, row) in gate.chunks.iter().enumerate() {
                frozen.chunks.push(FrozenChunk {
                    seq: gate.header.seq,
                    ord: ord as u32,
                    hash: hex(&row.hash),
                    body: hex(&row.body),
                });
            }
        });
    }
}

impl GateStore for Capture {
    fn claim<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Head, StoreError>> {
        self.inner.claim(session)
    }

    fn tip<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Option<Tip>, StoreError>> {
        self.inner.tip(session)
    }

    fn append<'a>(
        &'a self,
        session: &'a Session,
        head: Head,
        gate: &'a Encoded,
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        self.append_templated(session, head, gate, &[], &[])
    }

    fn append_templated<'a>(
        &'a self,
        session: &'a Session,
        head: Head,
        gate: &'a Encoded,
        templates: &'a [Hash],
        uploads: &'a [(Hash, &'a [u8])],
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        Box::pin(async move {
            let next = self
                .inner
                .append_templated(session, head, gate, templates, uploads)
                .await?;
            self.kept(session, next, gate, uploads);
            Ok(next)
        })
    }

    fn live<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        self.inner.live(session, sink)
    }

    fn chunks<'a>(
        &'a self,
        session: &'a Session,
        keys: &'a [ChunkKey],
        sink: &'a mut dyn ChunkSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.inner.chunks(session, keys, sink)
    }

    fn template<'a>(
        &'a self,
        digest: &'a Hash,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        self.inner.template(digest)
    }

    fn put_template<'a>(
        &'a self,
        digest: &'a Hash,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            self.inner.put_template(digest, body).await?;
            self.image
                .update(|image| template_kept(image, digest, body));
            Ok(())
        })
    }
}

struct Frozen {
    image: Image,
}

impl Frozen {
    fn session(&self, session: &Session) -> Result<&FrozenSession, StoreError> {
        self.image
            .sessions
            .iter()
            .find(|frozen| frozen.id == session.id())
            .ok_or_else(|| StoreError::NotCommitted(format!("no session {}", session.id())))
    }
}

fn frozen_bytes(text: &str) -> Result<Vec<u8>, StoreError> {
    unhex(text).map_err(StoreError::Backend)
}

const fn frozen_head(frozen: &FrozenSession) -> Head {
    Head {
        epoch: frozen.epoch,
        last: frozen.last,
        root: frozen.root,
        deferred_base: 0,
    }
}

impl GateStore for Frozen {
    fn claim<'a>(&'a self, _session: &'a Session) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(async move { Err(StoreError::Backend(READ_ONLY.to_owned())) })
    }

    fn tip<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Option<Tip>, StoreError>> {
        Box::pin(async move {
            Ok(Some(Tip {
                head: frozen_head(self.session(session)?),
                check: None,
            }))
        })
    }

    fn append<'a>(
        &'a self,
        _session: &'a Session,
        _head: Head,
        _gate: &'a Encoded,
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        Box::pin(async move {
            Err(GateError::Backend(StoreError::Backend(
                READ_ONLY.to_owned(),
            )))
        })
    }

    fn live<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(async move {
            let frozen = self.session(session)?;
            let head = frozen_head(frozen);
            sink.head(head)?;
            for gate in frozen
                .gates
                .iter()
                .filter(|gate| gate.seq >= head.first() && gate.seq <= head.last)
            {
                sink.gate(gate.seq, &frozen_bytes(&gate.body)?)?;
            }
            Ok(head)
        })
    }

    fn chunks<'a>(
        &'a self,
        session: &'a Session,
        keys: &'a [ChunkKey],
        sink: &'a mut dyn ChunkSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let frozen = self.session(session)?;
            for key in keys {
                let chunk = frozen
                    .chunks
                    .iter()
                    .find(|chunk| chunk.seq == key.seq && chunk.ord == key.ord)
                    .ok_or_else(|| StoreError::NotCommitted("a chunk row is missing".to_owned()))?;
                if frozen_bytes(&chunk.hash)? != key.hash {
                    return Err(StoreError::Backend(
                        "a chunk row holds another hash".to_owned(),
                    ));
                }
                sink.chunk(*key, &frozen_bytes(&chunk.body)?)?;
            }
            Ok(())
        })
    }

    fn template<'a>(
        &'a self,
        digest: &'a Hash,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        Box::pin(async move {
            let digest = hex(digest);
            self.image
                .templates
                .iter()
                .find(|template| template.digest == digest)
                .map(|template| frozen_bytes(&template.body))
                .transpose()
        })
    }

    fn put_template<'a>(
        &'a self,
        _digest: &'a Hash,
        _body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move { Err(StoreError::Backend(READ_ONLY.to_owned())) })
    }
}

fn json<T: Serialize>(value: &T) -> Result<Vec<u8>, String> {
    let mut bytes = serde_json::to_vec_pretty(value).map_err(failed)?;
    bytes.push(b'\n');
    Ok(bytes)
}

fn write(version: &str) -> Result<Vec<u8>, String> {
    if !versions().iter().any(|known| known == version) {
        return Err(format!("no writer writes gatelog {version}"));
    }
    let capture = Arc::new(Capture {
        inner: MemoryGates::new(),
        image: Atom::new(Image::default()),
    });
    let store = Arc::clone(&capture) as Arc<dyn GateStore>;
    if version == gatelog::formats::BASE_VERSION.to_string() {
        sessions_written(&store)?;
    } else {
        sessions_tabled(&store)?;
    }
    json(&*capture.image.get())
}

fn read(version: &str, bytes: &[u8]) -> Result<String, String> {
    let image: Image = serde_json::from_slice(bytes).map_err(failed)?;
    let store: Arc<dyn GateStore> = Arc::new(Frozen { image });
    reading(gatelog::formats::FAMILY, version, &store)
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct LogRow {
    session: i64,
    seq: i64,
    body: String,
    templates: Option<Vec<String>>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct LogChunk {
    session: i64,
    seq: i64,
    ord: i64,
    hash: String,
    body: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct LogOwner {
    session: i64,
    epoch: i64,
    id: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct LogTables {
    formats: BTreeMap<String, i64>,
    owners: Vec<LogOwner>,
    log: Vec<LogRow>,
    bases: Vec<(i64, i64)>,
    chunks: Vec<LogChunk>,
    templates: Vec<FrozenTemplate>,
}

type Templates = Option<Vec<Vec<u8>>>;

#[derive(Clone, Default)]
struct Tables {
    formats: BTreeMap<String, i64>,
    owners: BTreeMap<i64, (i64, String)>,
    log: BTreeMap<(i64, i64), (Vec<u8>, Templates)>,
    bases: BTreeSet<(i64, i64)>,
    chunks: BTreeMap<(i64, i64, i64), (Vec<u8>, Vec<u8>)>,
    templates: BTreeMap<Vec<u8>, Vec<u8>>,
}

impl Tables {
    fn frozen(&self) -> LogTables {
        LogTables {
            formats: self.formats.clone(),
            owners: self
                .owners
                .iter()
                .map(|(session, (epoch, id))| LogOwner {
                    session: *session,
                    epoch: *epoch,
                    id: id.clone(),
                })
                .collect(),
            log: self
                .log
                .iter()
                .map(|((session, seq), (body, templates))| LogRow {
                    session: *session,
                    seq: *seq,
                    body: hex(body),
                    templates: templates
                        .as_ref()
                        .map(|templates| templates.iter().map(|digest| hex(digest)).collect()),
                })
                .collect(),
            bases: self.bases.iter().copied().collect(),
            chunks: self
                .chunks
                .iter()
                .map(|((session, seq, ord), (hash, body))| LogChunk {
                    session: *session,
                    seq: *seq,
                    ord: *ord,
                    hash: hex(hash),
                    body: hex(body),
                })
                .collect(),
            templates: self
                .templates
                .iter()
                .map(|(digest, body)| FrozenTemplate {
                    digest: hex(digest),
                    body: hex(body),
                })
                .collect(),
        }
    }

    fn thawed(frozen: LogTables) -> Result<Self, String> {
        let mut tables = Self {
            formats: frozen.formats,
            bases: frozen.bases.into_iter().collect(),
            ..Self::default()
        };
        for owner in frozen.owners {
            tables.owners.insert(owner.session, (owner.epoch, owner.id));
        }
        for row in frozen.log {
            let templates = row
                .templates
                .map(|templates| {
                    templates
                        .iter()
                        .map(|digest| unhex(digest))
                        .collect::<Result<Vec<_>, _>>()
                })
                .transpose()?;
            tables
                .log
                .insert((row.session, row.seq), (unhex(&row.body)?, templates));
        }
        for chunk in frozen.chunks {
            tables.chunks.insert(
                (chunk.session, chunk.seq, chunk.ord),
                (unhex(&chunk.hash)?, unhex(&chunk.body)?),
            );
        }
        for template in frozen.templates {
            tables
                .templates
                .insert(unhex(&template.digest)?, unhex(&template.body)?);
        }
        Ok(tables)
    }

    fn last(&self, session: i64) -> i64 {
        self.log
            .range((session, i64::MIN)..=(session, i64::MAX))
            .next_back()
            .map_or(0, |((_, seq), _)| *seq)
    }

    fn root(&self, session: i64) -> i64 {
        self.bases
            .range((session, i64::MIN)..=(session, i64::MAX))
            .next_back()
            .map_or(0, |(_, seq)| *seq)
    }
}

type Cell = Option<Vec<u8>>;

fn int(value: i64) -> Cell {
    Some(value.to_be_bytes().to_vec())
}

fn param_int(params: &[SqlParam<'_>], at: usize) -> Result<i64, StoreError> {
    match params.get(at) {
        Some(SqlParam::Int(value)) => Ok(*value),
        other => Err(StoreError::Backend(format!(
            "the log sends {other:?} for an integer"
        ))),
    }
}

fn param_text<'p>(params: &'p [SqlParam<'_>], at: usize) -> Result<&'p str, StoreError> {
    match params.get(at) {
        Some(SqlParam::Text(text)) => Ok(text),
        other => Err(StoreError::Backend(format!(
            "the log sends {other:?} for text"
        ))),
    }
}

fn param_bytes(params: &[SqlParam<'_>], at: usize) -> Result<Vec<u8>, StoreError> {
    match params.get(at) {
        Some(SqlParam::Bytes(bytes)) => Ok(bytes.to_vec()),
        other => Err(StoreError::Backend(format!(
            "the log sends {other:?} for bytes"
        ))),
    }
}

fn param_array(params: &[SqlParam<'_>], at: usize) -> Result<Vec<Vec<u8>>, StoreError> {
    match params.get(at) {
        Some(SqlParam::BytesArray(values)) => {
            Ok(values.iter().map(|value| value.to_vec()).collect())
        }
        other => Err(StoreError::Backend(format!(
            "the log sends {other:?} for a bytea array"
        ))),
    }
}

fn list(text: &str) -> Result<Vec<i64>, StoreError> {
    text.split(',')
        .map(|value| {
            value
                .parse()
                .map_err(|_| StoreError::Backend(format!("{value} is not an integer")))
        })
        .collect()
}

struct LogHost {
    tables: Atom<Tables>,
}

const READ_FORMAT: &str = "SELECT CAST(version AS TEXT) FROM nanocode_formats";
const WRITE_FORMAT: &str = "INSERT INTO nanocode_formats";

impl LogHost {
    fn claimed(tables: &mut Tables, params: &[SqlParam<'_>]) -> Result<Vec<Vec<Cell>>, StoreError> {
        let session = param_int(params, 0)?;
        let id = param_text(params, 1)?;
        let format = param_int(params, 2)?;
        if tables.formats.get(gatelog::formats::LOG_FAMILY) != Some(&format) {
            return Err(StoreError::Backend(format!(
                "mws_log_claim: the gatelog_log format is not {format}"
            )));
        }
        let epoch = match tables.owners.get(&session) {
            None => 1,
            Some((epoch, owner)) if owner == id => epoch + 1,
            Some(_) => return Ok(Vec::new()),
        };
        tables.owners.insert(session, (epoch, id.to_owned()));
        Ok(vec![vec![
            int(epoch),
            int(tables.last(session)),
            int(tables.root(session)),
        ]])
    }

    fn live(tables: &Tables, params: &[SqlParam<'_>]) -> Result<Vec<Vec<Cell>>, StoreError> {
        Self::live_from(tables, params, 0, i64::MAX)
    }

    fn live_from(
        tables: &Tables,
        params: &[SqlParam<'_>],
        after: i64,
        until: i64,
    ) -> Result<Vec<Vec<Cell>>, StoreError> {
        let session = param_int(params, 0)?;
        let Some((epoch, _)) = tables.owners.get(&session) else {
            return Ok(Vec::new());
        };
        let last = tables.last(session);
        let root = tables.root(session);
        let first = root.max(1).max(after + 1);
        let end = last.min(until);
        let mut rows = vec![vec![
            int(*epoch),
            int(last),
            int(root),
            None,
            None,
            None,
            int(0),
            None,
        ]];
        if end < first {
            return Ok(rows);
        }
        let gates: Vec<_> = tables
            .log
            .range((session, first)..=(session, end))
            .collect();
        let named: BTreeSet<&Vec<u8>> = gates
            .iter()
            .filter_map(|(_, (_, templates))| templates.as_ref())
            .flatten()
            .collect();
        for (digest, body) in &tables.templates {
            if named.contains(digest) {
                rows.push(vec![
                    None,
                    None,
                    None,
                    None,
                    Some(body.clone()),
                    Some(digest.clone()),
                    int(1),
                    None,
                ]);
            }
        }
        for ((_, seq, ord), (hash, body)) in tables
            .chunks
            .range((session, first, i64::MIN)..=(session, end, i64::MAX))
        {
            rows.push(vec![
                None,
                None,
                None,
                int(*seq),
                Some(body.clone()),
                Some(hash.clone()),
                int(2),
                int(*ord),
            ]);
        }
        for ((_, seq), (body, _)) in gates {
            rows.push(vec![
                None,
                None,
                None,
                int(*seq),
                Some(body.clone()),
                None,
                int(3),
                None,
            ]);
        }
        Ok(rows)
    }

    fn tip(tables: &Tables, params: &[SqlParam<'_>]) -> Result<Vec<Vec<Cell>>, StoreError> {
        let session = param_int(params, 0)?;
        let Some((epoch, _)) = tables.owners.get(&session) else {
            return Ok(Vec::new());
        };
        let last = tables.last(session);
        let tail = tables
            .log
            .get(&(session, last))
            .map(|(body, _)| body[body.len().saturating_sub(gatelog::CHECK_BYTES)..].to_vec());
        Ok(vec![vec![
            int(*epoch),
            int(last),
            int(tables.root(session)),
            tail,
        ]])
    }

    fn gate(
        tables: &mut Tables,
        sql: &str,
        params: &[SqlParam<'_>],
    ) -> Result<Vec<Vec<Cell>>, StoreError> {
        let session = param_int(params, 0)?;
        let epoch = param_int(params, 1)?;
        let seq = param_int(params, 2)?;
        let simple = params.len() == 4;
        let (deferred, body, hashes, bodies, named, digests, texts) = if simple {
            (
                0,
                param_bytes(params, 3)?,
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )
        } else {
            (
                param_int(params, 3)?,
                param_bytes(params, 4)?,
                param_array(params, 5)?,
                param_array(params, 6)?,
                param_array(params, 7)?,
                param_array(params, 8)?,
                param_array(params, 9)?,
            )
        };
        let held = tables
            .owners
            .get(&session)
            .is_some_and(|(owner, _)| *owner == epoch);
        let landed = held
            && !tables.log.contains_key(&(session, seq))
            && (seq == 1 || tables.log.contains_key(&(session, seq - 1)));
        if !landed {
            return Ok(vec![if simple {
                vec![int(0)]
            } else {
                vec![int(0), int(0), int(0)]
            }]);
        }
        tables
            .log
            .insert((session, seq), (body, (!named.is_empty()).then_some(named)));
        let bases = i64::from(deferred > 0 && tables.bases.insert((session, deferred)));
        if bases == 1 && sql.contains("DELETE FROM mws_log") {
            tables.log.retain(|&(s, q), _| s != session || q >= deferred);
            tables
                .chunks
                .retain(|&(s, q, _), _| s != session || q >= deferred);
            tables
                .bases
                .retain(|&(s, q)| s != session || q >= deferred);
        }
        let chunks = hashes.len() as i64;
        for (ord, (hash, chunk)) in hashes.into_iter().zip(bodies).enumerate() {
            tables
                .chunks
                .insert((session, seq, ord as i64), (hash, chunk));
        }
        for (digest, text) in digests.into_iter().zip(texts) {
            tables.templates.entry(digest).or_insert(text);
        }
        Ok(vec![if simple {
            vec![int(1)]
        } else {
            vec![int(1), int(bases), int(chunks)]
        }])
    }

    fn chunks(tables: &Tables, sql: &str, params: &[SqlParam<'_>]) -> Result<Vec<Vec<Cell>>, StoreError> {
        let session = param_int(params, 0)?;
        let seqs = list(param_text(params, 1)?)?;
        let ords = list(param_text(params, 2)?)?;
        let frame = param_bytes(params, 3)?;
        let mut rows = BTreeMap::new();
        for (seq, ord) in seqs.iter().zip(&ords) {
            if let Some((hash, body)) = tables.chunks.get(&(session, *seq, *ord)) {
                rows.insert((*seq, *ord), (hash, body));
            }
            if let Some((hash, body)) = tables.chunks.get(&(session, *seq, 0))
                && *hash == frame
            {
                rows.insert((*seq, 0), (hash, body));
            }
        }
        let ord_int8 = sql.contains("c.ord::bigint") || sql.contains("CAST(c.ord AS BIGINT)");
        rows.into_iter()
            .map(|((seq, ord), (hash, body))| {
                let ord_cell = if ord_int8 {
                    int(ord)
                } else {
                    let ord32 = i32::try_from(ord)
                        .map_err(|_| StoreError::Backend("chunk ord overflows int4".to_owned()))?;
                    Some(ord32.to_be_bytes().to_vec())
                };
                Ok(vec![int(seq), ord_cell, Some(hash.clone()), Some(body.clone())])
            })
            .collect()
    }

    fn answer(
        &self,
        operation: &str,
        statement: usize,
        sql: &str,
        params: &[SqlParam<'_>],
    ) -> Result<Vec<Vec<Cell>>, StoreError> {
        self.tables.modify(|tables| match (operation, statement) {
            ("mws_log_claim" | "mws_log_open", 0) => Self::claimed(tables, params),
            ("mws_log_live", 0) | ("mws_log_open", 1) => Self::live(tables, params),
            ("mws_log_live_after", 0) => {
                Self::live_from(tables, params, param_int(params, 1)?, i64::MAX)
            }
            ("mws_log_live_range", 0) => {
                Self::live_from(tables, params, param_int(params, 1)?, param_int(params, 2)?)
            }
            ("mws_log_tip", 0) => Self::tip(tables, params),
            (
                "mws_log_snapshot_rows" | "mws_log_snapshot_head" | "mws_log_snapshot_missing",
                _,
            ) => Ok(Vec::new()),
            ("mws_log_snapshot_tip" | "mws_log_snapshot_head_tip", _) => match params.first() {
                Some(SqlParam::Text(family)) => Ok(tables
                    .formats
                    .get(*family)
                    .map(|version| vec![int(*version)])
                    .into_iter()
                    .collect()),
                Some(SqlParam::Bytes(_)) => Ok(Vec::new()),
                _ => Self::tip(tables, params),
            },
            ("mws_log_open_live", 0) => {
                let session = param_int(params, 0)?;
                let snap_key = param_bytes(params, 1)?;
                let checked_query = params.len() == 4;
                let mut out: Vec<Vec<Cell>> = Vec::new();
                if checked_query {
                    let family = param_text(params, 2)?;
                    let expected_ver = param_int(params, 3)?;
                    let Some(&ver) = tables.formats.get(family) else {
                        return Err(StoreError::Backend(
                            "relation nanocode_formats does not exist".to_owned(),
                        ));
                    };
                    out.push(vec![int(ver), None, None, None, None, None, int(-2), None]);
                    if ver != expected_ver {
                        return Ok(out);
                    }
                }
                let snap = tables.templates.get(&snap_key).cloned();
                if let Some(ref body) = snap {
                    out.push(vec![None, None, None, None, Some(body.clone()), None, int(-1), None]);
                }
                if let Some((epoch, _)) = tables.owners.get(&session) {
                    let last = tables.last(session);
                    let root = tables.root(session);
                    out.push(vec![int(*epoch), int(last), int(root), None, None, None, int(0), None]);
                    if last > 0 {
                        if snap.is_some() {
                            if let Some((body, _)) = tables.log.get(&(session, last)) {
                                out.push(vec![None, None, None, int(last), Some(body.clone()), None, None, None]);
                            }
                        } else {
                            let floor = root.max(1);
                            let mut seen_tpl = std::collections::BTreeSet::new();
                            let mut gates_out = Vec::new();
                            for (&(s_id, seq), (body, tpls)) in tables.log.range((session, floor)..=(session, last)) {
                                if s_id != session { continue; }
                                if let Some(tpls) = tpls {
                                    for d in tpls {
                                        seen_tpl.insert(d.clone());
                                    }
                                }
                                gates_out.push((seq, body.clone()));
                            }
                            for d in seen_tpl {
                                if let Some(body) = tables.templates.get(&d) {
                                    out.push(vec![None, None, None, None, Some(body.clone()), Some(d), int(1), None]);
                                }
                            }
                            for (seq, body) in gates_out {
                                out.push(vec![None, None, None, int(seq), Some(body), None, None, None]);
                            }
                        }
                    }
                }
                Ok(out)
            }
            ("mws_log_claim_gate", 0) => {
                let session = param_int(params, 0)?;
                let id = param_text(params, 1)?;
                let (fresh, single_col, seq, deferred, body, hashes, bodies, named, digests, texts, exp_epoch, exp_last, exp_root) =
                    match params.len() {
                        3 => (true, true, 1, 0, param_bytes(params, 2)?, Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), 0, 0, 0),
                        6 => (true, true, 1, 0, param_bytes(params, 2)?, Vec::new(), Vec::new(), param_array(params, 3)?, param_array(params, 4)?, param_array(params, 5)?, 0, 0, 0),
                        7 => (false, true, param_int(params, 2)?, 0, param_bytes(params, 3)?, Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), param_int(params, 4)?, param_int(params, 5)?, param_int(params, 6)?),
                        11 => (true, false, param_int(params, 2)?, param_int(params, 3)?, param_bytes(params, 4)?, param_array(params, 5)?, param_array(params, 6)?, param_array(params, 7)?, param_array(params, 8)?, param_array(params, 9)?, 0, 0, 0),
                        14 => (false, false, param_int(params, 2)?, param_int(params, 3)?, param_bytes(params, 4)?, param_array(params, 5)?, param_array(params, 6)?, param_array(params, 7)?, param_array(params, 8)?, param_array(params, 9)?, param_int(params, 11)?, param_int(params, 12)?, param_int(params, 13)?),
                        n => return Err(StoreError::Backend(format!("unexpected mws_log_claim_gate params {n}"))),
                    };
                let ok_owner = if fresh {
                    if tables.owners.contains_key(&session) || seq != 1 {
                        false
                    } else {
                        tables.owners.insert(session, (1, id.to_owned()));
                        true
                    }
                } else {
                    match tables.owners.get(&session).cloned() {
                        Some((ep, owner))
                            if owner == id
                                && ep == exp_epoch
                                && tables.last(session) == exp_last
                                && tables.root(session) == exp_root =>
                        {
                            tables.owners.insert(session, (ep + 1, owner));
                            true
                        }
                        _ => false,
                    }
                };
                let landed = ok_owner
                    && !tables.log.contains_key(&(session, seq))
                    && (seq == 1 || tables.log.contains_key(&(session, seq - 1)));
                if !landed {
                    return Ok(vec![if single_col {
                        vec![int(0)]
                    } else {
                        vec![int(0), int(0), int(0)]
                    }]);
                }
                tables
                    .log
                    .insert((session, seq), (body, (!named.is_empty()).then_some(named)));
                let bases = i64::from(deferred > 0 && tables.bases.insert((session, deferred)));
                if bases == 1 && sql.contains("DELETE FROM mws_log") {
                    tables.log.retain(|&(s, q), _| s != session || q >= deferred);
                    tables
                        .chunks
                        .retain(|&(s, q, _), _| s != session || q >= deferred);
                    tables
                        .bases
                        .retain(|&(s, q)| s != session || q >= deferred);
                }
                let chunks = hashes.len() as i64;
                for (ord, (hash, chunk)) in hashes.into_iter().zip(bodies).enumerate() {
                    tables.chunks.insert((session, seq, ord as i64), (hash, chunk));
                }
                for (digest, text) in digests.into_iter().zip(texts) {
                    tables.templates.entry(digest).or_insert(text);
                }
                Ok(vec![if single_col {
                    vec![int(1)]
                } else {
                    vec![int(1), int(bases), int(chunks)]
                }])
            }
            ("mws_log_gate", 0) => Self::gate(tables, sql, params),
            ("mws_log_vacuum", 0) => Ok(Vec::new()),
            ("mws_log_chunks", 0) => Self::chunks(tables, sql, params),
            ("mws_log_template", 0) => Ok(tables
                .templates
                .get(&param_bytes(params, 0)?)
                .map(|body| vec![Some(body.clone())])
                .into_iter()
                .collect()),
            ("mws_log_put_template", 0) => {
                let digest = param_bytes(params, 0)?;
                let body = param_bytes(params, 1)?;
                tables.templates.entry(digest).or_insert(body);
                Ok(Vec::new())
            }
            (other, _) => Err(StoreError::Backend(format!(
                "the golden log host does not run {other}"
            ))),
        })
    }
}

impl Sql for LogHost {
    fn transaction<'a>(
        &'a self,
        _operation: &'static str,
        statements: &'a [SqlStatement<'a>],
    ) -> StoreFuture<'a, Result<Vec<Vec<SqlRow>>, StoreError>> {
        Box::pin(async move {
            Ok(self.tables.update(|tables| {
                statements
                    .iter()
                    .map(|statement| {
                        if statement.sql.starts_with(READ_FORMAT) {
                            return tables
                                .formats
                                .get(statement.params[0])
                                .map(|version| vec![Some(version.to_string())])
                                .into_iter()
                                .collect();
                        }
                        if statement.sql.starts_with(WRITE_FORMAT) {
                            tables.formats.insert(
                                statement.params[0].to_owned(),
                                statement.params[1].parse().unwrap_or_default(),
                            );
                        }
                        Vec::new()
                    })
                    .collect()
            }))
        })
    }

    fn call_bound(&self) -> Option<Duration> {
        None
    }

    fn dialect(&self) -> SqlDialect {
        SqlDialect::Postgres
    }

    fn binary_rows(&self) -> bool {
        true
    }

    fn stream<'a>(
        &'a self,
        _access: SqlAccess,
        _settle: Settle,
        operation: &'static str,
        statements: &'a [SqlQuery<'a>],
        sink: &'a mut dyn SqlSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            for (at, statement) in statements.iter().enumerate() {
                for row in self.answer(operation, at, statement.sql, &statement.params)? {
                    let columns: Vec<Option<&[u8]>> = row.iter().map(Option::as_deref).collect();
                    sink.row(at, &columns)?;
                }
            }
            Ok(())
        })
    }
}

async fn log_store(host: &Arc<LogHost>) -> Result<Arc<dyn GateStore>, String> {
    let gates = gatelog::SqlGates::log(Arc::clone(host) as Arc<dyn Sql>)
        .await
        .map_err(failed)?;
    Ok(Arc::new(gates))
}

fn log_write(version: &str) -> Result<Vec<u8>, String> {
    if !log_versions().iter().any(|known| known == version) {
        return Err(format!("no writer writes gatelog_log {version}"));
    }
    let host = Arc::new(LogHost {
        tables: Atom::new(Tables::default()),
    });
    sessions_written(&block_on(log_store(&host))?)?;
    json(&host.tables.get().frozen())
}

fn log_read(version: &str, bytes: &[u8]) -> Result<String, String> {
    let frozen: LogTables = serde_json::from_slice(bytes).map_err(failed)?;
    let host = Arc::new(LogHost {
        tables: Atom::new(Tables::thawed(frozen)?),
    });
    reading(
        gatelog::formats::LOG_FAMILY,
        version,
        &block_on(log_store(&host))?,
    )
}

pub(super) const SHARD: Family = Family {
    name: gatelog::formats::SHARD_FAMILY,
    versions: shard_versions,
    write: shard_write,
    read: shard_read,
};

const TIPS_EVERY: u64 = 3;
const PACK_BYTES: u64 = 4 * 1024;
const ROLLED_AT: u64 = 1;
const SPILLED_SEGMENT: u64 = 1;

fn shard_versions() -> Vec<String> {
    released(gatelog::formats::shard_releases())
}

struct Flushing {
    shard: Arc<gatelog::ShardGates<dyn Sql>>,
}

impl Flushing {
    async fn flushed(
        &self,
        session: &Session,
        head: Head,
        gate: &Encoded,
    ) -> Result<Head, GateError> {
        let mut append = self.shard.append(session, head, gate);
        if let Poll::Ready(done) = append
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            return done;
        }
        self.shard.flush().await.map_err(GateError::Backend)?;
        append.await
    }
}

impl GateStore for Flushing {
    fn claim<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Head, StoreError>> {
        self.shard.claim(session)
    }

    fn tip<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Option<Tip>, StoreError>> {
        self.shard.tip(session)
    }

    fn append<'a>(
        &'a self,
        session: &'a Session,
        head: Head,
        gate: &'a Encoded,
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        Box::pin(self.flushed(session, head, gate))
    }

    fn live<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        self.shard.live(session, sink)
    }

    fn chunks<'a>(
        &'a self,
        session: &'a Session,
        keys: &'a [ChunkKey],
        sink: &'a mut dyn ChunkSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.shard.chunks(session, keys, sink)
    }

    fn template<'a>(
        &'a self,
        digest: &'a Hash,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        self.shard.template(digest)
    }

    fn put_template<'a>(
        &'a self,
        digest: &'a Hash,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.shard.put_template(digest, body)
    }
}

async fn shard_open(golden: &GoldenShard) -> Result<Arc<gatelog::ShardGates<dyn Sql>>, String> {
    let policy = gatelog::ShardPolicy {
        tips_every: NonZeroU64::new(TIPS_EVERY).ok_or("tips come every 3 rows")?,
    };
    let shard = gatelog::ShardGates::open(golden.host(), golden.packs(), policy, 0)
        .await
        .map_err(failed)?;
    Ok(Arc::new(shard))
}

fn shard_write(version: &str) -> Result<Vec<u8>, String> {
    if !shard_versions().iter().any(|known| known == version) {
        return Err(format!("no writer writes gatelog_shard {version}"));
    }
    let golden = GoldenShard::new();
    let shard = block_on(shard_open(&golden))?;
    let store: Arc<dyn GateStore> = Arc::new(Flushing {
        shard: Arc::clone(&shard),
    });
    let [(first, first_coding), (second, second_coding)] = SESSIONS;
    block_on(session_written(
        Arc::clone(&store),
        first,
        first_coding,
        false,
    ))?;
    block_on(shard.roll(ROLLED_AT)).map_err(failed)?;
    block_on(session_written(
        Arc::clone(&store),
        second,
        second_coding,
        false,
    ))?;
    block_on(shard.spill(
        SPILLED_SEGMENT,
        NonZeroU64::new(PACK_BYTES).ok_or("a pack holds 4 KiB")?,
    ))
    .map_err(failed)?;
    golden.image().map(String::into_bytes)
}

fn shard_read(version: &str, bytes: &[u8]) -> Result<String, String> {
    let golden = GoldenShard::thawed(bytes)?;
    let shard = block_on(shard_open(&golden))?;
    let store: Arc<dyn GateStore> = Arc::new(Flushing { shard });
    reading(gatelog::formats::SHARD_FAMILY, version, &store)
}

pub(crate) async fn log_gates() -> Result<Arc<dyn GateStore + Send + Sync>, String> {
    let host = Arc::new(LogHost {
        tables: Atom::new(Tables::default()),
    });
    let gates = gatelog::SqlGates::log(host as Arc<dyn Sql>)
        .await
        .map_err(failed)?;
    Ok(Arc::new(gates))
}

pub(crate) async fn shard_gates() -> Result<Arc<dyn GateStore + Send + Sync>, String> {
    let shard = shard_open(&GoldenShard::new()).await?;
    Ok(Arc::new(Flushing { shard }))
}

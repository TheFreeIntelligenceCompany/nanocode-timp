use nanocode_digest::{blake3, xxh64};

use super::{Invariant, Run, resume::Live, store::Chunk, workload::Turn};
use crate::rng::{PPM, Rng};

pub const VERSION: u8 = 1;
pub const ID_BYTES: usize = 16;
pub const HASH_BYTES: usize = 32;
const CHECK_BYTES: usize = 8;
const VARINT_MAX: usize = 10;
const GATE_VARINTS: usize = 6;
pub const GATE_ENVELOPE_MAX: usize = 2 + GATE_VARINTS * VARINT_MAX + CHECK_BYTES;
pub const ENTRY_ENVELOPE_MAX: usize = 1 + VARINT_MAX + ID_BYTES + 1 + 2 * VARINT_MAX + 1;
pub const CHUNK_ENVELOPE: usize = HASH_BYTES + VARINT_MAX;
const TAG: usize = 1;
const ENTRY_HEAD: usize = TAG + VARINT_MAX;
const CONTENT_HEAD: usize = TAG + VARINT_MAX;
const INPUT_FIXED: usize = TAG + ID_BYTES;
const RESULT_FIXED: usize = 2 * VARINT_MAX + TAG;
const OUTPUT_FIXED: usize = 2 * VARINT_MAX;
const BLOCK_FIXED: usize = TAG + VARINT_MAX;
const KIND_MASK: u8 = 0b11;
const VARINT_MORE: u8 = 0x80;
const VARINT_BITS: u32 = 7;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mutation {}

pub const ALL: [Mutation; 0] = [];

impl Mutation {
    pub const fn name(self) -> &'static str {
        match self {}
    }

    pub const fn target(self) -> Invariant {
        match self {}
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Effect,
    Reply,
    Compaction,
    AtRisk,
}

impl Kind {
    const fn bits(self) -> u8 {
        match self {
            Self::Effect => 0,
            Self::Reply => 1,
            Self::Compaction => 2,
            Self::AtRisk => 3,
        }
    }

    const fn from_bits(bits: u8) -> Self {
        match bits & KIND_MASK {
            0 => Self::Effect,
            1 => Self::Reply,
            2 => Self::Compaction,
            _ => Self::AtRisk,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputClass {
    Prompt,
    Steer,
    Edit,
    Harness,
    AgentMessage,
}

impl InputClass {
    const ALL: [Self; 5] = [
        Self::Prompt,
        Self::Steer,
        Self::Edit,
        Self::Harness,
        Self::AgentMessage,
    ];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Ok,
    Error,
    Unknown,
    NotRun,
}

impl Status {
    const ALL: [Self; 4] = [Self::Ok, Self::Error, Self::Unknown, Self::NotRun];
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    Inline(Vec<u8>),
    Chunks {
        total: u64,
        refs: Vec<([u8; HASH_BYTES], u64)>,
    },
    Same {
        seq: u64,
        entry: u64,
    },
    Workspace {
        manifest: [u8; HASH_BYTES],
        path: Vec<u8>,
        hash: [u8; HASH_BYTES],
        len: u64,
    },
}

impl Content {
    pub fn payload(&self) -> usize {
        match self {
            Self::Inline(bytes) => bytes.len(),
            Self::Chunks { .. } | Self::Same { .. } | Self::Workspace { .. } => 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    Text(Vec<u8>),
    ToolUse {
        id: Vec<u8>,
        tool: u64,
        input: Vec<u8>,
    },
    Thinking {
        text: Vec<u8>,
        signature: Vec<u8>,
    },
    Redacted(Vec<u8>),
    Native(Vec<u8>),
    Retrieve(Vec<u8>),
}

impl Block {
    const fn envelope(&self) -> usize {
        BLOCK_FIXED
            + match self {
                Self::ToolUse { .. } => 2 * VARINT_MAX,
                Self::Thinking { .. } => VARINT_MAX,
                Self::Text(_) | Self::Redacted(_) | Self::Native(_) | Self::Retrieve(_) => 0,
            }
    }

    fn payload(&self) -> usize {
        match self {
            Self::Text(bytes)
            | Self::Redacted(bytes)
            | Self::Native(bytes)
            | Self::Retrieve(bytes) => bytes.len(),
            Self::ToolUse { id, input, .. } => id.len() + input.len(),
            Self::Thinking { text, signature } => text.len() + signature.len(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    Input {
        class: InputClass,
        id: [u8; ID_BYTES],
        content: Content,
    },
    Output {
        call: u64,
        blocks: Vec<Block>,
    },
    Result {
        call: u64,
        block: u64,
        status: Status,
        content: Content,
    },
    Template {
        digest: [u8; HASH_BYTES],
    },
    Value {
        what: u8,
        bytes: Vec<u8>,
    },
    Summary {
        content: Content,
    },
    Seen {
        ids: Vec<[u8; ID_BYTES]>,
        turns: Vec<u64>,
    },
    Close {
        outcome: u8,
    },
    Derivable {
        class: u8,
        bytes: Vec<u8>,
    },
}

impl Entry {
    pub fn payload(&self) -> usize {
        match self {
            Self::Input { content, .. }
            | Self::Result { content, .. }
            | Self::Summary { content } => content.payload(),
            Self::Output { blocks, .. } => blocks.iter().map(Block::payload).sum(),
            Self::Value { bytes, .. } => bytes.len(),
            Self::Seen { ids, turns } => {
                let mut turn_bytes = Vec::new();
                for turn in turns {
                    varint(&mut turn_bytes, *turn);
                }
                ids.len() * ID_BYTES + turn_bytes.len()
            }
            Self::Template { .. } | Self::Close { .. } => 0,
            Self::Derivable { bytes, .. } => bytes.len(),
        }
    }

    pub fn envelope(&self) -> usize {
        ENTRY_HEAD
            + match self {
                Self::Input { .. } => INPUT_FIXED + CONTENT_HEAD,
                Self::Result { .. } => RESULT_FIXED + CONTENT_HEAD,
                Self::Summary { .. } => CONTENT_HEAD,
                Self::Output { blocks, .. } => {
                    OUTPUT_FIXED + blocks.iter().map(Block::envelope).sum::<usize>()
                }
                Self::Template { .. } => HASH_BYTES,
                Self::Value { .. } | Self::Derivable { .. } => TAG + VARINT_MAX,
                Self::Seen { .. } => VARINT_MAX,
                Self::Close { .. } => TAG,
            }
    }

    pub const fn derivable(&self) -> bool {
        matches!(self, Self::Derivable { .. })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gate {
    pub kind: Kind,
    pub epoch: u64,
    pub seq: u64,
    pub turn: u64,
    pub entries: Vec<Entry>,
}

fn varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let low = u8::try_from(value & u64::from(!VARINT_MORE)).expect("seven bits fit in a byte");
        value >>= VARINT_BITS;
        if value == 0 {
            out.push(low);
            return;
        }
        out.push(low | VARINT_MORE);
    }
}

fn len(out: &mut Vec<u8>, bytes: &[u8]) {
    varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

fn content(out: &mut Vec<u8>, content: &Content) {
    match content {
        Content::Inline(bytes) => {
            out.push(0);
            len(out, bytes);
        }
        Content::Chunks { total, refs } => {
            out.push(1);
            varint(out, *total);
            varint(out, refs.len() as u64);
            for (hash, size) in refs {
                out.extend_from_slice(hash);
                varint(out, *size);
            }
        }
        Content::Same { seq, entry } => {
            out.push(2);
            varint(out, *seq);
            varint(out, *entry);
        }
        Content::Workspace {
            manifest,
            path,
            hash,
            len: size,
        } => {
            out.push(3);
            out.extend_from_slice(manifest);
            len(out, path);
            out.extend_from_slice(hash);
            varint(out, *size);
        }
    }
}

fn block(out: &mut Vec<u8>, block: &Block) {
    match block {
        Block::Text(bytes) => {
            out.push(1);
            len(out, bytes);
        }
        Block::ToolUse { id, tool, input } => {
            out.push(2);
            len(out, id);
            varint(out, *tool);
            len(out, input);
        }
        Block::Thinking { text, signature } => {
            out.push(3);
            len(out, text);
            len(out, signature);
        }
        Block::Redacted(bytes) => {
            out.push(4);
            len(out, bytes);
        }
        Block::Native(bytes) => {
            out.push(5);
            len(out, bytes);
        }
        Block::Retrieve(bytes) => {
            out.push(6);
            len(out, bytes);
        }
    }
}

fn entry(entry: &Entry) -> (u8, Vec<u8>) {
    let mut out = Vec::new();
    let kind = match entry {
        Entry::Input {
            class,
            id,
            content: body,
        } => {
            out.push(
                InputClass::ALL
                    .iter()
                    .position(|at| at == class)
                    .expect("a class is listed") as u8,
            );
            out.extend_from_slice(id);
            content(&mut out, body);
            1
        }
        Entry::Output { call, blocks } => {
            varint(&mut out, *call);
            varint(&mut out, blocks.len() as u64);
            for at in blocks {
                block(&mut out, at);
            }
            2
        }
        Entry::Result {
            call,
            block: at,
            status,
            content: body,
        } => {
            varint(&mut out, *call);
            varint(&mut out, *at);
            out.push(
                Status::ALL
                    .iter()
                    .position(|it| it == status)
                    .expect("a status is listed") as u8,
            );
            content(&mut out, body);
            3
        }
        Entry::Template { digest } => {
            out.extend_from_slice(digest);
            4
        }
        Entry::Value { what, bytes } => {
            out.push(*what);
            len(&mut out, bytes);
            5
        }
        Entry::Summary { content: body } => {
            content(&mut out, body);
            6
        }
        Entry::Seen { ids, turns } => {
            varint(&mut out, ids.len() as u64);
            for (id, turn) in ids.iter().zip(turns) {
                varint(&mut out, *turn);
                out.extend_from_slice(id);
            }
            7
        }
        Entry::Close { outcome } => {
            out.push(*outcome);
            8
        }
        Entry::Derivable { class, bytes } => {
            out.push(*class);
            len(&mut out, bytes);
            0x7f
        }
    };
    (kind, out)
}

pub fn check(key: u64, bytes: &[u8]) -> u64 {
    xxh64(bytes, key)
}

pub fn encode(gate: &Gate, key: u64) -> Vec<u8> {
    let mut body = Vec::new();
    for at in &gate.entries {
        let (kind, payload) = entry(at);
        body.push(kind);
        len(&mut body, &payload);
    }
    let mut out = vec![VERSION, gate.kind.bits()];
    varint(&mut out, gate.epoch);
    varint(&mut out, gate.seq);
    varint(&mut out, gate.turn);
    varint(&mut out, body.len() as u64);
    varint(&mut out, body.len() as u64);
    out.extend_from_slice(&body);
    let sum = check(key, &out);
    out.extend_from_slice(&sum.to_le_bytes());
    out
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn byte(&mut self) -> Option<u8> {
        let byte = *self.bytes.get(self.at)?;
        self.at += 1;
        Some(byte)
    }

    fn take(&mut self, count: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(count)?;
        let slice = self.bytes.get(self.at..end)?;
        self.at = end;
        Some(slice)
    }

    fn fixed<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }

    fn varint(&mut self) -> Option<u64> {
        let mut value = 0_u64;
        let mut shift = 0_u32;
        loop {
            let byte = self.byte()?;
            value |= u64::from(byte & !VARINT_MORE).checked_shl(shift)?;
            if byte & VARINT_MORE == 0 {
                return Some(value);
            }
            shift += VARINT_BITS;
        }
    }

    fn bytes(&mut self) -> Option<Vec<u8>> {
        let count = usize::try_from(self.varint()?).ok()?;
        Some(self.take(count)?.to_vec())
    }

    fn content(&mut self) -> Option<Content> {
        Some(match self.byte()? {
            0 => Content::Inline(self.bytes()?),
            1 => {
                let total = self.varint()?;
                let count = self.varint()?;
                let mut refs = Vec::new();
                for _ in 0..count {
                    refs.push((self.fixed()?, self.varint()?));
                }
                Content::Chunks { total, refs }
            }
            2 => Content::Same {
                seq: self.varint()?,
                entry: self.varint()?,
            },
            3 => Content::Workspace {
                manifest: self.fixed()?,
                path: self.bytes()?,
                hash: self.fixed()?,
                len: self.varint()?,
            },
            _ => return None,
        })
    }

    fn block(&mut self) -> Option<Block> {
        Some(match self.byte()? {
            1 => Block::Text(self.bytes()?),
            2 => Block::ToolUse {
                id: self.bytes()?,
                tool: self.varint()?,
                input: self.bytes()?,
            },
            3 => Block::Thinking {
                text: self.bytes()?,
                signature: self.bytes()?,
            },
            4 => Block::Redacted(self.bytes()?),
            5 => Block::Native(self.bytes()?),
            6 => Block::Retrieve(self.bytes()?),
            _ => return None,
        })
    }

    fn entry(&mut self, kind: u8) -> Option<Entry> {
        Some(match kind {
            1 => Entry::Input {
                class: *InputClass::ALL.get(usize::from(self.byte()?))?,
                id: self.fixed()?,
                content: self.content()?,
            },
            2 => {
                let call = self.varint()?;
                let count = self.varint()?;
                let mut blocks = Vec::new();
                for _ in 0..count {
                    blocks.push(self.block()?);
                }
                Entry::Output { call, blocks }
            }
            3 => Entry::Result {
                call: self.varint()?,
                block: self.varint()?,
                status: *Status::ALL.get(usize::from(self.byte()?))?,
                content: self.content()?,
            },
            4 => Entry::Template {
                digest: self.fixed()?,
            },
            5 => Entry::Value {
                what: self.byte()?,
                bytes: self.bytes()?,
            },
            6 => Entry::Summary {
                content: self.content()?,
            },
            7 => {
                let count = self.varint()?;
                let mut ids = Vec::new();
                let mut turns = Vec::new();
                for _ in 0..count {
                    turns.push(self.varint()?);
                    ids.push(self.fixed()?);
                }
                Entry::Seen { ids, turns }
            }
            8 => Entry::Close {
                outcome: self.byte()?,
            },
            0x7f => Entry::Derivable {
                class: self.byte()?,
                bytes: self.bytes()?,
            },
            _ => return None,
        })
    }
}

pub fn decode(bytes: &[u8], key: u64) -> Option<Gate> {
    let split = bytes.len().checked_sub(CHECK_BYTES)?;
    let (head, sum) = bytes.split_at(split);
    if check(key, head).to_le_bytes() != sum {
        return None;
    }
    let mut reader = Reader { bytes: head, at: 0 };
    if reader.byte()? != VERSION {
        return None;
    }
    let kind = Kind::from_bits(reader.byte()?);
    let epoch = reader.varint()?;
    let seq = reader.varint()?;
    let turn = reader.varint()?;
    let _plain = reader.varint()?;
    let body = usize::try_from(reader.varint()?).ok()?;
    if reader.at + body != head.len() {
        return None;
    }
    let mut entries = Vec::new();
    while reader.at < head.len() {
        let kind = reader.byte()?;
        let payload = reader.bytes()?;
        let mut inner = Reader {
            bytes: &payload,
            at: 0,
        };
        entries.push(inner.entry(kind)?);
        if inner.at != payload.len() {
            return None;
        }
    }
    Some(Gate {
        kind,
        epoch,
        seq,
        turn,
        entries,
    })
}

pub const INLINE_MAX: usize = 1 << 10;
pub const WHOLE_MAX: usize = 16 << 10;
pub const CDC_MIN: usize = 4 << 10;
pub const CDC_AVG: usize = 16 << 10;
pub const CDC_MAX: usize = 64 << 10;
const CDC_NORMALIZATION: u32 = 2;
const GEAR_LABEL: &str = "write_set fastcdc gear";
const BYTE_VALUES: usize = 1 << u8::BITS;
const HASH_BITS: u32 = u64::BITS;

fn top_bits(count: u32) -> u64 {
    !0_u64 << (HASH_BITS - count)
}

fn gear() -> [u64; BYTE_VALUES] {
    let mut rng = Rng::derive(u64::from(VERSION), GEAR_LABEL);
    std::array::from_fn(|_| rng.draw())
}

fn cut(bytes: &[u8], gear: &[u64; BYTE_VALUES]) -> usize {
    if bytes.len() <= CDC_MIN {
        return bytes.len();
    }
    let bits = CDC_AVG.trailing_zeros();
    let (small, large) = (
        top_bits(bits + CDC_NORMALIZATION),
        top_bits(bits - CDC_NORMALIZATION),
    );
    let normal = bytes.len().min(CDC_AVG);
    let end = bytes.len().min(CDC_MAX);
    let mut hash = 0_u64;
    for (at, byte) in bytes.iter().enumerate().take(end).skip(CDC_MIN) {
        hash = (hash << 1).wrapping_add(gear[usize::from(*byte)]);
        let mask = if at < normal { small } else { large };
        if hash & mask == 0 {
            return at + 1;
        }
    }
    end
}

pub fn chunk(bytes: &[u8]) -> Vec<&[u8]> {
    let gear = gear();
    let mut out = Vec::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        let (head, tail) = rest.split_at(cut(rest, &gear));
        out.push(head);
        rest = tail;
    }
    out
}

fn same(live: &Live, bytes: &[u8]) -> Option<Content> {
    let digest = blake3(bytes);
    let mut at = None;
    let mut index = 0_u64;
    for (seq, entry) in &live.entries {
        if at != Some(*seq) {
            at = Some(*seq);
            index = 0;
        }
        if let Entry::Input {
            content: Content::Inline(found),
            ..
        }
        | Entry::Result {
            content: Content::Inline(found),
            ..
        } = entry
            && found.len() == bytes.len()
            && blake3(found) == digest
        {
            return Some(Content::Same {
                seq: *seq,
                entry: index,
            });
        }
        index += 1;
    }
    None
}

fn known(live: &Live, chunks: &[Chunk], hash: &[u8; HASH_BYTES]) -> bool {
    chunks.iter().any(|chunk| &chunk.hash == hash)
        || live.entries.iter().any(|(_, entry)| match entry {
            Entry::Input { content, .. }
            | Entry::Result { content, .. }
            | Entry::Summary { content } => match content {
                Content::Chunks { refs, .. } => refs.iter().any(|(at, _)| at == hash),
                Content::Inline(_) | Content::Same { .. } | Content::Workspace { .. } => false,
            },
            _ => false,
        })
}

pub fn settle(run: &mut Run, live: &Live, content: Content, chunks: &mut Vec<Chunk>) -> Content {
    match content {
        Content::Inline(bytes) => place(run, live, bytes, chunks),
        Content::Chunks { .. } | Content::Same { .. } | Content::Workspace { .. } => content,
    }
}

pub fn place(run: &mut Run, live: &Live, bytes: Vec<u8>, chunks: &mut Vec<Chunk>) -> Content {
    if bytes.len() < INLINE_MAX {
        run.cover("content_inline");
        return Content::Inline(bytes);
    }
    if bytes.len() < WHOLE_MAX {
        if let Some(found) = same(live, &bytes) {
            run.cover("content_same");
            return found;
        }
        run.cover("content_whole_new");
        return Content::Inline(bytes);
    }
    run.cover("content_chunks");
    let mut refs = Vec::new();
    for piece in chunk(&bytes) {
        let hash = *blake3(piece).as_bytes();
        if known(live, chunks, &hash) {
            run.cover("chunk_known");
        } else {
            chunks.push(Chunk {
                hash,
                body: piece.to_vec(),
            });
        }
        refs.push((hash, piece.len() as u64));
    }
    Content::Chunks {
        total: bytes.len() as u64,
        refs,
    }
}

const REREAD_PPM: u64 = PPM / 8;
const LARGE_PPM: u64 = PPM / 16;
const TOOL_RESULT_TOKENS: u64 = 25_000;
const BYTES_PER_TOKEN: u64 = 4;
const LARGE_BYTES: (u64, u64) = (WHOLE_MAX as u64, TOOL_RESULT_TOKENS * BYTES_PER_TOKEN);
const EDIT_BYTES: usize = CDC_MIN;

fn noise(rng: &mut Rng, count: u64) -> Vec<u8> {
    (0..count).map(|_| rng.draw().to_le_bytes()[0]).collect()
}

pub fn reread(rng: &mut Rng, turns: &mut [Turn]) {
    let mut seen: Vec<Vec<u8>> = Vec::new();
    let mut large: Option<Vec<u8>> = None;
    for tool in turns
        .iter_mut()
        .flat_map(|turn| turn.calls.iter_mut())
        .flat_map(|call| call.tools.iter_mut())
    {
        if rng.chance(LARGE_PPM) {
            let mut output = match &large {
                Some(before) if rng.chance(REREAD_PPM) => before.clone(),
                _ => {
                    let count = rng.range(LARGE_BYTES.0, LARGE_BYTES.1);
                    noise(rng, count)
                }
            };
            let at = rng.pick(output.len() - EDIT_BYTES);
            let edit = noise(rng, EDIT_BYTES as u64);
            output[at..at + EDIT_BYTES].copy_from_slice(&edit);
            large = Some(output.clone());
            tool.output = output;
        } else if !seen.is_empty() && rng.chance(REREAD_PPM) {
            tool.output = seen[rng.pick(seen.len())].clone();
        }
        seen.push(tool.output.clone());
    }
}

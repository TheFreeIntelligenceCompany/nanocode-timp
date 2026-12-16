use std::collections::BTreeMap;

use nanocode_digest::blake3;

use super::{
    Invariant, Run, WriteSetMutation,
    record::{self, Block, Content, Entry, HASH_BYTES},
    resume::{self, Live},
    store::Store,
    workload::{Recording, Tool},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mutation {
    RenderReorders,
    ReproducibleRefUnverified,
    ThinkingDroppedLiveOnly,
}

pub const ALL: [Mutation; 3] = [
    Mutation::RenderReorders,
    Mutation::ReproducibleRefUnverified,
    Mutation::ThinkingDroppedLiveOnly,
];

pub const COVERAGE: &[&str] = &["resume_workspace_ref"];

impl Mutation {
    pub const fn name(self) -> &'static str {
        match self {
            Self::RenderReorders => "render_reorders",
            Self::ReproducibleRefUnverified => "reproducible_ref_unverified",
            Self::ThinkingDroppedLiveOnly => "thinking_dropped_live_only",
        }
    }

    pub const fn target(self) -> Invariant {
        Invariant::D5
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ThinkingRetention {
    #[default]
    Session,
    Turn,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Policy {
    pub retention: ThinkingRetention,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Edits {
    pub root: u64,
    pub cleared_below: u64,
    pub dropped: u64,
}

#[derive(Clone, Debug)]
pub struct Audit {
    image: Live,
    edits: Edits,
    canonical: Vec<u8>,
}

const TURN_RETENTION_EVERY: u64 = 2;
const CLEAR_KEEP_TURNS: u64 = 4;
const CLEAR_STEP_TURNS: u64 = 4;
const VARINT_MORE: u8 = 0x80;
const VARINT_BITS: u32 = 7;
const MISSING: &[u8] = b"\0missing";
const TEMPLATE: u8 = b'T';
const INPUT: u8 = b'U';
const SUMMARY: u8 = b'S';
const OUTPUT: u8 = b'A';
const TEXT: u8 = b't';
const THINKING: u8 = b'h';
const SIGNATURE: u8 = b's';
const REDACTED: u8 = b'r';
const NATIVE: u8 = b'n';
const RETRIEVE: u8 = b'v';
const TOOL_USE: u8 = b'u';
const TOOL_INPUT: u8 = b'i';
const RESULT: u8 = b'R';
const CLEARED: u8 = b'C';
const VALUE: u8 = b'V';

type Tree = BTreeMap<Vec<u8>, [u8; HASH_BYTES]>;

#[derive(Clone, Debug, Default)]
pub struct Workspace {
    tree: Tree,
    manifest: [u8; HASH_BYTES],
    manifests: BTreeMap<[u8; HASH_BYTES], Tree>,
    blobs: BTreeMap<[u8; HASH_BYTES], Vec<u8>>,
}

impl Workspace {
    pub const fn new() -> Self {
        Self {
            tree: BTreeMap::new(),
            manifest: [0; HASH_BYTES],
            manifests: BTreeMap::new(),
            blobs: BTreeMap::new(),
        }
    }

    fn path(tool: &Tool) -> Vec<u8> {
        format!("src/tool_{}.rs", tool.tool).into_bytes()
    }

    fn put(&mut self, path: Vec<u8>, bytes: &[u8]) {
        let hash = *blake3(bytes).as_bytes();
        self.blobs.entry(hash).or_insert_with(|| bytes.to_vec());
        self.tree.insert(path, hash);
        let mut listing = Vec::new();
        for (path, hash) in &self.tree {
            varint(&mut listing, path.len() as u64);
            listing.extend_from_slice(path);
            listing.extend_from_slice(hash);
        }
        self.manifest = *blake3(&listing).as_bytes();
        if !self.manifests.contains_key(&self.manifest) {
            self.manifests.insert(self.manifest, self.tree.clone());
        }
    }

    fn read(&mut self, tool: &Tool) -> Content {
        let path = Self::path(tool);
        if !self.tree.contains_key(&path) {
            self.put(path.clone(), &tool.output);
        }
        let hash = self.tree[&path];
        Content::Workspace {
            manifest: self.manifest,
            path,
            hash,
            len: self.blobs[&hash].len() as u64,
        }
    }

    pub fn edit(&mut self, tool: &Tool) {
        self.put(Self::path(tool), &tool.input);
    }

    fn verified(
        &self,
        manifest: &[u8; HASH_BYTES],
        path: &[u8],
        hash: &[u8; HASH_BYTES],
        len: u64,
    ) -> Option<&[u8]> {
        let at = self
            .manifests
            .get(manifest)?
            .get(path)
            .filter(|at| *at == hash)?;
        let blob = self.blobs.get(at)?;
        (blob.len() as u64 == len && blake3(blob).as_bytes() == hash).then_some(blob.as_slice())
    }

    fn current(&self, path: &[u8]) -> Option<&[u8]> {
        self.blobs.get(self.tree.get(path)?).map(Vec::as_slice)
    }
}

pub fn content(workspace: &mut Workspace, tool: &Tool, output: Vec<u8>) -> Content {
    match tool.recording {
        Recording::Reproducible => workspace.read(tool),
        Recording::Recorded => Content::Inline(output),
    }
}

pub trait Bodies {
    fn resumed(&self) -> bool;
    fn chunk(&mut self, hash: &[u8; HASH_BYTES]) -> Option<Vec<u8>>;
    fn workspace(
        &mut self,
        manifest: &[u8; HASH_BYTES],
        path: &[u8],
        hash: &[u8; HASH_BYTES],
        len: u64,
    ) -> Option<Vec<u8>>;
}

struct Resident<'a> {
    chunks: &'a BTreeMap<[u8; HASH_BYTES], Vec<u8>>,
    workspace: &'a Workspace,
}

impl Bodies for Resident<'_> {
    fn resumed(&self) -> bool {
        false
    }

    fn chunk(&mut self, hash: &[u8; HASH_BYTES]) -> Option<Vec<u8>> {
        self.chunks.get(hash).cloned()
    }

    fn workspace(
        &mut self,
        manifest: &[u8; HASH_BYTES],
        path: &[u8],
        hash: &[u8; HASH_BYTES],
        len: u64,
    ) -> Option<Vec<u8>> {
        self.workspace
            .verified(manifest, path, hash, len)
            .map(<[u8]>::to_vec)
    }
}

struct Streamed<'a> {
    store: Option<&'a mut Box<dyn Store>>,
    chunks: &'a BTreeMap<[u8; HASH_BYTES], Vec<u8>>,
    workspace: &'a Workspace,
    verify: bool,
    refs: u64,
}

impl Bodies for Streamed<'_> {
    fn resumed(&self) -> bool {
        true
    }

    fn chunk(&mut self, hash: &[u8; HASH_BYTES]) -> Option<Vec<u8>> {
        match self.store.as_mut() {
            Some(store) => store.chunk(hash).ok().flatten(),
            None => self.chunks.get(hash).cloned(),
        }
    }

    fn workspace(
        &mut self,
        manifest: &[u8; HASH_BYTES],
        path: &[u8],
        hash: &[u8; HASH_BYTES],
        len: u64,
    ) -> Option<Vec<u8>> {
        self.refs += 1;
        if self.verify {
            self.workspace.verified(manifest, path, hash, len)
        } else {
            self.workspace.current(path)
        }
        .map(<[u8]>::to_vec)
    }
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

fn frame(out: &mut Vec<u8>, tag: u8, bytes: &[u8]) {
    out.push(tag);
    varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

fn same(live: &Live, seq: u64, entry: u64) -> Option<&Content> {
    let start = live.entries.partition_point(|(at, _)| *at < seq);
    let at = start + usize::try_from(entry).ok()?;
    match live.entries.get(at) {
        Some((
            found,
            Entry::Input { content, .. }
            | Entry::Result { content, .. }
            | Entry::Summary { content },
        )) if *found == seq => Some(content),
        _ => None,
    }
}

fn resolve(live: &Live, content: &Content, bodies: &mut dyn Bodies, out: &mut Vec<u8>) {
    match content {
        Content::Inline(bytes) => out.extend_from_slice(bytes),
        Content::Chunks { refs, .. } => {
            for (hash, len) in refs {
                match bodies.chunk(hash) {
                    Some(body) if body.len() as u64 == *len => out.extend_from_slice(&body),
                    _ => out.extend_from_slice(MISSING),
                }
            }
        }
        Content::Same { seq, entry } => match same(live, *seq, *entry) {
            Some(found) if !matches!(found, Content::Same { .. }) => {
                resolve(live, found, bodies, out);
            }
            _ => out.extend_from_slice(MISSING),
        },
        Content::Workspace {
            manifest,
            path,
            hash,
            len,
        } => match bodies.workspace(manifest, path, hash, *len) {
            Some(bytes) => out.extend_from_slice(&bytes),
            None => out.extend_from_slice(MISSING),
        },
    }
}

fn body(live: &Live, content: &Content, bodies: &mut dyn Bodies, out: &mut Vec<u8>, tag: u8) {
    let mut bytes = Vec::new();
    resolve(live, content, bodies, &mut bytes);
    frame(out, tag, &bytes);
}

const fn cleared_below(turn: u64) -> u64 {
    turn.saturating_sub(CLEAR_KEEP_TURNS) / CLEAR_STEP_TURNS * CLEAR_STEP_TURNS
}

pub fn policy(run: &Run) -> Policy {
    Policy {
        retention: if run.seed % TURN_RETENTION_EVERY == 0 {
            ThinkingRetention::Turn
        } else {
            ThinkingRetention::Session
        },
    }
}

pub fn render(
    live: &Live,
    policy: Policy,
    bodies: &mut dyn Bodies,
    mutation: WriteSetMutation,
) -> (Vec<u8>, Edits) {
    let resumed = bodies.resumed();
    let retention =
        if !resumed && mutation == WriteSetMutation::Render(Mutation::ThinkingDroppedLiveOnly) {
            ThinkingRetention::Turn
        } else {
            policy.retention
        };
    let open = (!live.closed).then_some(live.turn);
    let mut edits = Edits {
        root: live.root,
        cleared_below: cleared_below(live.turn),
        dropped: 0,
    };
    let mut order: Vec<usize> = (0..live.entries.len()).collect();
    if resumed && mutation == WriteSetMutation::Render(Mutation::RenderReorders) {
        order.sort_by_key(|&at| {
            let (seq, entry) = &live.entries[at];
            (*seq, !matches!(entry, Entry::Result { .. }))
        });
    }
    let mut out = Vec::new();
    for at in order {
        let (_, entry) = &live.entries[at];
        let turn = live.turns.get(at).copied().unwrap_or(live.turn);
        match entry {
            Entry::Template { digest } => frame(&mut out, TEMPLATE, digest),
            Entry::Input { content, .. } => body(live, content, bodies, &mut out, INPUT),
            Entry::Summary { content } => body(live, content, bodies, &mut out, SUMMARY),
            Entry::Output { blocks, .. } => {
                let drop = retention == ThinkingRetention::Turn && open != Some(turn);
                let mut dropped = false;
                out.push(OUTPUT);
                for block in blocks {
                    match block {
                        Block::Thinking { .. } | Block::Redacted(_) if drop => dropped = true,
                        Block::Thinking { text, signature } => {
                            frame(&mut out, THINKING, text);
                            frame(&mut out, SIGNATURE, signature);
                        }
                        Block::Redacted(bytes) => frame(&mut out, REDACTED, bytes),
                        Block::Text(bytes) => frame(&mut out, TEXT, bytes),
                        Block::Native(bytes) => frame(&mut out, NATIVE, bytes),
                        Block::Retrieve(bytes) => frame(&mut out, RETRIEVE, bytes),
                        Block::ToolUse { id, tool, input } => {
                            frame(&mut out, TOOL_USE, id);
                            varint(&mut out, *tool);
                            frame(&mut out, TOOL_INPUT, input);
                        }
                    }
                }
                edits.dropped += u64::from(dropped);
            }
            Entry::Result { content, .. } if turn < edits.cleared_below => {
                frame(&mut out, CLEARED, &[]);
                let _ = content;
            }
            Entry::Result { content, .. } => body(live, content, bodies, &mut out, RESULT),
            Entry::Value { bytes, .. } => frame(&mut out, VALUE, bytes),
            Entry::Seen { .. } | Entry::Close { .. } | Entry::Derivable { .. } => {}
        }
    }
    (out, edits)
}

pub fn resident(run: &Run, live: &Live, workspace: &Workspace) -> (Vec<u8>, Edits) {
    let mut bodies = Resident {
        chunks: &live.chunks,
        workspace,
    };
    render(live, policy(run), &mut bodies, run.args.mutation)
}

pub fn bare(run: &Run, live: &Live) -> Vec<u8> {
    resident(run, live, &Workspace::new()).0
}

fn first_difference(left: &[u8], right: &[u8]) -> usize {
    left.iter()
        .zip(right)
        .position(|(a, b)| a != b)
        .unwrap_or_else(|| left.len().min(right.len()))
}

pub fn check(
    run: &mut Run,
    store: &dyn Store,
    live: &mut Live,
    bytes: &[u8],
    workspace: &Workspace,
) {
    run.checked(Invariant::D5);
    let policy = policy(run);
    let mutation = run.args.mutation;
    let verify = !run.is(WriteSetMutation::Render(
        Mutation::ReproducibleRefUnverified,
    ));
    let previous = live.audit.take();
    let decoded = record::decode(bytes, run.key);
    let seq = decoded.as_ref().map_or(0, |gate| gate.seq);
    let prior = previous
        .as_ref()
        .map(|audit| (audit.edits, audit.canonical.clone()));
    let mut fork = None;
    let image = match (previous, decoded) {
        (Some(audit), Some(gate)) if !resume::sampled(seq) && gate.seq == audit.image.last + 1 => {
            let mut image = audit.image;
            image.apply(gate.seq, gate);
            image
        }
        (_, None) => {
            run.fail(
                Invariant::D5,
                format!(
                    "the gate appended after seq {} does not decode",
                    live.last.saturating_sub(1)
                ),
            );
            return;
        }
        _ => {
            let mut forked = store.fork();
            match resume::resume(forked.as_mut(), run) {
                Ok(resumed) => {
                    fork = Some(forked);
                    resumed.live
                }
                Err(_) => {
                    run.fail(
                        Invariant::D5,
                        "a resume read crashed with no fault armed".to_owned(),
                    );
                    return;
                }
            }
        }
    };
    let (rendered, edits) = resident(run, live, workspace);
    let mut streamed = Streamed {
        store: fork.as_mut(),
        chunks: &live.chunks,
        workspace,
        verify,
        refs: 0,
    };
    let (resumed, resumed_edits) = render(&image, policy, &mut streamed, mutation);
    if streamed.refs > 0 {
        run.cover("resume_workspace_ref");
    }
    if resumed != rendered {
        run.fail(
            Invariant::D5,
            format!(
                "render after resume at seq {} differs from the live render at byte {} ({} resumed bytes, {} live)",
                image.last,
                first_difference(&resumed, &rendered),
                resumed.len(),
                rendered.len()
            ),
        );
    } else if resumed_edits != edits {
        run.fail(
            Invariant::D5,
            format!("edit points after resume at seq {} differ: {resumed_edits:?} resumed, {edits:?} live", image.last),
        );
    }
    if let Some((before, canonical)) = prior {
        if before == edits {
            run.cover("render_prefix_checked");
            if !rendered.starts_with(&canonical) {
                run.fail(
                    Invariant::D5,
                    format!(
                        "the render at seq {} is not an extension of the previous one at byte {} with no declared edit point",
                        live.last,
                        first_difference(&rendered, &canonical)
                    ),
                );
            }
        } else {
            if before.root != edits.root {
                run.cover("render_edit_compaction");
            }
            if before.cleared_below != edits.cleared_below {
                run.cover("render_edit_cleared");
            }
            if before.dropped != edits.dropped {
                run.count("thinking_edit_points", 1);
            }
        }
    }
    live.audit = Some(Box::new(Audit {
        image,
        edits,
        canonical: rendered,
    }));
}

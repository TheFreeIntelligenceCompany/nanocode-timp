use nanocode_sync::{Pages, SectionBytes};
use std::sync::Arc;

use nanocode_durability_core::{
    DIGEST_BYTES, Digest, FoldError, PackRead, PackSource, Packed, SectionSource, Snapshot, Split,
    StoreError, Values,
};
use nanocode_gatelog::sections::{self, Assembled, Assembler, Chunks, Section, Sections};
use nanocode_gatelog::{
    Codec, GateStore, Hash, Head as GateHead, LiveContext, LiveError, LiveSink, OpenedLive,
    Session, SnapshotReader, SnapshotSink, SnapshotWriter, StreamingLiveSections, Tip, WireError,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::sim::Refusal;
use crate::turns::SnapshotTurns;

const JSON_STATE: u8 = 0;

const PACKED_STATE: u8 = 1;

pub(crate) type Sealed = sections::Sealed;

pub(crate) async fn read_snapshot(
    store: &dyn GateStore,
    session: &Session,
) -> Result<Option<Assembled>, StoreError> {
    let mut assembler = Assembler::new(session.key());
    if crate::sim::mutated(crate::sim::Mutation::SnapshotHeadMisread) {
        let mut misread = Misread(&mut assembler);
        store.snapshot_rows(session, &mut misread).await?;
    } else {
        store.snapshot_rows(session, &mut assembler).await?;
    }
    let opened = assembler.opened();
    let refusal = if assembler.unread() {
        Refusal::Version
    } else {
        Refusal::Broken
    };
    let assembled = assembler.finish();
    if opened && assembled.is_none() {
        crate::sim::refused_sections(refusal);
    }
    Ok(assembled)
}

pub(crate) enum OpenedSnapshotOrLive {
    Absent,
    Snapshot(Option<Assembled>, Tip),
    Live(GateHead, Option<u64>),
}

pub(crate) async fn open_snapshot_or_live(
    store: &dyn GateStore,
    session: &Session,
    live: &mut dyn LiveSink,
) -> Result<OpenedSnapshotOrLive, StoreError> {
    let mut assembler = Assembler::new(session.key());
    let opened = if crate::sim::mutated(crate::sim::Mutation::SnapshotHeadMisread) {
        let mut misread = Misread(&mut assembler);
        store.open_live(session, &mut misread, live).await?
    } else {
        store.open_live(session, &mut assembler, live).await?
    };
    match opened {
        OpenedLive::Absent => Ok(OpenedSnapshotOrLive::Absent),
        OpenedLive::Live(head, check) => Ok(OpenedSnapshotOrLive::Live(head, check)),
        OpenedLive::Snapshot(tip) => {
            let opened_snap = assembler.opened();
            let refusal = if assembler.unread() {
                Refusal::Version
            } else {
                Refusal::Broken
            };
            let assembled = assembler.finish();
            if opened_snap && assembled.is_none() {
                crate::sim::refused_sections(refusal);
            }
            Ok(OpenedSnapshotOrLive::Snapshot(assembled, tip))
        }
    }
}

pub(crate) async fn read_snapshot_and_tip(
    store: &dyn GateStore,
    session: &Session,
) -> Result<Option<(Assembled, Tip)>, StoreError> {
    let mut assembler = Assembler::new(session.key());
    let tip = if crate::sim::mutated(crate::sim::Mutation::SnapshotHeadMisread) {
        let mut misread = Misread(&mut assembler);
        store.snapshot_rows_and_tip(session, &mut misread).await?
    } else {
        store.snapshot_rows_and_tip(session, &mut assembler).await?
    };
    let opened = assembler.opened();
    let refusal = if assembler.unread() {
        Refusal::Version
    } else {
        Refusal::Broken
    };
    let assembled = assembler.finish();
    if opened && assembled.is_none() {
        crate::sim::refused_sections(refusal);
    }
    Ok(assembled.zip(tip))
}

type LiveDecoded = (Kept, bool, LiveContext);

struct Misread<'a>(&'a mut Assembler);

impl SnapshotSink for Misread<'_> {
    fn row(&mut self, key: &[u8], body: &[u8]) -> Result<(), StoreError> {
        let mut body = body.to_vec();
        if key.is_empty()
            && let Some(byte) = body.get_mut(1)
        {
            *byte ^= 0x40;
        }
        self.0.row(key, &body)
    }
}

pub(crate) struct Kept {
    pub(crate) last: u64,
    pub(crate) root: u64,
    pub(crate) check: Option<u64>,
    pub(crate) template: Option<Hash>,
    pub(crate) route: Option<Vec<u8>>,
    pub(crate) fold: Snapshot,
    pub(crate) turns: Option<SnapshotTurns>,
}

#[derive(Deserialize, Serialize)]
struct Head {
    last: u64,
    root: u64,
    check: Option<u64>,
    template: Option<Hash>,
    route: Option<Vec<u8>>,
    family: String,
    format: u32,
    seq: u64,
    applied: u64,
    values: Values,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    turns: Option<SnapshotTurns>,
}

fn write_part(writer: &mut SnapshotWriter, part: &[u8]) -> Result<(), WireError> {
    writer.write(&(part.len() as u64).to_le_bytes())?;
    writer.write(part)
}

impl Kept {
    pub(crate) fn encode_live_only(
        last: u64,
        root: u64,
        check: Option<u64>,
        session_key: u64,
        codec: Codec,
        live: &LiveContext,
        chunks: &Chunks,
    ) -> Result<Option<Sealed>, String> {
        assert!(last > 0, "a live checkpoint covers at least one gate");
        let head = Head {
            last,
            root,
            check,
            template: None,
            route: None,
            family: String::new(),
            format: 0,
            seq: 0,
            applied: 0,
            values: Values::default(),
            turns: None,
        };
        let head = serde_json::to_vec(&head).map_err(|error| error.to_string())?;
        let Some(parts) = live.sections_streaming() else {
            return Ok(None);
        };
        let state = State::Json(b"null".to_vec());
        seal_sectioned(
            session_key,
            codec,
            (head, Vec::new()),
            state,
            Some(parts),
            Vec::new(),
            (live, chunks),
        )
        .map(Some)
    }

    pub(crate) fn live_snapshot_budget(live: &LiveContext, chunks: &Chunks) -> Option<u64> {
        if chunks.holds() {
            return None;
        }
        let parts = live.sections_streaming()?;
        let mut live_min = usize::try_from(parts.cold.section_len()).unwrap_or(usize::MAX);
        if !parts.index_regions().is_empty() {
            live_min = live_min.saturating_add(parts.index.len());
        }
        if !sections::chunks_pay(live_min) {
            return None;
        }
        Some(live.stored().saturating_sub(live_min as u64))
    }

    /// Exact lower bound on Sealed::written() when no prior chunk table exists (!chunks.known)
    /// and the raw sections already exceed the chunking threshold (chunks_pay).
    /// Lets facts::persist_snapshot skip sealed_turns and Kept::encode when the snapshot
    /// cannot possibly be smaller than live.stored().
    pub(crate) fn written_lower_bound(
        fold: &Snapshot,
        live: &LiveContext,
        chunks: &Chunks,
    ) -> u64 {
        if chunks.holds() {
            return 0;
        }
        let Some(live_sections) = live.sections_streaming() else {
            return 0;
        };
        let cold_len = usize::try_from(live_sections.cold.section_len()).unwrap_or(usize::MAX);
        let mut total = cold_len;
        if !live_sections.index_regions().is_empty() {
            total = total.saturating_add(live_sections.index.len());
        }
        if let Some(Packed::Deferred(source)) = &fold.packed
            && let Ok(Some(Split { sections, .. })) = source.split()
        {
            for (_, sec) in &sections {
                total = total.saturating_add(usize::try_from(sec.section_len()).unwrap_or(usize::MAX));
            }
        }
        if sections::chunks_pay(total) {
            total as u64
        } else {
            0
        }
    }

    pub(crate) fn encode(
        mut self,
        session_key: u64,
        codec: Codec,
        live: &LiveContext,
        chunks: &Chunks,
    ) -> Result<Sealed, String> {
        let values = std::mem::take(&mut self.fold.values);
        let values = values
            .iter()
            .flat_map(|digest| *digest.as_bytes())
            .collect();
        let head = Head {
            last: self.last,
            root: self.root,
            check: self.check,
            template: self.template,
            route: self.route,
            family: self.fold.family,
            format: self.fold.format,
            seq: self.fold.seq,
            applied: self.fold.applied,
            values: self.fold.values,
            turns: self.turns,
        };
        let head = serde_json::to_vec(&head).map_err(|error| error.to_string())?;
        let packed = self.fold.packed.take();
        let state = self.fold.state;
        let (state, sections) = match packed {
            Some(Packed::Deferred(source)) => {
                match source.split().map_err(|error| error.to_string())? {
                    Some(Split { head, sections }) => (State::Packed(head), sections),
                    None => (
                        State::Packed(
                            Packed::Deferred(source)
                                .into_bytes()
                                .map_err(|error| error.to_string())?,
                        ),
                        Vec::new(),
                    ),
                }
            }
            Some(Packed::Bytes(bytes)) => (State::Packed(bytes), Vec::new()),
            None => (State::Json(state.get().as_bytes().to_vec()), Vec::new()),
        };
        seal_sectioned(
            session_key,
            codec,
            (head, values),
            state,
            live.sections_streaming(),
            sections,
            (live, chunks),
        )
    }

    pub(crate) fn decode(
        session_key: u64,
        body: &[u8],
        verified: bool,
        pages: &[(u8, Arc<Pages>)],
    ) -> Option<Self> {
        let verify = !verified && !crate::sim::mutated(crate::sim::Mutation::SnapshotUnchecked);
        if !sections::sectioned(body) {
            return None;
        }
        let opened = Sections::open(session_key, body, verify).ok()?;
        let mut reader = opened.reader(sections::HEAD).ok()??;
        let (mut head, kind, state_len) = read_head(&mut reader)?;
        sectioned_values(&mut head, &opened)?;
        let (state, packed) = read_sectioned_state(
            &mut reader,
            &opened,
            session_key,
            body,
            kind,
            state_len,
            false,
            pages,
        )?;
        Some(Self::of(head, state, packed))
    }

    pub(crate) fn decode_live(
        session_key: u64,
        body: &[u8],
        tip: Tip,
        unvalidated: bool,
        verified: bool,
        pages: &[(u8, Arc<Pages>)],
    ) -> Option<LiveDecoded> {
        let verify = !verified && !crate::sim::mutated(crate::sim::Mutation::SnapshotUnchecked);
        if !sections::sectioned(body) {
            return None;
        }
        match Self::decode_sectioned_live(
            session_key,
            body,
            tip,
            unvalidated,
            verify,
            pages,
        ) {
            Ok(decoded) => decoded,
            Err(refusal) => {
                crate::sim::refused_sections(refusal);
                None
            }
        }
    }

    fn decode_sectioned_live(
        session_key: u64,
        body: &[u8],
        tip: Tip,
        unvalidated: bool,
        verify: bool,
        pages: &[(u8, Arc<Pages>)],
    ) -> Result<Option<LiveDecoded>, Refusal> {
        let broken = Refusal::Broken;
        let opened = Sections::open(session_key, body, verify).map_err(|_| broken)?;
        let mut reader = opened
            .reader(sections::HEAD)
            .map_err(|_| broken)?
            .ok_or(broken)?;
        let (mut head, kind, state_len) = read_head(&mut reader).ok_or(broken)?;
        sectioned_values(&mut head, &opened).ok_or(broken)?;
        let exact =
            tip.head.last == head.last && tip.head.root == head.root && tip.check == head.check;
        let at_tip = exact || unvalidated;
        let partial = !(head.last == 0
            || head.check.is_none()
            || tip.head.last < head.last
            || tip.head.root != head.root);
        if !(at_tip || partial) {
            return Ok(None);
        }
        let (fold, packed) = read_sectioned_state(
            &mut reader,
            &opened,
            session_key,
            body,
            kind,
            state_len,
            true,
            pages,
        )
        .ok_or(broken)?;
        let live_len = reader.read_u64().map_err(|_| broken)?;
        if live_len == 0 {
            return Ok(None);
        }
        if live_len != reader.remaining() {
            return Err(broken);
        }
        let state = reader.read_vec(live_len).map_err(|_| broken)?;
        let cold = match pages
            .iter()
            .find(|(kind, _)| *kind == sections::GATELOG_COLD)
        {
            Some((_, pages)) => SectionBytes::Paged(Arc::clone(pages)),
            None => {
                let bytes = opened
                    .unpacked(sections::GATELOG_COLD, session_key)
                    .map_err(|_| broken)?
                    .ok_or(broken)?;
                SectionBytes::Whole(Arc::<[u8]>::from(bytes.as_ref()))
            }
        };
        let index = opened
            .unpacked(sections::GATELOG_INDEX, session_key)
            .map_err(|_| broken)?
            .ok_or(broken)?;
        let live_head = if at_tip {
            tip.head
        } else {
            GateHead {
                epoch: tip.head.epoch,
                last: head.last,
                root: head.root,
                deferred_base: 0,
            }
        };
        let live = LiveContext::from_sections_paged(live_head, &state, &cold, &index).map_err(
            |error| match error {
                LiveError::Version { .. } => Refusal::Version,
                _ => broken,
            },
        )?;
        for kind in [
            sections::GATELOG_COLD,
            sections::GATELOG_INDEX,
            sections::FOLD_COLD,
        ] {
            if let Some(entry) = opened.entry(kind) {
                let len = pages
                    .iter()
                    .find(|(k, _)| *k == kind)
                    .map_or(entry.len, |(_, p)| p.len());
                live.stored_section(kind, (entry.codec == sections::RAW).then_some(len));
            }
        }
        Ok(Some((Self::of(head, fold, packed), at_tip, live)))
    }

    fn of(head: Head, state: Box<RawValue>, packed: Option<Packed>) -> Self {
        let fold = Snapshot {
            family: head.family,
            format: head.format,
            seq: head.seq,
            applied: head.applied,
            values: head.values,
            state,
            packed,
        };
        Self {
            last: head.last,
            root: head.root,
            check: head.check,
            template: head.template,
            route: head.route,
            fold,
            turns: head.turns,
        }
    }
}

fn source_regions(source: &dyn SectionSource) -> Vec<sections::Region> {
    source
        .regions()
        .into_iter()
        .filter_map(|(start, cut)| {
            Some(sections::Region {
                start: usize::try_from(start).ok()?,
                cut: cut.and_then(|cut| usize::try_from(cut).ok()),
            })
        })
        .collect()
}

enum State {
    Json(Vec<u8>),
    Packed(Vec<u8>),
}

fn seal_sectioned(
    session_key: u64,
    codec: Codec,
    (head, values): (Vec<u8>, Vec<u8>),
    state: State,
    live: Option<StreamingLiveSections>,
    fold: Vec<(u8, Arc<dyn SectionSource>)>,
    (context, chunks): (&LiveContext, &Chunks),
) -> Result<Sealed, String> {
    let live = live.unwrap_or_default();
    let cold_regions = live.cold_regions();
    let index_regions = live.index_regions();
    let cold_len = usize::try_from(live.cold.section_len()).unwrap_or(usize::MAX);
    let cold_source: Arc<dyn SectionSource> = Arc::clone(&live.cold) as Arc<dyn SectionSource>;
    let pack = |kind: u8, plain: Vec<u8>| {
        if context.stays_raw(kind, plain.len()) {
            return Ok(Section::raw(kind, plain));
        }
        Section::packed(kind, codec, session_key, plain).map_err(|error| error.to_string())
    };
    let first = {
        let (kind, state_bytes) = match &state {
            State::Json(json) => (JSON_STATE, json.as_slice()),
            State::Packed(packed) => (PACKED_STATE, packed.as_slice()),
        };
        Section::streamed(sections::HEAD, codec, |writer| {
            write_part(writer, &head)?;
            writer.write(&[kind])?;
            write_part(writer, state_bytes)?;
            write_part(writer, &live.state)
        })
        .map_err(|error: WireError| error.to_string())?
    };
    drop(head);
    drop(state);
    let pre_chunk = {
        let mut raw_total = first
            .len()
            .saturating_add(cold_len)
            .saturating_add(live.index.len())
            .saturating_add(values.len());
        for (_, source) in &fold {
            raw_total = raw_total
                .saturating_add(usize::try_from(source.section_len()).unwrap_or(usize::MAX));
        }
        sections::chunks_pay(raw_total)
    };
    let index_raw = (!pre_chunk
        && !index_regions.is_empty()
        && !context.stays_raw(sections::GATELOG_INDEX, live.index.len()))
    .then(|| live.index.clone());
    let mut all = vec![
        first,
        if pre_chunk || context.stays_raw(sections::GATELOG_COLD, cold_len) {
            Section::sourced(sections::GATELOG_COLD, Arc::clone(&cold_source))
        } else {
            pack(sections::GATELOG_COLD, live.cold.to_vec())?
        },
        if pre_chunk && !index_regions.is_empty() {
            Section::raw(sections::GATELOG_INDEX, live.index)
        } else {
            pack(sections::GATELOG_INDEX, live.index)?
        },
    ];
    let mut sources = Vec::with_capacity(fold.len());
    for (kind, source) in fold {
        if kind < sections::FOLD_COLD || all.iter().any(|section| section.kind == kind) {
            return Err(format!(
                "a fold keeps section kind {kind}, which it can't own"
            ));
        }
        sources.push((kind, Arc::clone(&source)));
        let mut section = if !pre_chunk
            && kind == sections::FOLD_COLD
            && !context.stays_raw(
                kind,
                usize::try_from(source.section_len()).unwrap_or(usize::MAX),
            ) {
            let mut plain = Vec::with_capacity(usize::try_from(source.section_len()).unwrap_or(0));
            source
                .write_section(&mut |chunk| {
                    plain.extend_from_slice(chunk);
                    Ok(())
                })
                .map_err(|error| error.to_string())?;
            pack(kind, plain)?
        } else {
            Section::sourced(kind, source)
        };
        if !sections::REQUIRED.contains(&kind) {
            section.flags = sections::OPTIONAL;
        }
        all.push(section);
    }
    if !all
        .iter()
        .any(|section| section.kind == sections::FOLD_COLD)
    {
        all.push(Section::raw(sections::FOLD_COLD, Vec::new()));
    }
    if !values.is_empty() {
        all.push(Section::raw(sections::VALUES, values));
    }
    let total: usize = all.iter().map(Section::len).sum();
    if sections::chunks_pay(total) {
        let mut index_raw = index_raw;
        for section in &mut all {
            let flags = section.flags;
            if section.kind == sections::GATELOG_COLD {
                *section = Section::sourced(sections::GATELOG_COLD, Arc::clone(&cold_source))
                    .regions(cold_regions.clone());
            } else if section.kind == sections::VALUES {
                let raw = std::mem::take(&mut section.bytes);
                *section = Section::raw(sections::VALUES, raw).regions(vec![sections::Region {
                    start: 0,
                    cut: None,
                }]);
            } else if section.kind == sections::GATELOG_INDEX && !index_regions.is_empty() {
                let raw = index_raw
                    .take()
                    .unwrap_or_else(|| std::mem::take(&mut section.bytes));
                *section =
                    Section::raw(sections::GATELOG_INDEX, raw).regions(index_regions.clone());
            } else if let Some((_, source)) = sources.iter().find(|(kind, _)| *kind == section.kind)
                && let regions = source_regions(source.as_ref())
                && !regions.is_empty()
            {
                *section = Section::sourced(section.kind, Arc::clone(source)).regions(regions);
            }
            section.flags = flags;
        }
    }
    for section in &all {
        context.stored_section(
            section.kind,
            (section.codec == sections::RAW).then(|| section.len()),
        );
    }
    sections::seal_chunked(session_key, all, chunks).map_err(|error| error.to_string())
}

fn read_sectioned_state(
    reader: &mut SnapshotReader<'_>,
    opened: &Sections<'_>,
    session_key: u64,
    body: &[u8],
    kind: u8,
    state_len: u64,
    past: bool,
    pages: &[(u8, Arc<Pages>)],
) -> Option<(Box<RawValue>, Option<Packed>)> {
    match kind {
        JSON_STATE => read_state(reader, session_key, body, kind, state_len, past),
        PACKED_STATE => {
            let mut kept = Vec::new();
            for entry in opened.entries() {
                if entry.kind >= sections::FOLD_COLD && entry.kind != sections::VALUES {
                    let held = match pages.iter().find(|(kind, _)| *kind == entry.kind) {
                        Some((_, pages)) => SectionBytes::Paged(Arc::clone(pages)),
                        None => {
                            let bytes = opened.unpacked(entry.kind, session_key).ok()??;
                            SectionBytes::Whole(Arc::<[u8]>::from(bytes.as_ref()))
                        }
                    };
                    kept.push((entry.kind, held));
                }
            }
            let (body_box, state_bytes, at) = if past {
                let bytes = reader.read_vec(state_len).ok()?;
                (Box::default(), Some(bytes.into_boxed_slice()), 0)
            } else {
                let at = reader.len() - reader.remaining();
                (body.into(), None, at)
            };
            let sealed = SealedState {
                body: body_box,
                state: state_bytes,
                session_key,
                at,
                len: state_len,
                sections: Some(kept),
            };
            Some((
                RawValue::NULL.to_owned(),
                Some(Packed::Deferred(Arc::new(sealed))),
            ))
        }
        _ => None,
    }
}

fn sectioned_values(head: &mut Head, opened: &Sections<'_>) -> Option<()> {
    let Some(bytes) = opened.raw(sections::VALUES).ok()? else {
        return Some(());
    };
    if !head.values.is_empty() || bytes.len() % DIGEST_BYTES != 0 {
        return None;
    }
    head.values = Values::of(
        bytes
            .chunks_exact(DIGEST_BYTES)
            .map(|digest| Digest::from_bytes(digest.try_into().expect("a digest chunk")))
            .collect(),
    );
    Some(())
}

fn read_head(reader: &mut SnapshotReader<'_>) -> Option<(Head, u8, u64)> {
    let head_len = reader.read_u64().ok()?;
    let head = reader.read_vec(head_len).ok()?;
    let head: Head = serde_json::from_slice(&head).ok()?;
    let kind = reader.read_u8().ok()?;
    let state_len = reader.read_u64().ok()?;
    if state_len > reader.remaining() {
        return None;
    }
    Some((head, kind, state_len))
}

fn read_state(
    reader: &mut SnapshotReader<'_>,
    session_key: u64,
    body: &[u8],
    kind: u8,
    state_len: u64,
    past: bool,
) -> Option<(Box<RawValue>, Option<Packed>)> {
    match kind {
        JSON_STATE => {
            let json = String::from_utf8(reader.read_vec(state_len).ok()?).ok()?;
            Some((RawValue::from_string(json).ok()?, None))
        }
        PACKED_STATE => {
            if past {
                let bytes = reader.read_vec(state_len).ok()?;
                return Some((RawValue::NULL.to_owned(), Some(Packed::Bytes(bytes))));
            }
            let at = reader.len() - reader.remaining();
            let sealed = SealedState {
                body: body.into(),
                state: None,
                session_key,
                at,
                len: state_len,
                sections: None,
            };
            Some((
                RawValue::NULL.to_owned(),
                Some(Packed::Deferred(Arc::new(sealed))),
            ))
        }
        _ => None,
    }
}

struct SealedState {
    body: Box<[u8]>,
    state: Option<Box<[u8]>>,
    session_key: u64,
    at: u64,
    len: u64,
    sections: Option<Vec<(u8, SectionBytes)>>,
}

impl SealedState {
    fn opened(&self) -> Result<SnapshotReader<'_>, FoldError> {
        let failed = |error: WireError| FoldError::Encode(error.to_string());
        let mut reader = match self.sections {
            Some(_) => Sections::open(self.session_key, &self.body, false)
                .and_then(|opened| opened.reader(sections::HEAD))
                .map_err(failed)?
                .ok_or_else(|| {
                    FoldError::Encode("a sectioned snapshot lost its head".to_owned())
                })?,
            None => return Err(failed(WireError::Truncated)),
        };
        reader
            .skip(self.at)
            .map_err(|error| FoldError::Encode(error.to_string()))?;
        Ok(reader)
    }
}

impl PackSource for SealedState {
    fn packed_len(&self) -> u64 {
        self.len
    }

    fn pack_into(
        &self,
        write: &mut dyn FnMut(&[u8]) -> Result<(), FoldError>,
    ) -> Result<(), FoldError> {
        if let Some(state) = &self.state {
            return write(state);
        }
        let mut reader = self.opened()?;
        let mut failed = None;
        let read = reader.each(self.len, |chunk| {
            write(chunk).map_err(|error| {
                let reason = error.to_string();
                failed = Some(error);
                WireError::Codec(reason)
            })
        });
        if let Some(error) = failed {
            return Err(error);
        }
        read.map_err(|error| FoldError::Encode(error.to_string()))
    }

    fn reader(&self) -> Result<Box<dyn PackRead + '_>, FoldError> {
        if let Some(state) = &self.state {
            return Ok(Box::new(SliceRead {
                bytes: state,
                sections: self.sections.as_deref().unwrap_or_default(),
            }));
        }
        Ok(Box::new(SealedRead {
            reader: self.opened()?,
            left: self.len,
            sections: self.sections.as_deref().unwrap_or_default(),
        }))
    }

    fn split(&self) -> Result<Option<Split>, FoldError> {
        let Some(kept) = &self.sections else {
            return Ok(None);
        };
        let mut head = Vec::with_capacity(usize::try_from(self.len).unwrap_or(0));
        self.pack_into(&mut |chunk| {
            head.extend_from_slice(chunk);
            Ok(())
        })?;
        Ok(Some(Split {
            head,
            sections: kept
                .iter()
                .map(|(kind, bytes)| (*kind, Arc::new(bytes.clone()) as Arc<dyn SectionSource>))
                .collect(),
        }))
    }
}

struct SliceRead<'a> {
    bytes: &'a [u8],
    sections: &'a [(u8, SectionBytes)],
}

impl PackRead for SliceRead<'_> {
    fn remaining(&self) -> u64 {
        self.bytes.len() as u64
    }

    fn read_exact(&mut self, into: &mut [u8]) -> Result<(), FoldError> {
        if into.len() > self.bytes.len() {
            return Err(FoldError::Encode("a packed state ended early".to_owned()));
        }
        into.copy_from_slice(&self.bytes[..into.len()]);
        self.bytes = &self.bytes[into.len()..];
        Ok(())
    }

    fn section(&self, kind: u8) -> Option<SectionBytes> {
        self.sections
            .iter()
            .find(|(kept, _)| *kept == kind)
            .map(|(_, bytes)| bytes.clone())
    }
}

struct SealedRead<'a> {
    reader: SnapshotReader<'a>,
    left: u64,
    sections: &'a [(u8, SectionBytes)],
}

impl PackRead for SealedRead<'_> {
    fn remaining(&self) -> u64 {
        self.left
    }

    fn section(&self, kind: u8) -> Option<SectionBytes> {
        self.sections
            .iter()
            .find(|(held, _)| *held == kind)
            .map(|(_, bytes)| bytes.clone())
    }

    fn read_exact(&mut self, out: &mut [u8]) -> Result<(), FoldError> {
        if out.len() as u64 > self.left {
            return Err(FoldError::Encode(format!(
                "a packed read of {} bytes passes the {} left",
                out.len(),
                self.left
            )));
        }
        self.reader
            .read_exact(out)
            .map_err(|error| FoldError::Encode(error.to_string()))?;
        self.left -= out.len() as u64;
        Ok(())
    }
}


use std::sync::{Arc, OnceLock};

use nanocode_durability_core::FoldError;

use super::{ColdBlock, Kept, KeptBody, KeptSource, wire_text::WireText};
use crate::durability::v7;

pub(super) const KIND: u8 = v7::FOLD_COLD_KIND;
const VERSION: u8 = v7::FOLD_COLD_WIRE_VERSION;
const WIRED: u8 = v7::FOLD_COLD_WIRE_VERSION;
const GROUPED: u8 = v7::FOLD_COLD_GROUPED;
const HEAD: usize = v7::FOLD_COLD_HEAD;
const BLOCK: usize = v7::FOLD_COLD_BLOCK;
const RECORD: usize = v7::FOLD_COLD_RECORD;
const DICTIONARY_AT: usize = v7::FOLD_COLD_DICTIONARY_AT;
const COLD_SLOT: u8 = v7::RECORD_COLD;
const INDEXED: u8 = v7::RECORD_INDEXED;
const KNOWN: u8 = v7::RECORD_INDEX_KNOWN;
const CLEARABLE: u8 = v7::RECORD_CLEARABLE;
const BASH: u16 = v7::BLOCK_BASH;
const WIRE: u16 = v7::BLOCK_WIRE;
const UNNAMED: u32 = u32::MAX;

fn malformed(seq: u64, what: &str) -> FoldError {
    FoldError::Decode {
        seq,
        reason: format!("a Claude fold's cold section has no {what}"),
    }
}

fn word<const N: usize>(bytes: &[u8], at: usize) -> [u8; N] {
    bytes[at..at + N]
        .try_into()
        .expect("a fixed field fits its section")
}

fn content_size(frame: &[u8]) -> Option<u64> {
    match nanocode_zstd::parse_frame_header(frame) {
        Ok(nanocode_zstd::FrameHeader::Zstandard(header)) => header.content_size,
        _ => None,
    }
}

fn inflate_upto(
    frame: &[u8],
    dictionary: &'static [u8],
    size: usize,
    exact: bool,
) -> Option<Vec<u8>> {
    let plain = inflate_any(frame, dictionary, size)?;
    (!exact || plain.len() == size).then_some(plain)
}

fn inflate(frame: &[u8], dictionary: &'static [u8], size: usize) -> Option<Vec<u8>> {
    inflate_upto(frame, dictionary, size, true)
}

fn inflate_any(frame: &[u8], dictionary: &'static [u8], size: usize) -> Option<Vec<u8>> {
    let options = nanocode_zstd::DecoderOptions {
        max_output_size: Some(size),
        single_frame: true,
        ..nanocode_zstd::DecoderOptions::default()
    };
    let mut decoder = match dictionary.is_empty() {
        true => nanocode_zstd::StreamingDecoder::new(options),
        false => nanocode_zstd::StreamingDecoder::with_dictionary(
            options,
            std::borrow::Cow::Borrowed(dictionary),
        ),
    };
    decoder.push(frame).ok()?;
    decoder.finish().ok()?;
    Some(decoder.take_output())
}

pub(crate) struct FoldIndex {
    section: Arc<[u8]>,
    frames: Box<[(usize, usize, usize)]>,
    plain: usize,
    dictionary: &'static [u8],
    records: Box<[(u8, u32)]>,
    decoded: OnceLock<Option<Decoded>>,
}

struct Decoded {
    plain: Vec<u8>,
    starts: Box<[u32]>,
}

impl FoldIndex {
    pub(crate) fn has_index(&self, message: u32) -> bool {
        if message == UNNAMED {
            return false;
        }
        let (flags, len) = self.records[message as usize];
        flags & KNOWN != 0 && len > 0
    }

    pub(crate) fn is_known_empty(&self, message: u32) -> bool {
        if message == UNNAMED {
            return false;
        }
        let (flags, len) = self.records[message as usize];
        flags & KNOWN != 0 && len == 0
    }

    pub(crate) fn get(&self, message: u32) -> Option<&[u8]> {
        if message == UNNAMED {
            return None;
        }
        let (flags, len) = self.records[message as usize];
        if flags & KNOWN == 0 {
            return None;
        }
        if len == 0 {
            return Some(&[]);
        }
        let decoded = self.decoded.get_or_init(|| self.decode()).as_ref()?;
        let start = decoded.starts[message as usize] as usize;
        Some(&decoded.plain[start..start + len as usize])
    }

    fn decode(&self) -> Option<Decoded> {
        let mut plain = Vec::with_capacity(self.plain);
        for &(at, len, size) in &self.frames {
            plain.extend_from_slice(&inflate(
                &self.section[at..at + len],
                self.dictionary,
                size,
            )?);
        }
        let mut starts = Vec::with_capacity(self.records.len());
        let mut at = 0_u64;
        for (_, len) in &self.records {
            starts.push(u32::try_from(at).ok()?);
            at += u64::from(*len);
        }
        if at != plain.len() as u64
            && !crate::sim::mutated(crate::sim::Mutation::SnapshotIndexUnchecked)
        {
            return None;
        }
        Some(Decoded {
            plain,
            starts: starts.into_boxed_slice(),
        })
    }
}

fn index_frames(area: &[u8], version: u8) -> Option<Vec<(usize, usize)>> {
    if area.is_empty() {
        return Some(Vec::new());
    }
    if version < GROUPED {
        return Some(vec![(0, area.len())]);
    }
    let count_at = area.len().checked_sub(4)?;
    let count = u32::from_le_bytes(word(area, count_at)) as usize;
    let lens_at = count_at.checked_sub(count.checked_mul(4)?)?;
    let mut frames = Vec::with_capacity(count);
    let mut at = 0_usize;
    for frame in 0..count {
        let len = u32::from_le_bytes(word(area, lens_at + frame * 4)) as usize;
        frames.push((at, len));
        at = at.checked_add(len)?;
    }
    (at == lens_at).then_some(frames)
}

struct Entry {
    frame_at: usize,
    frame_len: usize,
    plain_len: u32,
    slots: u16,
    bash: bool,
    wire: bool,
}

pub(super) fn restore(
    seq: u64,
    section: &nanocode_sync::SectionBytes,
    count: usize,
    wire: Option<&nanocode_sync::SectionBytes>,
) -> Result<Vec<Kept>, FoldError> {
    if section.len() < HEAD {
        return Err(malformed(seq, "head"));
    }
    let front: Arc<[u8]> = match section.whole() {
        Some(whole) => Arc::clone(whole),
        None => {
            let head = section
                .read(0..HEAD)
                .ok_or_else(|| malformed(seq, "head"))?;
            let block_count = u32::from_le_bytes(word(&head, 4)) as usize;
            let records_len = u32::from_le_bytes(word(&head, 12)) as usize;
            let index_len = u32::from_le_bytes(word(&head, 16)) as usize;
            let frames_at = block_count
                .checked_mul(BLOCK)
                .and_then(|table| table.checked_add(HEAD))
                .and_then(|at| at.checked_add(records_len))
                .and_then(|at| at.checked_add(index_len))
                .filter(|&at| at <= section.len())
                .ok_or_else(|| malformed(seq, "length its head gives"))?;
            Arc::from(
                section
                    .read(0..frames_at)
                    .ok_or_else(|| malformed(seq, "length its head gives"))?
                    .as_ref(),
            )
        }
    };
    let bytes: &[u8] = &front;
    let [version, flags] = word::<2>(bytes, 0);
    let reserved = u16::from_le_bytes(word(bytes, 2));
    if version > VERSION {
        return Err(FoldError::Decode {
            seq,
            reason: format!(
                "a Claude fold's cold section is at version {version}, past the {VERSION} this reader reads"
            ),
        });
    }
    if version == 0 || flags != 0 || reserved != 0 {
        return Err(malformed(seq, "known version or flags"));
    }
    let block_count = u32::from_le_bytes(word(bytes, 4)) as usize;
    let message_count = u32::from_le_bytes(word(bytes, 8)) as usize;
    let records_len = u32::from_le_bytes(word(bytes, 12)) as usize;
    let index_len = u32::from_le_bytes(word(bytes, 16)) as usize;
    let frames_len = usize::try_from(u64::from_le_bytes(word(bytes, 20)))
        .map_err(|_| malformed(seq, "frames length"))?;
    let dictionary: &'static [u8] = match u32::from_le_bytes(word(bytes, DICTIONARY_AT)) {
        0 => &[],
        id => nanocode_gatelog::shipped(u64::from(id))
            .ok_or_else(|| malformed(seq, "shipped dictionary"))?
            .bytes(),
    };
    let records_at = block_count
        .checked_mul(BLOCK)
        .and_then(|table| table.checked_add(HEAD))
        .ok_or_else(|| malformed(seq, "block table"))?;
    let index_at = records_at
        .checked_add(records_len)
        .ok_or_else(|| malformed(seq, "records"))?;
    let frames_at = index_at
        .checked_add(index_len)
        .ok_or_else(|| malformed(seq, "index area"))?;
    if frames_at.checked_add(frames_len) != Some(section.len()) {
        return Err(malformed(seq, "length its head gives"));
    }
    if message_count != count {
        return Err(malformed(seq, "record for each message"));
    }
    let frames_checked = !crate::sim::mutated(crate::sim::Mutation::SnapshotFrameUnchecked);
    let slots_checked = !crate::sim::mutated(crate::sim::Mutation::SnapshotSlotsUnchecked);
    let index_checked = !crate::sim::mutated(crate::sim::Mutation::SnapshotIndexUnchecked);
    let mut table = Vec::with_capacity(block_count);
    let mut next = 0_usize;
    for block in 0..block_count {
        let base = HEAD + block * BLOCK;
        let frame_at = usize::try_from(u64::from_le_bytes(word(bytes, base)))
            .map_err(|_| malformed(seq, "block frame"))?;
        let frame_len = u32::from_le_bytes(word(bytes, base + 8)) as usize;
        let plain_len = u32::from_le_bytes(word(bytes, base + 12));
        let slots = u16::from_le_bytes(word(bytes, base + 16));
        let flags = u16::from_le_bytes(word(bytes, base + 18));
        let reserved = u32::from_le_bytes(word(bytes, base + 20));
        let known = if version >= WIRED { BASH | WIRE } else { BASH };
        if flags & !known != 0 || reserved != 0 || slots == 0 {
            return Err(malformed(seq, "known block entry"));
        }
        if frames_checked && frame_at != next {
            return Err(malformed(seq, "blocks tiling the frames area"));
        }
        if frame_at
            .checked_add(frame_len)
            .is_none_or(|end| end > frames_len)
        {
            return Err(malformed(seq, "block frame inside the frames area"));
        }
        next = frame_at + frame_len;
        table.push(Entry {
            frame_at,
            frame_len,
            plain_len,
            slots,
            bash: flags & BASH != 0,
            wire: flags & WIRE != 0,
        });
    }
    if frames_checked && next != frames_len {
        return Err(malformed(seq, "blocks filling the frames area"));
    }
    let columns_checked = !crate::sim::mutated(crate::sim::Mutation::SnapshotColumnsUnchecked);
    let records = match records_len {
        0 if message_count == 0 => Vec::new(),
        0 => return Err(malformed(seq, "records")),
        len => inflate_upto(
            &bytes[records_at..records_at + len],
            dictionary,
            message_count * RECORD,
            columns_checked,
        )
        .ok_or_else(|| malformed(seq, "records frame of a full column per field"))?,
    };
    let n = message_count;
    let column = |at: usize, width: usize, record: usize| -> &[u8] {
        let start = at * n + record * width;
        &records[start..start + width]
    };
    let index_frames = index_frames(&bytes[index_at..index_at + index_len], version)
        .ok_or_else(|| malformed(seq, "index frames tiling the index area"))?;
    let mut frames = Vec::with_capacity(index_frames.len());
    let mut index_plain = 0_usize;
    for (at, len) in index_frames {
        let size = content_size(&bytes[index_at + at..index_at + at + len])
            .and_then(|size| usize::try_from(size).ok())
            .ok_or_else(|| malformed(seq, "index frame size"))?;
        index_plain = index_plain
            .checked_add(size)
            .ok_or_else(|| malformed(seq, "index frame size"))?;
        frames.push((index_at + at, len, size));
    }
    let mut names: Vec<Vec<u32>> = table
        .iter()
        .map(|entry| vec![UNNAMED; usize::from(entry.slots)])
        .collect();
    let mut clearables: Vec<Vec<u64>> = table
        .iter()
        .map(|entry| vec![0_u64; usize::from(entry.slots).div_ceil(64)])
        .collect();
    let mut kept = Vec::with_capacity(count);
    let mut places = Vec::with_capacity(count);
    let mut lens = Vec::with_capacity(count);
    let mut indexed = 0_u64;
    for record in 0..n {
        let kind = column(0, 1, record)[0];
        let flags = column(1, 1, record)[0];
        let slot = u16::from_le_bytes(word(column(2, 2, record), 0));
        let block = u32::from_le_bytes(word(column(4, 4, record), 0)) as usize;
        let len = u32::from_le_bytes(word(column(8, 4, record), 0));
        let message = u32::try_from(record).map_err(|_| malformed(seq, "message position"))?;
        match kind {
            INDEXED if flags == 0 && slot == 0 && block == 0 && len == 0 => {
                kept.push(Kept::Indexed(None));
            }
            COLD_SLOT if flags & !(KNOWN | CLEARABLE) == 0 && (flags & KNOWN != 0 || len == 0) => {
                let named = names
                    .get_mut(block)
                    .and_then(|slots| slots.get_mut(usize::from(slot)));
                match named {
                    Some(named) if *named != UNNAMED && slots_checked => {
                        return Err(malformed(seq, "slot named once"));
                    }
                    Some(named) => *named = message,
                    None if slots_checked => {
                        return Err(malformed(seq, "record inside its block's slots"));
                    }
                    None => {}
                }
                if flags & CLEARABLE != 0 {
                    let s = usize::from(slot);
                    if let Some(word) = clearables
                        .get_mut(block)
                        .and_then(|bits| bits.get_mut(s / 64))
                    {
                        *word |= 1_u64 << (s % 64);
                    }
                }
                places.push((message, block, slot));
                kept.push(Kept::Indexed(None));
            }
            _ => return Err(malformed(seq, "known record")),
        }
        indexed += u64::from(len);
        lens.push((flags, len));
    }
    if index_checked && indexed != index_plain as u64 {
        return Err(malformed(seq, "indexes filling the index area"));
    }
    let index = Arc::new(FoldIndex {
        section: Arc::clone(&front),
        frames: frames.into_boxed_slice(),
        plain: index_plain,
        dictionary,
        records: lens.into_boxed_slice(),
        decoded: OnceLock::new(),
    });
    let wire = match table.iter().any(|entry| entry.wire) {
        true => Some(Arc::new(
            wire.and_then(WireText::parse)
                .ok_or_else(|| malformed(seq, "request body its blocks name"))?,
        )),
        false => None,
    };
    if let Some(text) = &wire {
        for (entry, named) in table.iter().zip(&names) {
            if !entry.wire {
                continue;
            }
            let mut len = 0_u64;
            for &message in named {
                len += text
                    .len(message)
                    .ok_or_else(|| malformed(seq, "request body message for each slot"))?
                    as u64;
            }
            if len != u64::from(entry.plain_len) {
                return Err(malformed(
                    seq,
                    "request body messages as long as their block",
                ));
            }
        }
    }
    let blocks: Vec<Arc<ColdBlock>> = table
        .iter()
        .zip(names)
        .zip(clearables)
        .map(|((entry, named), clearable)| {
            let start = frames_at + entry.frame_at;
            Arc::new(ColdBlock::kept(
                KeptBody {
                    source: KeptSource::Section(section.clone(), start..start + entry.frame_len),
                    slots: entry.slots,
                    plain_len: entry.plain_len,
                    bash: entry.bash,
                    clearable: clearable.into_boxed_slice(),
                    wire: entry.wire.then(|| {
                        Arc::clone(wire.as_ref().expect("a wire block has its request body"))
                    }),
                    wire_check: None,
                    frame_len: None,
                },
                dictionary,
                (Arc::clone(&index), named.into_boxed_slice()),
            ))
        })
        .collect();
    for (message, block, slot) in places {
        kept[message as usize] = Kept::Cold(Arc::clone(&blocks[block]), slot);
    }
    Ok(kept)
}

pub(super) fn render_spliced_direct(
    section: &nanocode_sync::SectionBytes,
    count: usize,
    wire: Option<&nanocode_sync::SectionBytes>,
    thinking_kept: bool,
    out: &mut Vec<u8>,
) -> Option<bool> {
    if count == 0
        || section.len() < HEAD
        || crate::sim::mutated(crate::sim::Mutation::SnapshotFrameUnchecked)
        || crate::sim::mutated(crate::sim::Mutation::SnapshotSlotsUnchecked)
        || crate::sim::mutated(crate::sim::Mutation::SnapshotIndexUnchecked)
        || crate::sim::mutated(crate::sim::Mutation::SnapshotColumnsUnchecked)
    {
        return None;
    }
    let head = section.read(0..HEAD)?;
    let [version, flags] = word::<2>(&head, 0);
    let reserved = u16::from_le_bytes(word(&head, 2));
    if version == 0 || version > VERSION || flags != 0 || reserved != 0 {
        return None;
    }
    let block_count = u32::from_le_bytes(word(&head, 4)) as usize;
    let message_count = u32::from_le_bytes(word(&head, 8)) as usize;
    let records_len = u32::from_le_bytes(word(&head, 12)) as usize;
    let index_len = u32::from_le_bytes(word(&head, 16)) as usize;
    let frames_len = usize::try_from(u64::from_le_bytes(word(&head, 20))).ok()?;
    if message_count != count || records_len == 0 {
        return None;
    }
    let dictionary: &'static [u8] = match u32::from_le_bytes(word(&head, DICTIONARY_AT)) {
        0 => &[],
        id => nanocode_gatelog::shipped(u64::from(id))?.bytes(),
    };
    let records_at = block_count.checked_mul(BLOCK)?.checked_add(HEAD)?;
    let index_at = records_at.checked_add(records_len)?;
    let frames_at = index_at.checked_add(index_len)?;
    if frames_at.checked_add(frames_len) != Some(section.len()) {
        return None;
    }
    let front = section.read(0..index_at)?;
    let bytes: &[u8] = &front;
    let known = if version >= WIRED { BASH | WIRE } else { BASH };
    let mut table = Vec::with_capacity(block_count);
    let mut next = 0_usize;
    for block in 0..block_count {
        let base = HEAD + block * BLOCK;
        let frame_at = usize::try_from(u64::from_le_bytes(word(bytes, base))).ok()?;
        let frame_len = u32::from_le_bytes(word(bytes, base + 8)) as usize;
        let plain_len = u32::from_le_bytes(word(bytes, base + 12));
        let slots = u16::from_le_bytes(word(bytes, base + 16));
        let block_flags = u16::from_le_bytes(word(bytes, base + 18));
        let block_reserved = u32::from_le_bytes(word(bytes, base + 20));
        if block_flags & !known != 0
            || block_reserved != 0
            || slots == 0
            || frame_at != next
            || frame_at
                .checked_add(frame_len)
                .is_none_or(|end| end > frames_len)
        {
            return None;
        }
        next = frame_at + frame_len;
        table.push(Entry {
            frame_at,
            frame_len,
            plain_len,
            slots,
            bash: block_flags & BASH != 0,
            wire: block_flags & WIRE != 0,
        });
    }
    if next != frames_len {
        return None;
    }
    let records = inflate(
        &bytes[records_at..records_at + records_len],
        dictionary,
        count.checked_mul(RECORD)?,
    )?;
    let n = count;
    let column = |at: usize, width: usize, record: usize| -> &[u8] {
        let start = at * n + record * width;
        &records[start..start + width]
    };
    let wire_limit = match wire {
        Some(wb) => {
            let wb_head = wb.read(0..32.min(wb.len()))?;
            if wb_head.len() >= 32 && wb_head[0] == 1 {
                (u32::from_le_bytes(word(&wb_head, 8)) as usize).min(count)
            } else {
                0
            }
        }
        None => 0,
    };
    for record in 0..n {
        let kind = column(0, 1, record)[0];
        let rec_flags = column(1, 1, record)[0];
        let slot = u16::from_le_bytes(word(column(2, 2, record), 0));
        let block = u32::from_le_bytes(word(column(4, 4, record), 0)) as usize;
        let len = u32::from_le_bytes(word(column(8, 4, record), 0));
        if kind != COLD_SLOT
            || rec_flags & !(KNOWN | CLEARABLE) != 0
            || (rec_flags & KNOWN == 0 && len != 0)
        {
            return None;
        }
        let entry = table.get(block)?;
        if slot >= entry.slots || (entry.wire && record >= wire_limit) {
            return None;
        }
    }
    let mut prev_system = false;
    let mut has_system = false;
    let mut cached_block: Option<(usize, Vec<u8>, Vec<u32>)> = None;
    let mut record = 0usize;
    while record < n {
        let block = u32::from_le_bytes(word(column(4, 4, record), 0)) as usize;
        if table[block].wire {
            let run_start = record;
            while record < n {
                let b = u32::from_le_bytes(word(column(4, 4, record), 0)) as usize;
                if !table[b].wire {
                    break;
                }
                record += 1;
            }
            let wb = wire?;
            super::ClaudeFold::append_wire_body_range(
                wb,
                run_start,
                record,
                thinking_kept,
                &mut prev_system,
                &mut has_system,
                out,
            )?;
            continue;
        }
        let slot = u16::from_le_bytes(word(column(2, 2, record), 0)) as usize;
        let needs_decode = cached_block.as_ref().is_none_or(|(b, _, _)| *b != block);
        if needs_decode {
            let entry = table.get(block)?;
            let start = frames_at + entry.frame_at;
            let frame_bytes = section.read(start..start + entry.frame_len)?;
            let raw: &[u8] = &frame_bytes;
            if raw.len() < 16 {
                return None;
            }
            let entries = u32::from_le_bytes(word(raw, 0)) as usize;
            let plain_len = u32::from_le_bytes(word(raw, 4));
            let comp_len = usize::try_from(u64::from_le_bytes(word(raw, 8))).ok()?;
            if entries != usize::from(entry.slots) || plain_len != entry.plain_len {
                return None;
            }
            let comp_end = 16usize.checked_add(comp_len)?;
            let ends_end = comp_end.checked_add(entries.checked_mul(4)?)?;
            if ends_end > raw.len() {
                return None;
            }
            let plain = inflate(&raw[16..comp_end], dictionary, plain_len as usize)?;
            let mut ends = Vec::with_capacity(entries);
            let mut last_end = 0u32;
            for i in 0..entries {
                let end = u32::from_le_bytes(word(raw, comp_end + i * 4));
                if end < last_end || end > plain_len {
                    return None;
                }
                ends.push(end);
                last_end = end;
            }
            if last_end != plain_len {
                return None;
            }
            cached_block = Some((block, plain, ends));
        }
        let (_, plain, ends) = cached_block.as_ref()?;
        let start = slot.checked_sub(1).map_or(0, |prev| ends[prev] as usize);
        let end = *ends.get(slot)? as usize;
        let msg = plain.get(start..end)?;
        if !thinking_kept && super::has_thinking_bytes(msg) {
            return None;
        }
        if !super::check_wire_message_role(msg, &mut prev_system, &mut has_system) {
            return None;
        }
        if !out.is_empty() {
            out.push(b',');
        }
        out.extend_from_slice(msg);
        record += 1;
    }
    (!out.is_empty() && !prev_system).then_some(has_system)
}

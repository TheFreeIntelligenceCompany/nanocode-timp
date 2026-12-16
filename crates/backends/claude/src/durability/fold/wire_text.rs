use std::sync::Arc;

const VERSION: u8 = 1;
const HEAD: usize = 32;
const CHUNK: usize = 24;

struct Chunk {
    frame: std::ops::Range<usize>,
    plain_len: usize,
}

pub(crate) struct WireText {
    section: nanocode_sync::SectionBytes,
    chunks: Box<[Chunk]>,
    places: Box<[(u32, u32, u32)]>,
    last: nanocode_sync::Atom<Option<(usize, Arc<[u8]>)>>,
}

fn word(bytes: &[u8], at: usize) -> Option<usize> {
    usize::try_from(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?)).ok()
}

fn wide(bytes: &[u8], at: usize) -> Option<usize> {
    usize::try_from(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?)).ok()
}

fn inflate(frame: &[u8], size: usize) -> Option<Vec<u8>> {
    let mut decoder = nanocode_zstd::StreamingDecoder::new(nanocode_zstd::DecoderOptions {
        max_output_size: Some(size),
        single_frame: true,
        ..nanocode_zstd::DecoderOptions::default()
    });
    decoder.push(frame).ok()?;
    decoder.finish().ok()?;
    let plain = decoder.take_output();
    (plain.len() == size).then_some(plain)
}

impl WireText {
    pub(crate) fn parse(section: &nanocode_sync::SectionBytes) -> Option<Self> {
        let head = section.read(0..HEAD.min(section.len()))?;
        if head.first() != Some(&VERSION) {
            return None;
        }
        let count = word(&head, 4)?;
        let total = word(&head, 8)?;
        let lengths_at = HEAD.checked_add(count.checked_mul(CHUNK)?)?;
        let seed_at = lengths_at.checked_add(word(&head, 12)?)?;
        let frames_at = seed_at.checked_add(word(&head, 16)?)?;
        let frames_len = wide(&head, 20)?;
        if frames_at.checked_add(frames_len)? != section.len() {
            return None;
        }
        let front = section.read(0..frames_at)?;
        let bytes: &[u8] = &front;
        let lengths = inflate(bytes.get(lengths_at..seed_at)?, total.checked_mul(4)?)?;
        let mut chunks = Vec::with_capacity(count);
        let mut places = Vec::with_capacity(total);
        let mut next = 0_usize;
        for chunk in 0..count {
            let entry = HEAD + chunk * CHUNK;
            let frame_at = frames_at.checked_add(wide(bytes, entry)?)?;
            let frame_end = frame_at.checked_add(word(bytes, entry + 8)?)?;
            let plain_len = word(bytes, entry + 12)?;
            let first = word(bytes, entry + 16)?;
            let messages = word(bytes, entry + 20)?;
            if first != next || messages == 0 || frame_end > section.len() {
                return None;
            }
            next = first.checked_add(messages)?;
            let mut start = 0_usize;
            for message in first..next {
                let at = message.checked_mul(4)?;
                let len = usize::try_from(u32::from_le_bytes(
                    lengths.get(at..at + 4)?.try_into().ok()?,
                ))
                .ok()?;
                let end = start.checked_add(len)?;
                places.push((
                    u32::try_from(chunk).ok()?,
                    u32::try_from(start).ok()?,
                    u32::try_from(len).ok()?,
                ));
                start = end.checked_add(1)?;
            }
            if start != plain_len.checked_add(1)? {
                return None;
            }
            chunks.push(Chunk {
                frame: frame_at..frame_end,
                plain_len,
            });
        }
        if next != total {
            return None;
        }
        Some(Self {
            section: section.clone(),
            chunks: chunks.into_boxed_slice(),
            places: places.into_boxed_slice(),
            last: nanocode_sync::Atom::new(None),
        })
    }

    pub(crate) fn len(&self, message: u32) -> Option<usize> {
        self.places
            .get(message as usize)
            .map(|&(_, _, len)| len as usize)
    }

    fn chunk(&self, chunk: usize) -> Option<Arc<[u8]>> {
        if let Some(cached) = self.last.read(|last| {
            last.as_ref()
                .filter(|(held, _)| *held == chunk)
                .map(|(_, plain)| Arc::clone(plain))
        }) {
            return Some(cached);
        }
        let entry = self.chunks.get(chunk)?;
        let plain: Arc<[u8]> =
            inflate(&self.section.read(entry.frame.clone())?, entry.plain_len)?.into();
        self.last.set(Some((chunk, Arc::clone(&plain))));
        Some(plain)
    }

    pub(crate) fn append(&self, message: u32, out: &mut Vec<u8>) -> Option<()> {
        let &(chunk, start, len) = self.places.get(message as usize)?;
        let plain = self.chunk(chunk as usize)?;
        out.extend_from_slice(plain.get(start as usize..start as usize + len as usize)?);
        Some(())
    }
}

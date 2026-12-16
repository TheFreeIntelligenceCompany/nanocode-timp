use crate::{
    DecoderOptions,
    block::{BLOCK_SIZE_MAX, BlockHeader, BlockType},
    decode::{append_bytes, append_repeated, decode_compressed_block_into},
    decode_out::DecodeOut,
    error::{Error, Result},
    frame::{FrameHeader, ZstandardFrameHeader, parse_frame_header_with_format},
    literals::LiteralsState,
    sequence::{OutputLimit, RepeatOffsets, SequenceTablesState},
    xxhash::Xxh64State,
};
use std::borrow::Cow;
use std::mem;
use std::ops::Range;
const FRAME_HEADER_BYTES_MAX: usize = 18;

pub struct StreamingDecoder {
    options: DecoderOptions,
    input: Vec<u8>,
    input_pos: usize,
    output: Vec<u8>,
    output_pos: usize,
    literals_scratch: Vec<u8>,
    state: DecoderState,
    spare_frame: Option<Box<FrameDecodeState>>,
    total_output_size: u64,
    finished_input: bool,
    input_dropped: usize,
    decoded_a_frame: bool,
    dictionary: Option<Cow<'static, [u8]>>,
}
impl StreamingDecoder {
    pub fn new(options: DecoderOptions) -> Self {
        Self::initialize(options)
    }
    pub fn with_dictionary(
        options: DecoderOptions,
        dictionary: impl Into<Cow<'static, [u8]>>,
    ) -> Self {
        let mut decoder = Self::initialize(options);
        decoder.dictionary = Some(dictionary.into());
        decoder
    }
}
impl Default for StreamingDecoder {
    fn default() -> Self {
        Self::new(DecoderOptions::default())
    }
}
impl StreamingDecoder {
    pub const RECOMMENDED_INPUT_SIZE: usize = BLOCK_SIZE_MAX + BlockHeader::SIZE;
    pub const RECOMMENDED_OUTPUT_SIZE: usize = BLOCK_SIZE_MAX;
    pub fn push(&mut self, src: &[u8]) -> Result<()> {
        if self.finished_input {
            return Err(Error::InvalidParameter("cannot push after finish"));
        }
        self.input.extend_from_slice(src);
        self.process(None)
    }
    pub fn push_bounded(&mut self, src: &[u8], max_pending: usize) -> Result<()> {
        if self.finished_input {
            return Err(Error::InvalidParameter("cannot push after finish"));
        }
        self.input.extend_from_slice(src);
        self.process(Some(max_pending))
    }
    pub fn drain_output(&mut self, dst: &mut Vec<u8>) {
        if self.output_pos < self.output.len() {
            dst.extend_from_slice(&self.output[self.output_pos..]);
            self.output_pos = self.output.len();
            self.compact_output();
        }
    }
    pub fn finish(&mut self) -> Result<()> {
        if self.finished_input {
            return self.finish_status();
        }
        self.finished_input = true;
        self.process(None)?;
        self.finish_status()
    }
    pub fn reset(&mut self) -> Result<()> {
        self.finish_status()?;
        self.reset_state();
        Ok(())
    }
    pub fn decompress_reuse(
        &mut self,
        frame: &[u8],
        options: DecoderOptions,
        dictionary: Option<Cow<'static, [u8]>>,
    ) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        self.decompress_into(frame, options, dictionary, &mut out)?;
        Ok(out)
    }

    pub fn decompress_into(
        &mut self,
        frame: &[u8],
        options: DecoderOptions,
        dictionary: Option<Cow<'static, [u8]>>,
        dst: &mut Vec<u8>,
    ) -> Result<()> {
        self.reset_state();
        dst.clear();
        if let Some(capacity) = options.max_output_size
            && dst.capacity() < capacity
        {
            dst.reserve_exact(capacity - dst.len());
        }
        mem::swap(&mut self.output, dst);
        self.output_pos = 0;
        self.options = options;
        self.dictionary = dictionary;
        let outcome = self.decode_slice(frame);
        mem::swap(&mut self.output, dst);
        self.output.clear();
        self.output_pos = 0;
        self.reset_state();
        if self.input.capacity() > 262_144 {
            self.input = Vec::new();
        }
        if self.literals_scratch.capacity() > 262_144 {
            self.literals_scratch = Vec::new();
        }
        if self.output.capacity() > 262_144 {
            self.output = Vec::new();
        }
        outcome
    }

    fn decode_slice(&mut self, src: &[u8]) -> Result<()> {
        if src.is_empty() {
            return Err(Error::UnexpectedEof);
        }
        let mut pos = 0;
        while pos < src.len() {
            if self.options.single_frame && self.decoded_a_frame {
                return Err(Error::TrailingInput { offset: pos });
            }
            match parse_frame_header_with_format(&src[pos..], self.options.format)? {
                FrameHeader::Skippable(skippable) => {
                    if self.options.single_frame {
                        return Err(Error::TrailingInput { offset: pos });
                    }
                    pos += skippable.header_size;
                    let skip = usize::try_from(skippable.size)
                        .map_err(|_| Error::UnexpectedEof)?;
                    if src.len() - pos < skip {
                        return Err(Error::UnexpectedEof);
                    }
                    pos += skip;
                }
                FrameHeader::Zstandard(header) => {
                    let checksum = header.checksum;
                    pos += header.header_size;
                    self.start_frame(header)?;
                    loop {
                        if src.len() - pos < BlockHeader::SIZE {
                            return Err(Error::UnexpectedEof);
                        }
                        let block_header =
                            BlockHeader::parse(&src[pos..pos + BlockHeader::SIZE])?;
                        pos += BlockHeader::SIZE;
                        let payload_size = block_header.payload_size();
                        if src.len() - pos < payload_size {
                            return Err(Error::UnexpectedEof);
                        }
                        let payload = &src[pos..pos + payload_size];
                        pos += payload_size;
                        self.decode_block_payload(block_header, payload)?;
                        if block_header.last_block {
                            break;
                        }
                    }
                    if checksum {
                        if src.len() - pos < 4 {
                            return Err(Error::UnexpectedEof);
                        }
                        let expected = u32::from_le_bytes([
                            src[pos],
                            src[pos + 1],
                            src[pos + 2],
                            src[pos + 3],
                        ]);
                        pos += 4;
                        if self.options.verify_checksum {
                            let DecoderState::Frame { frame, .. } = &self.state else {
                                return Err(Error::Generic);
                            };
                            let actual = frame
                                .checksum
                                .as_ref()
                                .ok_or(Error::Corruption("missing frame checksum state"))?
                                .digest() as u32;
                            if actual != expected {
                                return Err(Error::ChecksumMismatch { expected, actual });
                            }
                        }
                    }
                    self.finish_frame()?;
                }
            }
        }
        Ok(())
    }
    pub fn read(&mut self, dst: &mut [u8]) -> usize {
        let count = dst.len().min(self.pending_output_len());
        if count == 0 {
            return 0;
        }
        dst[..count].copy_from_slice(&self.pending_output()[..count]);
        self.consume_output(count);
        count
    }
    pub fn take_output(&mut self) -> Vec<u8> {
        if self.output_pos == 0 && !self.in_frame() {
            return mem::take(&mut self.output);
        }
        let out = self.output[self.output_pos..].to_vec();
        self.output_pos = self.output.len();
        self.compact_output();
        out
    }
    pub fn input_wanted(&self) -> usize {
        let wanted = match &self.state {
            DecoderState::FrameHeader => FRAME_HEADER_BYTES_MAX,
            DecoderState::Skippable { remaining } => *remaining,
            DecoderState::Frame { stage, .. } => match stage {
                FrameStage::BlockHeader => BlockHeader::SIZE,
                FrameStage::BlockPayload { header } => header.payload_size(),
                FrameStage::Checksum => 4,
            },
        };
        wanted
            .saturating_sub(self.input.len() - self.input_pos)
            .max(1)
    }
    pub const fn pending_output_len(&self) -> usize {
        self.output.len().saturating_sub(self.output_pos)
    }
    pub fn pending_output(&self) -> &[u8] {
        &self.output[self.output_pos..]
    }
    pub fn consume_output(&mut self, count: usize) {
        assert!(
            count <= self.pending_output_len(),
            "consumed {count} bytes of pending output but only {} are pending",
            self.pending_output_len()
        );
        self.output_pos += count;
        self.compact_output();
    }
    pub fn unconsumed_input(&self) -> &[u8] {
        &self.input[self.input_pos..]
    }
    pub const fn input_consumed(&self) -> usize {
        self.stream_input_pos()
    }
    pub const fn is_finished(&self) -> bool {
        self.finished_input
            && matches!(self.state, DecoderState::FrameHeader)
            && self.input_pos == self.input.len()
    }
    fn initialize(options: DecoderOptions) -> Self {
        let mut decoder = Self {
            options,
            input: Vec::new(),
            input_pos: 0,
            output: Vec::new(),
            output_pos: 0,
            literals_scratch: Vec::new(),
            state: DecoderState::FrameHeader,
            spare_frame: None,
            total_output_size: 0,
            finished_input: false,
            input_dropped: 0,
            decoded_a_frame: false,
            dictionary: None,
        };
        decoder.reset_state();
        decoder
    }
    fn process(&mut self, max_pending: Option<usize>) -> Result<()> {
        loop {
            let progress = match self.state {
                DecoderState::FrameHeader => self.process_frame_header()?,
                DecoderState::Skippable { .. } => self.process_skippable_frame(),
                DecoderState::Frame {
                    stage: FrameStage::BlockHeader,
                    ..
                } => self.process_block_header()?,
                DecoderState::Frame {
                    stage: FrameStage::BlockPayload { .. },
                    ..
                } => self.process_block_payload()?,
                DecoderState::Frame {
                    stage: FrameStage::Checksum,
                    ..
                } => self.process_frame_checksum()?,
            };
            if let Some(limit) = max_pending
                && self.pending_output_len() > limit
            {
                return Err(Error::OutputSizeTooLarge {
                    output_size: self.pending_output_len() as u64,
                    max_output_size: limit,
                });
            }
            if !progress {
                break;
            }
        }
        self.compact_input();
        Ok(())
    }
    fn process_frame_header(&mut self) -> Result<bool> {
        if self.input_pos == self.input.len() {
            return Ok(false);
        }
        if self.options.single_frame && self.decoded_a_frame {
            return Err(Error::TrailingInput {
                offset: self.stream_input_pos(),
            });
        }
        match parse_frame_header_with_format(&self.input[self.input_pos..], self.options.format) {
            Ok(FrameHeader::Skippable(skippable)) => {
                if self.options.single_frame {
                    return Err(Error::TrailingInput {
                        offset: self.stream_input_pos(),
                    });
                }
                self.input_pos += skippable.header_size;
                self.state = DecoderState::Skippable {
                    remaining: skippable.size as usize,
                };
                Ok(true)
            }
            Ok(FrameHeader::Zstandard(header)) => {
                self.input_pos += header.header_size;
                self.start_frame(header)?;
                Ok(true)
            }
            Err(Error::UnexpectedEof) => Ok(false),
            Err(err) => Err(err),
        }
    }
    fn process_skippable_frame(&mut self) -> bool {
        let DecoderState::Skippable { remaining } = &mut self.state else {
            unreachable!();
        };
        let available = self.input.len() - self.input_pos;
        let consumed = available.min(*remaining);
        self.input_pos += consumed;
        *remaining -= consumed;
        if *remaining == 0 {
            self.state = DecoderState::FrameHeader;
        }
        consumed != 0
    }
    fn process_block_header(&mut self) -> Result<bool> {
        if self.input.len() - self.input_pos < BlockHeader::SIZE {
            return Ok(false);
        }
        let header =
            BlockHeader::parse(&self.input[self.input_pos..self.input_pos + BlockHeader::SIZE])?;
        self.input_pos += BlockHeader::SIZE;
        self.set_stage(FrameStage::BlockPayload { header });
        Ok(true)
    }
    fn process_block_payload(&mut self) -> Result<bool> {
        let DecoderState::Frame {
            ref frame,
            stage: FrameStage::BlockPayload { header },
        } = self.state
        else {
            unreachable!();
        };
        let checksum = frame.header.checksum;
        let payload_size = header.payload_size();
        if self.input.len() - self.input_pos < payload_size {
            return Ok(false);
        }
        let payload = self.input_pos..self.input_pos + payload_size;
        self.input_pos += payload_size;
        self.decode_block(header, payload)?;
        match (header.last_block, checksum) {
            (false, _) => self.set_stage(FrameStage::BlockHeader),
            (true, true) => self.set_stage(FrameStage::Checksum),
            (true, false) => self.finish_frame()?,
        }
        Ok(true)
    }
    fn process_frame_checksum(&mut self) -> Result<bool> {
        if self.input.len() - self.input_pos < 4 {
            return Ok(false);
        }
        let expected = u32::from_le_bytes([
            self.input[self.input_pos],
            self.input[self.input_pos + 1],
            self.input[self.input_pos + 2],
            self.input[self.input_pos + 3],
        ]);
        self.input_pos += 4;
        let DecoderState::Frame { frame, .. } = &self.state else {
            return Err(Error::Generic);
        };
        if self.options.verify_checksum {
            let actual = frame
                .checksum
                .as_ref()
                .ok_or(Error::Corruption("missing frame checksum state"))?
                .digest() as u32;
            if actual != expected {
                return Err(Error::ChecksumMismatch { expected, actual });
            }
        }
        self.finish_frame()?;
        Ok(true)
    }
    fn start_frame(&mut self, header: ZstandardFrameHeader) -> Result<()> {
        self.compact_between_frames();
        if let Some(dictionary_id) = header.dictionary_id {
            return Err(Error::DictionaryRequired(Some(dictionary_id)));
        }
        if let Some(max_window_size) = self.options.max_window_size
            && header.window_size > max_window_size
        {
            return Err(Error::WindowSizeTooLarge {
                window_size: header.window_size,
                max_window_size,
            });
        }
        if let Some(content_size) = header.content_size {
            ensure_total_size_limit(
                self.total_output_size,
                content_size,
                self.options.max_output_size,
            )?;
        }
        let window_size = usize::try_from(header.window_size).unwrap_or(usize::MAX);
        let bounded = window_size
            .saturating_mul(2)
            .saturating_add(2 * BLOCK_SIZE_MAX)
            .min(header.content_size.map_or(usize::MAX, |size| {
                usize::try_from(size).unwrap_or(usize::MAX)
            }));
        if bounded < usize::MAX {
            let _ = self
                .output
                .try_reserve_exact(bounded.saturating_sub(self.output.len()));
        }
        let frame_start = self.output.len();
        let frame = match self.spare_frame.take() {
            Some(mut recycled) => {
                recycled.reset(header, window_size, frame_start);
                recycled
            }
            None => Box::new(FrameDecodeState::new(header, window_size, frame_start)),
        };
        self.state = DecoderState::Frame {
            frame,
            stage: FrameStage::BlockHeader,
        };
        Ok(())
    }
    fn decode_block(
        &mut self,
        block_header: BlockHeader,
        payload_range: Range<usize>,
    ) -> Result<()> {
        let payload = &self.input[payload_range];
        decode_block_into(
            block_header,
            payload,
            self.options.max_output_size,
            self.dictionary.as_deref(),
            &mut self.state,
            &mut self.literals_scratch,
            &mut self.output,
            &mut self.total_output_size,
        )
    }
    fn decode_block_payload(&mut self, block_header: BlockHeader, payload: &[u8]) -> Result<()> {
        decode_block_into(
            block_header,
            payload,
            self.options.max_output_size,
            self.dictionary.as_deref(),
            &mut self.state,
            &mut self.literals_scratch,
            &mut self.output,
            &mut self.total_output_size,
        )
    }
    fn finish_frame(&mut self) -> Result<()> {
        let frame = match mem::replace(&mut self.state, DecoderState::FrameHeader) {
            DecoderState::Frame { frame, .. } => frame,
            other => {
                self.state = other;
                return Err(Error::Generic);
            }
        };
        if let Some(expected_size) = frame.header.content_size
            && frame.frame_output_size != expected_size
        {
            return Err(Error::ContentSizeMismatch {
                expected: expected_size,
                actual: frame.frame_output_size,
            });
        }
        self.decoded_a_frame = true;
        self.spare_frame = Some(frame);
        Ok(())
    }
    const fn finish_status(&self) -> Result<()> {
        if self.input_dropped == 0 && self.input.is_empty() {
            return Err(Error::UnexpectedEof);
        }
        if !matches!(self.state, DecoderState::FrameHeader) {
            return Err(Error::UnexpectedEof);
        }
        if self.input_pos != self.input.len() {
            return Err(Error::UnexpectedEof);
        }
        Ok(())
    }
    fn compact_input(&mut self) {
        if self.input_pos == 0 {
            return;
        }
        if self.input_pos == self.input.len() {
            self.input_dropped += self.input_pos;
            self.input.clear();
            self.input_pos = 0;
            return;
        }
        if self.input_pos >= 4096 || self.input_pos * 2 >= self.input.len() {
            self.input_dropped += self.input_pos;
            self.input.drain(..self.input_pos);
            self.input_pos = 0;
        }
    }
    const fn stream_input_pos(&self) -> usize {
        self.input_dropped + self.input_pos
    }
    fn compact_output(&mut self) {
        let retain = self.retain_for_matches();
        let droppable = self
            .output_pos
            .min(self.output.len().saturating_sub(retain));
        if droppable == 0 {
            return;
        }
        if droppable == self.output.len() {
            self.output.clear();
            self.output_pos = 0;
            self.release_history(droppable);
            return;
        }
        if !self.in_frame() {
            return;
        }
        if droppable * 2 >= self.output.len() {
            self.output.drain(..droppable);
            self.output_pos -= droppable;
            self.release_history(droppable);
        }
    }
    fn compact_between_frames(&mut self) {
        debug_assert!(
            !self.in_frame(),
            "a frame is opening while another is still current"
        );
        if self.output_pos != 0 && self.output_pos * 2 >= self.output.len() {
            self.output.drain(..self.output_pos);
            self.output_pos = 0;
        }
    }
    const fn in_frame(&self) -> bool {
        matches!(self.state, DecoderState::Frame { .. })
    }
    const fn set_stage(&mut self, next: FrameStage) {
        if let DecoderState::Frame { stage, .. } = &mut self.state {
            *stage = next;
        }
    }
    fn retain_for_matches(&self) -> usize {
        match &self.state {
            DecoderState::Frame { frame, .. } => frame.window_size.saturating_add(1),
            DecoderState::FrameHeader | DecoderState::Skippable { .. } => 0,
        }
    }
    fn release_history(&mut self, dropped: usize) {
        let retained = self.output.len();
        if let DecoderState::Frame { frame, .. } = &mut self.state {
            frame.frame_start = frame.frame_start.saturating_sub(dropped);
            debug_assert!(
                frame.frame_start <= retained,
                "compaction left the frame starting past the end of the buffer"
            );
            let held = (retained - frame.frame_start) as u64;
            debug_assert!(
                held == frame.frame_output_size || held > frame.window_size as u64,
                "compaction left {held} bytes of a {}-byte frame, inside its {}-byte window",
                frame.frame_output_size,
                frame.window_size
            );
        }
    }
    fn reset_state(&mut self) {
        self.input.clear();
        self.input_pos = 0;
        if let DecoderState::Frame { frame, .. } =
            mem::replace(&mut self.state, DecoderState::FrameHeader)
        {
            self.spare_frame = Some(frame);
        }
        self.total_output_size = 0;
        self.finished_input = false;
        self.input_dropped = 0;
        self.decoded_a_frame = false;
    }
}
enum DecoderState {
    FrameHeader,
    Skippable {
        remaining: usize,
    },
    Frame {
        frame: Box<FrameDecodeState>,
        stage: FrameStage,
    },
}
#[derive(Clone, Copy)]
enum FrameStage {
    BlockHeader,
    BlockPayload { header: BlockHeader },
    Checksum,
}
struct FrameDecodeState {
    header: ZstandardFrameHeader,
    literals_state: LiteralsState,
    sequence_tables: SequenceTablesState,
    repeat_offsets: RepeatOffsets,
    checksum: Option<Xxh64State>,
    frame_output_size: u64,
    window_size: usize,
    frame_start: usize,
}
impl FrameDecodeState {
    fn new(header: ZstandardFrameHeader, window_size: usize, frame_start: usize) -> Self {
        let checksum = header.checksum;
        Self {
            literals_state: LiteralsState::default(),
            sequence_tables: SequenceTablesState::default(),
            repeat_offsets: RepeatOffsets::default(),
            checksum: checksum.then(|| Xxh64State::new(0)),
            frame_output_size: 0,
            window_size,
            frame_start,
            header,
        }
    }

    fn reset(&mut self, header: ZstandardFrameHeader, window_size: usize, frame_start: usize) {
        self.literals_state.reset();
        self.sequence_tables.reset();
        self.repeat_offsets = RepeatOffsets::default();
        self.checksum = header.checksum.then(|| Xxh64State::new(0));
        self.frame_output_size = 0;
        self.window_size = window_size;
        self.frame_start = frame_start;
        self.header = header;
    }

    fn absorb_block_output(&mut self, produced: &[u8]) {
        if let Some(checksum) = self.checksum.as_mut() {
            checksum.update(produced);
        }
        self.frame_output_size += produced.len() as u64;
    }
}

fn decode_block_into(
    block_header: BlockHeader,
    payload: &[u8],
    max_output_size: Option<usize>,
    dictionary_content: Option<&[u8]>,
    state: &mut DecoderState,
    literals_scratch: &mut Vec<u8>,
    output: &mut Vec<u8>,
    total_output_size: &mut u64,
) -> Result<()> {
    let block_start = output.len();
    let released = total_output_size.saturating_sub(block_start as u64);
    let limit = OutputLimit::after(released, max_output_size);
    let DecoderState::Frame { frame, .. } = state else {
        return Err(Error::Generic);
    };
    let oversized = block_header.block_size > frame.header.block_size_max;
    match block_header.block_type {
        BlockType::Raw => {
            if oversized {
                return Err(Error::Corruption(
                    "block size exceeds frame block size limit",
                ));
            }
            append_bytes(&mut DecodeOut::growable(output), payload, limit)?;
        }
        BlockType::Rle => {
            if oversized {
                return Err(Error::Corruption(
                    "block size exceeds frame block size limit",
                ));
            }
            append_repeated(
                &mut DecodeOut::growable(output),
                *payload.first().ok_or(Error::UnexpectedEof)?,
                block_header.block_size as usize,
                limit,
            )?;
        }
        BlockType::Compressed => decode_compressed_block_into(
            payload,
            frame.header.block_size_max as usize,
            frame.frame_start,
            frame.window_size,
            dictionary_content,
            &mut frame.literals_state,
            &mut frame.sequence_tables,
            &mut frame.repeat_offsets,
            literals_scratch,
            &mut DecodeOut::growable(output),
            limit,
        )?,
    }
    let produced = output.len() - block_start;
    frame.absorb_block_output(&output[block_start..]);
    *total_output_size += produced as u64;
    Ok(())
}
fn ensure_total_size_limit(
    current_output_size: u64,
    content_size: u64,
    max_output_size: Option<usize>,
) -> Result<()> {
    if let Some(limit) = max_output_size {
        let total = current_output_size
            .checked_add(content_size)
            .ok_or(Error::OutputSizeOverflow)?;
        if total > limit as u64 {
            return Err(Error::OutputSizeTooLarge {
                output_size: total,
                max_output_size: limit,
            });
        }
    }
    Ok(())
}
impl std::fmt::Debug for StreamingDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamingDecoder")
            .field("pending_output_len", &self.pending_output_len())
            .field("finished", &self.is_finished())
            .finish_non_exhaustive()
    }
}

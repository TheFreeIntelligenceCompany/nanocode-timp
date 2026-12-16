use std::sync::{Arc, Weak};

use nanocode_bytes::Bytes;
use nanocode_http::layer::{BodyChunks, BodySource};

use super::{HistorySegment, RequestInput, RequestResponseItem, ResponseHistory, ResponseItem};

#[derive(Clone, Copy)]
pub(super) struct Rewrite {
    pub(super) strip_image_detail: bool,
    pub(super) custom_tools_as_functions: bool,
    pub(super) reasoning_effort_updates: bool,
    pub(super) top_level_tools: bool,
}

impl Rewrite {
    pub(super) const fn supports(self, item: &ResponseItem) -> bool {
        (self.reasoning_effort_updates || !matches!(item, ResponseItem::ConfigurationUpdate { .. }))
            && !(self.top_level_tools && matches!(item, ResponseItem::AdditionalTools { .. }))
    }

    pub(super) const fn element(self, item: &ResponseItem) -> RequestResponseItem<'_> {
        RequestResponseItem {
            item,
            strip_image_detail: self.strip_image_detail,
            custom_tools_as_functions: self.custom_tools_as_functions,
        }
    }

    pub(super) fn flags(self) -> usize {
        usize::from(self.strip_image_detail)
            | (usize::from(self.custom_tools_as_functions) << 1)
            | (usize::from(self.reasoning_effort_updates) << 2)
            | (usize::from(self.top_level_tools) << 3)
    }

    fn measure<'a>(
        self,
        items: impl IntoIterator<Item = &'a ResponseItem>,
    ) -> Result<Span, serde_json::Error> {
        let mut span = Span::default();
        for item in items.into_iter().filter(|item| self.supports(item)) {
            let mut length = Measure(0);
            serde_json::to_writer(&mut length, &self.element(item))?;
            span.items += 1;
            span.bytes += length.0;
        }
        Ok(span)
    }
}

pub(super) struct Measure(pub(super) u64);

impl std::io::Write for Measure {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len() as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
struct Span {
    items: u64,
    bytes: u64,
}

impl Span {
    const fn add(self, other: Self) -> Self {
        Self {
            items: self.items + other.items,
            bytes: self.bytes + other.bytes,
        }
    }
}

struct Mark {
    segment: Weak<HistorySegment>,
    flags: usize,
    span: Span,
}

#[derive(Default)]
pub(super) struct WireMemo(nanocode_sync::SwapOption<Mark>);

impl WireMemo {
    fn committed(
        &self,
        head: &Arc<HistorySegment>,
        rewrite: Rewrite,
    ) -> Result<Span, serde_json::Error> {
        let flags = rewrite.flags();
        let mark = self.0.load_full().filter(|mark| mark.flags == flags);
        let known = mark
            .as_ref()
            .and_then(|mark| mark.segment.upgrade().map(|segment| (segment, mark.span)));
        let mut pending = Vec::new();
        let mut base = Span::default();
        let mut current = Some(head);
        while let Some(segment) = current {
            if let Some((known, span)) = &known
                && Arc::ptr_eq(known, segment)
            {
                base = *span;
                break;
            }
            pending.push(segment);
            current = segment.previous.as_ref();
        }
        for segment in pending.into_iter().rev() {
            base = base.add(rewrite.measure(segment.items.iter())?);
        }
        self.0.store(Some(Arc::new(Mark {
            segment: Arc::downgrade(head),
            flags,
            span: base,
        })));
        Ok(base)
    }
}

struct Slices {
    segments: Box<[Arc<HistorySegment>]>,
    start: usize,
    tail: Arc<Vec<ResponseItem>>,
    tail_start: usize,
}

impl Slices {
    fn part(&self, index: usize) -> Option<&[ResponseItem]> {
        match self.segments.get(index) {
            Some(segment) => {
                let start = if index == 0 { self.start } else { 0 };
                Some(segment.items.get(start..).unwrap_or_default())
            }
            None if index == self.segments.len() => {
                Some(self.tail.get(self.tail_start..).unwrap_or_default())
            }
            None => None,
        }
    }

    fn items(&self) -> impl Iterator<Item = &ResponseItem> {
        (0..=self.segments.len())
            .filter_map(|index| self.part(index))
            .flatten()
    }
}

impl ResponseHistory {
    fn slices(&self, start: usize) -> Slices {
        let committed = self.head.as_ref().map_or(0, |segment| segment.len);
        let mut segments = Vec::new();
        let mut first = 0;
        let mut current = self.head.as_ref();
        while let Some(segment) = current
            && segment.len > start
        {
            let previous = segment.previous.as_ref().map_or(0, |previous| previous.len);
            first = start.saturating_sub(previous);
            segments.push(Arc::clone(segment));
            current = segment.previous.as_ref();
        }
        segments.reverse();
        let slices = Slices {
            segments: segments.into_boxed_slice(),
            start: first,
            tail: Arc::clone(&self.tail),
            tail_start: start.saturating_sub(committed).min(self.tail.len()),
        };
        assert!(slices.segments.is_empty() || slices.tail_start == 0);
        slices
    }

    fn span_from(
        &self,
        start: usize,
        slices: &Slices,
        rewrite: Rewrite,
        memo: &WireMemo,
    ) -> Result<Span, serde_json::Error> {
        if let (0, Some(head)) = (start, self.head.as_ref()) {
            let tail = rewrite.measure(self.tail.iter())?;
            return Ok(memo.committed(head, rewrite)?.add(tail));
        }
        rewrite.measure(slices.items())
    }
}

struct InputPlan {
    rewrite: Rewrite,
    records: Box<[Arc<str>]>,
    slices: Option<Slices>,
    trailing: Option<ResponseItem>,
    length: u64,
}

impl InputPlan {
    fn new(input: &RequestInput<'_>, memo: &WireMemo) -> Result<Option<Self>, serde_json::Error> {
        let rewrite = input.rewrite();
        let records: Box<[Arc<str>]> = match input.prefix {
            Some(records) => records.into(),
            None if input.input.first.is_empty() => Box::default(),
            None => return Ok(None),
        };
        if !input.input.second.is_empty() {
            return Ok(None);
        }
        let mut span = Span::default();
        for record in &records {
            assert!(record.starts_with('='));
            span = span.add(Span {
                items: 1,
                bytes: record.len() as u64 - 1,
            });
        }
        let slices = match input.input.history {
            Some(history) => {
                let start = input.input.history_start.min(history.len());
                let slices = history.slices(start);
                span = span.add(history.span_from(start, &slices, rewrite, memo)?);
                Some(slices)
            }
            None => None,
        };
        let trailing = input
            .input
            .tail
            .filter(|item| rewrite.supports(item))
            .cloned();
        span = span.add(rewrite.measure(trailing.iter())?);
        Ok(Some(Self {
            rewrite,
            records,
            slices,
            trailing,
            length: span.bytes + span.items.saturating_sub(1),
        }))
    }
}

pub(crate) struct RequestPlan {
    head: Box<[u8]>,
    input: InputPlan,
    tail: Box<[u8]>,
}

impl RequestPlan {
    pub(super) fn new(
        frame: &[u8],
        at: usize,
        input: &RequestInput<'_>,
        memo: &WireMemo,
    ) -> Result<Option<Self>, serde_json::Error> {
        let Some(input) = InputPlan::new(input, memo)? else {
            return Ok(None);
        };
        let (head, tail) = frame.split_at(at);
        assert!(head.ends_with(b"["));
        assert!(tail.starts_with(b"]"));
        Ok(Some(Self {
            head: head.into(),
            input,
            tail: tail.into(),
        }))
    }

    pub(crate) fn length(&self) -> u64 {
        self.head.len() as u64 + self.input.length + self.tail.len() as u64
    }

    pub(crate) fn head(&self) -> &[u8] {
        &self.head
    }

    pub(crate) fn materialize(&self) -> Result<String, serde_json::Error> {
        let length = self.length();
        let mut out = Vec::with_capacity(usize::try_from(length).unwrap_or_default());
        let mut cursor = Cursor::default();
        while cursor.step(self, &mut out)? {}
        assert_eq!(out.len() as u64, length);
        assert_eq!(cursor.written, length);
        String::from_utf8(out).map_err(<serde_json::Error as serde::ser::Error>::custom)
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Stage {
    #[default]
    Head,
    Record(usize),
    Item {
        chunk: usize,
        index: usize,
    },
    Trailing,
    Tail,
    Done,
}

#[derive(Default)]
struct Cursor {
    stage: Stage,
    separate: bool,
    written: u64,
}

impl Cursor {
    fn step(&mut self, plan: &RequestPlan, out: &mut Vec<u8>) -> Result<bool, serde_json::Error> {
        let start = out.len();
        let more = self.write_next(plan, out)?;
        self.written += (out.len() - start) as u64;
        assert!(self.written <= plan.length());
        Ok(more)
    }

    fn write_next(
        &mut self,
        plan: &RequestPlan,
        out: &mut Vec<u8>,
    ) -> Result<bool, serde_json::Error> {
        let input = &plan.input;
        loop {
            match self.stage {
                Stage::Head => {
                    out.extend_from_slice(&plan.head);
                    self.stage = Stage::Record(0);
                    return Ok(true);
                }
                Stage::Record(index) => {
                    let Some(record) = input.records.get(index) else {
                        self.stage = Stage::Item { chunk: 0, index: 0 };
                        continue;
                    };
                    self.stage = Stage::Record(index + 1);
                    self.separator(out);
                    out.extend_from_slice(record.get(1..).unwrap_or_default().as_bytes());
                    return Ok(true);
                }
                Stage::Item { chunk, index } => {
                    let Some(part) = input.slices.as_ref().and_then(|slices| slices.part(chunk))
                    else {
                        self.stage = Stage::Trailing;
                        continue;
                    };
                    let Some(item) = part.get(index) else {
                        self.stage = Stage::Item {
                            chunk: chunk + 1,
                            index: 0,
                        };
                        continue;
                    };
                    self.stage = Stage::Item {
                        chunk,
                        index: index + 1,
                    };
                    if input.rewrite.supports(item) {
                        self.item(input.rewrite, item, out)?;
                        return Ok(true);
                    }
                }
                Stage::Trailing => {
                    self.stage = Stage::Tail;
                    if let Some(item) = &input.trailing {
                        self.item(input.rewrite, item, out)?;
                    }
                    return Ok(true);
                }
                Stage::Tail => {
                    out.extend_from_slice(&plan.tail);
                    self.stage = Stage::Done;
                    return Ok(true);
                }
                Stage::Done => return Ok(false),
            }
        }
    }

    fn separator(&mut self, out: &mut Vec<u8>) {
        if std::mem::replace(&mut self.separate, true) {
            out.push(b',');
        }
    }

    fn item(
        &mut self,
        rewrite: Rewrite,
        item: &ResponseItem,
        out: &mut Vec<u8>,
    ) -> Result<(), serde_json::Error> {
        self.separator(out);
        serde_json::to_writer(&mut *out, &rewrite.element(item))
    }
}

impl RequestPlan {
    pub(crate) fn chunks(self: &Arc<Self>) -> Chunks {
        Chunks {
            plan: Arc::clone(self),
            cursor: Cursor::default(),
        }
    }

    pub(crate) fn input_json(&self) -> Result<String, serde_json::Error> {
        let length = self.input.length + 2;
        let mut out = Vec::with_capacity(usize::try_from(length).unwrap_or_default());
        out.push(b'[');
        let mut cursor = Cursor {
            stage: Stage::Record(0),
            ..Cursor::default()
        };
        while cursor.stage != Stage::Tail {
            cursor.write_next(self, &mut out)?;
        }
        out.push(b']');
        assert_eq!(out.len() as u64, length);
        String::from_utf8(out).map_err(<serde_json::Error as serde::ser::Error>::custom)
    }
}

pub(crate) struct Chunks {
    plan: Arc<RequestPlan>,
    cursor: Cursor,
}

impl Iterator for Chunks {
    type Item = Result<Bytes, serde_json::Error>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut out = Vec::new();
        loop {
            match self.cursor.step(&self.plan, &mut out) {
                Ok(true) if out.is_empty() => {}
                Ok(true) => return Some(Ok(Bytes::from(out))),
                Ok(false) => {
                    assert_eq!(self.cursor.written, self.plan.length());
                    return None;
                }
                Err(error) => {
                    self.cursor.stage = Stage::Done;
                    return Some(Err(error));
                }
            }
        }
    }
}

pub(crate) struct PlanSource(pub(crate) Arc<RequestPlan>);

impl BodySource for PlanSource {
    fn length(&self) -> u64 {
        self.0.length()
    }

    fn open(&self) -> BodyChunks {
        Box::pin(nanocode_sync::stream::iter(self.0.chunks().map(|chunk| {
            chunk.map_err(|error| {
                nanocode_http::layer::Error::new(format!("encode a Responses request: {error}"))
            })
        })))
    }
}

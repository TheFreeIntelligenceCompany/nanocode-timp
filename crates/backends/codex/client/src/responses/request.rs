use std::{borrow::Cow, sync::Arc};

use serde::{Deserialize, Serialize, Serializer, ser::SerializeSeq};
use serde_json::value::{RawValue, to_raw_value};

use super::{ContentItem, FunctionOutputBody, FunctionOutputContent, ResponseItem, ToolDefinition};
use crate::client::{ModelConfig, Thinking, pricing::ServiceTier};

mod plan;

pub(crate) use plan::{PlanSource, RequestPlan};

pub const DEFAULT_FUNCTION_NAMESPACE: &str = "functions";

type PrefixItems = [std::sync::OnceLock<Option<Box<[Arc<str>]>>>; 16];

struct SharedPrefix {
    encoded: PrefixItems,
    prefix: Arc<[ResponseItem]>,
    records: Box<[std::sync::OnceLock<Option<Arc<str>>>]>,
}

fn record<T: Serialize>(value: &T) -> Option<Arc<str>> {
    let mut record = vec![b'='];
    serde_json::to_writer(&mut record, value).ok()?;
    String::from_utf8(record).ok().map(Arc::from)
}

impl SharedPrefix {
    fn new(prefix: Arc<[ResponseItem]>) -> Arc<Self> {
        Arc::new(Self {
            encoded: std::array::from_fn(|_| std::sync::OnceLock::new()),
            records: prefix.iter().map(|_| std::sync::OnceLock::new()).collect(),
            prefix,
        })
    }

    fn record(&self, index: usize) -> Option<&Arc<str>> {
        self.records[index]
            .get_or_init(|| record(&self.prefix[index]))
            .as_ref()
    }
}

static LAST_PREFIX: nanocode_sync::SwapOption<SharedPrefix> =
    nanocode_sync::SwapOption::const_empty();

fn shared_prefix(prefix: &Arc<[ResponseItem]>) -> Arc<SharedPrefix> {
    if prefix.is_empty() {
        return SharedPrefix::new(Arc::clone(prefix));
    }
    if let Some(last) = LAST_PREFIX
        .load_full()
        .filter(|last| Arc::ptr_eq(&last.prefix, prefix))
    {
        return last;
    }
    let shared = SharedPrefix::new(Arc::clone(prefix));
    LAST_PREFIX.store(Some(Arc::clone(&shared)));
    shared
}

#[doc(hidden)]
#[must_use]
pub fn shared_prefix_records(prefix: &Arc<[ResponseItem]>) -> Option<Box<[Arc<str>]>> {
    let shared = LAST_PREFIX
        .load_full()
        .filter(|last| Arc::ptr_eq(&last.prefix, prefix))?;
    (0..prefix.len())
        .map(|index| shared.record(index).cloned())
        .collect()
}

fn turn_id(thread_id: &str, logical_turn: u64) -> String {
    format!("{thread_id}:{logical_turn}")
}

#[derive(Clone)]
pub struct RequestProfile {
    session_id: String,
    thread_id: String,
    prompt_cache_key: String,
    prefix: Arc<[ResponseItem]>,
    shared: Arc<SharedPrefix>,
    logical_turn: u64,
    retained_config: Option<RetainedRequestConfig>,
    wire: Arc<plan::WireMemo>,
}

#[derive(Clone)]
struct RetainedRequestConfig {
    model_id_prefix: Option<String>,
    reasoning_mode: crate::client::ReasoningMode,
    store_responses: bool,
}

impl RequestProfile {
    #[must_use]
    pub fn new(
        session_id: impl Into<String>,
        prompt_cache_key: impl Into<String>,
        prefix: Arc<[ResponseItem]>,
    ) -> Self {
        let session_id = session_id.into();
        let shared = shared_prefix(&prefix);
        Self {
            shared,
            thread_id: session_id.clone(),
            session_id,
            prompt_cache_key: prompt_cache_key.into(),
            prefix,
            logical_turn: 0,
            retained_config: None,
            wire: Arc::default(),
        }
    }

    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    #[must_use]
    pub fn thread_id(&self) -> &str {
        &self.thread_id
    }

    #[must_use]
    pub fn turn_id(&self) -> String {
        turn_id(self.thread_id(), self.logical_turn)
    }

    #[must_use]
    pub const fn logical_turn(&self) -> u64 {
        self.logical_turn
    }

    #[must_use]
    pub fn with_thread_id(mut self, thread_id: impl Into<String>) -> Self {
        self.thread_id = thread_id.into();
        self
    }

    pub(crate) const fn with_logical_turn(mut self, logical_turn: u64) -> Self {
        self.logical_turn = logical_turn;
        self
    }

    #[must_use]
    pub fn prompt_cache_key(&self) -> &str {
        &self.prompt_cache_key
    }

    #[must_use]
    pub fn prefix(&self) -> &[ResponseItem] {
        &self.prefix
    }

    #[doc(hidden)]
    #[must_use]
    pub fn shared_prefix(&self) -> Arc<[ResponseItem]> {
        Arc::clone(&self.prefix)
    }

    fn encoded_prefix(&self, input: &RequestInput<'_>) -> Option<&[Arc<str>]> {
        if !std::ptr::eq(input.input.first, &*self.shared.prefix) {
            return None;
        }
        self.shared.encoded[input.flags()]
            .get_or_init(|| input.encode_prefix(&self.shared))
            .as_deref()
    }

    pub(crate) fn with_request_content(
        mut self,
        prompt_cache_key: String,
        prefix: Arc<[ResponseItem]>,
        model_id_prefix: Option<String>,
        reasoning_mode: crate::client::ReasoningMode,
        store_responses: bool,
    ) -> Self {
        self.prompt_cache_key = prompt_cache_key;
        self.shared = SharedPrefix::new(Arc::clone(&prefix));
        self.prefix = prefix;
        self.retained_config = Some(RetainedRequestConfig {
            model_id_prefix,
            reasoning_mode,
            store_responses,
        });
        self
    }
}

#[derive(Clone, Default)]
pub struct ResponseHistory {
    head: Option<Arc<HistorySegment>>,
    tail: Arc<Vec<ResponseItem>>,
}

struct HistorySegment {
    previous: Option<Arc<Self>>,
    items: Box<[ResponseItem]>,
    len: usize,
    totals: std::sync::OnceLock<HistoryTotals>,
}

#[derive(Clone, Copy, Default)]
struct HistoryTotals {
    reasoning_tokens: u64,
    images: usize,
    first_image: Option<usize>,
}

impl HistoryTotals {
    fn add(mut self, items: &[ResponseItem], offset: usize) -> Self {
        for (index, item) in items.iter().enumerate() {
            if matches!(
                item,
                ResponseItem::Reasoning {
                    encrypted_content: Some(_),
                    ..
                }
            ) {
                self.reasoning_tokens = self
                    .reasoning_tokens
                    .saturating_add(crate::session::compaction::estimate_item_tokens(item));
            }
            let images = image_count(item);
            if images > 0 {
                self.images += images;
                self.first_image.get_or_insert(offset + index);
            }
        }
        self
    }
}

impl HistorySegment {
    fn totals(&self) -> HistoryTotals {
        if let Some(totals) = self.totals.get() {
            return *totals;
        }
        let mut pending = Vec::new();
        let mut base = HistoryTotals::default();
        let mut current = Some(self);
        while let Some(segment) = current {
            if let Some(totals) = segment.totals.get() {
                base = *totals;
                break;
            }
            pending.push(segment);
            current = segment.previous.as_deref();
        }
        for segment in pending.into_iter().rev() {
            let offset = segment.previous.as_ref().map_or(0, |previous| previous.len);
            base = base.add(&segment.items, offset);
            let _ = segment.totals.set(base);
        }
        base
    }
}

impl ResponseHistory {
    #[must_use]
    pub fn new(items: Vec<ResponseItem>) -> Self {
        Self {
            head: None,
            tail: Arc::new(items),
        }
    }

    #[doc(hidden)]
    #[must_use]
    pub fn loaded(items: Vec<ResponseItem>) -> Self {
        if items.is_empty() {
            return Self::default();
        }
        let items = items.into_boxed_slice();
        Self {
            head: Some(Arc::new(HistorySegment {
                previous: None,
                len: items.len(),
                items,
                totals: std::sync::OnceLock::new(),
            })),
            tail: Arc::default(),
        }
    }

    #[doc(hidden)]
    #[must_use]
    pub fn extended_loaded(&self, keep: usize, items: Vec<ResponseItem>) -> Self {
        let mut history = self.clone();
        if keep < history.len() {
            history.replace_suffix(keep, Vec::new());
        }
        history.commit_tail();
        if items.is_empty() {
            return history;
        }
        let items = items.into_boxed_slice();
        let previous_len = history.head.as_ref().map_or(0, |segment| segment.len);
        history.head = Some(Arc::new(HistorySegment {
            previous: history.head.take(),
            len: previous_len + items.len(),
            items,
            totals: std::sync::OnceLock::new(),
        }));
        history
    }

    #[must_use]
    pub fn get(&self, index: usize) -> Option<&ResponseItem> {
        let committed_len = self.head.as_ref().map_or(0, |segment| segment.len);
        if index >= committed_len {
            return self.tail.get(index - committed_len);
        }
        let mut current = self.head.as_deref();
        while let Some(segment) = current {
            let previous_len = segment.previous.as_ref().map_or(0, |previous| previous.len);
            if index >= previous_len {
                return segment.items.get(index - previous_len);
            }
            current = segment.previous.as_deref();
        }
        None
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.head.as_ref().map_or(0, |segment| segment.len) + self.tail.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[must_use]
    pub fn tail(&self) -> &[ResponseItem] {
        &self.tail
    }

    #[must_use]
    pub fn shared_tail(&self) -> Arc<Vec<ResponseItem>> {
        Arc::clone(&self.tail)
    }

    pub fn push(&mut self, item: ResponseItem) {
        Arc::make_mut(&mut self.tail).push(item);
    }

    pub fn tail_mut(&mut self) -> &mut Vec<ResponseItem> {
        Arc::make_mut(&mut self.tail)
    }

    pub fn commit_tail(&mut self) {
        if self.tail.is_empty() {
            return;
        }
        let tail = std::mem::take(&mut self.tail);
        let items = match Arc::try_unwrap(tail) {
            Ok(vec) => vec.into_boxed_slice(),
            Err(shared) => shared.as_slice().to_vec().into_boxed_slice(),
        };
        let previous_len = self.head.as_ref().map_or(0, |segment| segment.len);
        self.head = Some(Arc::new(HistorySegment {
            previous: self.head.take(),
            len: previous_len + items.len(),
            items,
            totals: std::sync::OnceLock::new(),
        }));
    }

    fn totals_before(&self, end: usize) -> HistoryTotals {
        let committed_len = self.head.as_ref().map_or(0, |segment| segment.len);
        if end >= committed_len {
            let base = self
                .head
                .as_deref()
                .map(HistorySegment::totals)
                .unwrap_or_default();
            let tail = &self.tail[..(end - committed_len).min(self.tail.len())];
            return base.add(tail, committed_len);
        }
        let mut current = self.head.as_deref();
        while let Some(segment) = current {
            let previous_len = segment.previous.as_ref().map_or(0, |previous| previous.len);
            if previous_len <= end {
                let base = segment
                    .previous
                    .as_deref()
                    .map(HistorySegment::totals)
                    .unwrap_or_default();
                return base.add(&segment.items[..end - previous_len], previous_len);
            }
            current = segment.previous.as_deref();
        }
        HistoryTotals::default()
    }

    #[must_use]
    pub fn images_before(&self, end: usize) -> (usize, Option<usize>) {
        let totals = self.totals_before(end);
        (totals.images, totals.first_image)
    }

    pub(crate) fn reasoning_tokens_before(&self, end: usize) -> u64 {
        self.totals_before(end).reasoning_tokens
    }

    pub fn replace(&mut self, items: Vec<ResponseItem>) {
        self.head = None;
        self.tail = Arc::new(items);
    }

    #[doc(hidden)]
    pub fn replace_suffix(&mut self, start: usize, replacement: Vec<ResponseItem>) {
        let start = start.min(self.len());
        let committed_len = self.head.as_ref().map_or(0, |segment| segment.len);
        if start >= committed_len {
            let tail_prefix_len = start - committed_len;
            let mut tail = Vec::with_capacity(tail_prefix_len + replacement.len());
            tail.extend(self.tail[..tail_prefix_len].iter().cloned());
            tail.extend(replacement);
            self.tail = Arc::new(tail);
            return;
        }
        let mut current = self.head.clone();
        while let Some(segment) = current.take() {
            let previous_len = segment.previous.as_ref().map_or(0, |previous| previous.len);
            if start >= previous_len {
                self.head.clone_from(&segment.previous);
                self.tail = Arc::new(segment.items[..start - previous_len].to_vec());
                break;
            }
            current.clone_from(&segment.previous);
        }
        Arc::make_mut(&mut self.tail).extend(replacement);
    }

    #[doc(hidden)]
    #[must_use]
    pub fn shared_prefix_len(&self, other: &Self) -> usize {
        let mut left = self.head.as_ref();
        let mut right = other.head.as_ref();
        while let (Some(segment), Some(other_segment)) = (left, right) {
            if Arc::ptr_eq(segment, other_segment) {
                return segment.len;
            }
            if segment.len >= other_segment.len {
                left = segment.previous.as_ref();
            } else {
                right = other_segment.previous.as_ref();
            }
        }
        0
    }

    #[must_use]
    pub fn iter(&self) -> ResponseHistoryIter<'_> {
        ResponseHistoryIter::new(self, 0)
    }

    #[must_use]
    pub fn iter_from(&self, start: usize) -> ResponseHistoryIter<'_> {
        ResponseHistoryIter::new(self, start)
    }

    #[must_use]
    pub fn iter_rev(&self) -> ResponseHistoryRevIter<'_> {
        ResponseHistoryRevIter {
            tail: self.tail.iter().rev(),
            segment: self.head.as_deref(),
            segment_items: None,
            remaining: self.len(),
        }
    }
}

impl<'a> IntoIterator for &'a ResponseHistory {
    type Item = &'a ResponseItem;
    type IntoIter = ResponseHistoryIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

pub struct ResponseHistoryIter<'a> {
    history: &'a ResponseHistory,
    start: usize,
    segments: Option<Vec<&'a HistorySegment>>,
    segment_index: usize,
    item_index: usize,
    tail: std::slice::Iter<'a, ResponseItem>,
    remaining: usize,
}

impl<'a> ResponseHistoryIter<'a> {
    fn new(history: &'a ResponseHistory, start: usize) -> Self {
        let committed_len = history.head.as_ref().map_or(0, |segment| segment.len);
        let start = start.min(history.len());
        let tail_start = start.saturating_sub(committed_len);
        Self {
            history,
            start,
            segments: (start >= committed_len).then(Vec::new),
            segment_index: 0,
            item_index: 0,
            tail: history.tail[tail_start..].iter(),
            remaining: history.len() - start,
        }
    }

    fn segments(&mut self) -> &[&'a HistorySegment] {
        if self.segments.is_none() {
            let mut segments = Vec::new();
            let mut current = self.history.head.as_deref();
            while let Some(segment) = current {
                let previous_len = segment.previous.as_ref().map_or(0, |previous| previous.len);
                segments.push(segment);
                if self.start >= previous_len {
                    self.item_index = self.start - previous_len;
                    break;
                }
                current = segment.previous.as_deref();
            }
            segments.reverse();
            self.segments = Some(segments);
        }
        self.segments.as_deref().unwrap_or_default()
    }
}

impl<'a> Iterator for ResponseHistoryIter<'a> {
    type Item = &'a ResponseItem;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let index = self.segment_index;
            let Some(&segment) = self.segments().get(index) else {
                break;
            };
            if let Some(item) = segment.items.get(self.item_index) {
                self.item_index += 1;
                self.remaining -= 1;
                return Some(item);
            }
            self.segment_index += 1;
            self.item_index = 0;
        }
        let item = self.tail.next()?;
        self.remaining -= 1;
        Some(item)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl ExactSizeIterator for ResponseHistoryIter<'_> {}

pub struct ResponseHistoryRevIter<'a> {
    tail: std::iter::Rev<std::slice::Iter<'a, ResponseItem>>,
    segment: Option<&'a HistorySegment>,
    segment_items: Option<std::iter::Rev<std::slice::Iter<'a, ResponseItem>>>,
    remaining: usize,
}

impl<'a> Iterator for ResponseHistoryRevIter<'a> {
    type Item = &'a ResponseItem;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(item) = self.tail.next() {
            self.remaining -= 1;
            return Some(item);
        }
        loop {
            if let Some(item) = self.segment_items.as_mut().and_then(Iterator::next) {
                self.remaining -= 1;
                return Some(item);
            }
            let segment = self.segment.take()?;
            self.segment = segment.previous.as_deref();
            self.segment_items = Some(segment.items.iter().rev());
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl ExactSizeIterator for ResponseHistoryRevIter<'_> {}

#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct Continuation<'a> {
    pub previous_response_id: &'a str,
    pub sent: usize,
}

#[derive(Clone, Copy)]
pub struct ResponsesInput<'a> {
    first: &'a [ResponseItem],
    second: &'a [ResponseItem],
    history: Option<&'a ResponseHistory>,
    history_start: usize,
    tail: Option<&'a ResponseItem>,
}

impl<'a> ResponsesInput<'a> {
    #[must_use]
    pub const fn new(
        first: &'a [ResponseItem],
        second: &'a [ResponseItem],
        tail: Option<&'a ResponseItem>,
    ) -> Self {
        Self {
            first,
            second,
            history: None,
            history_start: 0,
            tail,
        }
    }

    #[must_use]
    pub const fn history(
        first: &'a [ResponseItem],
        history: &'a ResponseHistory,
        tail: Option<&'a ResponseItem>,
    ) -> Self {
        Self {
            first,
            second: &[],
            history: Some(history),
            history_start: 0,
            tail,
        }
    }

    #[must_use]
    pub const fn history_suffix(
        first: &'a [ResponseItem],
        history: &'a ResponseHistory,
        history_start: usize,
        tail: Option<&'a ResponseItem>,
    ) -> Self {
        Self {
            first,
            second: &[],
            history: Some(history),
            history_start,
            tail,
        }
    }

    #[must_use]
    pub fn after(self, sent: usize) -> Self {
        let first = sent.min(self.first.len());
        let second = (sent - first).min(self.second.len());
        Self {
            first: self
                .first
                .get(first..)
                .filter(|rest| !rest.is_empty())
                .unwrap_or(&[]),
            second: self
                .second
                .get(second..)
                .filter(|rest| !rest.is_empty())
                .unwrap_or(&[]),
            history: self.history,
            history_start: self.history_start + (sent - first - second),
            tail: self.tail,
        }
    }

    #[must_use]
    pub fn iter(self) -> ResponsesInputIter<'a> {
        ResponsesInputIter {
            first: self.first.iter(),
            second: self.second.iter(),
            history: self
                .history
                .map(|history| history.iter_from(self.history_start)),
            tail: self.tail.into_iter(),
        }
    }

    #[must_use]
    pub fn len(self) -> usize {
        self.first.len()
            + self.second.len()
            + self.history.map_or(0, |history| {
                history.len().saturating_sub(self.history_start)
            })
            + usize::from(self.tail.is_some())
    }

    #[must_use]
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }
}

pub struct ResponsesInputIter<'a> {
    first: std::slice::Iter<'a, ResponseItem>,
    second: std::slice::Iter<'a, ResponseItem>,
    history: Option<ResponseHistoryIter<'a>>,
    tail: std::option::IntoIter<&'a ResponseItem>,
}

impl<'a> Iterator for ResponsesInputIter<'a> {
    type Item = &'a ResponseItem;

    fn next(&mut self) -> Option<Self::Item> {
        self.first
            .next()
            .or_else(|| self.second.next())
            .or_else(|| self.history.as_mut().and_then(Iterator::next))
            .or_else(|| self.tail.next())
    }
}

impl Serialize for ResponsesInput<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut sequence = serializer.serialize_seq(Some(self.len()))?;
        for item in self.iter() {
            sequence.serialize_element(&RequestResponseItem {
                item,
                strip_image_detail: false,
                custom_tools_as_functions: false,
            })?;
        }
        sequence.end()
    }
}

#[derive(Clone, Copy)]
struct RequestInput<'a> {
    input: ResponsesInput<'a>,
    strip_image_detail: bool,
    reasoning_effort_updates: bool,
    custom_tools_as_functions: bool,
    top_level_tools: bool,
    prefix: Option<&'a [Arc<str>]>,
}

impl RequestInput<'_> {
    const fn rewrite(&self) -> plan::Rewrite {
        plan::Rewrite {
            strip_image_detail: self.strip_image_detail,
            custom_tools_as_functions: self.custom_tools_as_functions,
            reasoning_effort_updates: self.reasoning_effort_updates,
            top_level_tools: self.top_level_tools,
        }
    }

    const fn supports(&self, item: &ResponseItem) -> bool {
        self.rewrite().supports(item)
    }

    fn flags(&self) -> usize {
        self.rewrite().flags()
    }

    fn encode_prefix(&self, shared: &SharedPrefix) -> Option<Box<[Arc<str>]>> {
        shared
            .prefix
            .iter()
            .enumerate()
            .filter(|(_, item)| self.supports(item))
            .map(|(index, item)| match self.element(item).rewritten() {
                Some(item) => record(&item),
                None => shared.record(index).cloned(),
            })
            .collect()
    }

    const fn element<'b>(&self, item: &'b ResponseItem) -> RequestResponseItem<'b> {
        self.rewrite().element(item)
    }

    fn write_input<W: std::io::Write>(&self, out: &mut W) -> Result<(), serde_json::Error> {
        let mut first = true;
        let mut separate = |out: &mut W| {
            if !std::mem::take(&mut first) {
                out.write_all(b",").map_err(serde_json::Error::io)?;
            }
            Ok::<_, serde_json::Error>(())
        };
        match self.prefix {
            Some(prefix) => {
                for record in prefix {
                    separate(out)?;
                    out.write_all(record[1..].as_bytes())
                        .map_err(serde_json::Error::io)?;
                }
            }
            None => {
                for item in self.input.first.iter().filter(|item| self.supports(item)) {
                    separate(out)?;
                    serde_json::to_writer(&mut *out, &self.element(item))?;
                }
            }
        }
        let history = self
            .input
            .history
            .map(|history| history.iter_from(self.input.history_start));
        for item in self
            .input
            .second
            .iter()
            .chain(history.into_iter().flatten())
            .chain(self.input.tail)
            .filter(|item| self.supports(item))
        {
            separate(out)?;
            serde_json::to_writer(&mut *out, &self.element(item))?;
        }
        Ok(())
    }
}

impl Serialize for RequestInput<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_seq(Some(0))?.end()
    }
}

struct RequestResponseItem<'a> {
    item: &'a ResponseItem,
    strip_image_detail: bool,
    custom_tools_as_functions: bool,
}

impl RequestResponseItem<'_> {
    fn rewritten(&self) -> Option<ResponseItem> {
        let function = self
            .custom_tools_as_functions
            .then(|| crate::client::transport::freeform::function_item(self.item))
            .flatten();
        let function = functions_namespace(function.as_ref().unwrap_or(self.item)).or(function);
        let source = function.as_ref().unwrap_or(self.item);
        let unprefixed_id = source.id().is_some_and(|id| !id.is_prefixed());
        let strip_image_detail = self.strip_image_detail && has_image_detail(source);
        if unprefixed_id || strip_image_detail {
            let mut item = function.unwrap_or_else(|| self.item.clone());
            if unprefixed_id {
                item.set_id(None);
            }
            if strip_image_detail {
                item.strip_image_details();
            }
            Some(item)
        } else {
            function
        }
    }
}

impl Serialize for RequestResponseItem<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self.rewritten() {
            Some(item) => item.serialize(serializer),
            None => self.item.serialize(serializer),
        }
    }
}

fn functions_namespace(item: &ResponseItem) -> Option<ResponseItem> {
    let ResponseItem::AdditionalTools { id, role, tools } = item else {
        return None;
    };
    let mut description: Arc<str> = Arc::from("");
    let mut functions = Vec::new();
    let mut index = None;
    let mut rest = Vec::with_capacity(tools.len());
    for tool in tools {
        match tool {
            ToolDefinition::Function { .. } | ToolDefinition::Custom { .. } => {
                functions.push(tool.clone());
            }
            ToolDefinition::Namespace {
                name,
                description: namespace_description,
                tools: children,
            } if &**name == DEFAULT_FUNCTION_NAMESPACE => {
                if !namespace_description.trim().is_empty() {
                    description = Arc::clone(namespace_description);
                }
                functions.extend(children.iter().cloned());
            }
            ToolDefinition::Namespace { .. }
            | ToolDefinition::ToolSearch { .. }
            | ToolDefinition::WebSearch { .. } => {
                rest.push(tool.clone());
                continue;
            }
        }
        index.get_or_insert(rest.len());
    }
    let index = index.filter(|_| !functions.is_empty())?;
    rest.insert(
        index,
        ToolDefinition::namespace(DEFAULT_FUNCTION_NAMESPACE, description, functions),
    );
    Some(ResponseItem::AdditionalTools {
        id: id.clone(),
        role: *role,
        tools: rest,
    })
}

fn image_count(item: &ResponseItem) -> usize {
    match item {
        ResponseItem::Message { content, .. } => content
            .iter()
            .filter(|part| {
                matches!(
                    part,
                    ContentItem::InputImage { .. } | ContentItem::InputImageFile { .. }
                )
            })
            .count(),
        ResponseItem::FunctionCallOutput {
            output: FunctionOutputBody::Content(content),
            ..
        }
        | ResponseItem::CustomToolCallOutput {
            output: FunctionOutputBody::Content(content),
            ..
        } => content
            .iter()
            .filter(|part| {
                matches!(
                    part,
                    FunctionOutputContent::InputImage { .. }
                        | FunctionOutputContent::InputImageFile { .. }
                )
            })
            .count(),
        _ => 0,
    }
}

fn has_image_detail(item: &ResponseItem) -> bool {
    match item {
        ResponseItem::Message { content, .. } => content.iter().any(|part| {
            matches!(
                part,
                ContentItem::InputImage {
                    detail: Some(_),
                    ..
                } | ContentItem::InputImageFile {
                    detail: Some(_),
                    ..
                }
            )
        }),
        ResponseItem::FunctionCallOutput {
            output: FunctionOutputBody::Content(content),
            ..
        }
        | ResponseItem::CustomToolCallOutput {
            output: FunctionOutputBody::Content(content),
            ..
        } => content.iter().any(|part| {
            matches!(
                part,
                FunctionOutputContent::InputImage {
                    detail: Some(_),
                    ..
                } | FunctionOutputContent::InputImageFile {
                    detail: Some(_),
                    ..
                }
            )
        }),
        _ => false,
    }
}

fn top_level_tools(
    canonical: ResponsesInput<'_>,
    custom_tools_as_functions: bool,
) -> Option<Box<RawValue>> {
    let item = canonical
        .first
        .iter()
        .chain(canonical.second)
        .find(|item| matches!(item, ResponseItem::AdditionalTools { .. }))?;
    let converted = custom_tools_as_functions
        .then(|| crate::client::transport::freeform::function_item(item))
        .flatten();
    let ResponseItem::AdditionalTools { tools, .. } = converted.as_ref().unwrap_or(item) else {
        return None;
    };
    let mut tools = serde_json::to_value(tools).ok()?;
    if tool_schemas_canonicalized() {
        for tool in tools.as_array_mut()? {
            sort_tool_parameters(tool);
        }
    }
    to_raw_value(&tools).ok()
}

#[must_use]
pub fn tool_schemas_canonicalized() -> bool {
    !crate::sim::mutated(crate::sim::Mutation::UnsortedToolSchemaKeys)
}

#[must_use]
pub fn canonicalize_json_value(value: serde_json::Value) -> serde_json::Value {
    if !tool_schemas_canonicalized() {
        return value;
    }
    sorted(value)
}

fn canonicalize_json_schema(schema: crate::responses::JsonSchema) -> crate::responses::JsonSchema {
    crate::responses::JsonSchema::from(std::sync::Arc::new(sorted(schema.as_value().clone())))
}

#[must_use]
pub fn canonicalize_tool_definition(tool: ToolDefinition) -> ToolDefinition {
    if !tool_schemas_canonicalized() {
        return tool;
    }
    match tool {
        ToolDefinition::Function {
            name,
            description,
            strict,
            defer_loading,
            asynchronous,
            parameters,
            output_schema,
        } => ToolDefinition::Function {
            name,
            description,
            strict,
            defer_loading,
            asynchronous,
            parameters: canonicalize_json_schema(parameters),
            output_schema: output_schema.map(canonicalize_json_schema),
        },
        ToolDefinition::ToolSearch {
            execution,
            description,
            parameters,
        } => ToolDefinition::ToolSearch {
            execution,
            description,
            parameters: canonicalize_json_schema(parameters),
        },
        ToolDefinition::Namespace {
            name,
            description,
            tools,
        } => ToolDefinition::Namespace {
            name,
            description,
            tools: tools
                .into_iter()
                .map(canonicalize_tool_definition)
                .collect(),
        },
        other => other,
    }
}

#[must_use]
pub fn canonicalize_tool_definitions(tools: Vec<ToolDefinition>) -> Vec<ToolDefinition> {
    if !tool_schemas_canonicalized() {
        return tools;
    }
    tools
        .into_iter()
        .map(canonicalize_tool_definition)
        .collect()
}

fn canonicalize_strict_json_schema(
    schema: &crate::responses::StrictJsonSchema,
) -> Result<Box<RawValue>, serde_json::Error> {
    if !tool_schemas_canonicalized() {
        return to_raw_value(schema);
    }
    let mut value = serde_json::to_value(schema)?;
    if let Some(inner) = value.get_mut("schema") {
        *inner = sorted(inner.take());
    }
    to_raw_value(&value)
}

fn sort_tool_parameters(tool: &mut serde_json::Value) {
    if let Some(parameters) = tool.get_mut("parameters") {
        *parameters = sorted(parameters.take());
    }
    if let Some(nested) = tool
        .get_mut("tools")
        .and_then(serde_json::Value::as_array_mut)
    {
        for child in nested {
            sort_tool_parameters(child);
        }
    }
}

fn has_direct_mode_tools(canonical: ResponsesInput<'_>) -> bool {
    let mut saw_tool = false;
    let mut has_exec = false;
    for item in canonical.iter() {
        if let ResponseItem::AdditionalTools { tools, .. } = item {
            inspect_tool_definitions(tools, &mut saw_tool, &mut has_exec);
        }
    }
    saw_tool && !has_exec
}

fn inspect_tool_definitions(tools: &[ToolDefinition], saw_tool: &mut bool, has_exec: &mut bool) {
    for tool in tools {
        match tool {
            ToolDefinition::Function { name, .. } | ToolDefinition::Custom { name, .. } => {
                *saw_tool = true;
                if &**name == "exec" {
                    *has_exec = true;
                }
            }
            ToolDefinition::Namespace { tools, .. } => {
                inspect_tool_definitions(tools, saw_tool, has_exec);
            }
            ToolDefinition::ToolSearch { .. } | ToolDefinition::WebSearch { .. } => {
                *saw_tool = true;
            }
        }
    }
}

fn sorted(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut entries = map.into_iter().collect::<Vec<_>>();
            entries.sort_by(|(left, _), (right, _)| left.cmp(right));
            serde_json::Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| (key, sorted(value)))
                    .collect(),
            )
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(sorted).collect())
        }
        other => other,
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RenderTemplate {
    websocket: bool,
    model: String,
    reasoning_mode: Option<String>,
    effort: String,
    summary: Option<String>,
    lite: bool,
    store: bool,
    max_output_tokens: Option<u64>,
    prompt_cache_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompt_cache_retention: Option<crate::client::PromptCacheRetention>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompt_cache_ttl: Option<crate::client::PromptCacheTtl>,
    verbosity: Option<String>,
    format: Option<Box<RawValue>>,
    service_tier: Option<String>,
    session_id: String,
    thread_id: String,
    reasoning_effort: String,
    access_programs: Option<Box<RawValue>>,
    provider: Option<Box<RawValue>>,
    provider_options: Option<Box<RawValue>>,
    reasoning_effort_updates: bool,
    custom_tools_as_functions: bool,
    strip_image_detail: bool,
}

impl RenderTemplate {
    #[must_use]
    pub fn prompt_cache_key(&self) -> &str {
        &self.prompt_cache_key
    }

    #[must_use]
    pub const fn prompt_cache_retention(&self) -> Option<crate::client::PromptCacheRetention> {
        self.prompt_cache_retention
    }

    #[must_use]
    pub const fn prompt_cache_ttl(&self) -> Option<crate::client::PromptCacheTtl> {
        self.prompt_cache_ttl
    }

    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }

    #[must_use]
    pub fn reasoning_effort(&self) -> &str {
        &self.reasoning_effort
    }

    #[must_use]
    pub fn service_tier(&self) -> Option<&str> {
        self.service_tier.as_deref()
    }

    #[must_use]
    pub const fn reasoning_effort_updates(&self) -> bool {
        self.reasoning_effort_updates
    }

    #[must_use]
    pub const fn stores(&self) -> bool {
        self.store
    }

    pub fn resolve(
        config: &ModelConfig,
        model: crate::client::Model,
        thinking: Thinking,
        service_tier: impl Into<ServiceTier>,
        profile: &RequestProfile,
    ) -> Result<Self, serde_json::Error> {
        Self::new(
            config,
            CreatePolicy::new(
                config.responses_transport,
                model,
                thinking,
                service_tier.into(),
            ),
            profile,
        )
    }

    fn new(
        config: &ModelConfig,
        policy: CreatePolicy,
        profile: &RequestProfile,
    ) -> Result<Self, serde_json::Error> {
        let retained = profile.retained_config.as_ref();
        let model = retained.map_or_else(
            || config.wire_model_id(policy.model),
            |retained| {
                crate::client::openai::prefixed_model_id(
                    retained.model_id_prefix.as_deref(),
                    policy.model,
                )
            },
        );
        let reasoning_mode =
            retained.map_or(config.reasoning_mode, |retained| retained.reasoning_mode);
        let prompt_cache_retention =
            (!crate::sim::mutated(crate::sim::Mutation::PromptCacheRetentionDropped))
                .then(|| config.effective_prompt_cache_retention(policy.model, &model))
                .flatten();
        let prompt_cache_ttl = (!crate::sim::mutated(crate::sim::Mutation::PromptCacheTtlDropped))
            .then(|| config.effective_prompt_cache_ttl(policy.model, &model))
            .flatten();
        Ok(Self {
            websocket: matches!(
                policy.transport,
                crate::client::ResponsesTransport::WebSocket
            ),
            model: model.into_owned(),
            reasoning_mode: policy
                .model
                .supports_reasoning_mode(reasoning_mode)
                .then(|| reasoning_mode.request_value())
                .flatten()
                .map(str::to_owned),
            effort: policy
                .model
                .wire_thinking(policy.thinking)
                .request_value()
                .to_owned(),
            summary: policy
                .model
                .requests_reasoning_summary()
                .then(|| "auto".to_owned()),
            lite: policy.model.uses_responses_lite(),
            store: retained.map_or(config.store_responses, |retained| retained.store_responses),
            max_output_tokens: config.max_output_tokens,
            prompt_cache_key: profile.prompt_cache_key().to_owned(),
            prompt_cache_retention,
            prompt_cache_ttl,
            verbosity: policy.model.supports_verbosity().then(|| "low".to_owned()),
            format: config
                .strict_json_schema
                .as_ref()
                .map(canonicalize_strict_json_schema)
                .transpose()?,
            service_tier: policy
                .service_tier
                .request_value(policy.model)
                .map(str::to_owned),
            session_id: profile.session_id().to_owned(),
            thread_id: profile.thread_id().to_owned(),
            reasoning_effort: policy.thinking.as_str().to_owned(),
            access_programs: config
                .cyber_access_program_for(policy.model)
                .map(|cyber| to_raw_value(&AccessPrograms { cyber }))
                .transpose()?,
            provider: config
                .responses_gateway
                .as_deref()
                .and_then(crate::client::transport::ResponsesGateway::openrouter_provider)
                .map(to_raw_value)
                .transpose()?,
            provider_options: config
                .responses_gateway
                .as_deref()
                .and_then(crate::client::transport::ResponsesGateway::vercel_provider_options)
                .map(|options| to_raw_value(&options))
                .transpose()?,
            reasoning_effort_updates: policy.model.supports_reasoning_effort_updates()
                && retained.map_or(config.model_id_prefix.is_none(), |retained| {
                    retained.model_id_prefix.is_none()
                }),
            custom_tools_as_functions: config
                .responses_gateway
                .as_deref()
                .is_some_and(|gateway| gateway.sends_custom_tools_as_functions(policy.model)),
            strip_image_detail: matches!(
                policy.model,
                crate::client::Model::Sol
                    | crate::client::Model::Terra
                    | crate::client::Model::Luna
                    | crate::client::Model::Astra
                    | crate::client::Model::DaybreakBlue
            ),
        })
    }

    pub fn render(
        &self,
        canonical: ResponsesInput<'_>,
        continuation: Option<(&str, usize)>,
        logical_turn: u64,
    ) -> Result<String, serde_json::Error> {
        let wire = plan::WireMemo::default();
        ResponseCreate::from_template(
            Cow::Borrowed(self),
            canonical,
            continuation
                .filter(|_| self.store)
                .map(|(previous_response_id, sent)| Continuation {
                    previous_response_id,
                    sent,
                }),
            None,
            turn_id(&self.thread_id, logical_turn),
            None,
            false,
            &wire,
            None,
        )
        .encode()
    }
}

pub(crate) struct ResponseCreate<'a> {
    template: Cow<'a, RenderTemplate>,
    previous_response_id: Option<&'a str>,
    input: RequestInput<'a>,
    tools: Option<Box<RawValue>>,
    tool_choice: &'static str,
    parallel_tool_calls: bool,
    generate: Option<bool>,
    turn_id: String,
    turn_state: Option<&'a str>,
    hedge: bool,
    wire: &'a plan::WireMemo,
}

#[derive(Serialize)]
struct PromptCacheOptionsWire {
    ttl: crate::client::PromptCacheTtl,
}

#[derive(Serialize)]
struct WireCreate<'a> {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    kind: Option<&'static str>,
    model: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_response_id: Option<&'a str>,
    input: &'a RequestInput<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<&'a RawValue>,
    tool_choice: &'static str,
    parallel_tool_calls: bool,
    reasoning: ReasoningControls<'a>,
    store: bool,
    stream: bool,
    include: [&'static str; 1],
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u64>,
    prompt_cache_key: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_retention: Option<crate::client::PromptCacheRetention>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_options: Option<PromptCacheOptionsWire>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<TextControls<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    service_tier: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    generate: Option<bool>,
    client_metadata: ClientMetadata<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    access_programs: Option<&'a RawValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<&'a RawValue>,
    #[serde(rename = "providerOptions", skip_serializing_if = "Option::is_none")]
    provider_options: Option<&'a RawValue>,
}

impl Serialize for ResponseCreate<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let template = &*self.template;
        WireCreate {
            kind: template.websocket.then_some("response.create"),
            model: &template.model,
            previous_response_id: self.previous_response_id,
            input: &self.input,
            tools: self.tools.as_deref(),
            tool_choice: self.tool_choice,
            parallel_tool_calls: self.parallel_tool_calls,
            reasoning: ReasoningControls {
                mode: template.reasoning_mode.as_deref(),
                effort: &template.effort,
                summary: template.summary.as_deref(),
                context: template.lite.then_some("all_turns"),
            },
            store: template.store,
            stream: true,
            include: ["reasoning.encrypted_content"],
            max_output_tokens: template.max_output_tokens,
            prompt_cache_key: &template.prompt_cache_key,
            prompt_cache_retention: template.prompt_cache_retention,
            prompt_cache_options: template
                .prompt_cache_ttl
                .map(|ttl| PromptCacheOptionsWire { ttl }),
            text: TextControls {
                verbosity: template.verbosity.as_deref(),
                format: template.format.as_deref(),
            }
            .present(),
            service_tier: template.service_tier.as_deref(),
            generate: self.generate,
            client_metadata: ClientMetadata {
                session_id: &template.session_id,
                thread_id: &template.thread_id,
                responses_lite: (template.websocket && template.lite).then_some("true"),
                turn_state: template.websocket.then_some(self.turn_state).flatten(),
                turn_metadata: Some(SerializedTurnMetadata(TurnMetadata {
                    session_id: &template.session_id,
                    thread_id: &template.thread_id,
                    turn_id: &self.turn_id,
                    request_kind: if self.generate == Some(false) {
                        "prewarm"
                    } else {
                        "turn"
                    },
                    model: &template.model,
                    reasoning_effort: &template.reasoning_effort,
                })),
                hedge: self.hedge.then_some("1"),
            },
            access_programs: template.access_programs.as_deref(),
            provider: template.provider.as_deref(),
            provider_options: template.provider_options.as_deref(),
        }
        .serialize(serializer)
    }
}

impl<'a> ResponseCreate<'a> {
    pub(crate) const fn responses_lite(&self) -> bool {
        match &self.template {
            Cow::Borrowed(template) => template.lite,
            Cow::Owned(template) => template.lite,
        }
    }

    pub(crate) fn plan(&self) -> Result<Option<RequestPlan>, serde_json::Error> {
        let frame = serde_json::to_vec(self)?;
        let at = input_at(&frame)?;
        RequestPlan::new(&frame, at, &self.input, self.wire)
    }

    pub(crate) fn encode(&self) -> Result<String, serde_json::Error> {
        match self.plan()? {
            Some(plan) => plan.materialize(),
            None => self.encode_measured(),
        }
    }

    fn encode_measured(&self) -> Result<String, serde_json::Error> {
        let mut inserted = plan::Measure(0);
        self.input.write_input(&mut inserted)?;
        let frame = serde_json::to_vec(self)?;
        let at = input_at(&frame)?;
        let mut json =
            Vec::with_capacity(frame.len() + usize::try_from(inserted.0).unwrap_or_default());
        json.extend_from_slice(&frame[..at]);
        self.input.write_input(&mut json)?;
        json.extend_from_slice(&frame[at..]);
        String::from_utf8(json).map_err(<serde_json::Error as serde::ser::Error>::custom)
    }

    pub(crate) fn warmup(
        config: &'a ModelConfig,
        model: crate::client::Model,
        thinking: Thinking,
        service_tier: ServiceTier,
        profile: &'a RequestProfile,
        turn_state: Option<&'a str>,
    ) -> Result<Self, serde_json::Error> {
        Self::new(
            config,
            CreatePolicy::new(config.responses_transport, model, thinking, service_tier),
            ResponsesInput::new(profile.prefix(), &[], None),
            None,
            Some(false),
            profile,
            turn_state,
        )
    }

    pub(crate) fn render(
        config: &'a ModelConfig,
        policy: CreatePolicy,
        canonical: ResponsesInput<'a>,
        continuation: Option<Continuation<'a>>,
        profile: &'a RequestProfile,
        turn_state: Option<&'a str>,
    ) -> Result<Self, serde_json::Error> {
        Self::new(
            config,
            policy,
            canonical,
            continuation,
            None,
            profile,
            turn_state,
        )
    }

    pub(crate) const fn with_tool_choice_none(mut self) -> Self {
        self.tool_choice = "none";
        self
    }

    fn new(
        config: &'a ModelConfig,
        policy: CreatePolicy,
        canonical: ResponsesInput<'a>,
        continuation: Option<Continuation<'a>>,
        generate: Option<bool>,
        profile: &'a RequestProfile,
        turn_state: Option<&'a str>,
    ) -> Result<Self, serde_json::Error> {
        Ok(Self::from_template(
            Cow::Owned(RenderTemplate::new(config, policy, profile)?),
            canonical,
            continuation,
            generate,
            profile.turn_id(),
            turn_state,
            policy.hedge,
            &profile.wire,
            Some(profile),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn from_template(
        template: Cow<'a, RenderTemplate>,
        canonical: ResponsesInput<'a>,
        continuation: Option<Continuation<'a>>,
        generate: Option<bool>,
        turn_id: String,
        turn_state: Option<&'a str>,
        hedge: bool,
        wire: &'a plan::WireMemo,
        profile: Option<&'a RequestProfile>,
    ) -> Self {
        let (input, previous_response_id) = match continuation {
            Some(continuation) => (
                canonical.after(continuation.sent),
                Some(continuation.previous_response_id),
            ),
            None => (canonical, None),
        };
        let mut request_input = RequestInput {
            input,
            reasoning_effort_updates: template.reasoning_effort_updates,
            custom_tools_as_functions: template.custom_tools_as_functions,
            strip_image_detail: template.strip_image_detail,
            top_level_tools: !template.lite,
            prefix: None,
        };
        request_input.prefix = profile.and_then(|profile| profile.encoded_prefix(&request_input));
        let tools = request_input
            .top_level_tools
            .then(|| top_level_tools(canonical, request_input.custom_tools_as_functions))
            .flatten();
        let parallel_tool_calls = !template.lite || has_direct_mode_tools(canonical);
        Self {
            template,
            previous_response_id,
            input: request_input,
            tools,
            tool_choice: "auto",
            parallel_tool_calls,
            generate,
            turn_id,
            turn_state,
            hedge,
            wire,
        }
    }
}

fn input_at(frame: &[u8]) -> Result<usize, serde_json::Error> {
    const INPUT: &[u8] = b"\"input\":[";
    memchr::memmem::find(frame, INPUT)
        .map(|at| at + INPUT.len())
        .ok_or_else(|| {
            <serde_json::Error as serde::ser::Error>::custom("a Responses request has no input")
        })
}

#[derive(Clone, Copy, Serialize)]
struct AccessPrograms {
    cyber: crate::client::CyberAccessProgram,
}

#[derive(Clone, Copy)]
pub(crate) struct CreatePolicy {
    transport: crate::client::ResponsesTransport,
    model: crate::client::Model,
    thinking: Thinking,
    service_tier: ServiceTier,
    hedge: bool,
}

impl CreatePolicy {
    pub(crate) const fn new(
        transport: crate::client::ResponsesTransport,
        model: crate::client::Model,
        thinking: Thinking,
        service_tier: ServiceTier,
    ) -> Self {
        Self {
            transport,
            model,
            thinking,
            service_tier,
            hedge: false,
        }
    }

    pub(crate) const fn hedged(mut self) -> Self {
        self.hedge = true;
        self
    }
}

#[derive(Clone, Copy, Serialize)]
struct ReasoningControls<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<&'a str>,
    effort: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context: Option<&'static str>,
}

#[derive(Clone, Copy, Serialize)]
struct TextControls<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    verbosity: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    format: Option<&'a RawValue>,
}

impl<'a> TextControls<'a> {
    const fn present(self) -> Option<Self> {
        match (self.verbosity, self.format) {
            (None, None) => None,
            _ => Some(self),
        }
    }
}

#[derive(Clone, Serialize)]
struct ClientMetadata<'a> {
    session_id: &'a str,
    thread_id: &'a str,
    #[serde(rename = "ws_request_header_x_openai_internal_codex_responses_lite")]
    #[serde(skip_serializing_if = "Option::is_none")]
    responses_lite: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "x-codex-turn-state")]
    turn_state: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "x-codex-turn-metadata")]
    turn_metadata: Option<SerializedTurnMetadata<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "x-nanocode-hedge")]
    hedge: Option<&'static str>,
}

#[derive(Clone, Serialize)]
struct TurnMetadata<'a> {
    session_id: &'a str,
    thread_id: &'a str,
    turn_id: &'a str,
    request_kind: &'static str,
    model: &'a str,
    reasoning_effort: &'a str,
}

#[derive(Clone)]
struct SerializedTurnMetadata<'a>(TurnMetadata<'a>);

impl Serialize for SerializedTurnMetadata<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let value = serde_json::to_string(&self.0).map_err(serde::ser::Error::custom)?;
        serializer.serialize_str(&value)
    }
}

#[doc(hidden)]
pub fn render_json_for_sim(
    config: &ModelConfig,
    model: crate::client::Model,
    canonical: ResponsesInput<'_>,
    continuation: Option<Continuation<'_>>,
    profile: &RequestProfile,
) -> Result<serde_json::Value, serde_json::Error> {
    let policy = CreatePolicy::new(
        crate::client::ResponsesTransport::Https,
        model,
        Thinking::Medium,
        ServiceTier::default(),
    );
    let create = ResponseCreate::render(config, policy, canonical, continuation, profile, None)?;
    let body = create.encode()?;
    serde_json::from_str(&body)
}

#[doc(hidden)]
pub fn render_local_compaction_json_for_sim(
    config: &ModelConfig,
    model: crate::client::Model,
    canonical: ResponsesInput<'_>,
    profile: &RequestProfile,
) -> Result<serde_json::Value, serde_json::Error> {
    let policy = CreatePolicy::new(
        crate::client::ResponsesTransport::Https,
        model,
        Thinking::Medium,
        ServiceTier::default(),
    );
    let create = ResponseCreate::render(config, policy, canonical, None, profile, None)?
        .with_tool_choice_none();
    let body = create.encode()?;
    serde_json::from_str(&body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::__private::shared_request_prefix;
    use crate::client::{MessageRole, Model};
    use nanocode_types::responses::CustomToolFormat;

    fn render_parallel_tool_calls(model: Model, tools: Vec<ToolDefinition>) -> bool {
        let config = ModelConfig::for_sim(model);
        let prefix =
            shared_request_prefix("cache-key", tools, "system prompt").expect("prefix serializes");
        let profile = RequestProfile::new("session-1", "cache-key", prefix);
        let template = RenderTemplate::resolve(
            &config,
            model,
            config.thinking,
            config.service_tier,
            &profile,
        )
        .expect("template resolves");
        let user = [ResponseItem::message(
            MessageRole::User,
            [ContentItem::input_text("hello")],
        )];
        let encoded = template
            .render(ResponsesInput::new(profile.prefix(), &user, None), None, 1)
            .expect("request renders");
        let payload: serde_json::Value = serde_json::from_str(&encoded).expect("valid json");
        let first = payload["parallel_tool_calls"]
            .as_bool()
            .expect("parallel_tool_calls boolean");
        let continued = template
            .render(
                ResponsesInput::new(profile.prefix(), &user, None),
                Some(("resp_prev", profile.prefix().len())),
                2,
            )
            .expect("continuation request renders");
        let continued_payload: serde_json::Value =
            serde_json::from_str(&continued).expect("valid json");
        assert_eq!(
            continued_payload["parallel_tool_calls"].as_bool(),
            Some(first)
        );
        first
    }

    #[test]
    fn lite_models_use_parallel_tool_calls_only_in_direct_mode() {
        let code_mode_tools = vec![
            ToolDefinition::custom(
                "exec",
                "run js",
                CustomToolFormat::grammar("lark", "start: /.+/"),
            ),
            ToolDefinition::function(
                "wait",
                "wait for cell",
                serde_json::json!({"type": "object", "properties": {}}),
            ),
        ];
        let direct_mode_tools = vec![
            ToolDefinition::function(
                "exec_command",
                "run command",
                serde_json::json!({"type": "object", "properties": {}}),
            ),
            ToolDefinition::custom(
                "apply_patch",
                "edit files",
                CustomToolFormat::grammar("lark", "start: /.+/"),
            ),
        ];
        let namespaced_code_mode = vec![ToolDefinition::namespace(
            DEFAULT_FUNCTION_NAMESPACE,
            "",
            code_mode_tools.clone(),
        )];
        let namespaced_direct_mode = vec![ToolDefinition::namespace(
            DEFAULT_FUNCTION_NAMESPACE,
            "",
            direct_mode_tools.clone(),
        )];

        for model in [Model::Sol62, Model::Astra62] {
            assert!(!render_parallel_tool_calls(model, code_mode_tools.clone()));
            assert!(!render_parallel_tool_calls(
                model,
                namespaced_code_mode.clone()
            ));
            assert!(render_parallel_tool_calls(model, direct_mode_tools.clone()));
            assert!(render_parallel_tool_calls(
                model,
                namespaced_direct_mode.clone()
            ));
            assert!(!render_parallel_tool_calls(model, Vec::new()));
        }
    }

    #[test]
    fn effort_matrix_emits_wire_parameters_for_openai_and_anthropic_models() {
        let levels = [
            (Thinking::Medium, "medium"),
            (Thinking::High, "high"),
            (Thinking::Xhigh, "xhigh"),
        ];
        let user = [ResponseItem::message(
            MessageRole::User,
            [ContentItem::input_text("solve the task")],
        )];

        for model in [Model::Astra62, Model::Sol62] {
            for (thinking, expected) in levels {
                assert!(model.supports_thinking(thinking));
                let mut config = ModelConfig::for_sim(model);
                config.thinking = thinking;
                let prefix = shared_request_prefix("cache-key", Vec::new(), "system")
                    .expect("prefix serializes");
                let profile = RequestProfile::new("sess-effort", "cache-key", prefix);
                let template = RenderTemplate::resolve(
                    &config,
                    model,
                    thinking,
                    config.service_tier,
                    &profile,
                )
                .expect("template resolves");
                let encoded = template
                    .render(ResponsesInput::new(profile.prefix(), &user, None), None, 1)
                    .expect("request renders");
                let payload: serde_json::Value =
                    serde_json::from_str(&encoded).expect("valid json");
                assert_eq!(payload["model"], model.as_str());
                assert_eq!(payload["reasoning"]["effort"], expected);
            }
        }

        for model_id in ["claude-opus-5-5", "claude-sonnet-5-5", "claude-fable-5-2"] {
            let model: Model = model_id.parse().expect("custom model parses");
            for (thinking, expected) in levels {
                assert!(model.supports_thinking(thinking));
                let mut config = ModelConfig::for_sim(model);
                config.thinking = thinking;
                let prefix = shared_request_prefix("cache-key", Vec::new(), "system")
                    .expect("prefix serializes");
                let profile = RequestProfile::new("sess-effort", "cache-key", prefix);
                let template = RenderTemplate::resolve(
                    &config,
                    model,
                    thinking,
                    config.service_tier,
                    &profile,
                )
                .expect("template resolves");
                let encoded = template
                    .render(ResponsesInput::new(profile.prefix(), &user, None), None, 1)
                    .expect("request renders");
                let responses_payload: serde_json::Value =
                    serde_json::from_str(&encoded).expect("valid json");
                assert_eq!(responses_payload["reasoning"]["effort"], expected);

                for subscription in [false, true] {
                    let (anthropic_json, _, _) =
                        crate::client::transport::anthropic::translate_request(
                            &encoded,
                            subscription,
                        )
                        .expect("translates to anthropic");
                    let payload: serde_json::Value =
                        serde_json::from_str(&anthropic_json).expect("valid json");
                    assert_eq!(payload["model"], model_id);
                    assert_eq!(payload["output_config"]["effort"], expected);
                    assert_eq!(payload["thinking"]["type"], "adaptive");
                    assert_eq!(
                        payload["context_management"]["edits"][0]["type"],
                        "clear_thinking_20251015"
                    );
                }
            }
        }
    }
}

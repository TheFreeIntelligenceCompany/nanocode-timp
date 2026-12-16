use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    sync::{Arc, OnceLock},
};

use serde::{Serialize, de::DeserializeOwned};

use crate::{Error, PayloadPart, Result};

pub(crate) const INLINE_BYTES: usize = 16 * 1024;

const STEP_INLINE_BYTES: usize = 1024;

const CHUNK_MIN: usize = 2 * 1024;
const CHUNK_AVG: usize = 8 * 1024;
const CHUNK_MAX: usize = 32 * 1024;

const CHUNK_MASK_SMALL: u64 = !(u64::MAX >> 15);
const CHUNK_MASK_LARGE: u64 = !(u64::MAX >> 11);

const MANIFEST_PREFIX: char = '%';

const SHA256_MANIFEST_PREFIX: char = '#';

const TREE_PREFIX: char = '^';

const KEY_PREFIX: &str = "b3:";

const GEAR: [u64; 256] = gear_table();

const fn gear_table() -> [u64; 256] {
    let mut table = [0_u64; 256];
    let mut state: u64 = 0x6e61_6e6f_636f_6465;
    let mut index = 0;
    while index < 256 {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = state;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        table[index] = value ^ (value >> 31);
        index += 1;
    }
    table
}

fn chunk_end(content: &str) -> usize {
    let bytes = content.as_bytes();
    let length = bytes.len();

    if length <= CHUNK_MIN * 2 {
        return length;
    }
    let limit = length.min(CHUNK_MAX);
    let normal = limit.min(CHUNK_AVG);
    let mut hash = 0_u64;
    let mut index = CHUNK_MIN;
    let mut cut = limit;
    while index < limit {
        hash = (hash << 1).wrapping_add(GEAR[bytes[index] as usize]);
        let mask = if index < normal {
            CHUNK_MASK_SMALL
        } else {
            CHUNK_MASK_LARGE
        };
        if hash & mask == 0 {
            cut = index + 1;
            break;
        }
        index += 1;
    }
    content.ceil_char_boundary(cut)
}

fn chunk_key(hash: &str) -> String {
    format!("c:{hash}")
}

#[derive(Clone, Debug)]
pub struct EncodedPayload {
    body: Body,
    closure: Option<Arc<Closure>>,
}

#[derive(Debug, Default)]
struct Closure {
    pending: Box<[crate::StoreRecord]>,
    children: Box<[EncodedPayload]>,
}

#[derive(Clone, Debug)]
enum Body {
    Reference(Arc<str>),
    Content {
        json: Text,
        keyed: Arc<OnceLock<Keyed>>,
    },
}

#[derive(Clone, Debug)]
enum Text {
    Json(Arc<str>),
    Record(Arc<str>),
    Slice(nanocode_sync::SharedStr),
}

impl Text {
    fn json(&self) -> &str {
        match self {
            Self::Json(json) => json,
            Self::Record(record) => &record[1..],
            Self::Slice(slice) => slice.as_str(),
        }
    }

    fn chunk(&self, range: std::ops::Range<usize>) -> crate::Text {
        match self {
            Self::Json(json) => crate::Text::slice(json, range),
            Self::Record(record) => crate::Text::slice(record, range.start + 1..range.end + 1),
            Self::Slice(slice) => {
                let start = slice.range().start;
                crate::Text::slice(slice.owner(), range.start + start..range.end + start)
            }
        }
    }
}

#[derive(Clone, Debug)]
struct Keyed {
    key: Arc<str>,
    whole: bool,
}

impl serde::Serialize for EncodedPayload {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(self.key())
    }
}

impl<'de> serde::Deserialize<'de> for EncodedPayload {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let key = <std::borrow::Cow<'_, str> as serde::Deserialize>::deserialize(deserializer)?;
        Ok(Self::by_key(&key))
    }
}

#[derive(Debug)]
struct Layout {
    hashes: String,
    ends: Vec<usize>,
    nodes: Vec<(String, String)>,
    root: String,
}

impl Layout {
    fn of(content: &str) -> Self {
        let mut hashes = String::with_capacity(content.len() / CHUNK_MIN * HASH_HEX);
        let mut ends = Vec::with_capacity(content.len() / CHUNK_AVG + 1);
        let mut offset = 0;
        while offset < content.len() {
            let end = offset + chunk_end(&content[offset..]);
            assert!(end > offset, "a payload chunk is never empty");
            assert!(
                content.is_char_boundary(end),
                "a payload chunk ends on a character boundary"
            );
            hashes.push_str(&content_hash(&content[offset..end]));
            ends.push(end);
            offset = end;
        }
        assert_eq!(
            offset,
            content.len(),
            "payload chunks cover the content exactly"
        );
        assert_eq!(
            hashes.len(),
            ends.len() * HASH_HEX,
            "a payload layout names one hash per chunk"
        );
        let mut nodes = Vec::new();
        let root = manifest_tree(MANIFEST_PREFIX, &hashes, &mut nodes);
        Self {
            hashes,
            ends,
            nodes,
            root,
        }
    }

    fn hash(&self, index: usize) -> &str {
        &self.hashes[index * HASH_HEX..(index + 1) * HASH_HEX]
    }
}

const HASH_HEX: usize = 64;

fn manifest_tree(prefix: char, hashes: &str, nodes: &mut Vec<(String, String)>) -> String {
    if 1 + hashes.len() < INLINE_BYTES {
        return format!("{prefix}{hashes}");
    }
    let mut parents = String::new();
    let mut group = String::from(prefix);
    let mut count = 0;
    assert!(
        hashes.len().is_multiple_of(HASH_HEX),
        "a payload manifest holds whole hashes"
    );
    for hash in hashes.as_bytes().chunks(HASH_HEX) {
        let hash = std::str::from_utf8(hash).expect("a payload manifest hash is hex");
        group.push_str(hash);
        count += 1;
        if count >= CHUNK_MAX / HASH_HEX || (count >= CHUNK_MIN / HASH_HEX && node_cut(hash)) {
            close_group(&mut group, &mut parents, nodes, prefix);
            count = 0;
        }
    }
    if count > 0 {
        close_group(&mut group, &mut parents, nodes, prefix);
    }
    manifest_tree(TREE_PREFIX, &parents, nodes)
}

fn node_cut(hash: &str) -> bool {
    u32::from_str_radix(&hash[..8], 16)
        .is_ok_and(|value| value % (CHUNK_AVG / HASH_HEX) as u32 == 0)
}

fn close_group(
    group: &mut String,
    parents: &mut String,
    nodes: &mut Vec<(String, String)>,
    prefix: char,
) {
    let text = std::mem::replace(group, String::from(prefix));
    let hash = content_hash(&text);
    parents.push_str(&hash);
    nodes.push((hash, text));
}

fn keyed(json: &str) -> Keyed {
    if whole_keyed(json) {
        return Keyed {
            key: record_key(json).into(),
            whole: true,
        };
    }
    Keyed {
        key: record_key(&Layout::of(json).root).into(),
        whole: false,
    }
}

const fn whole_keyed(json: &str) -> bool {
    json.len() < INLINE_BYTES
}

impl EncodedPayload {
    pub fn key(&self) -> &str {
        self.shared_key()
    }

    pub fn keyed_by_whole_hash(&self) -> bool {
        match &self.body {
            Body::Reference(_) => false,
            Body::Content { json, keyed } => keyed
                .get()
                .map_or_else(|| whole_keyed(json.json()), |keyed| keyed.whole),
        }
    }

    fn shared_key(&self) -> &Arc<str> {
        match &self.body {
            Body::Reference(key) => key,
            Body::Content { json, keyed } => &keyed.get_or_init(|| self::keyed(json.json())).key,
        }
    }

    fn content(&self) -> Option<&str> {
        match &self.body {
            Body::Reference(_) => None,
            Body::Content { json, .. } => Some(json.json()),
        }
    }

    const fn of(body: Body) -> Self {
        Self {
            body,
            closure: None,
        }
    }

    pub fn matches_key(&self, key: &str) -> bool {
        self.key() == key
            || self
                .content()
                .is_some_and(|content| key_matches(key, content))
    }

    pub fn is_key(value: &str) -> bool {
        let hash = value.strip_prefix(KEY_PREFIX).unwrap_or(value);
        hash.len() == HASH_HEX
            && hash
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    }

    pub fn references(json: &str) -> impl Iterator<Item = &str> {
        json.match_indices(KEY_PREFIX).filter_map(|(at, _)| {
            json.get(at..at + KEY_PREFIX.len() + HASH_HEX)
                .filter(|key| Self::is_key(key))
        })
    }

    pub fn assembled<'a>(
        record: &'a str,
        chunk: &dyn Fn(&str) -> Option<&'a str>,
    ) -> Option<Cow<'a, str>> {
        match record.strip_prefix('=') {
            Some(content) => Some(Cow::Borrowed(content)),
            None => match spliced_parts(record) {
                Ok((_, json)) => Some(Cow::Borrowed(json)),
                Err(_) => manifest(record, chunk).map(Cow::Owned),
            },
        }
    }

    pub fn assembled_references<'a>(
        record: &'a str,
        chunk: &dyn Fn(&str) -> Option<&'a str>,
        visit: &mut dyn FnMut(&str),
    ) -> Option<()> {
        let json = match record.strip_prefix('=') {
            Some(content) => content,
            None => match spliced_parts(record) {
                Ok((_, json)) => json,
                Err(_) => return manifest_references(record, chunk, visit),
            },
        };
        Self::references(json).for_each(visit);
        Some(())
    }

    pub fn is_layout_key(key: &str) -> bool {
        key.strip_prefix(KEY_PREFIX)
            .or_else(|| key.strip_prefix("c:"))
            .is_some_and(Self::is_key)
    }

    pub fn verify_record(key: &str, value: &str) -> Result<()> {
        let invalid = |detail: &str| Err(Error::InvalidState(format!("record {key} {detail}")));
        if let Some(hash) = key.strip_prefix(KEY_PREFIX) {
            let (content, limit) = match value.strip_prefix('=') {
                Some(content) => (content, INLINE_BYTES),
                None if value.starts_with(MANIFEST_PREFIX) || value.starts_with(TREE_PREFIX) => {
                    check_hashes(&value[1..])?;
                    (value, INLINE_BYTES)
                }
                None => return invalid("is neither an inline payload nor a chunk manifest"),
            };
            if content.len() >= limit {
                return invalid("is larger than an inline payload or manifest can be");
            }
            if content_hash(content) != hash {
                return invalid("does not hold the content its key names");
            }
            return Ok(());
        }
        if let Some(hash) = key.strip_prefix("c:") {
            if value.len() > CHUNK_MAX + char::MAX_LEN_UTF8 - 1 {
                return invalid("is larger than a payload chunk can be");
            }
            if content_hash(value) != hash {
                return invalid("does not hold the content its key names");
            }
            return Ok(());
        }
        if !Self::is_key(key) {
            return invalid("is not a content-addressed record");
        }
        match value.strip_prefix('=') {
            Some(content) if sha256_key(content) == key => Ok(()),
            Some(_) => invalid("does not hold the content its key names"),
            None => invalid(
                "is a chunked payload of an earlier build, whose parts cannot be verified on their own",
            ),
        }
    }

    pub fn encode<T: Serialize + ?Sized>(value: &T) -> Result<Self> {
        let mut record = vec![b'='];
        serde_json::to_writer(&mut record, value).map_err(Error::InvalidPayload)?;
        let record = String::from_utf8(record)
            .map_err(|error| Error::InvalidState(format!("encoded payload {error}")))?;
        Self::from_record(record.into())
    }

    pub fn from_json(json: Arc<str>) -> Self {
        Self::of(Body::Content {
            json: Text::Json(json),
            keyed: Arc::default(),
        })
    }

    pub fn from_shared(json: nanocode_sync::SharedStr) -> Self {
        match json.into_whole() {
            Ok(json) => Self::from_json(json),
            Err(json) if json.owner().len() == json.len() + 1 && json.owner().starts_with('=') => {
                Self::of(Body::Content {
                    json: Text::Record(Arc::clone(json.owner())),
                    keyed: Arc::default(),
                })
            }
            Err(json) => Self::from_json(Arc::from(json.as_str())),
        }
    }

    /// A payload over json's bytes that shares their owner rather than copying them, so a
    /// slice of a larger record (a tool call's input within its response) costs no second
    /// buffer. It keeps the whole owner alive for as long as it lives.
    pub fn from_slice(json: nanocode_sync::SharedStr) -> Self {
        match json.into_whole() {
            Ok(json) => Self::from_json(json),
            Err(json) => Self::of(Body::Content {
                json: Text::Slice(json),
                keyed: Arc::default(),
            }),
        }
    }

    pub fn from_record(record: Arc<str>) -> Result<Self> {
        if !record.starts_with('=') {
            return Err(Error::InvalidState(
                "an inline payload record must start with =".into(),
            ));
        }
        Ok(Self::of(Body::Content {
            json: Text::Record(record),
            keyed: Arc::default(),
        }))
    }

    pub fn keyed(key: Arc<str>, json: Arc<str>) -> Self {
        Self::of(Body::Content {
            json: Text::Json(json),
            keyed: Arc::new(OnceLock::from(Keyed { key, whole: false })),
        })
    }

    pub fn by_key(key: &str) -> Self {
        Self::of(Body::Reference(key.into()))
    }

    pub fn decode<T: DeserializeOwned>(&self) -> Result<T> {
        serde_json::from_str(self.json()?).map_err(Error::InvalidPayload)
    }

    pub fn json(&self) -> Result<&str> {
        self.content().ok_or_else(|| {
            Error::InvalidState(
                "resolve the payload through its durable session before reading it".into(),
            )
        })
    }

    pub fn shared(&self) -> Result<nanocode_sync::SharedStr> {
        match &self.body {
            Body::Content {
                json: Text::Json(json),
                ..
            } => Ok(nanocode_sync::SharedStr::new(Arc::clone(json))),
            Body::Content {
                json: Text::Record(record),
                ..
            } => nanocode_sync::SharedStr::suffix(Arc::clone(record), 1)
                .ok_or_else(|| Error::InvalidState("invalid inline payload record".into())),
            Body::Content {
                json: Text::Slice(slice),
                ..
            } => Ok(slice.clone()),
            _ => self.json().map(nanocode_sync::SharedStr::from),
        }
    }

    /// Whether more than holders strong references hold this payload's content.
    #[doc(hidden)]
    #[must_use]
    pub fn content_held_beyond(&self, holders: usize) -> bool {
        match &self.body {
            Body::Content {
                json: Text::Json(text) | Text::Record(text),
                ..
            } => Arc::strong_count(text) > holders,
            Body::Content {
                json: Text::Slice(slice),
                ..
            } => Arc::strong_count(slice.owner()) > holders,
            Body::Reference(_) => false,
        }
    }

    pub fn shared_json(&self) -> Result<Arc<str>> {
        match &self.body {
            Body::Content {
                json: Text::Json(json),
                ..
            } => Ok(Arc::clone(json)),
            _ => self.json().map(Arc::from),
        }
    }

    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    pub fn from_key(key: &str) -> Self {
        Self::by_key(key)
    }

    pub fn reference(&self) -> Self {
        Self::of(Body::Reference(Arc::clone(self.shared_key())))
    }

    pub fn with_records(mut self, records: Vec<crate::StoreRecord>) -> Self {
        let children = self
            .closure
            .take()
            .map(|closure| match Arc::try_unwrap(closure) {
                Ok(closure) => closure.children,
                Err(closure) => closure.children.clone(),
            });
        self.closure = Some(Arc::new(Closure {
            pending: records.into(),
            children: children.unwrap_or_default(),
        }));
        self
    }

    pub fn with_payloads(mut self, payloads: Vec<Self>) -> Self {
        let pending = self
            .closure
            .take()
            .map(|closure| match Arc::try_unwrap(closure) {
                Ok(closure) => closure.pending,
                Err(closure) => closure.pending.clone(),
            });
        self.closure = Some(Arc::new(Closure {
            pending: pending.unwrap_or_default(),
            children: payloads.into(),
        }));
        self
    }

    pub fn stage(&mut self, records: &mut Vec<crate::StoreRecord>) {
        self.stage_unless(records, &|_| false);
    }

    pub fn stage_unless(
        &mut self,
        records: &mut Vec<crate::StoreRecord>,
        known: &dyn Fn(&str) -> bool,
    ) {
        self.stage_tree(records, known);
        self.release();
    }

    fn release(&mut self) {
        self.body = Body::Reference(Arc::clone(self.shared_key()));
        self.closure = None;
    }

    fn stage_tree(&self, records: &mut Vec<crate::StoreRecord>, known: &dyn Fn(&str) -> bool) {
        if !self.stages() || known(self.key()) {
            return;
        }
        self.stage_closure(records, known);
        let Body::Content { json: content, .. } = &self.body else {
            return;
        };
        if content.json().len() < INLINE_BYTES || !self.key().starts_with(KEY_PREFIX) {
            let value = match content {
                Text::Record(record) => Arc::clone(record),
                Text::Json(_) | Text::Slice(_) => {
                    let json = content.json();
                    let mut value = String::with_capacity(1 + json.len());
                    value.push('=');
                    value.push_str(json);
                    value.into()
                }
            };
            records.push(crate::StoreRecord {
                key: self.key().to_owned(),
                value: value.into(),
            });
            return;
        }
        let layout = Layout::of(content.json());
        let mut offset = 0;
        for (index, &end) in layout.ends.iter().enumerate() {
            let key = chunk_key(layout.hash(index));
            if !known(&key) {
                let value = content.chunk(offset..end);
                assert_eq!(
                    value.len(),
                    end - offset,
                    "a staged chunk holds its layout's bytes"
                );
                records.push(crate::StoreRecord { key, value });
            }
            offset = end;
        }
        for (hash, text) in &layout.nodes {
            let key = chunk_key(hash);
            if !known(&key) {
                records.push(crate::StoreRecord {
                    key,
                    value: text.as_str().into(),
                });
            }
        }
        records.push(crate::StoreRecord {
            key: self.key().to_owned(),
            value: layout.root.as_str().into(),
        });
    }

    fn inline_within(&self, limit: usize) -> Option<&str> {
        let Body::Content { json, keyed } = &self.body else {
            return None;
        };
        let json = json.json();
        (json.len() < limit
            && keyed
                .get()
                .is_none_or(|keyed| keyed.key.starts_with(KEY_PREFIX)))
        .then_some(json)
    }

    pub(crate) fn is_step_inline(&self) -> bool {
        self.inline_within(STEP_INLINE_BYTES).is_some()
    }

    pub(crate) fn is_head_inline(&self) -> bool {
        self.inline_within(INLINE_BYTES).is_some()
    }

    pub(crate) const fn stages(&self) -> bool {
        self.closure.is_some() || matches!(self.body, Body::Content { .. })
    }

    pub(crate) fn stages_step(&self) -> bool {
        self.stages_within(STEP_INLINE_BYTES)
    }

    pub(crate) fn stages_head(&self) -> bool {
        self.stages_within(INLINE_BYTES)
    }

    fn stages_within(&self, limit: usize) -> bool {
        self.closure.is_some()
            || matches!(self.body, Body::Content { .. }) && self.inline_within(limit).is_none()
    }

    pub(crate) fn stage_step_unless(
        &mut self,
        records: &mut Vec<crate::StoreRecord>,
        known: &dyn Fn(&str) -> bool,
    ) {
        self.stage_inline_unless(STEP_INLINE_BYTES, records, known);
    }

    pub(crate) fn stage_head_unless(
        &mut self,
        records: &mut Vec<crate::StoreRecord>,
        known: &dyn Fn(&str) -> bool,
    ) {
        self.stage_inline_unless(INLINE_BYTES, records, known);
    }

    fn stage_inline_unless(
        &mut self,
        limit: usize,
        records: &mut Vec<crate::StoreRecord>,
        known: &dyn Fn(&str) -> bool,
    ) {
        if self.inline_within(limit).is_none() {
            self.stage_unless(records, known);
            return;
        }
        self.stage_closure(records, known);
        self.closure = None;
    }

    fn stage_closure(&self, records: &mut Vec<crate::StoreRecord>, known: &dyn Fn(&str) -> bool) {
        let Some(closure) = &self.closure else {
            return;
        };
        records.extend(
            closure
                .pending
                .iter()
                .filter(|record| !known(&record.key))
                .cloned(),
        );
        for child in &closure.children {
            child.stage_tree(records, known);
        }
    }

    pub async fn load(&self, store: &mut dyn crate::StateStore, state_id: &str) -> Result<Self> {
        self.load_noting(store, state_id, &mut HashSet::new()).await
    }

    pub async fn load_noting(
        &self,
        store: &mut dyn crate::StateStore,
        state_id: &str,
        read: &mut HashSet<String>,
    ) -> Result<Self> {
        if self.content().is_some() {
            return Ok(self.clone());
        }
        crate::sim::record_read();
        let record = store
            .read_shared_records(state_id, std::slice::from_ref(&self.key().to_owned()))
            .await?
            .pop()
            .flatten()
            .ok_or_else(|| Error::missing_payload(PayloadPart::Record, self.key(), None))?;
        read.insert(self.key().to_owned());
        self.load_record(&mut Noting { store, read }, state_id, record)
            .await
    }

    pub async fn read(&self, reader: &mut dyn crate::StateReader, state_id: &str) -> Result<Self> {
        if self.content().is_some() {
            return Ok(self.clone());
        }
        crate::sim::record_read();
        let record = reader
            .read_shared_records(state_id, std::slice::from_ref(&self.key().to_owned()))
            .await?
            .pop()
            .flatten()
            .ok_or_else(|| Error::missing_payload(PayloadPart::Record, self.key(), None))?;
        self.load_record(reader, state_id, record).await
    }

    pub async fn read_many(
        values: &[Self],
        reader: &mut dyn crate::StateReader,
        state_id: &str,
    ) -> Result<Vec<Self>> {
        if values.is_empty() {
            return Ok(Vec::new());
        }
        if values.iter().any(|value| value.content().is_some()) {
            let missing: Vec<Self> = values
                .iter()
                .filter(|value| value.content().is_none())
                .cloned()
                .collect();
            let mut loaded = Box::pin(Self::read_many(&missing, reader, state_id))
                .await?
                .into_iter();
            return values
                .iter()
                .map(|value| match value.content() {
                    Some(_) => Ok(value.clone()),
                    None => loaded
                        .next()
                        .ok_or_else(|| Error::InvalidState("record batch length mismatch".into())),
                })
                .collect();
        }
        let keys: Vec<_> = values.iter().map(|value| value.key().to_owned()).collect();
        crate::sim::record_read();
        let records = reader.read_shared_records(state_id, &keys).await?;
        if records.len() != values.len() {
            return Err(Error::InvalidState("record batch length mismatch".into()));
        }
        let records = values
            .iter()
            .zip(records)
            .map(|(value, record)| {
                record.ok_or_else(|| Error::missing_payload(PayloadPart::Record, value.key(), None))
            })
            .collect::<Result<Vec<_>>>()?;
        Self::load_records(values, reader, state_id, records).await
    }

    pub async fn load_many(
        values: &[Self],
        store: &mut dyn crate::StateStore,
        state_id: &str,
    ) -> Result<Vec<Self>> {
        Self::load_many_noting(values, store, state_id, &mut HashSet::new()).await
    }

    pub async fn load_many_noting(
        values: &[Self],
        store: &mut dyn crate::StateStore,
        state_id: &str,
        read: &mut HashSet<String>,
    ) -> Result<Vec<Self>> {
        if values.is_empty() {
            return Ok(Vec::new());
        }
        if values.iter().any(|value| value.content().is_some()) {
            let missing: Vec<Self> = values
                .iter()
                .filter(|value| value.content().is_none())
                .cloned()
                .collect();
            let mut loaded = Box::pin(Self::load_many_noting(&missing, store, state_id, read))
                .await?
                .into_iter();
            return values
                .iter()
                .map(|value| match value.content() {
                    Some(_) => Ok(value.clone()),
                    None => loaded
                        .next()
                        .ok_or_else(|| Error::InvalidState("record batch length mismatch".into())),
                })
                .collect();
        }
        let keys: Vec<_> = values.iter().map(|value| value.key().to_owned()).collect();
        let mut source = Noting { store, read };
        let records = source.records(state_id, &keys).await?;
        if records.len() != values.len() {
            return Err(Error::InvalidState("record batch length mismatch".into()));
        }
        let records = values
            .iter()
            .zip(records)
            .map(|(value, record)| {
                record.ok_or_else(|| Error::missing_payload(PayloadPart::Record, value.key(), None))
            })
            .collect::<Result<Vec<_>>>()?;
        Self::load_records(values, &mut source, state_id, records).await
    }

    pub async fn manifests_by_content(
        store: &mut dyn crate::StateStore,
        state_id: &str,
    ) -> Result<HashMap<String, String>> {
        let mut manifests = HashMap::new();
        for key in store.list_records(state_id).await? {
            if !key.starts_with(KEY_PREFIX) {
                continue;
            }
            let Some(record) = store.read_record(state_id, &key).await? else {
                continue;
            };
            if !record.starts_with(MANIFEST_PREFIX) && !record.starts_with(TREE_PREFIX) {
                continue;
            }
            let read = &mut HashSet::new();
            let payload = Self::by_key(&key)
                .load_record(
                    &mut Noting {
                        store: &mut *store,
                        read,
                    },
                    state_id,
                    record.into(),
                )
                .await?;
            manifests.insert(record_key(payload.json()?), key);
        }
        Ok(manifests)
    }

    pub(crate) async fn reachable<S: crate::StateStore + ?Sized>(
        head: &str,
        staged: &nanocode_sync::OrdMap<String, Arc<str>>,
        store: &mut S,
        state_id: &str,
    ) -> Result<HashSet<String>> {
        let mut reached = HashSet::new();
        let mut queued = HashSet::new();
        let follow = |json: &str, queued: &mut HashSet<String>, level: &mut Vec<Self>| {
            for key in Self::references(json) {
                if staged.contains_key(key) && queued.insert(key.to_owned()) {
                    level.push(Self::by_key(key));
                }
            }
        };
        let mut level = Vec::new();
        follow(head, &mut queued, &mut level);
        while !level.is_empty() {
            let mut source = Overlay {
                staged,
                store: &mut *store,
                reached: &mut reached,
            };
            let keys: Vec<_> = level.iter().map(|value| value.key().to_owned()).collect();
            let records = source
                .records(state_id, &keys)
                .await?
                .into_iter()
                .zip(&keys)
                .map(|(record, key)| {
                    record.ok_or_else(|| {
                        Error::missing_payload(PayloadPart::Record, key.as_str(), None)
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            let loaded = Self::load_records(&level, &mut source, state_id, records).await?;
            level.clear();
            for payload in &loaded {
                follow(payload.json()?, &mut queued, &mut level);
            }
        }
        Ok(reached)
    }

    async fn load_record<S: RecordSource + ?Sized>(
        &self,
        store: &mut S,
        state_id: &str,
        record: Arc<str>,
    ) -> Result<Self> {
        Self::load_records(std::slice::from_ref(self), store, state_id, vec![record])
            .await?
            .pop()
            .ok_or_else(|| Error::InvalidState("record batch length mismatch".into()))
    }

    async fn load_records<S: RecordSource + ?Sized>(
        values: &[Self],
        store: &mut S,
        state_id: &str,
        records: Vec<Arc<str>>,
    ) -> Result<Vec<Self>> {
        let mut pending = Vec::with_capacity(values.len());
        for (value, record) in values.iter().zip(&records) {
            pending.push(if record.starts_with('=') {
                Assembly::Inline
            } else if record.starts_with(MANIFEST_PREFIX) || record.starts_with(TREE_PREFIX) {
                if record_key(record) != value.key() {
                    return Err(Error::InvalidState(format!(
                        "payload manifest checksum mismatch {}",
                        value.key()
                    )));
                }
                Assembly::Tree(vec![Arc::clone(record)])
            } else if let Some(hashes) = record.strip_prefix(SHA256_MANIFEST_PREFIX) {
                Assembly::Leaves(hashes.to_owned(), false)
            } else {
                Assembly::Assembled(value.numbered_chunks(store, state_id, record).await?.into())
            });
        }
        Self::resolve_trees(values, store, state_id, &mut pending).await?;
        Self::assemble(values, store, state_id, &mut pending).await?;
        let mut loaded = Vec::with_capacity(values.len());
        for ((value, record), assembly) in values.iter().zip(&records).zip(pending) {
            let (content, verified) = match &assembly {
                Assembly::Inline => (&record[1..], false),
                Assembly::Assembled(content) => (&**content, false),
                Assembly::Verified(content) => (&**content, true),
                Assembly::Tree(_) | Assembly::Leaves(..) => {
                    return Err(Error::InvalidState("invalid payload chunk manifest".into()));
                }
            };
            if !verified && !key_matches(value.key(), content) {
                return Err(Error::InvalidState(format!(
                    "payload record checksum mismatch {}",
                    value.key()
                )));
            }
            let json = match assembly {
                Assembly::Inline => Text::Record(Arc::clone(record)),
                Assembly::Assembled(content) | Assembly::Verified(content) => Text::Json(content),
                Assembly::Tree(_) | Assembly::Leaves(..) => {
                    return Err(Error::InvalidState("invalid payload chunk manifest".into()));
                }
            };
            loaded.push(Self::of(Body::Content {
                json,
                keyed: Arc::new(OnceLock::from(Keyed {
                    key: Arc::clone(value.shared_key()),
                    whole: false,
                })),
            }));
        }
        Ok(loaded)
    }

    async fn numbered_chunks<S: RecordSource + ?Sized>(
        &self,
        store: &mut S,
        state_id: &str,
        record: &str,
    ) -> Result<String> {
        let count: usize = record
            .strip_prefix('+')
            .ok_or_else(|| Error::InvalidState("invalid payload record".into()))?
            .parse()
            .map_err(|_| Error::InvalidState("invalid payload record count".into()))?;
        let mut content = String::new();
        for index in 0..count {
            let chunk = store
                .records(state_id, &[format!("{}/{index}", self.key())])
                .await?
                .pop()
                .flatten()
                .ok_or_else(|| {
                    Error::missing_payload(
                        PayloadPart::Chunk,
                        format!("{}/{index}", self.key()),
                        None,
                    )
                })?;
            content.push_str(&chunk);
        }
        Ok(content)
    }

    async fn resolve_trees<S: RecordSource + ?Sized>(
        values: &[Self],
        store: &mut S,
        state_id: &str,
        pending: &mut [Assembly],
    ) -> Result<()> {
        loop {
            let mut keys = Vec::new();
            let mut owners = Vec::new();
            for (index, assembly) in pending.iter_mut().enumerate() {
                let Assembly::Tree(level) = assembly else {
                    continue;
                };
                let leaves = level.iter().all(|text| text.starts_with(MANIFEST_PREFIX));
                if !leaves && !level.iter().all(|text| text.starts_with(TREE_PREFIX)) {
                    return Err(Error::InvalidState(format!(
                        "payload manifest tree mixes levels {}",
                        values[index].key()
                    )));
                }
                let hashes: String = level.iter().map(|text| &text[1..]).collect();
                check_hashes(&hashes)?;
                if leaves {
                    *assembly = Assembly::Leaves(hashes, true);
                    continue;
                }
                level.clear();
                for hash in hashes.as_bytes().chunks(HASH_HEX) {
                    let hash = std::str::from_utf8(hash).unwrap_or_default();
                    keys.push(chunk_key(hash));
                    owners.push((index, hash.to_owned()));
                }
            }
            if keys.is_empty() {
                return Ok(());
            }
            let children = store.records(state_id, &keys).await?;
            if children.len() != keys.len() {
                return Err(Error::InvalidState("record batch length mismatch".into()));
            }
            for ((key, child), (index, hash)) in keys.iter().zip(children).zip(owners) {
                let child = child.ok_or_else(|| {
                    Error::missing_payload(
                        PayloadPart::Manifest,
                        key.as_str(),
                        Some(values[index].key().to_owned()),
                    )
                })?;
                if content_hash(&child) != hash {
                    return Err(Error::InvalidState(format!(
                        "payload manifest checksum mismatch {key} of {}",
                        values[index].key()
                    )));
                }
                if let Assembly::Tree(level) = &mut pending[index] {
                    level.push(child);
                }
            }
        }
    }

    async fn assemble<S: RecordSource + ?Sized>(
        values: &[Self],
        store: &mut S,
        state_id: &str,
        pending: &mut [Assembly],
    ) -> Result<()> {
        let mut keys = Vec::new();
        let mut owners = Vec::new();
        for (index, assembly) in pending.iter().enumerate() {
            let Assembly::Leaves(hashes, _) = assembly else {
                continue;
            };
            check_hashes(hashes)?;
            for chunk in 0..hashes.len() / HASH_HEX {
                keys.push(chunk_key(&hashes[chunk * HASH_HEX..(chunk + 1) * HASH_HEX]));
                owners.push((index, chunk));
            }
        }
        if keys.is_empty() {
            return Ok(());
        }
        let chunks = store.records(state_id, &keys).await?;
        if chunks.len() != keys.len() {
            return Err(Error::InvalidState("record batch length mismatch".into()));
        }
        let mut content = String::new();
        let mut current = None;
        for ((key, chunk), (index, position)) in keys.iter().zip(chunks).zip(owners) {
            if current != Some(index) {
                if let Some(done) = current {
                    finish(&mut pending[done], std::mem::take(&mut content));
                }
                current = Some(index);
            }
            let chunk = chunk.ok_or_else(|| {
                Error::missing_payload(
                    PayloadPart::Chunk,
                    key.as_str(),
                    Some(values[index].key().to_owned()),
                )
            })?;
            if let Assembly::Leaves(hashes, true) = &pending[index]
                && content_hash(&chunk) != hashes[position * HASH_HEX..(position + 1) * HASH_HEX]
            {
                return Err(Error::InvalidState(format!(
                    "payload chunk checksum mismatch {key} of {}",
                    values[index].key()
                )));
            }
            content.push_str(&chunk);
        }
        if let Some(done) = current {
            finish(&mut pending[done], content);
        }
        Ok(())
    }
}

fn finish(assembly: &mut Assembly, content: String) {
    if let Assembly::Leaves(_, verified) = assembly {
        let content = Arc::from(content);
        *assembly = if *verified {
            Assembly::Verified(content)
        } else {
            Assembly::Assembled(content)
        };
    }
}

enum Assembly {
    Inline,
    Tree(Vec<Arc<str>>),
    Leaves(String, bool),
    Assembled(Arc<str>),
    Verified(Arc<str>),
}

fn manifest<'a>(record: &'a str, chunk: &dyn Fn(&str) -> Option<&'a str>) -> Option<String> {
    let leaves = record.starts_with(MANIFEST_PREFIX);
    if !leaves && !record.starts_with(TREE_PREFIX) {
        return None;
    }
    let hashes = &record[1..];
    check_hashes(hashes).ok()?;
    let mut content = String::new();
    for hash in hashes.as_bytes().chunks(HASH_HEX) {
        let piece = chunk(&chunk_key(std::str::from_utf8(hash).ok()?))?;
        if leaves {
            content.push_str(piece);
        } else {
            content.push_str(&manifest(piece, chunk)?);
        }
    }
    Some(content)
}

fn manifest_node(record: &str) -> Option<(bool, &str)> {
    let leaves = record.starts_with(MANIFEST_PREFIX);
    if !leaves && !record.starts_with(TREE_PREFIX) {
        return None;
    }
    let hashes = &record[1..];
    check_hashes(hashes).ok()?;
    Some((leaves, hashes))
}

fn manifest_references<'a>(
    record: &'a str,
    chunk: &dyn Fn(&str) -> Option<&'a str>,
    visit: &mut dyn FnMut(&str),
) -> Option<()> {
    let key_bytes = KEY_PREFIX.len() + HASH_HEX;
    let mut window = String::new();
    let mut tail = String::new();
    let mut nodes = vec![manifest_node(record)?];
    while let Some((leaves, hashes)) = nodes.pop() {
        let Some((hash, rest)) = hashes.split_at_checked(HASH_HEX) else {
            continue;
        };
        if !rest.is_empty() {
            nodes.push((leaves, rest));
        }
        let piece = chunk(&chunk_key(hash))?;
        if !leaves {
            nodes.push(manifest_node(piece)?);
            continue;
        }
        window.clear();
        window.push_str(&tail);
        window.push_str(piece);
        EncodedPayload::references(&window).for_each(&mut *visit);
        let mut start = window.len().saturating_sub(key_bytes - 1);
        while !window.is_char_boundary(start) {
            start += 1;
        }
        tail.clear();
        tail.push_str(&window[start..]);
        assert!(tail.len() < key_bytes, "a carried tail holds no whole key");
    }
    assert!(nodes.is_empty(), "a manifest walk ends with every node read");
    Some(())
}

fn check_hashes(hashes: &str) -> Result<()> {
    if hashes.is_empty()
        || !hashes.len().is_multiple_of(HASH_HEX)
        || !hashes.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(Error::InvalidState("invalid payload chunk manifest".into()));
    }
    Ok(())
}

trait RecordSource {
    fn records<'a>(
        &'a mut self,
        state_id: &'a str,
        keys: &'a [String],
    ) -> crate::StoreFuture<'a, std::result::Result<Vec<Option<Arc<str>>>, crate::StoreError>>;
}

struct Noting<'a, 'store> {
    store: &'a mut (dyn crate::StateStore + 'store),
    read: &'a mut HashSet<String>,
}

impl RecordSource for Noting<'_, '_> {
    fn records<'a>(
        &'a mut self,
        state_id: &'a str,
        keys: &'a [String],
    ) -> crate::StoreFuture<'a, std::result::Result<Vec<Option<Arc<str>>>, crate::StoreError>> {
        Box::pin(async move {
            crate::sim::record_read();
            let records = self.store.read_shared_records(state_id, keys).await?;
            for (key, record) in keys.iter().zip(&records) {
                if record.is_some() {
                    self.read.insert(key.clone());
                }
            }
            Ok(records)
        })
    }
}

struct Overlay<'a, S: ?Sized> {
    staged: &'a nanocode_sync::OrdMap<String, Arc<str>>,
    store: &'a mut S,
    reached: &'a mut HashSet<String>,
}

impl<S: crate::StateStore + ?Sized> RecordSource for Overlay<'_, S> {
    fn records<'a>(
        &'a mut self,
        state_id: &'a str,
        keys: &'a [String],
    ) -> crate::StoreFuture<'a, std::result::Result<Vec<Option<Arc<str>>>, crate::StoreError>> {
        Box::pin(async move {
            let missing: Vec<_> = keys
                .iter()
                .filter(|key| !self.staged.contains_key(*key))
                .cloned()
                .collect();
            let read = if missing.is_empty() {
                Vec::new()
            } else {
                crate::sim::record_read();
                self.store.read_shared_records(state_id, &missing).await?
            };
            if read.len() != missing.len() {
                return Err(crate::StoreError::Backend(format!(
                    "store answered {} of {} record reads",
                    read.len(),
                    missing.len()
                )));
            }
            let mut read = read.into_iter();
            Ok(keys
                .iter()
                .map(|key| match self.staged.get(key) {
                    Some(value) => {
                        self.reached.insert(key.clone());
                        Some(Arc::clone(value))
                    }
                    None => read.next().flatten(),
                })
                .collect())
        })
    }
}

impl RecordSource for dyn crate::StateReader + '_ {
    fn records<'a>(
        &'a mut self,
        state_id: &'a str,
        keys: &'a [String],
    ) -> crate::StoreFuture<'a, std::result::Result<Vec<Option<Arc<str>>>, crate::StoreError>> {
        crate::sim::record_read();
        self.read_shared_records(state_id, keys)
    }
}

fn content_hash(value: &str) -> String {
    nanocode_digest::blake3(value.as_bytes())
        .to_hex()
        .to_string()
}

fn record_key(value: &str) -> String {
    format!("{KEY_PREFIX}{}", content_hash(value))
}

fn key_matches(key: &str, content: &str) -> bool {
    match key.strip_prefix(KEY_PREFIX) {
        Some(hash) => content_hash(content) == hash,
        None => sha256_key(content) == key,
    }
}

fn sha256_key(value: &str) -> String {
    use nanocode_digest::Sha256;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(64);
    for byte in Sha256::digest(value.as_bytes()) {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 15) as usize] as char);
    }
    encoded
}

const SPLICED_PREFIX: char = '&';

const SPLICE_SEPARATOR: char = ',';

const SPLICE_END: char = ';';

fn string_literals(json: &str) -> impl Iterator<Item = std::ops::Range<usize>> + '_ {
    let bytes = json.as_bytes();
    let mut at = 0;
    std::iter::from_fn(move || {
        while at < bytes.len() && bytes[at] != b'"' {
            at += 1;
        }
        let start = at;
        at += 1;
        while at < bytes.len() {
            match bytes[at] {
                b'\\' => at += 2,
                b'"' => {
                    at += 1;
                    return Some(start..at);
                }
                _ => at += 1,
            }
        }
        None
    })
}

fn shared_literal(literal: &str) -> bool {
    (STEP_INLINE_BYTES..INLINE_BYTES).contains(&literal.len())
        && literal.starts_with('"')
        && literal.ends_with('"')
}

fn spliced_parts(record: &str) -> Result<(&str, &str)> {
    record
        .strip_prefix(SPLICED_PREFIX)
        .and_then(|rest| rest.split_once(SPLICE_END))
        .ok_or_else(|| Error::InvalidState("a spliced payload record has no splice list".into()))
}

fn splice_offsets(offsets: &str) -> impl Iterator<Item = Result<usize>> + '_ {
    offsets
        .split(SPLICE_SEPARATOR)
        .filter(|offset| !offset.is_empty())
        .map(|offset| {
            offset.parse::<usize>().map_err(|error| {
                Error::InvalidState(format!("a spliced payload offset {offset}: {error}"))
            })
        })
}

fn splice_placeholder(json: &str, offset: usize) -> Result<&str> {
    let end = offset + 1 + KEY_PREFIX.len() + HASH_HEX + 1;
    let placeholder = json.get(offset..end).ok_or_else(|| {
        Error::InvalidState(format!("a spliced payload offset {offset} is out of range"))
    })?;
    let key = placeholder
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .filter(|key| key.starts_with(KEY_PREFIX) && EncodedPayload::is_key(key))
        .ok_or_else(|| {
            Error::InvalidState(format!(
                "a spliced payload offset {offset} does not name a shared value"
            ))
        })?;
    Ok(key)
}

impl EncodedPayload {
    pub const SHARED_BYTES_MIN: usize = STEP_INLINE_BYTES;

    #[must_use]
    pub fn shared_value(literal: &str) -> Option<(String, String)> {
        shared_literal(literal).then(|| (record_key(literal), format!("={literal}")))
    }

    #[must_use]
    pub fn shareable(record: &str) -> Vec<String> {
        let Some(json) = record.strip_prefix('=') else {
            return Vec::new();
        };
        string_literals(json)
            .filter(|range| shared_literal(&json[range.clone()]))
            .map(|range| record_key(&json[range]))
            .collect()
    }

    #[must_use]
    pub fn splice(record: &str, held: &dyn Fn(&str) -> bool) -> Option<String> {
        let json = record.strip_prefix('=')?;
        let mut spliced = String::with_capacity(json.len());
        let mut offsets = String::new();
        let mut last = 0;
        for range in string_literals(json) {
            let literal = &json[range.clone()];
            if range.len() == json.len() || !shared_literal(literal) {
                continue;
            }
            let key = record_key(literal);
            if !held(&key) {
                continue;
            }
            spliced.push_str(&json[last..range.start]);
            if !offsets.is_empty() {
                offsets.push(SPLICE_SEPARATOR);
            }
            offsets.push_str(&spliced.len().to_string());
            spliced.push('"');
            spliced.push_str(&key);
            spliced.push('"');
            last = range.end;
        }
        if offsets.is_empty() {
            return None;
        }
        spliced.push_str(&json[last..]);
        Some(format!("{SPLICED_PREFIX}{offsets}{SPLICE_END}{spliced}"))
    }

    #[must_use]
    pub fn is_spliced(record: &str) -> bool {
        record.starts_with(SPLICED_PREFIX)
    }

    pub fn spliced_keys(record: &str) -> Result<Vec<&str>> {
        let (offsets, json) = spliced_parts(record)?;
        splice_offsets(offsets)
            .map(|offset| splice_placeholder(json, offset?))
            .collect()
    }

    pub fn unspliced<'a>(record: &str, shared: &dyn Fn(&str) -> Option<&'a str>) -> Result<String> {
        let (offsets, json) = spliced_parts(record)?;
        let mut whole = String::with_capacity(1 + json.len());
        whole.push('=');
        let mut last = 0;
        for offset in splice_offsets(offsets) {
            let offset = offset?;
            if offset < last {
                return Err(Error::InvalidState(format!(
                    "a spliced payload offset {offset} goes backwards"
                )));
            }
            let key = splice_placeholder(json, offset)?;
            let value = shared(key).ok_or_else(|| {
                Error::InvalidState(format!("a spliced payload's shared value {key} is missing"))
            })?;
            let literal = value.strip_prefix('=').ok_or_else(|| {
                Error::InvalidState(format!("shared value {key} is not an inline payload"))
            })?;
            if record_key(literal) != key {
                return Err(Error::InvalidState(format!(
                    "shared value {key} does not hold the content its key names"
                )));
            }
            whole.push_str(&json[last..offset]);
            whole.push_str(literal);
            last = offset + key.len() + 2;
        }
        whole.push_str(&json[last..]);
        Ok(whole)
    }
}

impl PartialEq for EncodedPayload {
    fn eq(&self, other: &Self) -> bool {
        match (&self.body, &other.body) {
            (
                Body::Content { json, keyed },
                Body::Content {
                    json: other_json,
                    keyed: other_keyed,
                },
            ) if keyed.get().is_none() && other_keyed.get().is_none() => {
                json.json() == other_json.json()
            }
            _ => self.key() == other.key(),
        }
    }
}
impl Eq for EncodedPayload {}

fn serialize_within<S: serde::Serializer>(
    payload: &EncodedPayload,
    limit: usize,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    match payload.inline_within(limit) {
        Some(content) => serializer.collect_str(&format_args!("={content}")),
        None => serializer.serialize_str(payload.key()),
    }
}

fn deserialize_within<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
    limit: usize,
) -> std::result::Result<EncodedPayload, D::Error> {
    let value = <std::borrow::Cow<'_, str> as serde::Deserialize>::deserialize(deserializer)?;
    let Some(content) = value.strip_prefix('=') else {
        return Ok(EncodedPayload::by_key(&value));
    };
    if content.len() >= limit {
        return Err(serde::de::Error::custom(
            "an inline payload exceeds its size limit",
        ));
    }
    Ok(EncodedPayload::from_json(content.into()))
}

pub(crate) mod step {
    use serde::{Deserializer, Serializer};

    use super::{EncodedPayload, STEP_INLINE_BYTES};

    pub fn serialize<S: Serializer>(
        payload: &EncodedPayload,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        super::serialize_within(payload, STEP_INLINE_BYTES, serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<EncodedPayload, D::Error> {
        super::deserialize_within(deserializer, STEP_INLINE_BYTES)
    }
}

pub(crate) mod head {
    use serde::{Deserialize, Deserializer, Serializer};

    use super::{EncodedPayload, INLINE_BYTES};

    #[allow(clippy::ref_option)]
    pub fn serialize<S: Serializer>(
        payload: &Option<EncodedPayload>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match payload {
            Some(payload) => super::serialize_within(payload, INLINE_BYTES, serializer),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<EncodedPayload>, D::Error> {
        struct Within(EncodedPayload);
        impl<'de> Deserialize<'de> for Within {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                super::deserialize_within(deserializer, INLINE_BYTES).map(Self)
            }
        }
        Ok(Option::<Within>::deserialize(deserializer)?.map(|within| within.0))
    }
}

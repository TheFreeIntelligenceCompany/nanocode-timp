use crate::sim;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const MAX_TEXT_BYTES: usize = 65_536;
pub const MAX_PAYLOAD_BYTES: usize = 65_536;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeMeta {
    pub tenant: String,
    pub kind: String,
    pub excluded: bool,
}

impl ScopeMeta {
    #[must_use]
    pub fn excluded(tenant: impl Into<String>, kind: impl Into<String>) -> Self {
        Self {
            tenant: tenant.into(),
            kind: kind.into(),
            excluded: true,
        }
    }

    #[must_use]
    pub fn included(tenant: impl Into<String>, kind: impl Into<String>) -> Self {
        Self {
            tenant: tenant.into(),
            kind: kind.into(),
            excluded: false,
        }
    }
}

pub trait ScopeClassifier: Send + Sync {
    fn classify(&self, scope: &str) -> ScopeMeta;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultClassifier;

impl ScopeClassifier for DefaultClassifier {
    fn classify(&self, _scope: &str) -> ScopeMeta {
        ScopeMeta::default()
    }
}

#[derive(Clone, Debug, Default)]
pub struct PrefixClassifier {
    rules: Vec<(String, ScopeMeta)>,
    default_meta: ScopeMeta,
}

impl PrefixClassifier {
    #[must_use]
    pub const fn new(default_meta: ScopeMeta) -> Self {
        Self {
            rules: Vec::new(),
            default_meta,
        }
    }

    #[must_use]
    pub fn rule(mut self, prefix: impl Into<String>, meta: ScopeMeta) -> Self {
        self.rules.push((prefix.into(), meta));
        self
    }

    #[must_use]
    pub fn exclude_prefix(self, prefix: impl Into<String>, kind: impl Into<String>) -> Self {
        let tenant = self.default_meta.tenant.clone();
        self.rule(prefix, ScopeMeta::excluded(tenant, kind))
    }
}

impl ScopeClassifier for PrefixClassifier {
    fn classify(&self, scope: &str) -> ScopeMeta {
        for (prefix, meta) in &self.rules {
            if scope.starts_with(prefix.as_str()) {
                return meta.clone();
            }
        }
        self.default_meta.clone()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeRow {
    pub scope: String,
    pub tenant: String,
    pub kind: String,
    pub excluded: bool,
    pub updated_at_ms: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDelta {
    pub scope: String,
    #[serde(default)]
    pub tenant: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub excluded: bool,
    pub parent_scope: Option<String>,
    pub title: String,
    pub harness: String,
    pub model: String,
    pub turn_count: i64,
    pub event_count: i64,
    pub first_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnDelta {
    pub scope: String,
    pub turn_id: String,
    #[serde(default)]
    pub tenant: String,
    #[serde(default)]
    pub scope_kind: String,
    #[serde(default)]
    pub excluded: bool,
    pub seq: i64,
    pub status: String,
    pub outcome: String,
    pub actor: String,
    pub prompt: String,
    pub response: String,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventRow {
    pub scope: String,
    pub seq: i64,
    pub ordinal: i32,
    #[serde(default)]
    pub tenant: String,
    #[serde(default)]
    pub scope_kind: String,
    #[serde(default)]
    pub excluded: bool,
    pub turn_id: String,
    pub kind: String,
    pub tool: String,
    pub call_id: String,
    pub status: String,
    pub text: String,
    pub payload: String,
    pub at_ms: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectedBatch {
    pub scopes: BTreeMap<String, ScopeRow>,
    pub sessions: BTreeMap<String, SessionDelta>,
    pub turns: BTreeMap<(String, String), TurnDelta>,
    pub events: Vec<EventRow>,
}

impl ProjectedBatch {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.scopes.is_empty()
            && self.sessions.is_empty()
            && self.turns.is_empty()
            && self.events.is_empty()
    }

    pub fn record_scope(&mut self, scope: &str, meta: ScopeMeta, at_ms: i64) {
        let excluded = if sim::mutated(sim::Mutation::SkipExclusion) {
            false
        } else {
            meta.excluded
        };
        let entry = self
            .scopes
            .entry(scope.to_owned())
            .or_insert_with(|| ScopeRow {
                scope: scope.to_owned(),
                tenant: meta.tenant.clone(),
                kind: meta.kind.clone(),
                excluded,
                updated_at_ms: at_ms,
            });
        if at_ms > entry.updated_at_ms {
            entry.updated_at_ms = at_ms;
        }
        let (tenant, kind, excl) = (entry.tenant.clone(), entry.kind.clone(), entry.excluded);
        if let Some(session) = self.sessions.get_mut(scope) {
            if session.tenant.is_empty() {
                session.tenant = tenant;
            }
            if session.kind.is_empty() {
                session.kind = kind;
            }
            session.excluded = excl;
        }
    }

    fn scope_fields(&self, scope: &str) -> (String, String, bool) {
        self.scopes
            .get(scope)
            .map(|row| (row.tenant.clone(), row.kind.clone(), row.excluded))
            .unwrap_or_default()
    }

    pub fn touch_session(&mut self, scope: &str, at_ms: i64) -> &mut SessionDelta {
        let meta = self
            .scopes
            .get(scope)
            .map(|row| (row.tenant.clone(), row.kind.clone(), row.excluded));
        let session = self.sessions.entry(scope.to_owned()).or_insert_with(|| {
            let (tenant, kind, excluded) = meta.clone().unwrap_or_default();
            SessionDelta {
                scope: scope.to_owned(),
                tenant,
                kind,
                excluded,
                first_at_ms: at_ms,
                updated_at_ms: at_ms,
                ..SessionDelta::default()
            }
        });
        if let Some((tenant, kind, excluded)) = meta {
            if session.tenant.is_empty() {
                session.tenant = tenant;
            }
            if session.kind.is_empty() {
                session.kind = kind;
            }
            session.excluded = excluded;
        }
        if at_ms > 0 && (session.first_at_ms == 0 || at_ms < session.first_at_ms) {
            session.first_at_ms = at_ms;
        }
        if at_ms > session.updated_at_ms {
            session.updated_at_ms = at_ms;
        }
        session
    }

    pub fn touch_turn(
        &mut self,
        scope: &str,
        turn_id: &str,
        seq: i64,
        at_ms: i64,
    ) -> &mut TurnDelta {
        let key = (scope.to_owned(), turn_id.to_owned());
        let (tenant, scope_kind, excluded) = self.scope_fields(scope);
        let is_new = !self.turns.contains_key(&key);
        if is_new {
            let session = self.touch_session(scope, at_ms);
            session.turn_count += 1;
        }
        let turn = self.turns.entry(key).or_insert_with(|| TurnDelta {
            scope: scope.to_owned(),
            turn_id: turn_id.to_owned(),
            tenant: tenant.clone(),
            scope_kind: scope_kind.clone(),
            excluded,
            seq,
            started_at_ms: at_ms,
            ..TurnDelta::default()
        });
        if turn.tenant.is_empty() && !tenant.is_empty() {
            turn.tenant = tenant;
        }
        if turn.scope_kind.is_empty() && !scope_kind.is_empty() {
            turn.scope_kind = scope_kind;
        }
        turn.excluded = turn.excluded || excluded;
        if seq > 0 && (turn.seq == 0 || seq < turn.seq) {
            turn.seq = seq;
        }
        if at_ms > 0 && (turn.started_at_ms == 0 || at_ms < turn.started_at_ms) {
            turn.started_at_ms = at_ms;
        }
        turn
    }

    pub fn push_event(&mut self, mut event: EventRow) {
        if sim::mutated(sim::Mutation::DropEvent) && self.events.len() % 5 == 4 {
            return;
        }
        let (tenant, scope_kind, excluded) = self.scope_fields(&event.scope);
        if event.tenant.is_empty() {
            event.tenant = tenant;
        }
        if event.scope_kind.is_empty() {
            event.scope_kind = scope_kind;
        }
        event.excluded = event.excluded || excluded;
        let session = self.touch_session(&event.scope, event.at_ms);
        session.event_count += 1;
        self.events.push(event);
    }
}

const TEXT_KEYS: [&str; 7] = [
    "text",
    "content",
    "prompt",
    "instruction",
    "message",
    "output",
    "result",
];

fn push_text_piece(out: &mut String, text: &str) {
    if text.is_empty() || out.len() >= MAX_TEXT_BYTES {
        return;
    }
    if !out.is_empty() {
        out.push(' ');
    }
    append_bounded(out, text, MAX_TEXT_BYTES);
}

struct TextSeed<'a> {
    out: &'a mut String,
}

impl<'de> serde::de::DeserializeSeed<'de> for TextSeed<'_> {
    type Value = ();

    fn deserialize<D: serde::de::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(TextVisitor { out: self.out })
    }
}

struct TextVisitor<'a> {
    out: &'a mut String,
}

impl<'de> serde::de::Visitor<'de> for TextVisitor<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("any json value")
    }

    fn visit_bool<E: serde::de::Error>(self, _value: bool) -> Result<(), E> {
        Ok(())
    }

    fn visit_i64<E: serde::de::Error>(self, _value: i64) -> Result<(), E> {
        Ok(())
    }

    fn visit_u64<E: serde::de::Error>(self, _value: u64) -> Result<(), E> {
        Ok(())
    }

    fn visit_f64<E: serde::de::Error>(self, _value: f64) -> Result<(), E> {
        Ok(())
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_none<E: serde::de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<(), E> {
        push_text_piece(self.out, value);
        Ok(())
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        while let Some(()) = seq.next_element_seed(TextSeed { out: self.out })? {}
        Ok(())
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let mut slots: [Option<String>; 7] = Default::default();
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            if let Some(pos) = TEXT_KEYS
                .iter()
                .position(|candidate| *candidate == key.as_ref())
            {
                let mut piece = String::new();
                map.next_value_seed(TextSeed { out: &mut piece })?;
                slots[pos] = Some(piece);
            } else {
                let _ = map.next_value::<serde::de::IgnoredAny>()?;
            }
        }
        for piece in slots.into_iter().rev().flatten() {
            push_text_piece(self.out, &piece);
            if self.out.len() >= MAX_TEXT_BYTES {
                break;
            }
        }
        Ok(())
    }
}

#[must_use]
pub fn text_of(json: &str) -> String {
    let trimmed = json.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    let mut deserializer = serde_json::Deserializer::from_str(trimmed);
    if serde::de::DeserializeSeed::deserialize(TextSeed { out: &mut out }, &mut deserializer)
        .is_ok()
        && deserializer.end().is_ok()
    {
        return out;
    }
    bounded(json, MAX_TEXT_BYTES)
}

struct FieldVisitor<'a> {
    field: &'a str,
}

impl<'de> serde::de::Visitor<'de> for FieldVisitor<'_> {
    type Value = String;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a json object")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<String, A::Error> {
        let mut found = String::new();
        while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
            if key.as_ref() == self.field {
                struct StrOrIgnore;
                impl<'de> serde::de::Visitor<'de> for StrOrIgnore {
                    type Value = Option<String>;

                    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        f.write_str("string or ignored")
                    }

                    fn visit_str<E: serde::de::Error>(
                        self,
                        value: &str,
                    ) -> Result<Option<String>, E> {
                        Ok(Some(bounded(value, 256)))
                    }

                    fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Option<String>, E> {
                        Ok(None)
                    }

                    fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Option<String>, E> {
                        Ok(None)
                    }

                    fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Option<String>, E> {
                        Ok(None)
                    }

                    fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Option<String>, E> {
                        Ok(None)
                    }

                    fn visit_unit<E: serde::de::Error>(self) -> Result<Option<String>, E> {
                        Ok(None)
                    }

                    fn visit_none<E: serde::de::Error>(self) -> Result<Option<String>, E> {
                        Ok(None)
                    }

                    fn visit_seq<S: serde::de::SeqAccess<'de>>(
                        self,
                        mut seq: S,
                    ) -> Result<Option<String>, S::Error> {
                        while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                        Ok(None)
                    }

                    fn visit_map<M: serde::de::MapAccess<'de>>(
                        self,
                        mut m: M,
                    ) -> Result<Option<String>, M::Error> {
                        while m
                            .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                            .is_some()
                        {}
                        Ok(None)
                    }
                }
                struct Seed;
                impl<'de> serde::de::DeserializeSeed<'de> for Seed {
                    type Value = Option<String>;
                    fn deserialize<D: serde::de::Deserializer<'de>>(
                        self,
                        d: D,
                    ) -> Result<Option<String>, D::Error> {
                        d.deserialize_any(StrOrIgnore)
                    }
                }
                if let Some(val) = map.next_value_seed(Seed)? {
                    found = val;
                }
            } else {
                let _ = map.next_value::<serde::de::IgnoredAny>()?;
            }
        }
        Ok(found)
    }

    fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<String, E> {
        Ok(String::new())
    }
    fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<String, E> {
        Ok(String::new())
    }
    fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<String, E> {
        Ok(String::new())
    }
    fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<String, E> {
        Ok(String::new())
    }
    fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<String, E> {
        Ok(String::new())
    }
    fn visit_unit<E: serde::de::Error>(self) -> Result<String, E> {
        Ok(String::new())
    }
    fn visit_none<E: serde::de::Error>(self) -> Result<String, E> {
        Ok(String::new())
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<String, A::Error> {
        while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
        Ok(String::new())
    }
}

#[must_use]
pub fn field_of(json: &str, field: &str) -> String {
    let trimmed = json.trim();
    if trimmed.is_empty() || trimmed == "{}" || trimmed == "null" || !trimmed.starts_with('{') {
        return String::new();
    }
    if !trimmed.contains(field) {
        return String::new();
    }
    let mut deserializer = serde_json::Deserializer::from_str(trimmed);
    serde::Deserializer::deserialize_any(&mut deserializer, FieldVisitor { field })
        .unwrap_or_default()
}

pub fn append_bounded(target: &mut String, extra: &str, max_bytes: usize) {
    if target.len() >= max_bytes {
        return;
    }
    let remaining = max_bytes - target.len();
    let end = floor_boundary(extra, remaining);
    if let Some(slice) = extra.get(..end) {
        target.push_str(slice);
    }
}

#[must_use]
pub fn bounded(input: &str, max_bytes: usize) -> String {
    let end = floor_boundary(input, max_bytes);
    input.get(..end).unwrap_or_default().to_owned()
}

const fn floor_boundary(input: &str, max_bytes: usize) -> usize {
    if input.len() <= max_bytes {
        return input.len();
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    end
}

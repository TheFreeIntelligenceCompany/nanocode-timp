use std::{
    cmp::{Ordering, Reverse},
    collections::{BinaryHeap, HashMap},
    sync::Arc,
};

use crate::{
    Committed, EventCursor, EventHit, EventHits, EventOrder, EventPage, EventQuery, EventRange,
    IndexedState, OwnedState, OwnerId, OwnerToken, StateCommit, StateCursor, StatePage, StateQuery,
    StateReader, StateStore, StateSummary, StoreError, StoreEvent, StoreFuture, StoredEvent,
    StoredState, SummaryUpdate,
};

struct Write {
    payload: String,
    records: Vec<crate::StoreRecord>,
    events: Vec<StoreEvent>,
    summary: SummaryUpdate,
}

#[derive(Default)]
struct Tables {
    records: HashMap<(String, String), Arc<str>>,
    record_order: std::collections::VecDeque<(String, String)>,
    states: HashMap<String, StoredState>,
    owners: HashMap<String, OwnerToken>,
    created: Vec<String>,
    events: HashMap<String, Vec<StoredEvent>>,
    next_event_seq: HashMap<String, u64>,
    summaries: HashMap<String, (u64, Option<StateSummary>)>,
    max_events: Option<usize>,
    max_records: Option<usize>,
}

impl Tables {
    fn acquire(&mut self, state_id: String, owner_id: OwnerId) -> Result<OwnedState, StoreError> {
        let fence = self
            .owners
            .get(&state_id)
            .map_or(Some(1), |owner| owner.fence().checked_add(1))
            .ok_or_else(|| {
                StoreError::NotCommitted("in-memory durability owner fence overflow".to_owned())
            })?;
        let owner = OwnerToken::new(owner_id, fence);
        let previous = self.owners.insert(state_id.clone(), owner.clone());
        assert!(
            previous.is_none_or(|previous| previous.fence() < fence),
            "an acquire grants a fence past the previous owner's"
        );
        Ok(OwnedState {
            owner,
            state: self.states.get(&state_id).cloned().unwrap_or_default(),
        })
    }

    fn commit(
        &mut self,
        state_id: &str,
        owner: &OwnerToken,
        expected_revision: u64,
        write: Write,
    ) -> Result<Committed, StoreError> {
        let Write {
            payload,
            records,
            events,
            summary,
        } = write;
        if self.owners.get(state_id) != Some(owner) {
            return Err(StoreError::Fenced);
        }
        let current = self.states.get(state_id).map_or(0, |state| state.revision);
        if current != expected_revision {
            return Err(StoreError::Conflict {
                expected: expected_revision,
                actual: current,
            });
        }
        let revision = current.checked_add(1).ok_or_else(|| {
            StoreError::NotCommitted("in-memory durability revision overflow".to_owned())
        })?;
        let mut staged = HashMap::new();
        for record in records.iter().filter(|record| !record.value.is_empty()) {
            let retained = self
                .records
                .get(&(state_id.to_owned(), record.key.clone()))
                .map(|value| &**value)
                .or_else(|| staged.get(&record.key).copied());
            if retained.is_some_and(|value| value != record.value.as_str()) {
                return Err(StoreError::NotCommitted(format!(
                    "durability record `{}` has conflicting content",
                    record.key
                )));
            }
            staged.insert(record.key.clone(), record.value.as_str());
        }
        let first_event = self
            .next_event_seq
            .get(state_id)
            .copied()
            .or_else(|| {
                self.events
                    .get(state_id)
                    .and_then(|events| events.last())
                    .and_then(|last| last.seq.checked_add(1))
            })
            .or(Some(1))
            .filter(|first| first.checked_add(events.len() as u64).is_some())
            .ok_or_else(|| {
                StoreError::NotCommitted("in-memory durability event sequence overflow".to_owned())
            })?;
        drop(staged);
        for record in records {
            let key = (state_id.to_owned(), record.key);
            if record.value.is_empty() {
                self.records.remove(&key);
            } else {
                let inserted = !self.records.contains_key(&key);
                self.records
                    .entry(key.clone())
                    .or_insert(record.value.into_arc());
                if inserted && let Some(limit) = self.max_records {
                    self.record_order.push_back(key);
                    while self.record_order.len() > limit {
                        if let Some(evicted) = self.record_order.pop_front() {
                            self.records.remove(&evicted);
                        }
                    }
                }
            }
        }
        let state = self.states.entry(state_id.to_owned()).or_default();
        if state.payload.is_none() {
            self.created.push(state_id.to_owned());
        }
        state.payload = Some(payload);
        state.revision = revision;
        let count = u64::try_from(events.len()).expect("an event count fits in u64");
        let stored = self.events.entry(state_id.to_owned()).or_default();
        stored.extend((first_event..).zip(events).map(|(seq, event)| StoredEvent {
            seq,
            revision,
            event,
        }));
        if count > 0 {
            self.next_event_seq
                .insert(state_id.to_owned(), first_event + count);
            if let Some(limit) = self.max_events
                && stored.len() > limit
            {
                let drop_count = stored.len() - limit;
                stored.drain(..drop_count);
            }
        }
        assert!(
            count == 0 || stored.last().map(|last| last.seq) == Some(first_event + count - 1),
            "a commit's events take consecutive sequence numbers from its first"
        );
        let appended = count > 0;
        match summary {
            SummaryUpdate::Unchanged => {}
            SummaryUpdate::Set(summary) => {
                self.summaries
                    .insert(state_id.to_owned(), (revision, Some(summary)));
            }
            SummaryUpdate::Remove => {
                self.summaries.insert(state_id.to_owned(), (revision, None));
            }
        }
        Ok(Committed {
            revision,
            first_event: appended.then_some(first_event),
        })
    }

    fn read_events(&self, state_id: &str, range: &EventRange) -> EventPage {
        if range.limit == 0 {
            return EventPage::default();
        }
        let events = self.events.get(state_id).map_or(&[][..], Vec::as_slice);
        let start = range.after.map_or(0, |after| {
            events.partition_point(|event| event.seq <= after)
        });
        let end = range.before.map_or(events.len(), |before| {
            events.partition_point(|event| event.seq < before)
        });
        let matching = events
            .get(start..end)
            .unwrap_or_default()
            .iter()
            .filter(|event| matches_kind(&range.kinds, &event.event));
        let mut events: Vec<&StoredEvent> = match range.order {
            EventOrder::Ascending => matching.take(range.limit.saturating_add(1)).collect(),
            EventOrder::Descending => matching.rev().take(range.limit.saturating_add(1)).collect(),
        };
        let more = events.len() > range.limit;
        events.truncate(range.limit);
        EventPage {
            next: more.then(|| events.last().map(|event| event.seq)).flatten(),
            events: events.into_iter().cloned().collect(),
        }
    }

    fn query_states(&self, query: &StateQuery) -> StatePage {
        if query.limit == 0 {
            return StatePage::default();
        }
        let after = query
            .after
            .as_ref()
            .map(|after| (after.updated_at_ms, after.state_id.as_str()));
        let states = self
            .summaries
            .iter()
            .filter_map(|(state_id, (revision, summary))| {
                let summary = summary.as_ref()?;
                let cursor = (summary.updated_at_ms, state_id.as_str());
                let listed = after.is_none_or(|after| cursor < after)
                    && matches_value(query.scope.as_ref(), summary.scope.as_ref())
                    && matches_value(query.parent.as_ref(), summary.parent.as_ref())
                    && query
                        .attributes
                        .iter()
                        .all(|(key, value)| summary.attributes.get(key) == Some(value))
                    && (query.text.is_empty()
                        || matches_text(&query.text, summary.title.as_deref())
                        || matches_text(&query.text, summary.preview.as_deref())
                        || self.events.get(state_id).is_some_and(|events| {
                            events
                                .iter()
                                .any(|event| matches_text(&query.text, event.event.text.as_deref()))
                        }));
                listed.then_some((cursor, (*revision, summary)))
            });
        let (states, more) = newest(states, query.limit);
        StatePage {
            next: more
                .then(|| {
                    states
                        .last()
                        .map(|((updated_at_ms, state_id), _)| StateCursor {
                            updated_at_ms: *updated_at_ms,
                            state_id: (*state_id).to_owned(),
                        })
                })
                .flatten(),
            states: states
                .into_iter()
                .map(|((_, state_id), (revision, summary))| IndexedState {
                    state_id: state_id.to_owned(),
                    revision,
                    summary: summary.clone(),
                })
                .collect(),
        }
    }

    fn query_events(&self, query: &EventQuery) -> EventHits {
        if query.limit == 0 {
            return EventHits::default();
        }
        let after = query
            .after
            .as_ref()
            .map(|after| (after.at_ms, after.state_id.as_str(), after.seq));
        let hits = self
            .summaries
            .iter()
            .filter_map(|(state_id, (_, summary))| Some((state_id, summary.as_ref()?)))
            .filter(|(state_id, summary)| {
                matches_value(query.state_id.as_ref(), Some(*state_id))
                    && matches_value(query.scope.as_ref(), summary.scope.as_ref())
            })
            .flat_map(|(state_id, _)| {
                self.events
                    .get(state_id)
                    .into_iter()
                    .flatten()
                    .map(move |event| ((event.event.at_ms, state_id.as_str(), event.seq), event))
            })
            .filter(|(cursor, event)| {
                after.is_none_or(|after| *cursor < after)
                    && matches_kind(&query.kinds, &event.event)
                    && (query.text.is_empty()
                        || matches_text(&query.text, event.event.text.as_deref()))
            });
        let (hits, more) = newest(hits, query.limit);
        EventHits {
            next: more
                .then(|| {
                    hits.last().map(|((at_ms, state_id, seq), _)| EventCursor {
                        at_ms: *at_ms,
                        state_id: (*state_id).to_owned(),
                        seq: *seq,
                    })
                })
                .flatten(),
            hits: hits
                .into_iter()
                .map(|((_, state_id, _), event)| EventHit {
                    state_id: state_id.to_owned(),
                    event: event.clone(),
                })
                .collect(),
        }
    }
}

struct Ranked<K, V>(K, V);

impl<K: Ord, V> PartialEq for Ranked<K, V> {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl<K: Ord, V> Eq for Ranked<K, V> {}

impl<K: Ord, V> PartialOrd for Ranked<K, V> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<K: Ord, V> Ord for Ranked<K, V> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.cmp(&other.0)
    }
}

fn newest<K: Ord, V>(items: impl Iterator<Item = (K, V)>, limit: usize) -> (Vec<(K, V)>, bool) {
    let mut kept = BinaryHeap::new();
    let mut more = false;
    for (key, value) in items {
        if kept.len() == limit {
            more = true;
            if kept
                .peek()
                .is_some_and(|Reverse(Ranked(oldest, _))| *oldest >= key)
            {
                continue;
            }
            kept.pop();
        }
        kept.push(Reverse(Ranked(key, value)));
    }
    let page = kept
        .into_sorted_vec()
        .into_iter()
        .map(|Reverse(Ranked(key, value))| (key, value))
        .collect();
    (page, more)
}

fn matches_value(expected: Option<&String>, actual: Option<&String>) -> bool {
    expected.is_none_or(|expected| actual == Some(expected))
}

fn matches_kind(kinds: &[String], event: &StoreEvent) -> bool {
    kinds.is_empty() || kinds.contains(&event.kind)
}

fn matches_text(patterns: &[String], text: Option<&str>) -> bool {
    let Some(text) = text else {
        return false;
    };
    patterns.iter().any(|pattern| {
        pattern.is_empty()
            || text
                .as_bytes()
                .windows(pattern.len())
                .any(|window| window.eq_ignore_ascii_case(pattern.as_bytes()))
    })
}

#[derive(Clone)]
pub struct MemoryStore {
    tables: nanocode_sync::Mailbox<Tables>,
    owned: bool,
}

impl MemoryStore {
    pub fn new() -> crate::Result<Self> {
        Ok(Self::with_owner(false))
    }

    pub(crate) fn new_bounded(max_events: usize, max_records: usize) -> crate::Result<Self> {
        let tables = Tables {
            max_events: Some(max_events),
            max_records: Some(max_records),
            ..Tables::default()
        };
        Ok(Self {
            tables: nanocode_sync::Mailbox::new(tables),
            owned: false,
        })
    }

    pub fn owned() -> crate::Result<Self> {
        Ok(Self::with_owner(true))
    }

    fn with_owner(owned: bool) -> Self {
        Self {
            tables: nanocode_sync::Mailbox::new(Tables::default()),
            owned,
        }
    }

    fn request<T, F>(
        &self,
        job: F,
    ) -> impl std::future::Future<Output = Result<T, StoreError>> + Send + use<T, F>
    where
        T: Send + 'static,
        F: FnOnce(&mut Tables) -> Result<T, StoreError> + Send + 'static,
    {
        self.tables.call(job)
    }
}

impl StateStore for MemoryStore {
    fn owned_by_caller(&self) -> bool {
        self.owned
    }

    fn read_record<'a>(
        &'a mut self,
        state_id: &'a str,
        key: &'a str,
    ) -> StoreFuture<'a, Result<Option<String>, StoreError>> {
        let key = (state_id.to_owned(), key.to_owned());
        Box::pin(self.request(move |tables| {
            Ok(tables.records.get(&key).map(|value| value.to_string()))
        }))
    }

    fn acquire<'a>(
        &'a mut self,
        state_id: &'a str,
        owner_id: OwnerId,
    ) -> StoreFuture<'a, Result<OwnedState, StoreError>> {
        let state_id = state_id.to_owned();
        Box::pin(self.request(move |tables| tables.acquire(state_id, owner_id)))
    }

    fn replace<'a>(
        &'a mut self,
        state_id: &'a str,
        owner: &'a OwnerToken,
        expected_revision: u64,
        payload: &'a str,
        records: &'a [crate::StoreRecord],
    ) -> StoreFuture<'a, Result<u64, StoreError>> {
        let (state_id, owner) = (state_id.to_owned(), owner.clone());
        let write = Write {
            payload: payload.to_owned(),
            records: records.to_vec(),
            events: Vec::new(),
            summary: SummaryUpdate::Unchanged,
        };
        Box::pin(self.request(move |tables| {
            tables
                .commit(&state_id, &owner, expected_revision, write)
                .map(|committed| committed.revision)
        }))
    }

    fn supports_events(&self) -> bool {
        true
    }

    fn supports_summaries(&self) -> bool {
        true
    }

    fn commit<'a>(
        &'a mut self,
        state_id: &'a str,
        owner: &'a OwnerToken,
        expected_revision: u64,
        commit: StateCommit<'a>,
    ) -> StoreFuture<'a, Result<Committed, StoreError>> {
        let (state_id, owner) = (state_id.to_owned(), owner.clone());
        let write = Write {
            payload: commit.payload.to_owned(),
            records: commit.records.to_vec(),
            events: commit.events.to_vec(),
            summary: commit.summary.clone(),
        };
        Box::pin(self.request(move |tables| {
            tables.commit(&state_id, &owner, expected_revision, write)
        }))
    }

    fn peek<'a>(
        &'a mut self,
        state_id: &'a str,
    ) -> StoreFuture<'a, Result<StoredState, StoreError>> {
        Box::pin(self.read_stored(state_id))
    }

    fn list_states<'a>(
        &'a mut self,
        limit: usize,
    ) -> StoreFuture<'a, Result<Vec<String>, StoreError>> {
        Box::pin(self.request(move |tables| {
            Ok(tables.created.iter().rev().take(limit).cloned().collect())
        }))
    }

    fn owner<'a>(
        &'a mut self,
        state_id: &'a str,
    ) -> StoreFuture<'a, Result<Option<OwnerToken>, StoreError>> {
        let state_id = state_id.to_owned();
        Box::pin(self.request(move |tables| Ok(tables.owners.get(&state_id).cloned())))
    }
}

impl MemoryStore {
    fn read_stored(
        &self,
        state_id: &str,
    ) -> impl std::future::Future<Output = Result<StoredState, StoreError>> + Send + use<> {
        let state_id = state_id.to_owned();
        self.request(move |tables| Ok(tables.states.get(&state_id).cloned().unwrap_or_default()))
    }
}

impl StateReader for MemoryStore {
    fn read_state<'a>(
        &'a mut self,
        state_id: &'a str,
    ) -> StoreFuture<'a, Result<StoredState, StoreError>> {
        Box::pin(self.read_stored(state_id))
    }

    fn read_records<'a>(
        &'a mut self,
        state_id: &'a str,
        keys: &'a [String],
    ) -> StoreFuture<'a, Result<Vec<Option<String>>, StoreError>> {
        let (state_id, keys) = (state_id.to_owned(), keys.to_vec());
        Box::pin(self.request(move |tables| {
            Ok(keys
                .into_iter()
                .map(|key| {
                    tables
                        .records
                        .get(&(state_id.clone(), key))
                        .map(|value| value.to_string())
                })
                .collect())
        }))
    }

    fn read_events<'a>(
        &'a mut self,
        state_id: &'a str,
        range: &'a EventRange,
    ) -> StoreFuture<'a, Result<EventPage, StoreError>> {
        let (state_id, range) = (state_id.to_owned(), range.clone());
        Box::pin(self.request(move |tables| Ok(tables.read_events(&state_id, &range))))
    }

    fn query_states<'a>(
        &'a mut self,
        query: &'a StateQuery,
    ) -> StoreFuture<'a, Result<StatePage, StoreError>> {
        let query = query.clone();
        Box::pin(self.request(move |tables| Ok(tables.query_states(&query))))
    }

    fn query_events<'a>(
        &'a mut self,
        query: &'a EventQuery,
    ) -> StoreFuture<'a, Result<EventHits, StoreError>> {
        let query = query.clone();
        Box::pin(self.request(move |tables| Ok(tables.query_events(&query))))
    }
}

use crate::{
    EventRow, LogQueryError, LogSource, LogTable, ProjectedBatch, QueryBounds, QueryResult,
    ReadOnlySql, RowSink, Scan, ScopeMeta, ScopeRow, SessionDelta, SessionSetup, TurnDelta,
    Visibility,
    select::{parse_websearch_query, score_weighted_parts},
    sim,
};
use nanocode_durability_core::{SqlDialect, StoreFuture};
use nanocode_sync::Atom;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

#[derive(Clone, Default)]
struct Scoped {
    session: Option<SessionDelta>,
    turns: BTreeMap<String, TurnDelta>,
    events: BTreeMap<(i64, i32), EventRow>,
}

#[derive(Clone, Default)]
struct Snapshot {
    scopes: BTreeMap<String, ScopeRow>,
    data: BTreeMap<String, Arc<Scoped>>,
}

impl Snapshot {
    fn sessions(&self) -> impl Iterator<Item = &SessionDelta> {
        self.data.values().filter_map(|scoped| scoped.session.as_ref())
    }

    fn turns(&self) -> impl Iterator<Item = &TurnDelta> {
        self.data.values().flat_map(|scoped| scoped.turns.values())
    }

    fn events(&self) -> impl Iterator<Item = &EventRow> {
        self.data.values().flat_map(|scoped| scoped.events.values())
    }

    fn scoped(&mut self, scope: &str) -> &mut Scoped {
        Arc::make_mut(self.data.entry(scope.to_owned()).or_default())
    }
}

#[derive(Clone, Default)]
pub struct MemoryLogIndex {
    state: Arc<Atom<Snapshot>>,
}

impl MemoryLogIndex {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn apply(&self, batch: &ProjectedBatch) {
        if batch.is_empty() {
            return;
        }
        self.state.update(|snapshot| merge(snapshot, batch));
    }

    pub fn set_scope_meta(&self, scope: &str, meta: ScopeMeta, updated_at_ms: i64) {
        self.state.update(|snapshot| {
            let row = snapshot
                .scopes
                .entry(scope.to_owned())
                .or_insert_with(|| ScopeRow {
                    scope: scope.to_owned(),
                    ..ScopeRow::default()
                });
            row.tenant.clone_from(&meta.tenant);
            row.kind.clone_from(&meta.kind);
            row.excluded = meta.excluded;
            if updated_at_ms > row.updated_at_ms {
                row.updated_at_ms = updated_at_ms;
            }
            if let Some(session) = snapshot
                .data
                .contains_key(scope)
                .then(|| snapshot.scoped(scope))
                .and_then(|scoped| scoped.session.as_mut())
            {
                session.tenant.clone_from(&meta.tenant);
                session.kind.clone_from(&meta.kind);
                session.excluded = meta.excluded;
            }
        });
    }

    #[must_use]
    pub fn search(
        &self,
        setup: &SessionSetup,
        query: &str,
        scope_filter: Option<&str>,
        tool_filter: Option<&str>,
        limit: u32,
    ) -> QueryResult {
        let parsed = parse_websearch_query(query);
        let snapshot = self.state.get();
        let allowed = visible_scopes(&snapshot, setup);
        let mut scored: Vec<(f32, i64, Vec<Option<String>>)> = Vec::new();
        for event in snapshot.events() {
            if !allowed.contains(&event.scope) {
                continue;
            }
            if let Some(target) = scope_filter
                && event.scope != target
            {
                continue;
            }
            if let Some(target) = tool_filter
                && event.tool != target
            {
                continue;
            }
            let score = score_weighted_parts(
                &parsed,
                &[event.tool.as_str(), event.kind.as_str()],
                &[event.text.as_str()],
                &[],
            );
            if score <= 0.0 {
                continue;
            }
            scored.push((
                score,
                event.at_ms,
                vec![
                    Some(event.scope.clone()),
                    Some(event.turn_id.clone()),
                    Some(event.seq.to_string()),
                    Some(event.kind.clone()),
                    Some(event.tool.clone()),
                    Some(event.text.clone()),
                    Some(event.at_ms.to_string()),
                ],
            ));
        }
        scored.sort_by(|left, right| {
            right
                .0
                .total_cmp(&left.0)
                .then_with(|| right.1.cmp(&left.1))
        });
        let cap = usize::try_from(limit).unwrap_or(usize::MAX);
        let truncated = scored.len() > cap;
        let rows = scored.into_iter().take(cap).map(|entry| entry.2).collect();
        QueryResult {
            columns: vec![
                "scope".to_owned(),
                "turn_id".to_owned(),
                "seq".to_owned(),
                "kind".to_owned(),
                "tool".to_owned(),
                "text".to_owned(),
                "at_ms".to_owned(),
            ],
            rows,
            truncated,
        }
    }
}

impl ReadOnlySql for MemoryLogIndex {
    fn dialect(&self) -> SqlDialect {
        SqlDialect::Sqlite
    }

    fn query<'a>(
        &'a self,
        setup: &'a SessionSetup,
        bounds: QueryBounds,
        sql: &'a str,
        params: &'a [&'a str],
    ) -> StoreFuture<'a, Result<QueryResult, LogQueryError>> {
        Box::pin(crate::select(self, setup, bounds, sql, params))
    }
}

impl LogSource for MemoryLogIndex {
    fn scan<'a>(
        &'a self,
        setup: &'a SessionSetup,
        scan: Scan,
        sink: &'a mut dyn RowSink,
    ) -> StoreFuture<'a, Result<(), LogQueryError>> {
        Box::pin(async move {
            let snapshot = self.state.get();
            let allowed = visible_scopes(&snapshot, setup);
            scanned(&snapshot, &allowed, &scan, sink);
            Ok(())
        })
    }
}

fn scanned(snapshot: &Snapshot, allowed: &BTreeSet<String>, scan: &Scan, sink: &mut dyn RowSink) {
    let table = scan.table;
    let scope_ok = |scope: &str| {
        allowed.contains(scope) && scan.scope.as_deref().is_none_or(|wanted| wanted == scope)
    };
    let meta = |scope: &str| snapshot.scopes.get(scope);
    match table {
        LogTable::Scopes => {
            for row in snapshot.scopes.values().filter(|row| scope_ok(&row.scope)) {
                let excluded = row.excluded.to_string();
                let updated = row.updated_at_ms.to_string();
                let cells = [
                    Some(row.scope.as_str()),
                    Some(row.tenant.as_str()),
                    Some(row.kind.as_str()),
                    Some(excluded.as_str()),
                    Some(updated.as_str()),
                ];
                if !sink.row(&cells) {
                    return;
                }
            }
        }
        LogTable::Sessions => {
            for row in snapshot.sessions().filter(|row| scope_ok(&row.scope)) {
                let scoped = meta(&row.scope);
                let tenant = scoped.map_or(row.tenant.as_str(), |s| s.tenant.as_str());
                let kind = scoped.map_or(row.kind.as_str(), |s| s.kind.as_str());
                let excluded = if scoped.map_or(row.excluded, |s| s.excluded) {
                    "true"
                } else {
                    "false"
                };
                let (turns, events) = (row.turn_count.to_string(), row.event_count.to_string());
                let (first, updated) = (row.first_at_ms.to_string(), row.updated_at_ms.to_string());
                let cells = [
                    Some(row.scope.as_str()),
                    Some(tenant),
                    Some(kind),
                    Some(excluded),
                    row.parent_scope.as_deref(),
                    Some(row.title.as_str()),
                    Some(row.harness.as_str()),
                    Some(row.model.as_str()),
                    Some(turns.as_str()),
                    Some(events.as_str()),
                    Some(first.as_str()),
                    Some(updated.as_str()),
                ];
                if !sink.row(&cells) {
                    return;
                }
            }
        }
        LogTable::Turns => {
            for row in snapshot.turns().filter(|row| scope_ok(&row.scope)) {
                let tenant = meta(&row.scope).map_or(row.tenant.as_str(), |s| s.tenant.as_str());
                let seq = row.seq.to_string();
                let (started, ended) = (row.started_at_ms.to_string(), row.ended_at_ms.to_string());
                let cells = [
                    Some(row.scope.as_str()),
                    Some(row.turn_id.as_str()),
                    Some(tenant),
                    Some(seq.as_str()),
                    Some(row.status.as_str()),
                    Some(row.outcome.as_str()),
                    Some(row.actor.as_str()),
                    Some(row.prompt.as_str()),
                    Some(row.response.as_str()),
                    Some(started.as_str()),
                    Some(ended.as_str()),
                ];
                if !sink.row(&cells) {
                    return;
                }
            }
        }
        LogTable::Events => {
            for row in snapshot.events().filter(|row| scope_ok(&row.scope)) {
                let tenant = meta(&row.scope).map_or(row.tenant.as_str(), |s| s.tenant.as_str());
                let (seq, ordinal, at) = (row.seq.to_string(), row.ordinal.to_string(), row.at_ms.to_string());
                let cells = [
                    Some(row.scope.as_str()),
                    Some(seq.as_str()),
                    Some(ordinal.as_str()),
                    Some(tenant),
                    Some(row.turn_id.as_str()),
                    Some(row.kind.as_str()),
                    Some(row.tool.as_str()),
                    Some(row.call_id.as_str()),
                    Some(row.status.as_str()),
                    Some(row.text.as_str()),
                    Some(row.payload.as_str()),
                    Some(at.as_str()),
                ];
                if !sink.row(&cells) {
                    return;
                }
            }
        }
    }
}

fn merge(snapshot: &mut Snapshot, batch: &ProjectedBatch) {
    for (scope, row) in &batch.scopes {
        snapshot
            .scopes
            .entry(scope.clone())
            .and_modify(|existing| {
                if row.updated_at_ms > existing.updated_at_ms {
                    existing.updated_at_ms = row.updated_at_ms;
                }
            })
            .or_insert_with(|| row.clone());
    }
    let mut new_turns: BTreeMap<&str, i64> = BTreeMap::new();
    let mut saw_turns: BTreeSet<&str> = BTreeSet::new();
    for ((scope, turn_id), delta) in &batch.turns {
        saw_turns.insert(scope.as_str());
        let turns = &mut snapshot.scoped(scope).turns;
        if let Some(existing) = turns.get_mut(turn_id) {
            merge_turn(existing, delta);
        } else {
            turns.insert(turn_id.clone(), delta.clone());
            *new_turns.entry(scope.as_str()).or_insert(0) += 1;
        }
    }
    let mut new_events: BTreeMap<&str, i64> = BTreeMap::new();
    let mut saw_events: BTreeSet<&str> = BTreeSet::new();
    for event in &batch.events {
        saw_events.insert(event.scope.as_str());
        let events = &mut snapshot.scoped(&event.scope).events;
        if let std::collections::btree_map::Entry::Vacant(slot) =
            events.entry((event.seq, event.ordinal))
        {
            slot.insert(event.clone());
            *new_events.entry(event.scope.as_str()).or_insert(0) += 1;
        }
    }
    for (scope, delta) in &batch.sessions {
        let mut adjusted = delta.clone();
        if !sim::mutated(sim::Mutation::ReplayNonIdempotent) {
            if saw_turns.contains(scope.as_str()) {
                adjusted.turn_count = new_turns.get(scope.as_str()).copied().unwrap_or(0);
            }
            if saw_events.contains(scope.as_str()) {
                adjusted.event_count = new_events.get(scope.as_str()).copied().unwrap_or(0);
            }
        }
        let scoped = snapshot.scoped(scope);
        match &mut scoped.session {
            Some(existing) => merge_session(existing, &adjusted),
            None => scoped.session = Some(adjusted),
        }
    }
}

fn merge_session(existing: &mut SessionDelta, delta: &SessionDelta) {
    if !delta.tenant.is_empty() {
        existing.tenant.clone_from(&delta.tenant);
    }
    if !delta.kind.is_empty() {
        existing.kind.clone_from(&delta.kind);
    }
    if delta.excluded {
        existing.excluded = true;
    }
    if delta.parent_scope.is_some() {
        existing.parent_scope.clone_from(&delta.parent_scope);
    }
    if !delta.title.is_empty() {
        existing.title.clone_from(&delta.title);
    }
    if !delta.harness.is_empty() {
        existing.harness.clone_from(&delta.harness);
    }
    if !delta.model.is_empty() {
        existing.model.clone_from(&delta.model);
    }
    existing.turn_count += delta.turn_count;
    existing.event_count += delta.event_count;
    if existing.first_at_ms == 0
        || (delta.first_at_ms > 0 && delta.first_at_ms < existing.first_at_ms)
    {
        existing.first_at_ms = delta.first_at_ms;
    }
    if delta.updated_at_ms > existing.updated_at_ms {
        existing.updated_at_ms = delta.updated_at_ms;
    }
}

fn merge_turn(existing: &mut TurnDelta, delta: &TurnDelta) {
    if existing.seq == 0 {
        existing.seq = delta.seq;
    }
    if !delta.status.is_empty() {
        existing.status.clone_from(&delta.status);
    }
    if !delta.outcome.is_empty() {
        existing.outcome.clone_from(&delta.outcome);
    }
    if !delta.actor.is_empty() {
        existing.actor.clone_from(&delta.actor);
    }
    if !delta.prompt.is_empty() {
        existing.prompt.clone_from(&delta.prompt);
    }
    if !delta.response.is_empty() {
        existing.response.push_str(&delta.response);
    }
    if existing.started_at_ms == 0 {
        existing.started_at_ms = delta.started_at_ms;
    }
    if delta.ended_at_ms > existing.ended_at_ms {
        existing.ended_at_ms = delta.ended_at_ms;
    }
}

fn visible_scopes(snapshot: &Snapshot, setup: &SessionSetup) -> BTreeSet<String> {
    let visibility = Visibility::of(setup);
    snapshot
        .scopes
        .values()
        .filter(|row| visibility.allows(&row.tenant, &row.kind, row.excluded))
        .map(|row| row.scope.clone())
        .collect()
}


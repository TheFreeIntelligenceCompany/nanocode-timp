use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use nanocode_sync::Atom;

use nanocode_durability_core::{StoreError, StoreFuture};
use nanocode_gatelog::{
    Block, ChunkKey, ChunkSink, Encoded, GateError, GateStore, Hash, Head, INLINE_MAX, InputClass,
    LiveSink, Outcome, Session, Status, Tip, ValueKind, WHOLE_MAX, put_var,
};
use nanocode_log_query::{QueryBounds, ReadOnlySql, SessionSetup};
use nanocode_log_query_runtime::{GateLogIndex, GateSessions};
use serde_json::json;

use crate::rng::{FNV_OFFSET, Rng, fnv};

const SESSION: &str = "0190f5a2-7c1e-7000-8000-00000010c001";
const MODEL: &str = "claude-haiku-5-5";
const TOOLS: [&str; 2] = ["ledger_scan", "ledger_write"];
const WINDOW_GATES: u64 = 64;

type Store = Arc<dyn GateStore + Send + Sync>;

struct Counted {
    inner: Store,
    gates: AtomicU64,
}

struct Counting<'s> {
    sink: &'s mut dyn LiveSink,
    gates: &'s AtomicU64,
}

impl LiveSink for Counting<'_> {
    fn head(&mut self, head: Head) -> Result<(), StoreError> {
        self.sink.head(head)
    }

    fn gate(&mut self, seq: u64, record: &[u8]) -> Result<(), StoreError> {
        self.gates.fetch_add(1, Ordering::Relaxed);
        self.sink.gate(seq, record)
    }

    fn template(&mut self, digest: Hash, body: &[u8]) -> Result<(), StoreError> {
        self.sink.template(digest, body)
    }

    fn chunk(&mut self, key: ChunkKey, body: &[u8]) -> Result<(), StoreError> {
        self.sink.chunk(key, body)
    }
}

impl GateStore for Counted {
    fn claim<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Head, StoreError>> {
        self.inner.claim(session)
    }

    fn tip<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Option<Tip>, StoreError>> {
        self.inner.tip(session)
    }

    fn append<'a>(
        &'a self,
        session: &'a Session,
        head: Head,
        gate: &'a Encoded,
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        self.inner.append(session, head, gate)
    }

    fn live<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(async move {
            let mut counting = Counting {
                sink,
                gates: &self.gates,
            };
            self.inner.live(session, &mut counting).await
        })
    }

    fn live_after<'a>(
        &'a self,
        session: &'a Session,
        after: u64,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(async move {
            let mut counting = Counting {
                sink,
                gates: &self.gates,
            };
            self.inner.live_after(session, after, &mut counting).await
        })
    }

    fn live_range<'a>(
        &'a self,
        session: &'a Session,
        after: u64,
        until: u64,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        Box::pin(async move {
            let mut counting = Counting {
                sink,
                gates: &self.gates,
            };
            self.inner
                .live_range(session, after, until, &mut counting)
                .await
        })
    }

    fn chunks<'a>(
        &'a self,
        session: &'a Session,
        keys: &'a [ChunkKey],
        sink: &'a mut dyn ChunkSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.inner.chunks(session, keys, sink)
    }

    fn template<'a>(
        &'a self,
        digest: &'a Hash,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        self.inner.template(digest)
    }

    fn put_template<'a>(
        &'a self,
        digest: &'a Hash,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.inner.put_template(digest, body)
    }
}

fn result_body(rng: &mut Rng, idx: u64) -> Vec<u8> {
    match rng.below(5) {
        0 => "m".repeat(2 * INLINE_MAX).into_bytes(),
        1 => "p".repeat(WHOLE_MAX + INLINE_MAX).into_bytes(),
        2 => format!("w{idx} {}", "q".repeat(WHOLE_MAX + INLINE_MAX)).into_bytes(),
        _ => format!("LQWIN row {idx}").into_bytes(),
    }
}

fn frame(turn: &str, metadata: &str, value: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    put_var(&mut bytes, turn.len() as u64);
    bytes.extend_from_slice(turn.as_bytes());
    put_var(&mut bytes, 0);
    put_var(&mut bytes, 0);
    put_var(&mut bytes, metadata.len() as u64);
    bytes.extend_from_slice(metadata.as_bytes());
    bytes.extend_from_slice(value.as_bytes());
    bytes
}

async fn write_turn(
    gs: &mut nanocode_gates::GateSession,
    rng: &mut Rng,
    seed: u64,
    idx: u64,
) -> Result<(), String> {
    let mut id = [0u8; 16];
    id[..8].copy_from_slice(&seed.to_le_bytes());
    id[8..].copy_from_slice(&idx.to_le_bytes());
    let instruction = if rng.below(6) == 0 {
        format!("window prompt {idx} {}", "r".repeat(WHOLE_MAX))
    } else {
        format!("window prompt {idx}")
    };
    let framed = frame(
        &format!("window-turn-{idx}"),
        &json!({"actor": "windows"}).to_string(),
        &json!({"instruction": instruction}).to_string(),
    );
    let _ = gs
        .input(InputClass::Prompt, id, &framed)
        .map_err(|error| format!("input: {error:?}"))?;
    gs.value(
        ValueKind::Time,
        (1_764_700_000_000_u64 + idx * 1000).to_le_bytes().to_vec(),
    )
    .map_err(|error| format!("time: {error:?}"))?;
    let calls = rng.range(1, 3);
    for call in 0..calls {
        let _ = gs
            .output(
                idx * 4 + call + 1,
                vec![Block::ToolUse {
                    id: format!("toolu_win_{idx}_{call}"),
                    tool: rng.below(TOOLS.len() as u64),
                    input: br#"{"ledger_scan_arg":"k"}"#.to_vec(),
                }],
                10,
                true,
            )
            .await
            .map_err(|error| format!("output: {error:?}"))?;
        gs.result(idx * 4 + call + 1, 0, Status::Ok, &result_body(rng, idx))
            .map_err(|error| format!("result: {error:?}"))?;
    }
    let _ = gs
        .output(
            idx * 4 + 3,
            vec![Block::Text(format!("window reply {idx}"))],
            10,
            true,
        )
        .await
        .map_err(|error| format!("reply output: {error:?}"))?;
    let _ = gs
        .reply(Outcome::Completed)
        .await
        .map_err(|error| format!("reply: {error:?}"))?;
    gs.published()
        .map_err(|error| format!("published: {error:?}"))?;
    Ok(())
}

async fn query(index: &dyn ReadOnlySql, sql: &str) -> Result<(Vec<Vec<String>>, bool), String> {
    let bounds = QueryBounds {
        max_rows: u32::MAX,
        max_bytes: u32::MAX,
        ..QueryBounds::default()
    };
    let result = index
        .query(&SessionSetup::default(), bounds, sql, &[])
        .await
        .map_err(|error| format!("{sql}: {error}"))?;
    let rows = result
        .rows
        .into_iter()
        .map(|row| row.into_iter().map(Option::unwrap_or_default).collect())
        .collect();
    Ok((rows, result.truncated))
}

async fn newest_matches(
    index: &dyn ReadOnlySql,
    from: &str,
    limits: &[usize],
    digest: &mut u64,
) -> Result<(), String> {
    let (ascending, _) = query(index, &format!("{from} ORDER BY seq")).await?;
    let mut descending = ascending;
    descending.reverse();
    let (whole, _) = query(index, &format!("{from} ORDER BY seq DESC")).await?;
    if whole != descending {
        return Err(format!(
            "{from} ORDER BY seq DESC answered {} rows unlike the reversed ascending {}",
            whole.len(),
            descending.len()
        ));
    }
    for &limit in limits {
        let sql = format!("{from} ORDER BY seq DESC LIMIT {limit}");
        let (rows, truncated) = query(index, &sql).await?;
        let wanted: Vec<Vec<String>> = descending.iter().take(limit).cloned().collect();
        if rows != wanted {
            return Err(format!("{sql} answered {rows:?}, not {wanted:?}"));
        }
        if truncated != (descending.len() > limit) {
            return Err(format!("{sql} reported truncated {truncated}"));
        }
        for row in &rows {
            *digest = fnv(*digest, row.join("|").as_bytes());
        }
    }
    Ok(())
}

async fn leading_matches(
    index: &dyn ReadOnlySql,
    from: &str,
    limits: &[usize],
    digest: &mut u64,
) -> Result<(), String> {
    let (whole, _) = query(index, from).await?;
    let (mut ascending, _) = query(index, &format!("{from} ORDER BY seq")).await?;
    let mut sorted = whole.clone();
    sorted.sort();
    ascending.sort();
    if sorted != ascending {
        return Err(format!(
            "{from} answered {} rows unlike its ordered {}",
            whole.len(),
            ascending.len()
        ));
    }
    for &limit in limits {
        let sql = format!("{from} LIMIT {limit}");
        let (rows, truncated) = query(index, &sql).await?;
        let wanted: Vec<Vec<String>> = whole.iter().take(limit).cloned().collect();
        if rows != wanted {
            return Err(format!("{sql} answered {rows:?}, not {wanted:?}"));
        }
        if truncated != (whole.len() > limit) {
            return Err(format!("{sql} reported truncated {truncated}"));
        }
        for row in &rows {
            *digest = fnv(*digest, row.join("|").as_bytes());
        }
    }
    Ok(())
}

async fn read_by(index: &dyn ReadOnlySql, counted: &Counted, sql: &str) -> Result<u64, String> {
    let before = counted.gates.load(Ordering::Relaxed);
    let (rows, _) = query(index, sql).await?;
    if rows.len() != 1 {
        return Err(format!("{sql} answered {rows:?}"));
    }
    Ok(counted.gates.load(Ordering::Relaxed) - before)
}

struct StaleTipOnce {
    inner: Store,
    stale: Atom<Option<Tip>>,
}

impl GateStore for StaleTipOnce {
    fn claim<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Head, StoreError>> {
        self.inner.claim(session)
    }

    fn tip<'a>(&'a self, session: &'a Session) -> StoreFuture<'a, Result<Option<Tip>, StoreError>> {
        Box::pin(async move {
            let mut taken = None;
            self.stale.update(|slot| {
                taken = slot.take();
            });
            if taken.is_some() {
                return Ok(taken);
            }
            self.inner.tip(session).await
        })
    }

    fn append<'a>(
        &'a self,
        session: &'a Session,
        head: Head,
        gate: &'a Encoded,
    ) -> StoreFuture<'a, Result<Head, GateError>> {
        self.inner.append(session, head, gate)
    }

    fn live<'a>(
        &'a self,
        session: &'a Session,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        self.inner.live(session, sink)
    }

    fn live_after<'a>(
        &'a self,
        session: &'a Session,
        after: u64,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        self.inner.live_after(session, after, sink)
    }

    fn live_range<'a>(
        &'a self,
        session: &'a Session,
        after: u64,
        until: u64,
        sink: &'a mut dyn LiveSink,
    ) -> StoreFuture<'a, Result<Head, StoreError>> {
        self.inner.live_range(session, after, until, sink)
    }

    fn chunks<'a>(
        &'a self,
        session: &'a Session,
        keys: &'a [ChunkKey],
        sink: &'a mut dyn ChunkSink,
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.inner.chunks(session, keys, sink)
    }

    fn template<'a>(
        &'a self,
        digest: &'a Hash,
    ) -> StoreFuture<'a, Result<Option<Vec<u8>>, StoreError>> {
        self.inner.template(digest)
    }

    fn put_template<'a>(
        &'a self,
        digest: &'a Hash,
        body: &'a [u8],
    ) -> StoreFuture<'a, Result<(), StoreError>> {
        self.inner.put_template(digest, body)
    }
}

pub async fn check(seed: u64, store: Store) -> Result<u64, String> {
    let mut rng = Rng::derive(seed, "log_query_windows");
    let policy = nanocode_gates::Policy {
        codec: nanocode_gatelog::Codec::Plain,
        at_risk: nanocode_gatelog::AtRisk { max: None },
        seen: nanocode_gates::Window::Turns(1),
        thinking: nanocode_gatelog::ThinkingRetention::Session,
    };
    let mut gs = nanocode_gates::GateSession::open(
        Arc::clone(&store) as Arc<dyn GateStore>,
        Session::new(SESSION),
        policy,
    )
    .await
    .map_err(|error| format!("open window session: {error:?}"))?;
    let schema = json!({"type": "object", "properties": {"ledger_scan_arg": {"type": "string"}}});
    let tools: Vec<serde_json::Value> = TOOLS
        .iter()
        .map(|name| json!({"name": name, "input_schema": schema}))
        .collect();
    let template = json!({"rendering": {"request": {"model": MODEL, "max_tokens": 1024, "messages": [], "tools": tools}}})
        .to_string()
        .into_bytes();
    gs.template(nanocode_gatelog::hash(&template), &template)
        .await
        .map_err(|error| format!("window template: {error:?}"))?;
    let turns = rng.range(100, 200);
    for idx in 0..turns {
        write_turn(&mut gs, &mut rng, seed, idx).await?;
    }
    let counted = Arc::new(Counted {
        inner: store,
        gates: AtomicU64::new(0),
    });
    let sessions: Arc<dyn GateSessions> = Arc::new(vec![SESSION.to_owned()]);
    let index = GateLogIndex::new(Arc::clone(&counted) as Store, sessions);
    let refreshed = index
        .refresh()
        .await
        .map_err(|error| format!("window refresh: {error}"))?;
    let total = refreshed.gates;
    let mut digest = fnv(FNV_OFFSET, &total.to_le_bytes());
    let turn_limits = [1, 2, usize::try_from(rng.range(3, 60)).unwrap_or(3)];
    let event_limits = [1, 20, usize::try_from(rng.range(21, 400)).unwrap_or(21)];
    for from in [
        "SELECT turn_id, seq, status, started_at_ms FROM nanocode_log_turns",
        "SELECT turn_id, prompt, response FROM nanocode_log_turns",
    ] {
        newest_matches(&index, from, &turn_limits, &mut digest).await?;
    }
    for from in [
        "SELECT seq, ordinal, kind, turn_id, tool, call_id, status, at_ms FROM nanocode_log_events",
        "SELECT seq, kind, text FROM nanocode_log_events",
    ] {
        newest_matches(&index, from, &event_limits, &mut digest).await?;
    }
    newest_matches(
        &index,
        "SELECT seq, call_id, text FROM nanocode_log_events WHERE kind = 'tool_result'",
        &turn_limits,
        &mut digest,
    )
    .await?;
    leading_matches(
        &index,
        "SELECT turn_id, seq, prompt FROM nanocode_log_turns",
        &turn_limits,
        &mut digest,
    )
    .await?;
    leading_matches(
        &index,
        "SELECT seq, ordinal, kind, turn_id, text FROM nanocode_log_events",
        &event_limits,
        &mut digest,
    )
    .await?;
    let newest = read_by(
        &index,
        &counted,
        "SELECT turn_id FROM nanocode_log_turns ORDER BY seq DESC LIMIT 1",
    )
    .await?;
    let leading = read_by(
        &index,
        &counted,
        "SELECT turn_id FROM nanocode_log_turns LIMIT 1",
    )
    .await?;
    let bound = 4 * WINDOW_GATES;
    if total > 2 * bound && (newest > bound || leading > bound) {
        return Err(format!(
            "LIMIT 1 read {newest} gates newest first and {leading} in log order of {total}"
        ));
    }
    // Compaction race invariant: compaction lands between tip() and live_after().
    let race_inner: Store = Arc::new(nanocode_gatelog::MemoryGates::new());
    let race_session_id = format!("0190f5a2-7c1e-7000-8000-{seed:012x}");
    let race_session = Session::new(race_session_id.as_str());
    let race_policy = nanocode_gates::Policy {
        codec: nanocode_gatelog::Codec::Plain,
        at_risk: nanocode_gatelog::AtRisk { max: None },
        seen: nanocode_gates::Window::Turns(1),
        thinking: nanocode_gatelog::ThinkingRetention::Session,
    };
    let mut race_gs = nanocode_gates::GateSession::open(
        Arc::clone(&race_inner) as Arc<dyn GateStore>,
        race_session.clone(),
        race_policy,
    )
    .await
    .map_err(|error| format!("race open: {error:?}"))?;
    for idx in 0..2 {
        write_turn(&mut race_gs, &mut rng, seed.wrapping_add(1), idx).await?;
    }
    let race_wrapper = Arc::new(StaleTipOnce {
        inner: Arc::clone(&race_inner),
        stale: Atom::new(None),
    });
    let race_sessions: Arc<dyn GateSessions> = Arc::new(vec![race_session_id.clone()]);
    let race_index = GateLogIndex::new(
        Arc::clone(&race_wrapper) as Store,
        Arc::clone(&race_sessions),
    );
    race_index
        .refresh()
        .await
        .map_err(|error| format!("race initial refresh: {error}"))?;
    write_turn(&mut race_gs, &mut rng, seed.wrapping_add(1), 2).await?;
    let pre_compact_tip = race_inner
        .tip(&race_session)
        .await
        .map_err(|error| format!("race pre-compact tip: {error}"))?;
    race_gs
        .compact([0u8; 32], b"race compaction summary", Vec::new())
        .await
        .map_err(|error| format!("race compact: {error:?}"))?;
    write_turn(&mut race_gs, &mut rng, seed.wrapping_add(1), 3).await?;
    race_wrapper.stale.update(|slot| *slot = pre_compact_tip);
    race_index
        .refresh()
        .await
        .map_err(|error| format!("race post-compact refresh: {error}"))?;
    write_turn(&mut race_gs, &mut rng, seed.wrapping_add(1), 4).await?;
    let cold_race = GateLogIndex::new(Arc::clone(&race_inner), race_sessions);
    cold_race
        .refresh()
        .await
        .map_err(|error| format!("race cold refresh: {error}"))?;
    let (inc_rows, _) = query(
        &race_index,
        "SELECT turn_count, event_count FROM nanocode_log_sessions",
    )
    .await?;
    let (cold_rows, _) = query(
        &cold_race,
        "SELECT turn_count, event_count FROM nanocode_log_sessions",
    )
    .await?;
    if inc_rows != cold_rows {
        return Err(format!(
            "compaction race drifted SessionCache counts: incremental={inc_rows:?} vs cold={cold_rows:?}"
        ));
    }
    Ok(fnv(digest, &turns.to_le_bytes()))
}

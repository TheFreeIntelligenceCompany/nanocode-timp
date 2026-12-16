//! Verifies that GateLog's production Actor path (GateLog::open /
//! GateFactBridge) and its sync wrapper (GateLog::new_sync / SyncTurnFacts)
//! produce identical turn records for the same operation sequence, and that
//! the production path survives crashes through its GateStore.
//!
//! 1. `gatelog_parity` – same ops through both paths, compare records at every step.
//! 2. `gatelog_crash_durability` – drop + reopen on the SAME MemoryGates; pending turns,
//!    finished results and re-submit semantics survive.
//! 3. `gatelog_divergence_detected` – inject a sim mutation, verify parity breaks.

use std::sync::Arc;

use nanocode_agent::gate_log::{GateLog, SyncTurnFacts, TurnFacts};
use nanocode_agent::{Submission, Submitted, TurnState};
use nanocode_agent::input::Prompt;
use nanocode_agent::turn_log::TurnLog;
use nanocode_gatelog::{Codec, MemoryGates, Session, ThinkingRetention, AtRisk};
use nanocode_gates::{
    Extract, Extracted, GateConfig, GateFactLog, GateFacts, Intended, Policy, SharedGates,
    Tools, Window,
};
use nanocode_tool_host::effects::EffectClass;
use serde_json::{Map, json, value::RawValue};

// ─── Minimal implementations ────────────────────────────────────

struct MinimalExtract;
impl Extract for MinimalExtract {
    fn blocks(&self, _: &RawValue) -> Result<Extracted, String> {
        Ok(Extracted { blocks: Vec::new(), cost: 0, retrievable: false })
    }
    fn response(&self, _: &[nanocode_gatelog::Block]) -> Result<Box<RawValue>, String> {
        serde_json::value::to_raw_value(&json!({})).map_err(|e| e.to_string())
    }
    fn intended(&self, _: &[nanocode_gatelog::Block], _: usize) -> Option<Intended> { None }
}

struct MinimalTools;
impl Tools for MinimalTools {
    fn effect(&self, _: &str) -> EffectClass { EffectClass::None }
}

const SESSION_ID: &str = "parity-test";

fn make_store() -> Arc<MemoryGates> {
    Arc::new(MemoryGates::new())
}

fn make_config(store: SharedGates) -> GateConfig {
    GateConfig {
        store,
        policy: Policy {
            codec: Codec::Plain,
            at_risk: AtRisk::default(),
            seen: Window::Turns(64),
            thinking: ThinkingRetention::Session,
        },
        extract: Arc::new(MinimalExtract),
        tools: Arc::new(MinimalTools),
        workspace: None,
    }
}

fn submission(id: &str) -> Submission {
    Submission {
        request_id: id.to_owned(),
        prompt: Prompt::new(format!("test prompt {id}")),
        hand: None,
        metadata: serde_json::value::to_raw_value(&json!(null)).expect("null"),
    }
}

/// Open a production (async) GateLog backed by the given MemoryGates.
async fn open_prod(store: &Arc<MemoryGates>) -> (GateLog, Arc<GateFacts>) {
    let config = make_config(Arc::clone(store) as SharedGates);
    let facts = Arc::new(GateFacts::new(config));
    let log = GateLog::open(facts.log(SESSION_ID), SESSION_ID)
        .await
        .expect("open production GateLog");
    (log, facts)
}

/// Open a durable sync GateLog backed by the given MemoryGates.
async fn open_sync_durable(store: &Arc<MemoryGates>) -> GateLog {
    let config = make_config(Arc::clone(store) as SharedGates);
    let fact_log = Arc::new(GateFactLog::new(Arc::new(config), Session::new(SESSION_ID)));
    GateLog::new_sync_durable(fact_log, SESSION_ID)
        .await
        .expect("open durable sync GateLog")
}

/// Open a sync GateLog backed by the given MemoryGates.
fn open_sync(store: &Arc<MemoryGates>) -> (GateLog, Arc<SyncTurnFacts>) {
    let config = make_config(Arc::clone(store) as SharedGates);
    let fact_log = Arc::new(GateFactLog::new(Arc::new(config), Session::new(SESSION_ID)));
    let sync_store = SyncTurnFacts::new();
    let log = GateLog::new_sync(fact_log, sync_store.clone() as Arc<dyn TurnFacts>);
    (log, sync_store)
}

/// Assert two optional turn records agree on request_id and state.
fn assert_turn_eq(prod: &Option<nanocode_agent::session_log::TurnRecord>,
                  sync: &Option<nanocode_agent::session_log::TurnRecord>,
                  label: &str) {
    match (prod, sync) {
        (Some(p), Some(s)) => {
            assert_eq!(p.request_id, s.request_id, "{label}: request_id mismatch");
            assert_eq!(p.state, s.state,
                "{label}: state mismatch (prod={:?}, sync={:?})", p.state, s.state);
        }
        (None, None) => {}
        _ => panic!("{label}: prod returned {:?} but sync returned {:?}",
            prod.as_ref().map(|r| &r.request_id),
            sync.as_ref().map(|r| &r.request_id)),
    }
}

/// Compare all named turns across both logs.
async fn compare_all(prod: &GateLog, sync: &GateLog, ids: &[&str], phase: &str) {
    for id in ids {
        let p = prod.turn(id).await.expect("prod turn");
        let s = sync.turn(id).await.expect("sync turn");
        assert_turn_eq(&p, &s, &format!("{phase}/{id}"));
    }
}

/// Compare pending sets across both logs.
async fn compare_pending(prod: &GateLog, sync: &GateLog, phase: &str) {
    let mut pp: Vec<String> = prod.pending().await.expect("prod pending")
        .iter().map(|r| r.request_id.clone()).collect();
    let mut sp: Vec<String> = sync.pending().await.expect("sync pending")
        .iter().map(|r| r.request_id.clone()).collect();
    pp.sort();
    sp.sort();
    assert_eq!(pp, sp, "{phase}: pending sets differ");
}

// ─────────────────────────────────────────────────────────────────
// 1. Parity: same operations produce identical turn records
//    One turn at a time through both production (Actor/GateFactBridge)
//    and sync (Slot/SyncTurnFacts) paths.
// ─────────────────────────────────────────────────────────────────
#[test]
fn gatelog_parity() {
    let rt = nanocode_executor::Builder::new_multi_thread()
        .worker_threads(2)
        .build()
        .expect("a tokio runtime");

    rt.block_on(async {
        let store_prod = make_store();
        let store_sync = make_store();

        let (prod, _facts) = open_prod(&store_prod).await;
        let (sync, _sync_facts) = open_sync(&store_sync);

        // ── t1: submit → start → finish(Completed) ──
        let p1 = prod.submit(&submission("t1")).await.expect("prod submit t1");
        let s1 = sync.submit(&submission("t1")).await.expect("sync submit t1");
        assert!(matches!(p1, Submitted::Accepted { .. }));
        assert!(matches!(s1, Submitted::Accepted { .. }));
        compare_all(&prod, &sync, &["t1"], "t1/submit").await;

        prod.start("t1").await.expect("prod start t1");
        sync.start("t1").await.expect("sync start t1");
        compare_all(&prod, &sync, &["t1"], "t1/start").await;

        prod.finish("t1", TurnState::Completed, &Map::new()).await.expect("prod finish t1");
        sync.finish("t1", TurnState::Completed, &Map::new()).await.expect("sync finish t1");
        compare_all(&prod, &sync, &["t1"], "t1/finish").await;

        // ── t2: submit → start → finish(Failed) ──
        prod.submit(&submission("t2")).await.expect("prod submit t2");
        sync.submit(&submission("t2")).await.expect("sync submit t2");
        prod.start("t2").await.expect("prod start t2");
        sync.start("t2").await.expect("sync start t2");
        prod.finish("t2", TurnState::Failed, &Map::new()).await.expect("prod finish t2");
        sync.finish("t2", TurnState::Failed, &Map::new()).await.expect("sync finish t2");
        compare_all(&prod, &sync, &["t1", "t2"], "t2/finish").await;

        // ── t3: submit → cancel from queued ──
        prod.submit(&submission("t3")).await.expect("prod submit t3");
        sync.submit(&submission("t3")).await.expect("sync submit t3");
        prod.cancel("t3", &Map::new()).await.expect("prod cancel t3");
        sync.cancel("t3", &Map::new()).await.expect("sync cancel t3");
        compare_all(&prod, &sync, &["t1", "t2", "t3"], "t3/cancel").await;

        // ── t4: submit → start (leave running) ──
        prod.submit(&submission("t4")).await.expect("prod submit t4");
        sync.submit(&submission("t4")).await.expect("sync submit t4");
        prod.start("t4").await.expect("prod start t4");
        sync.start("t4").await.expect("sync start t4");
        compare_all(&prod, &sync, &["t1", "t2", "t3", "t4"], "t4/start").await;

        // ── t5: submit (leave queued) ──
        prod.submit(&submission("t5")).await.expect("prod submit t5");
        sync.submit(&submission("t5")).await.expect("sync submit t5");
        compare_all(&prod, &sync, &["t1", "t2", "t3", "t4", "t5"], "t5/submit").await;

        // ── pending check: should be {t4=Running, t5=Queued} ──
        compare_pending(&prod, &sync, "final-pending").await;
        let pending = prod.pending().await.expect("pending");
        let mut ids: Vec<_> = pending.iter().map(|r| r.request_id.clone()).collect();
        ids.sort();
        assert_eq!(ids, vec!["t4", "t5"], "pending has t4 and t5");

        // ── idempotent re-submit of finished t1 ──
        let p_re = prod.submit(&submission("t1")).await.expect("prod re-submit t1");
        let s_re = sync.submit(&submission("t1")).await.expect("sync re-submit t1");
        assert!(matches!(p_re, Submitted::Existing(_)), "prod re-submit returns Existing");
        assert!(matches!(s_re, Submitted::Existing(_)), "sync re-submit returns Existing");

        println!("gatelog_parity: all phases passed — production and sync paths produce identical records");
    });
}

// ─────────────────────────────────────────────────────────────────
// 2. Crash durability: production path survives drop + reopen
// ─────────────────────────────────────────────────────────────────
#[test]
fn gatelog_crash_durability() {
    let rt = nanocode_executor::Builder::new_multi_thread()
        .worker_threads(2)
        .build()
        .expect("a tokio runtime");

    rt.block_on(async {
        let store = make_store();

        // ── set up initial state ──
        {
            let (log, _facts) = open_prod(&store).await;

            // t1: submit → start → finish(Completed)
            log.submit(&submission("t1")).await.expect("submit t1");
            log.start("t1").await.expect("start t1");
            log.finish("t1", TurnState::Completed, &Map::new()).await.expect("finish t1");

            // t2: submit → start (leave Running), ack so the Input fact flushes
            log.submit(&submission("t2")).await.expect("submit t2");
            log.start("t2").await.expect("start t2");
            log.facts().ack().await.expect("ack t2 input");

            // t3: submit only (Queued — no fact written)
            log.submit(&submission("t3")).await.expect("submit t3");

            // verify pre-crash state
            let t1 = log.turn("t1").await.expect("t1").expect("t1 exists");
            assert_eq!(t1.state, TurnState::Completed);
            let t2 = log.turn("t2").await.expect("t2").expect("t2 exists");
            assert_eq!(t2.state, TurnState::Running);
            let t3 = log.turn("t3").await.expect("t3").expect("t3 exists");
            assert_eq!(t3.state, TurnState::Queued);

            println!("crash_durability: pre-crash state verified, dropping log...");
            drop(log);
        }

        // ── reopen on the SAME store ──
        let (log, _facts) = open_prod(&store).await;

        // t1 (Completed) must survive
        let t1 = log.turn("t1").await.expect("t1");
        assert!(t1.is_some(), "t1 survives crash");
        assert_eq!(t1.unwrap().state, TurnState::Completed);

        // t2 (Running, ack'd) must survive
        let t2 = log.turn("t2").await.expect("t2");
        assert!(t2.is_some(), "t2 survives crash (ack'd)");
        assert_eq!(t2.unwrap().state, TurnState::Running);

        // t3 (Queued, never started) is lost — no fact written
        let t3 = log.turn("t3").await.expect("t3");
        assert!(t3.is_none(), "t3 is lost (never started, no fact)");

        // pending contains t2 only
        let pending = log.pending().await.expect("pending");
        let ids: Vec<_> = pending.iter().map(|r| r.request_id.clone()).collect();
        assert!(ids.contains(&"t2".to_owned()), "t2 in pending");
        assert!(!ids.contains(&"t3".to_owned()), "t3 NOT in pending");

        // e41c068dd semantics: re-submit of finished t1 → Existing
        let re = log.submit(&submission("t1")).await.expect("re-submit t1");
        assert!(matches!(re, Submitted::Existing(_)),
            "re-submit of finished t1 returns Existing after crash");

        // new request is accepted
        let fresh = log.submit(&submission("t_new")).await.expect("submit t_new");
        assert!(matches!(fresh, Submitted::Accepted { .. }));

        println!("gatelog_crash_durability: passed — pending, results and re-submit survive");
    });
}


// ─────────────────────────────────────────────────────────────────
// 3. Divergence detection: show that injecting a different operation
//    on one path is caught by the parity comparison.
// ─────────────────────────────────────────────────────────────────
#[test]
fn gatelog_divergence_detected() {
    let rt = nanocode_executor::Builder::new_multi_thread()
        .worker_threads(2)
        .build()
        .expect("a tokio runtime");

    rt.block_on(async {
        let store_prod = make_store();
        let store_sync = make_store();

        let (prod, _) = open_prod(&store_prod).await;
        let (sync, _) = open_sync(&store_sync);

        // Run identical submit + start on both
        prod.submit(&submission("d1")).await.expect("prod submit");
        sync.submit(&submission("d1")).await.expect("sync submit");
        prod.start("d1").await.expect("prod start");
        sync.start("d1").await.expect("sync start");

        // Now diverge: finish on prod only (not sync)
        prod.finish("d1", TurnState::Completed, &Map::new()).await.expect("prod finish");
        // sync stays at Running

        let p = prod.turn("d1").await.expect("prod").expect("exists");
        let s = sync.turn("d1").await.expect("sync").expect("exists");

        assert_ne!(p.state, s.state,
            "injected divergence: prod={:?}, sync={:?}", p.state, s.state);
        assert_eq!(p.state, TurnState::Completed);
        assert_eq!(s.state, TurnState::Running);

        // Verify the comparison framework would catch it
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // This can't be async easily; check manually
            assert_eq!(p.state, s.state, "parity check");
        }));
        assert!(result.is_err(), "the parity assertion fires on divergent state");

        println!("gatelog_divergence_detected: injected divergence correctly detected");
    });
}

// ─────────────────────────────────────────────────────────────────
// 4. Durable sync reopen: state SURVIVES a reopen on the same store.
#[test]
fn sync_reopen_state_survives() {
    let rt = nanocode_executor::Builder::new_multi_thread()
        .worker_threads(2)
        .build()
        .expect("a tokio runtime");

    rt.block_on(async {
        let store = make_store();

        {
            let log = open_sync_durable(&store).await;

            log.submit(&submission("s1")).await.expect("submit s1");
            log.start("s1").await.expect("start s1");
            log.finish("s1", TurnState::Completed, &Map::new()).await.expect("finish s1");

            log.submit(&submission("s2")).await.expect("submit s2");
            log.start("s2").await.expect("start s2");
            log.facts().ack().await.expect("ack s2");

            log.submit(&submission("s3")).await.expect("submit s3");

            drop(log);
        }

        let reopened = open_sync_durable(&store).await;

        let s1 = reopened.turn("s1").await.expect("s1");
        assert!(s1.is_some(), "s1 (Completed) survives reopen");
        assert_eq!(s1.unwrap().state, TurnState::Completed);

        let s2 = reopened.turn("s2").await.expect("s2");
        assert!(s2.is_some(), "s2 (Running, ack'd) survives reopen");
        assert_eq!(s2.unwrap().state, TurnState::Running);

        let s3 = reopened.turn("s3").await.expect("s3");
        assert!(s3.is_none(), "s3 (Queued, no fact) is lost");

        let re = reopened.submit(&submission("s1")).await.expect("re-submit s1");
        assert!(matches!(re, Submitted::Existing(_)));

        println!("sync_reopen_state_survives: passed");
    });
}

// 5. Starting a turn writes nothing of its own: its prompt waits for the
// turn's first gate, unless the host acknowledges the turn.
#[test]
fn started_turn_waits_for_its_first_gate() {
    let rt = nanocode_executor::Builder::new_multi_thread()
        .worker_threads(2)
        .build()
        .expect("a tokio runtime");

    rt.block_on(async {
        let store = make_store();

        {
            let log = open_sync_durable(&store).await;
            log.submit(&submission("t1")).await.expect("submit t1");
            log.start("t1").await.expect("start t1");
            drop(log);
        }

        let reopened = open_sync_durable(&store).await;
        let t1 = reopened.turn("t1").await.expect("t1");
        assert!(t1.is_none(), "start() alone must not write the prompt");
    });
}

// 6. An acknowledging log writes a started turn's prompt in start(), so
// the turn survives a reopen before its first gate.
#[test]
fn acknowledged_started_turn_survives_reopen() {
    let rt = nanocode_executor::Builder::new_multi_thread()
        .worker_threads(2)
        .build()
        .expect("a tokio runtime");

    rt.block_on(async {
        let store = make_store();

        {
            let log = open_sync_durable(&store).await.acknowledging(true);
            log.submit(&submission("t1")).await.expect("submit t1");
            log.start("t1").await.expect("start t1");
            drop(log);
        }

        let reopened = open_sync_durable(&store).await;
        let t1 = reopened.turn("t1").await.expect("t1");
        assert!(t1.is_some(), "an acknowledging log's started turn must survive reopen");
        assert_eq!(t1.unwrap().state, TurnState::Running,
            "an acknowledged started turn must still be Running after reopen");
    });
}



// 7. ContextNotice events recorded through EventLog::record persist across reopen
// in GateLog and derive context.notice with after_model_call_index mapped from the
// 1-based model call ordinal to the matching model.call.completed call_index.
#[test]
fn context_notice_persists_and_aligns_after_model_call_index() {
    use nanocode_agent::durability::facts::{Fact, ModelOut, Value};
    use nanocode_agent::events::{
        AGENT_EVENT_PROTOCOL_VERSION, AgentEvent, AgentEventKind, AgentEventTiming, EventPayload,
    };
    use nanocode_agent::turn_log::{EventLog, Recording};
    use nanocode_agent::SessionEvent;
    use nanocode_gatelog::Block;

    struct TextExtract;
    impl Extract for TextExtract {
        fn blocks(&self, body: &RawValue) -> Result<Extracted, String> {
            let parsed: serde_json::Value =
                serde_json::from_str(body.get()).map_err(|e| e.to_string())?;
            let text = parsed["content"][0]["text"].as_str().unwrap_or("").to_owned();
            Ok(Extracted {
                blocks: vec![Block::Text(text)],
                cost: 0,
                retrievable: false,
            })
        }
        fn response(&self, blocks: &[Block]) -> Result<Box<RawValue>, String> {
            let text = blocks
                .iter()
                .find_map(|b| match b {
                    Block::Text(t) => Some(t.as_str()),
                    _ => None,
                })
                .unwrap_or("");
            serde_json::value::to_raw_value(&json!({
                "model": "claude-test",
                "stop_reason": "end_turn",
                "content": [{ "type": "text", "text": text }],
                "usage": { "input_tokens": 10, "output_tokens": 5 }
            }))
            .map_err(|e| e.to_string())
        }
        fn intended(&self, _: &[Block], _: usize) -> Option<Intended> {
            None
        }
    }

    let rt = nanocode_executor::Builder::new_multi_thread()
        .worker_threads(2)
        .build()
        .expect("a tokio runtime");

    rt.block_on(async {
        let store = make_store();
        let make_log = |store: &Arc<MemoryGates>| {
            let config = GateConfig {
                store: Arc::clone(store) as SharedGates,
                policy: Policy {
                    codec: Codec::Plain,
                    at_risk: AtRisk::default(),
                    seen: Window::Turns(64),
                    thinking: ThinkingRetention::Session,
                },
                extract: Arc::new(TextExtract),
                tools: Arc::new(MinimalTools),
                workspace: None,
            };
            let facts = Arc::new(GateFacts::new(config));
            facts.log(SESSION_ID)
        };

        {
            let log = GateLog::new_sync_durable(make_log(&store), SESSION_ID)
                .await
                .expect("open sync durable");
            log.submit(&submission("t1")).await.expect("submit");
            log.start("t1").await.expect("start");

            // Append two model outputs before recording the notice (simulating
            // async SessionEvents coalescing after the follow-up model call).
            for (idx, text) in [(1, "first"), (2, "second")] {
                let raw = serde_json::value::to_raw_value(&json!({
                    "model": "claude-test",
                    "stop_reason": "end_turn",
                    "content": [{ "type": "text", "text": text }],
                    "usage": { "input_tokens": 10, "output_tokens": 5 }
                }))
                .expect("raw");
                log.facts()
                    .append_at_tip(Box::new(move |_unseen, sink| {
                        sink.append(Fact::ModelOut(ModelOut {
                            turn: "t1".to_owned(),
                            response: Value::Inline(raw),
                            content: None,
                            replayed: false,
                            duration_ns: Some(idx * 1000),
                            attempt: None,
                            time_to_first_event_ns: None,
                            time_to_first_output_ns: None,
                        }))
                    }))
                    .await
                    .expect("append model_out");
            }

            let notice_payload = EventPayload::encode(&json!({
                "after_model_call_index": 1,
                "role": "user",
                "text": "finish check"
            }))
            .expect("payload");
            let notice_event = SessionEvent::Agent {
                event: AgentEvent {
                    protocol_version: AGENT_EVENT_PROTOCOL_VERSION,
                    request_id: Arc::from("t1"),
                    seq: 1,
                    kind: AgentEventKind::ContextNotice,
                    payload: notice_payload,
                },
                timing: AgentEventTiming { emitted_ns: 0, source_received_ns: None },
                received_ns: 0,
            };
            let annotation = Map::new();
            let request_ids = vec![Some("t1".to_owned())];
            let read = |_: &str| false;
            log.record(Recording {
                session_id: SESSION_ID,
                annotation: &annotation,
                events: &[notice_event],
                request_ids: &request_ids,
                read: &read,
            })
            .await
            .expect("record context.notice");

            let mut outcome = Map::new();
            outcome.insert("ok".to_owned(), json!("done"));
            log.finish("t1", TurnState::Completed, &outcome)
                .await
                .expect("finish");
        }

        // Reopen on the same MemoryGates to prove durability across restart.
        let reopened = GateLog::new_sync_durable(make_log(&store), SESSION_ID)
            .await
            .expect("reopen sync durable");
        let page = reopened
            .page(0, 100)
            .await
            .expect("page");

        let mut model_call_indices = Vec::new();
        let mut notices = Vec::new();
        for ev in &page.events {
            let parsed: serde_json::Value =
                serde_json::from_str(ev.event.get()).expect("json event");
            let ty = parsed["event"]["type"].as_str().unwrap_or("");
            if ty == "model.call.completed" {
                model_call_indices.push(
                    parsed["event"]["payload"]["call_index"]
                        .as_u64()
                        .expect("call_index"),
                );
            } else if ty == "context.notice" {
                notices.push(parsed["event"]["payload"].clone());
            }
        }

        assert_eq!(model_call_indices.len(), 2, "expected 2 model calls: {model_call_indices:?}");
        assert_eq!(notices.len(), 1, "expected 1 persisted context.notice: {notices:?}");
        assert_eq!(notices[0]["role"], "user");
        assert_eq!(notices[0]["text"], "finish check");
        assert_eq!(
            notices[0]["after_model_call_index"].as_u64(),
            Some(model_call_indices[0]),
            "after_model_call_index must match first model.call.completed call_index"
        );
    });
}

#[test]
fn nested_code_mode_calls_derived_from_effect_result_metadata() {
    use nanocode_durability::facts::{EffectResult as FactEffectResult, Fact, ModelOut, Value};
    use nanocode_gatelog::Block;

    struct ToolUseExtract;
    impl Extract for ToolUseExtract {
        fn blocks(&self, _: &RawValue) -> Result<Extracted, String> {
            Ok(Extracted {
                blocks: vec![Block::ToolUse {
                    id: "toolu_exec_1".to_owned(),
                    tool: 0,
                    input: br#"{"code":"await tools.Bash({ command: 'echo hi' })"}"#.to_vec(),
                }],
                cost: 0,
                retrievable: false,
            })
        }
        fn response(&self, _: &[Block]) -> Result<Box<RawValue>, String> {
            serde_json::value::to_raw_value(&json!({
                "model": "claude-test",
                "stop_reason": "tool_use",
                "content": [{
                    "type": "tool_use",
                    "id": "toolu_exec_1",
                    "name": "exec",
                    "input": { "code": "await tools.Bash({ command: 'echo hi' })" }
                }],
                "usage": { "input_tokens": 10, "output_tokens": 5 }
            }))
            .map_err(|e| e.to_string())
        }
        fn intended(&self, _: &[Block], _: usize) -> Option<Intended> {
            None
        }
    }

    let rt = nanocode_executor::Builder::new_multi_thread()
        .worker_threads(2)
        .build()
        .expect("a tokio runtime");

    rt.block_on(async {
        let store = make_store();
        let make_log = |store: &Arc<MemoryGates>| {
            let config = GateConfig {
                store: Arc::clone(store) as SharedGates,
                policy: Policy {
                    codec: Codec::Plain,
                    at_risk: AtRisk::default(),
                    seen: Window::Turns(64),
                    thinking: ThinkingRetention::Session,
                },
                extract: Arc::new(ToolUseExtract),
                tools: Arc::new(MinimalTools),
                workspace: None,
            };
            let facts = Arc::new(GateFacts::new(config));
            facts.log(SESSION_ID)
        };

        let log = GateLog::new_sync_durable(make_log(&store), SESSION_ID)
            .await
            .expect("open sync durable");
        log.submit(&submission("t1")).await.expect("submit");
        log.start("t1").await.expect("start");

        let model_out = serde_json::value::to_raw_value(&json!({
            "model": "claude-test",
            "stop_reason": "tool_use",
            "content": [{
                "type": "tool_use",
                "id": "toolu_exec_1",
                "name": "exec",
                "input": { "code": "await tools.Bash({ command: 'echo hi' })" }
            }],
            "usage": { "input_tokens": 10, "output_tokens": 5 }
        }))
        .expect("model_out");
        log.facts()
            .append_at_tip(Box::new(move |_unseen, sink| {
                sink.append(Fact::ModelOut(ModelOut {
                    turn: "t1".to_owned(),
                    response: Value::Inline(model_out),
                    content: None,
                    replayed: false,
                    duration_ns: Some(1000),
                    attempt: None,
                    time_to_first_event_ns: None,
                    time_to_first_output_ns: None,
                }))
            }))
            .await
            .expect("append model_out");

        let effect_output = serde_json::value::to_raw_value(&json!({
            "success": true,
            "output": "Script completed",
            "metadata": {
                "_nanocode_code": {
                    "origin_call_id": "toolu_exec_1",
                    "running": false,
                    "calls": [
                        {
                            "call_id": "toolu_exec_1/code-1",
                            "name": "Bash",
                            "input": { "command": "echo hi" },
                            "output": "hi\n",
                            "structured_result": { "stdout": "hi\n", "exit_code": 0 },
                            "metadata": null,
                            "success": true,
                            "started_after_ns": 100,
                            "duration_ns": 200
                        }
                    ]
                }
            }
        }))
        .expect("effect output");

        log.facts()
            .append_at_tip(Box::new(move |_unseen, sink| {
                sink.append(Fact::EffectResult(FactEffectResult {
                    call_id: "toolu_exec_1".to_owned(),
                    output: Value::Inline(effect_output),
                    duration_ns: Some(500),
                    status: Some("completed".to_owned()),
                    tool: Some("exec".to_owned()),
                    structured_result: None,
                }))
            }))
            .await
            .expect("append effect result");

        let mut outcome = Map::new();
        outcome.insert("ok".to_owned(), json!("done"));
        log.finish("t1", TurnState::Completed, &outcome)
            .await
            .expect("finish");

        let page = log.page(0, 100).await.expect("page");
        let mut tool_calls = Vec::new();
        let mut tool_results = Vec::new();
        let mut nested_call_seq = None;
        for ev in &page.events {
            let parsed: serde_json::Value = serde_json::from_str(ev.event.get()).unwrap();
            let ty = parsed["event"]["type"].as_str().unwrap_or("");
            let payload = &parsed["event"]["payload"];
            if ty == "tool.call" {
                if payload["call_id"] == "toolu_exec_1/code-1" {
                    nested_call_seq = Some(ev.seq);
                    assert_eq!(payload["parent_call_id"], "toolu_exec_1");
                    assert_eq!(payload["tool"], "Bash");
                    assert_eq!(payload["arguments"]["command"], "echo hi");
                }
                tool_calls.push(payload["call_id"].as_str().unwrap().to_owned());
            } else if ty == "tool.result" {
                if payload["call_id"] == "toolu_exec_1/code-1" {
                    assert_eq!(payload["parent_call_id"], "toolu_exec_1");
                    assert_eq!(payload["tool"], "Bash");
                    assert_eq!(payload["result"]["text"], "hi\n");
                    assert_eq!(payload["structured_result"]["exit_code"], 0);
                    assert_eq!(payload["status"], "completed");
                }
                tool_results.push(payload["call_id"].as_str().unwrap().to_owned());
            }
        }
        assert!(
            tool_calls.contains(&"toolu_exec_1/code-1".to_owned()),
            "missing nested tool.call: {tool_calls:?}, events={:?}",
            page.events.iter().map(|e| (e.seq, e.event.get())).collect::<Vec<_>>()
        );
        assert_eq!(tool_results, vec!["toolu_exec_1/code-1", "toolu_exec_1"]);

        let after_nested = log
            .page(nested_call_seq.unwrap(), 100)
            .await
            .expect("page after nested");
        let rest: Vec<String> = after_nested
            .events
            .iter()
            .map(|ev| {
                let parsed: serde_json::Value = serde_json::from_str(ev.event.get()).unwrap();
                format!(
                    "{}:{}",
                    parsed["event"]["type"].as_str().unwrap(),
                    parsed["event"]["payload"]["call_id"].as_str().unwrap_or("")
                )
            })
            .collect();
        assert_eq!(rest[0], "tool.result:toolu_exec_1/code-1");
        assert_eq!(rest[1], "tool.result:toolu_exec_1");
        assert_eq!(rest[2], "run.completed:");
    });
}

#[test]
fn fallback_cost_derived_from_model_out_when_turn_cost_absent() {
    use nanocode_agent::durability::facts::{Decision, Fact, ModelOut, Value};
    use nanocode_gatelog::Block;

    struct InlineExtract;
    impl Extract for InlineExtract {
        fn blocks(&self, body: &RawValue) -> Result<Extracted, String> {
            Ok(Extracted {
                blocks: vec![Block::Native(body.get().as_bytes().to_vec())],
                cost: 0,
                retrievable: false,
            })
        }
        fn response(&self, blocks: &[Block]) -> Result<Box<RawValue>, String> {
            let Some(Block::Native(bytes)) = blocks.first() else {
                return Err("missing native block".into());
            };
            let text = String::from_utf8(bytes.clone()).map_err(|e| e.to_string())?;
            RawValue::from_string(text).map_err(|e| e.to_string())
        }
        fn intended(&self, _: &[Block], _: usize) -> Option<Intended> {
            None
        }
    }

    let rt = nanocode_executor::Builder::new_multi_thread()
        .worker_threads(2)
        .build()
        .expect("a tokio runtime");

    rt.block_on(async {
        let store = make_store();
        let config = GateConfig {
            store: Arc::clone(&store) as SharedGates,
            policy: Policy {
                codec: Codec::Plain,
                at_risk: AtRisk::default(),
                seen: Window::Turns(64),
                thinking: ThinkingRetention::Session,
            },
            extract: Arc::new(InlineExtract),
            tools: Arc::new(MinimalTools),
            workspace: None,
        };
        let facts = Arc::new(GateFacts::new(config));
        let log = GateLog::new_sync_durable(facts.log(SESSION_ID), SESSION_ID)
            .await
            .expect("open sync durable");

        // 1. Failed Claude turn with one real ModelOut + one replayed ModelOut (replayed must not double-count).
        log.submit(&submission("t-claude-fail")).await.expect("submit");
        log.start("t-claude-fail").await.expect("start");
        let claude_resp = serde_json::value::to_raw_value(&json!({
            "model": "claude-sonnet-4-6",
            "stop_reason": "tool_use",
            "content": [{"type": "text", "text": "searching"}],
            "usage": {"input_tokens": 8, "output_tokens": 4}
        }))
        .unwrap();
        log.facts()
            .append_at_tip(Box::new(move |_unseen, sink| {
                sink.append(Fact::ModelOut(ModelOut {
                    turn: "t-claude-fail".into(),
                    response: Value::Inline(claude_resp),
                    content: None,
                    replayed: false,
                    duration_ns: None,
                    attempt: None,
                    time_to_first_event_ns: None,
                    time_to_first_output_ns: None,
                }))
            }))
            .await
            .expect("append claude");
        log.finish("t-claude-fail", TurnState::Failed, &Map::new())
            .await
            .expect("finish");

        // 2. Unpriced custom model must NOT emit 0.0.
        log.submit(&submission("t-unpriced")).await.expect("submit");
        log.start("t-unpriced").await.expect("start");
        let unpriced_resp = serde_json::value::to_raw_value(&json!({
            "model": "custom-unpriced-model",
            "stop_reason": "end_turn",
            "content": [{"type": "text", "text": "ok"}],
            "usage": {"input_tokens": 100, "output_tokens": 50}
        }))
        .unwrap();
        log.facts()
            .append_at_tip(Box::new(move |_unseen, sink| {
                sink.append(Fact::ModelOut(ModelOut {
                    turn: "t-unpriced".into(),
                    response: Value::Inline(unpriced_resp),
                    content: None,
                    replayed: false,
                    duration_ns: None,
                    attempt: None,
                    time_to_first_event_ns: None,
                    time_to_first_output_ns: None,
                }))
            }))
            .await
            .expect("append unpriced");
        log.finish("t-unpriced", TurnState::Completed, &Map::new())
            .await
            .expect("finish");

        // 3. Gemini turn using persisted Antigravity Settings decision for model name.
        log.submit(&submission("t-gemini")).await.expect("submit");
        log.start("t-gemini").await.expect("start");
        let settings_decision = serde_json::value::to_raw_value(&json!({
            "settings": {
                "model": {"backend": "antigravity", "model": "gemini-4-neon"},
                "thinking": "medium"
            }
        }))
        .unwrap();
        let gemini_resp = serde_json::value::to_raw_value(&json!({
            "counters": {"usage": {"input": 1000, "cached": 200, "output": 100, "reasoning": 50}}
        }))
        .unwrap();
        log.facts()
            .append_at_tip(Box::new(move |_unseen, sink| {
                sink.append(Fact::Decision(Decision::Backend(settings_decision)))?;
                sink.append(Fact::ModelOut(ModelOut {
                    turn: "t-gemini".into(),
                    response: Value::Inline(gemini_resp),
                    content: None,
                    replayed: false,
                    duration_ns: None,
                    attempt: None,
                    time_to_first_event_ns: None,
                    time_to_first_output_ns: None,
                }))
            }))
            .await
            .expect("append gemini");
        log.finish("t-gemini", TurnState::Completed, &Map::new())
            .await
            .expect("finish");

        // 4. Hedged Claude turn with stored usage.estimated_cost.
        log.submit(&submission("t-hedged")).await.expect("submit");
        log.start("t-hedged").await.expect("start");
        let hedged_resp = serde_json::value::to_raw_value(&json!({
            "model": "claude-sonnet-4-6",
            "stop_reason": "end_turn",
            "content": [{"type": "text", "text": "hedged"}],
            "usage": {
                "input_tokens": 8,
                "output_tokens": 4,
                "hedge_input_tokens": 8,
                "estimated_cost": {
                    "usd": "0.000108",
                    "input_usd": "0.000048",
                    "cached_input_usd": "0",
                    "cache_write_input_usd": "0",
                    "output_usd": "0.00006"
                }
            }
        }))
        .unwrap();
        log.facts()
            .append_at_tip(Box::new(move |_unseen, sink| {
                sink.append(Fact::ModelOut(ModelOut {
                    turn: "t-hedged".into(),
                    response: Value::Inline(hedged_resp),
                    content: None,
                    replayed: false,
                    duration_ns: None,
                    attempt: None,
                    time_to_first_event_ns: None,
                    time_to_first_output_ns: None,
                }))
            }))
            .await
            .expect("append hedged");
        log.finish("t-hedged", TurnState::Completed, &Map::new())
            .await
            .expect("finish");

        let page = log.page(0, 200).await.expect("page");
        let mut by_turn: std::collections::HashMap<String, (String, Option<f64>)> =
            std::collections::HashMap::new();
        for ev in &page.events {
            let parsed: serde_json::Value = serde_json::from_str(ev.event.get()).unwrap();
            let ty = parsed["event"]["type"].as_str().unwrap_or("");
            if ty == "run.completed" || ty == "run.failed" {
                let payload = &parsed["event"]["payload"];
                by_turn.insert(
                    payload["request_id"].as_str().unwrap().to_owned(),
                    (ty.to_owned(), payload["cost_usd"].as_f64()),
                );
            }
        }

        let (ty, cost) = by_turn.get("t-claude-fail").expect("t-claude-fail event");
        assert_eq!(ty, "run.failed");
        assert!((cost.expect("claude fallback cost") - 0.000084).abs() < 1e-12, "got {cost:?}");

        let (ty, cost) = by_turn.get("t-unpriced").expect("t-unpriced event");
        assert_eq!(ty, "run.completed");
        assert_eq!(*cost, None, "unpriced model must not emit 0.0");

        let (ty, cost) = by_turn.get("t-gemini").expect("t-gemini event");
        assert_eq!(ty, "run.completed");
        let expected_gemini = serde_json::to_value(
            nanocode_agent::estimate_gemini_cost(
                "gemini-4-neon",
                nanocode_agent::GeminiTokens {
                    input_tokens: 1000,
                    cached_input_tokens: 200,
                    output_tokens: 150,
                },
            )
            .expect("gemini price"),
        )
        .unwrap()["usd"]
            .as_str()
            .unwrap()
            .parse::<f64>()
            .unwrap();
        assert!(
            (cost.expect("gemini fallback cost") - expected_gemini).abs() < 1e-12,
            "got {cost:?}, expected {expected_gemini}"
        );

        let (ty, cost) = by_turn.get("t-hedged").expect("t-hedged event");
        assert_eq!(ty, "run.completed");
        assert!((cost.expect("hedged fallback cost") - 0.000108).abs() < 1e-12, "got {cost:?}");
    });
}

// 8. Claude ModelOut round-tripped through Messages Extract + GateLog preserves
// input_tokens, cached_tokens, cache_write_tokens, and output_tokens without zeroing.
#[test]
fn claude_gatelog_preserves_cache_and_output_usage() {
    use nanocode_agent::durability::facts::{Fact, ModelOut, Value};
    use nanocode_gates::Messages;
    let rt = nanocode_executor::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("rt");
    rt.block_on(async {
        let store = make_store();
        let make_log = |store: &Arc<MemoryGates>| {
            let config = GateConfig {
                store: Arc::clone(store) as SharedGates,
                policy: Policy {
                    codec: Codec::Plain,
                    at_risk: AtRisk::default(),
                    seen: Window::Turns(64),
                    thinking: ThinkingRetention::Session,
                },
                extract: Arc::new(Messages::new(vec!["exec".to_owned()])),
                tools: Arc::new(MinimalTools),
                workspace: None,
            };
            let facts = Arc::new(GateFacts::new(config));
            facts.log(SESSION_ID)
        };
        {
            let log = GateLog::new_sync_durable(make_log(&store), SESSION_ID)
                .await
                .expect("open sync durable");
            log.submit(&submission("t1")).await.expect("submit");
            log.start("t1").await.expect("start");
            let raw = serde_json::value::to_raw_value(&json!({
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "model": "claude-opus-5-5",
                "stop_reason": "end_turn",
                "content": [{ "type": "text", "text": "done" }],
                "usage": {
                    "input_tokens": 4,
                    "cache_read_input_tokens": 11487,
                    "cache_creation_input_tokens": 978,
                    "output_tokens": 151
                }
            }))
            .expect("raw");
            log.facts()
                .append_at_tip(Box::new(move |_unseen, sink| {
                    sink.append(Fact::ModelOut(ModelOut {
                        turn: "t1".to_owned(),
                        response: Value::Inline(raw),
                        content: None,
                        replayed: false,
                        duration_ns: Some(2500),
                        attempt: None,
                        time_to_first_event_ns: None,
                        time_to_first_output_ns: None,
                    }))
                }))
                .await
                .expect("append model_out");
            let mut outcome = Map::new();
            outcome.insert("ok".to_owned(), json!("done"));
            log.finish("t1", TurnState::Completed, &outcome).await.expect("finish");
        }
        let reopened = GateLog::new_sync_durable(make_log(&store), SESSION_ID)
            .await
            .expect("reopen sync durable");
        let page = reopened.page(0, 100).await.expect("page");
        let completed = page
            .events
            .iter()
            .filter_map(|e| serde_json::from_str::<serde_json::Value>(e.event.get()).ok())
            .find(|v| v["event"]["type"] == "model.call.completed")
            .expect("expected model.call.completed event");
        let usage = &completed["event"]["payload"]["usage"];
        assert_eq!(completed["event"]["payload"]["model"], "claude-opus-5-5");
        assert_eq!(usage["input_tokens"], 12469);
        assert_eq!(usage["input_tokens_details"]["cached_tokens"], 11487);
        assert_eq!(usage["input_tokens_details"]["cache_write_tokens"], 978);
        assert_eq!(usage["output_tokens"], 151);
        assert_eq!(usage["total_tokens"], 12620);
    });
}

// 9. Reopening a Claude turn where an earlier round settled via a rendered decision (without
// Entry::Result, e.g. InputValidationError / unknown tool) while a later round has an open
// Effect gate must only reconcile the later round's tool_use and never emit an out-of-round
// Intent/EffectResult for the earlier round.
#[test]
fn claude_reopen_after_rendered_tool_round_does_not_reconcile_earlier_round() {
    use nanocode_agent::durability::facts::{
        BlockRef, Fact, Input, InputKind, Intent, IntentTarget, ModelOut, Value,
    };
    use nanocode_gates::Messages;
    struct ExecEffectTools;
    impl Tools for ExecEffectTools {
        fn effect(&self, name: &str) -> EffectClass {
            if name == "exec" {
                EffectClass::External
            } else {
                EffectClass::None
            }
        }
    }
    let rt = nanocode_executor::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("rt");
    rt.block_on(async {
        let store = make_store();
        let make_log = |store: &Arc<MemoryGates>| {
            let config = GateConfig {
                store: Arc::clone(store) as SharedGates,
                policy: Policy {
                    codec: Codec::Plain,
                    at_risk: AtRisk::default(),
                    seen: Window::Turns(64),
                    thinking: ThinkingRetention::Session,
                },
                extract: Arc::new(Messages::new(vec!["exec".to_owned()])),
                tools: Arc::new(ExecEffectTools),
                workspace: None,
            };
            let facts = Arc::new(GateFacts::new(config));
            facts.log(SESSION_ID)
        };
        {
            let log = GateLog::new_sync_durable(make_log(&store), SESSION_ID)
                .await
                .expect("open sync durable");
            log.submit(&submission("t1")).await.expect("submit");
            log.start("t1").await.expect("start");

            // Round 0: tool_use settled via Harness Rendered decision (no EffectResult written)
            let round0 = serde_json::value::to_raw_value(&json!({
                "id": "msg_r0",
                "type": "message",
                "role": "assistant",
                "model": "claude-opus-5-5",
                "stop_reason": "tool_use",
                "content": [{
                    "type": "tool_use",
                    "id": "toolu_r0_invalid",
                    "name": "exec",
                    "input": {}
                }],
                "usage": { "input_tokens": 10, "output_tokens": 10 }
            }))
            .expect("round0");
            let rendered0 = serde_json::value::to_raw_value(&json!({
                "kind": "rendered",
                "block": {
                    "type": "tool_result",
                    "tool_use_id": "toolu_r0_invalid",
                    "content": "<tool_use_error>InputValidationError</tool_use_error>",
                    "is_error": true
                }
            }))
            .expect("rendered0");
            log.facts()
                .append_at_tip(Box::new(move |_unseen, sink| {
                    sink.append(Fact::ModelOut(ModelOut {
                        turn: "t1".to_owned(),
                        response: Value::Inline(round0),
                        content: None,
                        replayed: false,
                        duration_ns: Some(100),
                        attempt: None,
                        time_to_first_event_ns: None,
                        time_to_first_output_ns: None,
                    }))?;
                    sink.append(Fact::Input(Input {
                        turn: "t1".to_owned(),
                        kind: InputKind::Harness,
                        value: Value::Inline(rendered0),
                        metadata: Value::Inline(
                            serde_json::value::RawValue::from_string("null".to_owned()).unwrap(),
                        ),
                        hand: None,
                        first: None,
                        session_id: None,
                        item_id: None,
                    }))
                }))
                .await
                .expect("append round0");

            // Round 1: gated exec tool_use interrupted mid-execution (Effect gate left open)
            let round1 = serde_json::value::to_raw_value(&json!({
                "id": "msg_r1",
                "type": "message",
                "role": "assistant",
                "model": "claude-opus-5-5",
                "stop_reason": "tool_use",
                "content": [{
                    "type": "tool_use",
                    "id": "toolu_r1_exec",
                    "name": "exec",
                    "input": { "code": "1 + 1" }
                }],
                "usage": { "input_tokens": 20, "output_tokens": 10 }
            }))
            .expect("round1");
            log.facts()
                .append_at_tip(Box::new(move |_unseen, sink| {
                    let out_seq = sink.append(Fact::ModelOut(ModelOut {
                        turn: "t1".to_owned(),
                        response: Value::Inline(round1),
                        content: None,
                        replayed: false,
                        duration_ns: Some(100),
                        attempt: None,
                        time_to_first_event_ns: None,
                        time_to_first_output_ns: None,
                    }))?;
                    sink.append(Fact::Intent(Intent {
                        turn: Some("t1".to_owned()),
                        call_id: "toolu_r1_exec".to_owned(),
                        tool: "exec".to_owned(),
                        target: IntentTarget::ToolUse(BlockRef {
                            model_out: out_seq,
                            block: 0,
                        }),
                        cell: false,
                    }))
                }))
                .await
                .expect("append round1");
        }

        // Reopen triggers reconcile() + rebuild_entries(): must recover ONLY toolu_r1_exec
        let reopened = GateLog::new_sync_durable(make_log(&store), SESSION_ID)
            .await
            .expect("reopen sync durable");
        let replay = nanocode_agent::durability::facts::FactLog::replay(reopened.facts().as_ref())
            .await
            .expect("replay reopened facts");
        let mut saw_r1_result = false;
        for (_, fact) in &replay.facts {
            match fact {
                Fact::Intent(intent) => {
                    assert_ne!(
                        intent.call_id, "toolu_r0_invalid",
                        "must never synthesize Intent for earlier rendered round toolu_r0_invalid"
                    );
                }
                Fact::EffectResult(result) => {
                    assert_ne!(
                        result.call_id, "toolu_r0_invalid",
                        "must never reconcile earlier rendered round toolu_r0_invalid"
                    );
                    if result.call_id == "toolu_r1_exec" {
                        saw_r1_result = true;
                    }
                }
                _ => {}
            }
        }
        assert!(
            saw_r1_result,
            "reopen must still reconcile the genuinely interrupted round-1 toolu_r1_exec"
        );
    });
}

#[test]
fn claude_reopen_after_rendered_call_in_latest_round_does_not_reconcile_it() {
    use nanocode_agent::durability::facts::{
        BlockRef, Decision, EffectResult, Fact, Intent, IntentTarget, ModelOut, Value,
    };
    use nanocode_gates::Messages;
    struct ExecEffectTools;
    impl Tools for ExecEffectTools {
        fn effect(&self, name: &str) -> EffectClass {
            if name == "exec" {
                EffectClass::External
            } else {
                EffectClass::None
            }
        }
    }
    let rt = nanocode_executor::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("rt");
    rt.block_on(async {
        let store = make_store();
        let make_log = |store: &Arc<MemoryGates>| {
            let config = GateConfig {
                store: Arc::clone(store) as SharedGates,
                policy: Policy {
                    codec: Codec::Plain,
                    at_risk: AtRisk::default(),
                    seen: Window::Turns(64),
                    thinking: ThinkingRetention::Session,
                },
                extract: Arc::new(Messages::new(vec!["exec".to_owned()])),
                tools: Arc::new(ExecEffectTools),
                workspace: None,
            };
            let facts = Arc::new(GateFacts::new(config).pin_model_boundaries());
            facts.log(SESSION_ID)
        };
        {
            let log = GateLog::new_sync_durable(make_log(&store), SESSION_ID)
                .await
                .expect("open sync durable");
            log.submit(&submission("t1")).await.expect("submit");
            log.start("t1").await.expect("start");

            let round0 = serde_json::value::to_raw_value(&json!({
                "id": "msg_r0",
                "type": "message",
                "role": "assistant",
                "model": "claude-opus-5-5",
                "stop_reason": "tool_use",
                "content": [
                    {
                        "type": "tool_use",
                        "id": "toolu_r0_rendered",
                        "name": "exec",
                        "input": {}
                    },
                    {
                        "type": "tool_use",
                        "id": "toolu_r0_exec",
                        "name": "exec",
                        "input": { "code": "1 + 1" }
                    }
                ],
                "usage": { "input_tokens": 10, "output_tokens": 10 }
            }))
            .expect("round0");
            log.facts()
                .append_at_tip(Box::new(move |_unseen, sink| {
                    let out_seq = sink.append(Fact::ModelOut(ModelOut {
                        turn: "t1".to_owned(),
                        response: Value::Inline(round0),
                        content: None,
                        replayed: false,
                        duration_ns: Some(100),
                        attempt: None,
                        time_to_first_event_ns: None,
                        time_to_first_output_ns: None,
                    }))?;
                    sink.append(Fact::Intent(Intent {
                        turn: Some("t1".to_owned()),
                        call_id: "toolu_r0_exec".to_owned(),
                        tool: "exec".to_owned(),
                        target: IntentTarget::ToolUse(BlockRef {
                            model_out: out_seq,
                            block: 1,
                        }),
                        cell: false,
                    }))
                }))
                .await
                .expect("append round0 intent");

            let ok_output = serde_json::value::to_raw_value(&json!({
                "ok": "2"
            }))
            .expect("ok_output");
            let rendered = serde_json::value::to_raw_value(&json!({
                "rendered": {
                    "type": "tool_result",
                    "tool_use_id": "toolu_r0_rendered",
                    "content": "<tool_use_error>InputValidationError</tool_use_error>",
                    "is_error": true
                }
            }))
            .expect("rendered");
            log.facts()
                .append_at_tip(Box::new(move |_unseen, sink| {
                    sink.append(Fact::EffectResult(EffectResult {
                        call_id: "toolu_r0_exec".to_owned(),
                        output: Value::Inline(ok_output),
                        duration_ns: Some(50),
                        status: None,
                        tool: Some("exec".to_owned()),
                        structured_result: None,
                    }))?;
                    sink.append(Fact::Decision(Decision::Backend(rendered)))
                }))
                .await
                .expect("append round0 results");
            nanocode_agent::durability::facts::FactLog::pin(log.facts().as_ref())
                .await
                .expect("pin before crash");
        }

        let reopened = GateLog::new_sync_durable(make_log(&store), SESSION_ID)
            .await
            .expect("reopen sync durable");
        let replay = nanocode_agent::durability::facts::FactLog::replay(reopened.facts().as_ref())
            .await
            .expect("replay reopened facts");
        let mut saw_rendered = false;
        let mut saw_exec_result = false;
        for (_, fact) in &replay.facts {
            match fact {
                Fact::EffectResult(result) => {
                    assert_ne!(
                        result.call_id, "toolu_r0_rendered",
                        "must never reconcile a tool call already settled by ClaudeDecision::Rendered"
                    );
                    if result.call_id == "toolu_r0_exec" {
                        saw_exec_result = true;
                    }
                }
                Fact::Decision(Decision::Backend(raw)) => {
                    if raw.get().contains("toolu_r0_rendered") {
                        saw_rendered = true;
                    }
                }
                _ => {}
            }
        }
        assert!(saw_rendered, "replayed log must retain the rendered decision");
        assert!(saw_exec_result, "replayed log must retain toolu_r0_exec result");
    });
}

#[test]
fn claude_reopen_ignores_stale_ok_result_from_earlier_round() {
    use nanocode_agent::durability::facts::{
        BlockRef, Decision, Fact, Intent, IntentTarget, ModelOut, Value,
    };
    use nanocode_gatelog::{GateStore, Status};
    use nanocode_gates::{GateSession, Messages};
    struct ExecEffectTools;
    impl Tools for ExecEffectTools {
        fn effect(&self, name: &str) -> EffectClass {
            if name == "exec" {
                EffectClass::External
            } else {
                EffectClass::None
            }
        }
    }
    let rt = nanocode_executor::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("rt");
    rt.block_on(async {
        let store = make_store();
        let make_log = |store: &Arc<MemoryGates>| {
            let config = GateConfig {
                store: Arc::clone(store) as SharedGates,
                policy: Policy {
                    codec: Codec::Plain,
                    at_risk: AtRisk::default(),
                    seen: Window::Turns(64),
                    thinking: ThinkingRetention::Session,
                },
                extract: Arc::new(Messages::new(vec!["exec".to_owned()])),
                tools: Arc::new(ExecEffectTools),
                workspace: None,
            };
            let facts = Arc::new(GateFacts::new(config));
            facts.log(SESSION_ID)
        };
        {
            let log = GateLog::new_sync_durable(make_log(&store), SESSION_ID)
                .await
                .expect("open sync durable");
            log.submit(&submission("t1")).await.expect("submit");
            log.start("t1").await.expect("start");

            let round0 = serde_json::value::to_raw_value(&json!({
                "id": "msg_r0",
                "type": "message",
                "role": "assistant",
                "model": "claude-opus-5-5",
                "stop_reason": "tool_use",
                "content": [{
                    "type": "tool_use",
                    "id": "toolu_r0_old",
                    "name": "exec",
                    "input": {}
                }],
                "usage": { "input_tokens": 10, "output_tokens": 10 }
            }))
            .expect("round0");
            let rendered0 = serde_json::value::to_raw_value(&json!({
                "rendered": {
                    "type": "tool_result",
                    "tool_use_id": "toolu_r0_old",
                    "content": "settled",
                    "is_error": true
                }
            }))
            .expect("rendered0");
            log.facts()
                .append_at_tip(Box::new(move |_unseen, sink| {
                    sink.append(Fact::ModelOut(ModelOut {
                        turn: "t1".to_owned(),
                        response: Value::Inline(round0),
                        content: None,
                        replayed: false,
                        duration_ns: Some(100),
                        attempt: None,
                        time_to_first_event_ns: None,
                        time_to_first_output_ns: None,
                    }))?;
                    sink.append(Fact::Decision(Decision::Backend(rendered0)))
                }))
                .await
                .expect("append round0");

            let round1 = serde_json::value::to_raw_value(&json!({
                "id": "msg_r1",
                "type": "message",
                "role": "assistant",
                "model": "claude-opus-5-5",
                "stop_reason": "tool_use",
                "content": [{
                    "type": "tool_use",
                    "id": "toolu_r1_exec",
                    "name": "exec",
                    "input": { "code": "2 + 2" }
                }],
                "usage": { "input_tokens": 20, "output_tokens": 10 }
            }))
            .expect("round1");
            log.facts()
                .append_at_tip(Box::new(move |_unseen, sink| {
                    let out_seq = sink.append(Fact::ModelOut(ModelOut {
                        turn: "t1".to_owned(),
                        response: Value::Inline(round1),
                        content: None,
                        replayed: false,
                        duration_ns: Some(100),
                        attempt: None,
                        time_to_first_event_ns: None,
                        time_to_first_output_ns: None,
                    }))?;
                    sink.append(Fact::Intent(Intent {
                        turn: Some("t1".to_owned()),
                        call_id: "toolu_r1_exec".to_owned(),
                        tool: "exec".to_owned(),
                        target: IntentTarget::ToolUse(BlockRef {
                            model_out: out_seq,
                            block: 0,
                        }),
                        cell: false,
                    }))
                }))
                .await
                .expect("append round1");
        }

        // Inject a stale earlier-round Status::Ok recovery result after round 1's Entry::Output.
        {
            let policy = Policy {
                codec: Codec::Plain,
                at_risk: AtRisk::default(),
                seen: Window::Turns(64),
                thinking: ThinkingRetention::Session,
            };
            let session = nanocode_gatelog::Session::new(SESSION_ID);
            let mut raw = GateSession::open(
                Arc::clone(&store) as Arc<dyn GateStore + Send + Sync>,
                session,
                policy,
            )
            .await
            .expect("open raw gate session");
            raw.result(1, 1, Status::Unknown, br#""interrupted""#)
                .expect("write round 1 result");
            raw.result(0, 1, Status::Ok, br#"{"ok":"stale"}"#)
                .expect("write stale earlier-round ok result");
            raw.ack().await.expect("ack stale results");
        }

        let reopened = GateLog::new_sync_durable(make_log(&store), SESSION_ID)
            .await
            .expect("reopen sync durable");
        let replay = nanocode_agent::durability::facts::FactLog::replay(reopened.facts().as_ref())
            .await
            .expect("replay reopened facts");
        let mut after_r1 = false;
        let mut saw_r1_result = false;
        for (_, fact) in &replay.facts {
            match fact {
                Fact::ModelOut(out) if matches!(&out.response, Value::Inline(r) if r.get().contains("msg_r1")) => {
                    after_r1 = true;
                }
                Fact::Intent(intent) if after_r1 => {
                    assert_ne!(
                        intent.call_id, "toolu_r0_old",
                        "must never emit stale earlier-round Intent after round 1 ModelOut"
                    );
                }
                Fact::EffectResult(result) if after_r1 => {
                    assert_ne!(
                        result.call_id, "toolu_r0_old",
                        "must never emit stale earlier-round Status::Ok EffectResult after round 1 ModelOut"
                    );
                    if result.call_id == "toolu_r1_exec" {
                        saw_r1_result = true;
                    }
                }
                _ => {}
            }
        }
        assert!(saw_r1_result, "round 1 result must still be replayed");
    });
}

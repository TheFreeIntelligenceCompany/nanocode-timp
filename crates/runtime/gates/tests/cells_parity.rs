//! Verifies that GateCells::new (Actor) and GateCells::new_sync (Slot)
//! produce identical cell journals for the same sequence of operations.
//! Both paths now share `apply_change`, so this confirms no divergence.

use std::collections::BTreeMap;
use std::sync::Arc;

use nanocode_gatelog::MemoryGates;
use nanocode_gates::cells::GateCells;
use nanocode_tool_host::code_mode::{
    CellJournalHeader, CellJournalSink, CellJournalUpdate, JournalEntry,
};

fn update(session: &str, cell_id: u64, seq: u64, new: bool, entries: Vec<JournalEntry>) -> CellJournalUpdate {
    CellJournalUpdate {
        session_id: session.to_owned(),
        cell_id,
        seq,
        header: if new {
            Some(CellJournalHeader {
                version: 1,
                origin_call_id: format!("call_{cell_id}"),
                script: format!("script_{cell_id}"),
                tools: Arc::from(Vec::new()),
                stored: BTreeMap::new(),
                started_at_ms: Some(1000),
                prelude: false,
                yield_time_ms: 10000,
                max_output_tokens: None,
            })
        } else {
            None
        },
        entries_from: 0,
        entries,
        calls: Vec::new(),
        observer_call_id: None,
        observer_yield_ms: None,
        observer_since_ms: None,
        content_returned: 0,
        finished: false,
    }
}

#[test]
fn cells_parity() {
    let rt = nanocode_executor::Builder::new_multi_thread()
        .worker_threads(2)
        .build()
        .expect("a tokio runtime");

    rt.block_on(async {
        let store_a: Arc<dyn nanocode_gatelog::GateStore + Send + Sync> =
            Arc::new(MemoryGates::new());
        let store_b: Arc<dyn nanocode_gatelog::GateStore + Send + Sync> =
            Arc::new(MemoryGates::new());

        let actor_cells = GateCells::new(Arc::clone(&store_a));
        let sync_cells = GateCells::new_sync(Arc::clone(&store_b));

        let session = "parity-test";

        // Apply the same sequence to both: open cell 1, append entries, open cell 2
        let entry_a = JournalEntry::Clock { value: 1.0 };
        let entry_b = JournalEntry::Random { value: 0.42 };

        let ops: Vec<CellJournalUpdate> = vec![
            update(session, 1, 0, true, vec![]),
            update(session, 1, 1, false, vec![entry_a.clone()]),
            update(session, 2, 0, true, vec![]),
            update(session, 2, 1, false, vec![entry_b.clone()]),
        ];

        for op in &ops {
            actor_cells.save(op.clone()).await.expect("actor save");
            sync_cells.save(op.clone()).await.expect("sync save");
        }

        // Compare loaded journals
        let actor_journals = actor_cells.load(session).await.expect("actor load");
        let sync_journals = sync_cells.load(session).await.expect("sync load");
        assert_eq!(actor_journals.len(), sync_journals.len(), "journal count differs");
        for (a, s) in actor_journals.iter().zip(sync_journals.iter()) {
            assert_eq!(a.cell_id, s.cell_id, "cell_id mismatch");
            assert_eq!(a.origin_call_id, s.origin_call_id, "origin_call_id mismatch");
            assert_eq!(a.entries.len(), s.entries.len(), "entries length mismatch for cell {}", a.cell_id);
        }

        // Test save_stored / load_stored
        actor_cells.save_stored(session, "state_1".into()).await.expect("actor save_stored");
        sync_cells.save_stored(session, "state_1".into()).await.expect("sync save_stored");

        let a_stored = actor_cells.load_stored(session).await.expect("actor load_stored");
        let s_stored = sync_cells.load_stored(session).await.expect("sync load_stored");
        assert_eq!(a_stored, s_stored, "stored state differs");

        // Test forget
        actor_cells.forget(session, 1).await;
        sync_cells.forget(session, 1).await;

        let actor_after = actor_cells.load(session).await.expect("actor load after forget");
        let sync_after = sync_cells.load(session).await.expect("sync load after forget");
        assert_eq!(actor_after.len(), sync_after.len(), "post-forget journal count differs");
        assert_eq!(actor_after.len(), 1, "expected 1 journal after forget");
        assert_eq!(actor_after[0].cell_id, sync_after[0].cell_id, "post-forget cell_id mismatch");
    });
}


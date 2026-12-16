use std::collections::BTreeMap;
use std::sync::Arc;

use nanocode_gatelog::{GateStore, MemoryGates, Session};
use nanocode_gates::cells::GateCells;
use nanocode_tool_host::code_mode::{
    CellJournalHeader, CellJournalSink, CellJournalUpdate, JournalEntry,
};

const SESSION: &str = "forget-test";

fn update(cell_id: u64, seq: u64, new: bool, finished: bool) -> CellJournalUpdate {
    CellJournalUpdate {
        session_id: SESSION.to_owned(),
        cell_id,
        seq,
        header: new.then(|| CellJournalHeader {
            version: 1,
            origin_call_id: format!("call_{cell_id}"),
            script: format!("script_{cell_id}"),
            tools: Arc::from(Vec::new()),
            stored: BTreeMap::new(),
            started_at_ms: Some(1000),
            prelude: false,
            yield_time_ms: 10000,
            max_output_tokens: None,
        }),
        entries_from: 0,
        entries: if new {
            Vec::new()
        } else {
            vec![JournalEntry::Clock { value: 1.0 }]
        },
        calls: Vec::new(),
        observer_call_id: None,
        observer_yield_ms: None,
        observer_since_ms: None,
        content_returned: 0,
        finished,
    }
}

async fn row(store: &MemoryGates) -> Option<Vec<u8>> {
    store
        .cells(&Session::new(SESSION))
        .await
        .expect("the journals row reads")
}

async fn stored_cells(store: &Arc<MemoryGates>) -> Vec<(u64, bool)> {
    let reopened = GateCells::new_sync(Arc::clone(store) as Arc<dyn GateStore + Send + Sync>);
    reopened
        .load(SESSION)
        .await
        .expect("a reopened session loads its journals")
        .into_iter()
        .map(|journal| (journal.cell_id, journal.finished))
        .collect()
}

fn block_on(test: impl std::future::Future<Output = ()>) {
    nanocode_executor::Builder::new_multi_thread()
        .worker_threads(2)
        .build()
        .expect("a tokio runtime")
        .block_on(test);
}

#[test]
fn a_finished_cell_is_dropped_by_the_next_save_instead_of_its_own_write() {
    block_on(async {
        let store = Arc::new(MemoryGates::new());
        let cells = GateCells::new(Arc::clone(&store) as Arc<dyn GateStore + Send + Sync>);
        cells.save(update(1, 0, true, false)).await.expect("cell 1 starts");
        cells.save(update(1, 1, false, true)).await.expect("cell 1 finishes");
        let finished = row(&store).await;

        cells.forget(SESSION, 1).await;
        assert_eq!(row(&store).await, finished, "forgetting a finished cell writes nothing");
        assert!(cells.load(SESSION).await.expect("journals load").is_empty());
        assert_eq!(stored_cells(&store).await, [(1, true)], "a reopened session sees it finished");

        cells.save(update(2, 0, true, false)).await.expect("cell 2 starts");
        assert_eq!(stored_cells(&store).await, [(2, false)], "the next save drops the finished cell");
    });
}

#[test]
fn a_running_cell_is_forgotten_at_once() {
    block_on(async {
        let store = Arc::new(MemoryGates::new());
        let cells = GateCells::new(Arc::clone(&store) as Arc<dyn GateStore + Send + Sync>);
        cells.save(update(1, 0, true, false)).await.expect("cell 1 starts");
        cells.forget(SESSION, 1).await;
        assert!(stored_cells(&store).await.is_empty(), "forgetting a running cell writes at once");
    });
}

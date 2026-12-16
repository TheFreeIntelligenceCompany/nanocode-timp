use std::collections::BTreeMap;

use super::{Family, filler, run};
use nanocode_digest::blake3;
use nanocode_durability::MemoryStore;
use nanocode_durability_core::{
    EncodedPayload, JournalState, OperationState, OperationStatus, OwnedState, OwnerId, OwnerToken,
    RetainedCheckpoint, StateStore, StepStatus, StoreError, StoreFuture, StoreRecord, StoredState,
    Transition, VALUE_INLINE_BYTES,
};

pub(super) const FAMILY: Family = Family {
    name: "durability_state",
    versions,
    write,
    read,
};

const STATE: &str = "golden-state";
const TURNS: u64 = 400;
const TURNS_KEPT: u64 = 48;
const KINDS: u64 = 4;
const STEP: u64 = 1;
const CONTINUATION: u64 = 2;
const STEER: u64 = 3;
const INLINE_STEP_FORMAT: u8 = 6;
const INLINE_CONTINUATION_FORMAT: u8 = 7;
const LARGE_AT: u64 = 2;
const LARGE_BYTES: usize = 2 * VALUE_INLINE_BYTES;
const FIRST_WRITABLE: u8 = 8;
const HEAD: &str = "nanocode_durable_state";
const FORMAT: &str = "format";

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
    revision: u64,
    payload: String,
    records: BTreeMap<String, String>,
    operations: Vec<String>,
    steers: Vec<String>,
}

fn versions() -> Vec<String> {
    JournalState::state_formats()
        .into_iter()
        .filter(|(_, release)| release.is_some())
        .map(|(format, _)| format.to_string())
        .collect()
}

fn failed(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn digest(text: &str) -> String {
    blake3(text.as_bytes()).to_hex().as_str().to_owned()
}

struct Captured {
    store: MemoryStore,
    records: BTreeMap<String, String>,
}

impl StateStore for Captured {
    fn read_record<'a>(
        &'a mut self,
        state_id: &'a str,
        key: &'a str,
    ) -> StoreFuture<'a, Result<Option<String>, StoreError>> {
        Box::pin(async move {
            let stored = self.store.read_record(state_id, key).await?;
            Ok(stored.or_else(|| self.records.get(key).cloned()))
        })
    }

    fn read_records<'a>(
        &'a mut self,
        state_id: &'a str,
        keys: &'a [String],
    ) -> StoreFuture<'a, Result<Vec<Option<String>>, StoreError>> {
        Box::pin(async move {
            let stored = self.store.read_records(state_id, keys).await?;
            Ok(stored
                .into_iter()
                .zip(keys)
                .map(|(value, key)| value.or_else(|| self.records.get(key).cloned()))
                .collect())
        })
    }

    fn peek<'a>(
        &'a mut self,
        state_id: &'a str,
    ) -> StoreFuture<'a, Result<StoredState, StoreError>> {
        self.store.peek(state_id)
    }

    fn acquire<'a>(
        &'a mut self,
        state_id: &'a str,
        owner_id: OwnerId,
    ) -> StoreFuture<'a, Result<OwnedState, StoreError>> {
        self.store.acquire(state_id, owner_id)
    }

    fn replace<'a>(
        &'a mut self,
        state_id: &'a str,
        owner: &'a OwnerToken,
        expected_revision: u64,
        payload: &'a str,
        records: &'a [StoreRecord],
    ) -> StoreFuture<'a, Result<u64, StoreError>> {
        self.records.extend(
            records
                .iter()
                .map(|record| (record.key.clone(), record.value.to_string())),
        );
        self.store
            .replace(state_id, owner, expected_revision, payload, records)
    }

    fn put_records<'a>(
        &'a mut self,
        _state_id: &'a str,
        records: &'a [StoreRecord],
    ) -> StoreFuture<'a, Result<bool, StoreError>> {
        self.records.extend(
            records
                .iter()
                .map(|record| (record.key.clone(), record.value.to_string())),
        );
        Box::pin(async { Ok(true) })
    }
}

struct Frozen<'f> {
    fixture: &'f Fixture,
}

impl Frozen<'_> {
    fn refused<'a, T: 'a>() -> StoreFuture<'a, Result<T, StoreError>> {
        Box::pin(async {
            Err(StoreError::Backend(
                "a golden fixture is read, never written".to_owned(),
            ))
        })
    }
}

impl StateStore for Frozen<'_> {
    fn read_record<'a>(
        &'a mut self,
        _state_id: &'a str,
        key: &'a str,
    ) -> StoreFuture<'a, Result<Option<String>, StoreError>> {
        let value = self.fixture.records.get(key).cloned();
        Box::pin(async move { Ok(value) })
    }

    fn read_records<'a>(
        &'a mut self,
        _state_id: &'a str,
        keys: &'a [String],
    ) -> StoreFuture<'a, Result<Vec<Option<String>>, StoreError>> {
        let values = keys
            .iter()
            .map(|key| self.fixture.records.get(key).cloned())
            .collect();
        Box::pin(async move { Ok(values) })
    }

    fn peek<'a>(
        &'a mut self,
        _state_id: &'a str,
    ) -> StoreFuture<'a, Result<StoredState, StoreError>> {
        let stored = StoredState {
            revision: self.fixture.revision,
            payload: Some(self.fixture.payload.clone()),
        };
        Box::pin(async move { Ok(stored) })
    }

    fn acquire<'a>(
        &'a mut self,
        _state_id: &'a str,
        _owner_id: OwnerId,
    ) -> StoreFuture<'a, Result<OwnedState, StoreError>> {
        Self::refused()
    }

    fn replace<'a>(
        &'a mut self,
        _state_id: &'a str,
        _owner: &'a OwnerToken,
        _expected_revision: u64,
        _payload: &'a str,
        _records: &'a [StoreRecord],
    ) -> StoreFuture<'a, Result<u64, StoreError>> {
        Self::refused()
    }

    fn put_records<'a>(
        &'a mut self,
        _state_id: &'a str,
        _records: &'a [StoreRecord],
    ) -> StoreFuture<'a, Result<bool, StoreError>> {
        Self::refused()
    }
}

struct Writer {
    store: Captured,
    owner: OwnerToken,
    journal: JournalState,
    operations: Vec<String>,
    steers: Vec<String>,
}

impl Writer {
    async fn write(&mut self, transition: Transition) -> Result<(), String> {
        let held = self.journal.revision();
        self.journal
            .apply_transition(held + 1, transition)
            .map_err(failed)?;
        self.journal.seal_receipts().map_err(failed)?;
        let records = self.journal.stage_records();
        let payload = self
            .journal
            .checkpoint_payload::<()>(None)
            .map_err(failed)?;
        let landed = self
            .store
            .replace(STATE, &self.owner, held, &payload, &records)
            .await
            .map_err(failed)?;
        if landed != held + 1 {
            return Err(format!("a replace at revision {held} landed at {landed}"));
        }
        Ok(())
    }

    async fn fixture(&mut self) -> Result<Fixture, String> {
        let stored = self.store.peek(STATE).await.map_err(failed)?;
        Ok(Fixture {
            revision: stored.revision,
            payload: stored.payload.ok_or("the written state has no head")?,
            records: self.store.records.clone(),
            operations: self.operations.clone(),
            steers: self.steers.clone(),
        })
    }
}

fn encoded(text: String) -> Result<EncodedPayload, String> {
    EncodedPayload::encode(&text).map_err(failed)
}

fn operation_text(number: u64, label: &str, target: u8) -> String {
    let text = format!("{label} {number}");
    if target < FIRST_WRITABLE {
        text + " " + &filler(number, label, EncodedPayload::SHARED_BYTES_MIN)
    } else {
        text
    }
}

const fn first_kind(target: u8) -> u64 {
    match target {
        INLINE_STEP_FORMAT => STEP,
        INLINE_CONTINUATION_FORMAT => CONTINUATION,
        _ => 0,
    }
}

async fn turn(
    writer: &mut Writer,
    number: u64,
    target: u8,
    kept: &mut Option<Fixture>,
) -> Result<(), String> {
    let operation_id = format!("op-{number}");
    writer.operations.push(operation_id.clone());
    let mut transitions = vec![Transition::OperationAccepted {
        operation_id: operation_id.clone(),
        input: encoded(operation_text(number, "input", target))?,
    }];
    match (number + first_kind(target)) % KINDS {
        STEP => {
            let step_id = format!("step-{number}");
            transitions.push(Transition::StepStarted {
                operation_id: operation_id.clone(),
                step_id: step_id.clone(),
                kind: "tool".to_owned(),
                input: encoded(format!("step input {number}"))?,
            });
            transitions.push(Transition::StepCompleted {
                operation_id: operation_id.clone(),
                step_id,
                output: encoded(format!("step output {number}"))?,
            });
        }
        CONTINUATION => transitions.push(Transition::ExecutionAdvanced {
            operation_id: operation_id.clone(),
            continuation: encoded(format!("continuation {number}"))?,
        }),
        STEER => {
            let message_id = format!("steer-{number}");
            writer.steers.push(message_id.clone());
            transitions.push(Transition::SteerAccepted {
                message_id: Some(message_id),
                operation_id: operation_id.clone(),
                steer_index: 1,
                accepted_after_model_call_index: 0,
                input: encoded(format!("steer {number}"))?,
                input_key: Some(format!("steer-input-{number}")),
            });
            transitions.push(Transition::SteerWithdrawn {
                operation_id: operation_id.clone(),
                steer_index: 1,
            });
        }
        _ => {}
    }
    let output = if number == LARGE_AT {
        filler(number, "golden durability_state output", LARGE_BYTES)
    } else {
        operation_text(number, "output", target)
    };
    transitions.push(Transition::OperationCompleted {
        operation_id,
        checkpoint: encoded(format!("checkpoint {number}"))?,
        output: encoded(output)?,
    });
    for transition in transitions {
        writer.write(transition).await?;
        if writer.journal.format() == target {
            *kept = Some(writer.fixture().await?);
        }
    }
    Ok(())
}

async fn written(target: u8) -> Result<Vec<u8>, String> {
    let mut store = Captured {
        store: MemoryStore::new().map_err(failed)?,
        records: BTreeMap::new(),
    };
    let owner = store
        .acquire(STATE, OwnerId::new())
        .await
        .map_err(failed)?
        .owner;
    let mut writer = Writer {
        store,
        owner,
        journal: JournalState::default(),
        operations: Vec::new(),
        steers: Vec::new(),
    };
    if target >= FIRST_WRITABLE {
        writer.journal.write_format(target).map_err(failed)?;
    }
    let mut kept = None;
    for number in 0..TURNS {
        turn(&mut writer, number, target, &mut kept).await?;
        if kept.is_some() && (writer.journal.format() != target || number + 1 >= TURNS_KEPT) {
            break;
        }
    }
    let fixture = kept.ok_or_else(|| format!("{TURNS} turns never wrote state format {target}"))?;
    serde_json::to_vec(&fixture).map_err(failed)
}

fn write(version: &str) -> Result<Vec<u8>, String> {
    let target: u8 = version.parse().map_err(failed)?;
    run("golden durability_state write", written(target))
}

fn payloads(operation: &OperationState) -> Vec<(String, EncodedPayload)> {
    let mut payloads = vec![("input".to_owned(), operation.input.clone())];
    match &operation.status {
        OperationStatus::Completed { checkpoint, output } => {
            payloads.push(("checkpoint".to_owned(), checkpoint.clone()));
            payloads.push(("output".to_owned(), output.clone()));
        }
        OperationStatus::Failed { checkpoint, .. }
        | OperationStatus::Cancelled {
            checkpoint: Some(checkpoint),
        } => payloads.push(("checkpoint".to_owned(), checkpoint.clone())),
        OperationStatus::Pending | OperationStatus::Cancelled { checkpoint: None } => {}
    }
    if let Some(continuation) = &operation.continuation {
        payloads.push(("continuation".to_owned(), continuation.clone()));
    }
    for (step_id, step) in &operation.steps {
        payloads.push((format!("step {step_id} input"), step.input.clone()));
        if let StepStatus::Completed(output) = &step.status {
            payloads.push((format!("step {step_id} output"), output.clone()));
        }
    }
    for (index, steer) in operation.steers.iter().enumerate() {
        payloads.push((format!("steer {index} input"), steer.input.clone()));
    }
    payloads
}

async fn seen(version: &str, bytes: &[u8]) -> Result<String, String> {
    let fixture: Fixture = serde_json::from_slice(bytes).map_err(failed)?;
    let mut store = Frozen { fixture: &fixture };
    let retained: RetainedCheckpoint<serde_json::Value> =
        serde_json::from_str(&fixture.payload).map_err(failed)?;
    let mut state =
        JournalState::from_checkpoint(fixture.revision, retained.nanocode_durable_state)
            .map_err(failed)?;
    let stored: serde_json::Value = serde_json::from_str(&fixture.payload).map_err(failed)?;
    let stored = &stored[HEAD][FORMAT];
    if stored.as_u64().map(|format| format.to_string()).as_deref() != Some(version) {
        return Err(format!("its head names state format {stored}"));
    }
    let mut lines = vec![
        format!("format {version} opens as {}", state.format()),
        format!("revision {}", state.revision()),
    ];
    let again = state
        .checkpoint_payload(retained.nanocode_session.as_ref())
        .map_err(failed)?;
    lines.push(if again == fixture.payload {
        "reencoded identical".to_owned()
    } else {
        format!("reencoded {}", digest(&again))
    });
    for id in &fixture.operations {
        lines.push(format!(
            "receipt {id} resident {} excluded {}",
            u8::from(state.operation(id).is_some()),
            u8::from(state.receipts_exclude(id))
        ));
    }
    for id in &fixture.steers {
        lines.push(format!(
            "steer {id} excluded {}",
            u8::from(state.receipts_exclude_steer(id))
        ));
    }
    let operations = state
        .operations()
        .iter()
        .map(|(id, operation)| (id.clone(), operation.clone()))
        .collect::<Vec<_>>();
    for (id, operation) in &operations {
        lines.push(format!(
            "operation {id} order {} {}",
            operation.accepted_order(),
            serde_json::to_string(operation).map_err(failed)?
        ));
        for (field, payload) in payloads(operation) {
            let loaded = payload.load(&mut store, STATE).await.map_err(failed)?;
            lines.push(format!(
                "payload {id} {field} {}",
                digest(loaded.json().map_err(failed)?)
            ));
        }
    }
    if let Some(latest) = state.latest_checkpoint().cloned() {
        let loaded = latest.load(&mut store, STATE).await.map_err(failed)?;
        lines.push(format!("latest {}", digest(loaded.json().map_err(failed)?)));
    }
    let mut pages = state.receipt_pages();
    let mut absorbed = 0;
    while !pages.is_empty() {
        let loaded = EncodedPayload::load_many(&pages, &mut store, STATE)
            .await
            .map_err(failed)?;
        absorbed += loaded.len();
        pages = state.absorb_receipt_pages(loaded).map_err(failed)?;
    }
    lines.push(format!("receipt pages {absorbed}"));
    for id in &fixture.operations {
        lines.push(format!(
            "hydrated {id} excluded {}",
            u8::from(state.receipts_exclude(id))
        ));
    }
    Ok(lines.join("\n") + "\n")
}

fn read(version: &str, bytes: &[u8]) -> Result<String, String> {
    run("golden durability_state read", seen(version, bytes))
}

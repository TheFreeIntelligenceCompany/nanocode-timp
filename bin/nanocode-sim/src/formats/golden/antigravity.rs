use std::collections::BTreeMap;

use nanocode_backend_antigravity::AntigravityCheckpointFormat;
use nanocode_digest::blake3;
use nanocode_durability::{
    CheckpointFormat, DurableSession, EncodedPayload, MemoryStore, OwnedState, OwnerId, OwnerToken,
    PayloadReader, StateStore, StoreError, StoreFuture, StoreRecord, StoredState,
};
use serde_json::{Value, json};

use super::{Family, run};

pub(super) const FAMILY: Family = Family {
    name: "antigravity_state",
    versions,
    write,
    read,
};

const V1: &str = "antigravity.v1";
const V2: &str = "antigravity.v2";
const STATE: &str = "golden-antigravity";
const TURNS: u64 = 40;
const ROOT: &str = "root";
const RECORDS: &str = "records";

fn versions() -> Vec<String> {
    vec![V1.to_owned(), V2.to_owned()]
}

fn failed(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn checkpoint() -> Value {
    let mut contents = Vec::new();
    for number in 0..TURNS {
        contents.push(json!({"role": "user", "parts": [{"text": format!("list files {number}")}]}));
        contents.push(json!({"role": "model", "parts": [
            {"text": format!("thinking {number}"), "thought": true},
            {"functionCall": {"id": format!("call-{number}"), "name": "list_dir", "args": {"path": "."}}}
        ]}));
        contents.push(json!({"role": "user", "parts": [
            {"functionResponse": {"id": format!("call-{number}"), "name": "list_dir", "response": {"output": format!("file-{number}.txt")}}}
        ]}));
    }
    json!({"format": V1, "model": "gemini-golden", "contents": contents})
}

fn stored(mut payload: EncodedPayload) -> Result<Vec<u8>, String> {
    let root = payload.key().to_owned();
    let mut records = Vec::new();
    payload.stage(&mut records);
    let records = records
        .into_iter()
        .map(|record| (record.key, record.value.to_string()))
        .collect::<BTreeMap<_, _>>();
    serde_json::to_vec(&json!({ROOT: root, RECORDS: records})).map_err(failed)
}

fn write(version: &str) -> Result<Vec<u8>, String> {
    let payload = match version {
        V1 => EncodedPayload::encode(&checkpoint()),
        V2 => AntigravityCheckpointFormat.encode(checkpoint()),
        other => return Err(format!("no writer writes {other}")),
    }
    .map_err(failed)?;
    stored(payload)
}

struct Seeded {
    store: MemoryStore,
    records: BTreeMap<String, String>,
}

impl Seeded {
    fn seeded(&self, key: &str) -> Option<String> {
        self.records.get(key).cloned()
    }
}

impl StateStore for Seeded {
    fn read_record<'a>(
        &'a mut self,
        state_id: &'a str,
        key: &'a str,
    ) -> StoreFuture<'a, Result<Option<String>, StoreError>> {
        Box::pin(async move {
            let stored = self.store.read_record(state_id, key).await?;
            Ok(stored.or_else(|| self.seeded(key)))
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
                .map(|(value, key)| value.or_else(|| self.seeded(key)))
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
        self.store
            .replace(state_id, owner, expected_revision, payload, records)
    }

    fn put_records<'a>(
        &'a mut self,
        state_id: &'a str,
        records: &'a [StoreRecord],
    ) -> StoreFuture<'a, Result<bool, StoreError>> {
        self.store.put_records(state_id, records)
    }
}

fn digest(text: &str) -> String {
    blake3(text.as_bytes()).to_hex().as_str().to_owned()
}

fn canonical(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys = map.keys().collect::<Vec<_>>();
            keys.sort();
            let body = keys
                .into_iter()
                .map(|key| format!("{}:{}", Value::String(key.clone()), canonical(&map[key])))
                .collect::<Vec<_>>();
            format!("{{{}}}", body.join(","))
        }
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(canonical).collect::<Vec<_>>().join(",")
        ),
        other => other.to_string(),
    }
}

async fn hydrated(bytes: &[u8]) -> Result<(Value, Value), String> {
    let stored: Value = serde_json::from_slice(bytes).map_err(failed)?;
    let root = stored[ROOT]
        .as_str()
        .ok_or("the fixture names no root")?
        .to_owned();
    let records: BTreeMap<String, String> =
        serde_json::from_value(stored[RECORDS].clone()).map_err(failed)?;
    let store = Seeded {
        store: MemoryStore::new().map_err(failed)?,
        records,
    };
    let session = DurableSession::open(store, STATE).await.map_err(failed)?;
    let reader = PayloadReader::from(&session);
    let head: Value = reader
        .load_payload(EncodedPayload::by_key(&root))
        .await
        .and_then(|payload| payload.decode())
        .map_err(failed)?;
    let hydrated = AntigravityCheckpointFormat
        .hydrate(reader, head.clone())
        .await
        .map_err(failed)?;
    Ok((head, hydrated))
}

fn read(version: &str, bytes: &[u8]) -> Result<String, String> {
    let (head, hydrated) = run("golden antigravity read", hydrated(bytes))?;
    if !AntigravityCheckpointFormat.owns(&head) {
        return Err("the antigravity format does not own the head".to_owned());
    }
    let again = stored(
        AntigravityCheckpointFormat
            .encode(hydrated.clone())
            .map_err(failed)?,
    )?;
    let mut lines = vec![
        format!("format {version}"),
        format!("head {}", digest(&canonical(&head))),
        format!("hydrated {}", digest(&canonical(&hydrated))),
        format!(
            "reencoded {}",
            if again == bytes {
                "identical"
            } else {
                "as the current writer's"
            }
        ),
    ];
    for item in AntigravityCheckpointFormat.transcript(&hydrated, &[]) {
        lines.push(format!("transcript {item:?}"));
    }
    Ok(lines.join("\n") + "\n")
}

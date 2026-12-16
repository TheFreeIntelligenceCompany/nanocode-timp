#![expect(
    dead_code,
    reason = "the previous release's schema names every field it decodes, read or not"
)]

use std::collections::{BTreeMap, BTreeSet};

use nanocode_durability_core::EncodedPayload;
use nanocode_sys::base64::STANDARD;
use serde_json::Value;

const STATE_FORMAT: u8 = 4;
const INDEX_STATE_FORMAT: u8 = 10;
const STEER_INDEX_STATE_FORMAT: u8 = 11;
const RECEIPT_PAGE: u64 = 16;
const INDEX_BITS_PER_ID: u64 = 16;
const BYTE_BITS: u64 = 8;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Retained {
    nanocode_durable_state: Checkpoint,
    #[serde(default)]
    nanocode_session: Option<Value>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    format: u8,
    operations: BTreeMap<String, Operation>,
    latest_checkpoint: Option<EncodedPayload>,
    #[serde(default)]
    sealed: Sealed,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Status {
    Pending,
    Completed {
        checkpoint: EncodedPayload,
        output: Value,
    },
    Failed {
        checkpoint: EncodedPayload,
        error: String,
    },
    Cancelled {
        checkpoint: Option<EncodedPayload>,
    },
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum StepStatus {
    EffectPending,
    Completed(Value),
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    kind: String,
    input: Value,
    status: StepStatus,
    attempts: u32,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Steer {
    #[serde(default)]
    message_id: Option<String>,
    input: EncodedPayload,
    accepted_after_model_call_index: u32,
    model_call_index: Option<u32>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SteerReceipt {
    input_key: String,
    index: u32,
    withdrawn: bool,
}

#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SealedSteers {
    count: u32,
    levels: Vec<Vec<EncodedPayload>>,
    #[serde(default)]
    withdrawn: Vec<u32>,
    #[serde(default)]
    bound: Vec<(u32, u32)>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Operation {
    #[serde(default)]
    steer_receipts: BTreeMap<String, SteerReceipt>,
    #[serde(default)]
    continuation: Option<Value>,
    #[serde(default)]
    retired_model_calls: u32,
    retired_steers: u32,
    input: Value,
    status: Status,
    steps: BTreeMap<String, Step>,
    #[serde(default)]
    steers: Vec<Steer>,
    #[serde(default)]
    steered: SealedSteers,
    accepted_order: u64,
}

#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Sealed {
    count: u64,
    through: u64,
    levels: Vec<Vec<EncodedPayload>>,
    #[serde(default)]
    index: Option<Vec<String>>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ReceiptPage {
    #[serde(default)]
    operations: BTreeMap<String, Operation>,
    #[serde(default)]
    pages: Vec<EncodedPayload>,
}

pub(super) struct Read {
    pub(super) format: u8,
    pub(super) operations: u64,
    pub(super) pages: u64,
}

const fn filter_of(position: u64) -> u64 {
    (position / RECEIPT_PAGE + 1).ilog2() as u64
}

fn index_matches(index: &[String], count: u64) -> Result<bool, String> {
    let filters = count.checked_sub(1).map_or(0, |last| filter_of(last) + 1);
    let mut matches = index.len() as u64 == filters;
    for (filter, encoded) in (0_u32..).zip(index) {
        let bits = STANDARD
            .decode(encoded)
            .map_err(|error| format!("a sealed index filter does not decode: {error}"))?;
        let capacity = RECEIPT_PAGE << filter;
        matches &= bits.len() as u64 == capacity * INDEX_BITS_PER_ID / BYTE_BITS;
    }
    Ok(matches)
}

fn checked(checkpoint: &Checkpoint, revision: u64) -> Result<(), String> {
    let sealed = &checkpoint.sealed;
    let empty = sealed.count == 0;
    let format = checkpoint.format;
    if !(format == STATE_FORMAT && empty
        || (STATE_FORMAT + 1..=STEER_INDEX_STATE_FORMAT).contains(&format))
    {
        return Err(format!("unsupported state format {format}"));
    }
    let indexed = match &sealed.index {
        Some(index) => index_matches(index, sealed.count)?,
        None => true,
    };
    if sealed.through > revision
        || sealed.count > sealed.through
        || empty != sealed.levels.iter().all(Vec::is_empty)
        || (format >= INDEX_STATE_FORMAT && !empty) != sealed.index.is_some()
        || !indexed
    {
        return Err("sealed receipts do not match their head".to_owned());
    }
    let mut orders = BTreeSet::new();
    for (operation_id, operation) in &checkpoint.operations {
        if operation.accepted_order <= sealed.through || !orders.insert(operation.accepted_order) {
            return Err(format!(
                "operation {operation_id} has an invalid compacted acceptance order"
            ));
        }
    }
    Ok(())
}

fn pages(
    roots: Vec<EncodedPayload>,
    records: &BTreeMap<String, String>,
) -> Result<(u64, u64), String> {
    let (mut operations, mut read) = (0, 0);
    let mut pending = roots;
    while let Some(page) = pending.pop() {
        let record = records
            .get(page.key())
            .ok_or_else(|| format!("sealed receipt page {} was never written", page.key()))?;
        let loaded = EncodedPayload::from_record(record.as_str().into())
            .map_err(|error| format!("sealed receipt page {}: {error}", page.key()))?;
        let ReceiptPage {
            operations: held,
            pages: children,
        } = loaded
            .decode()
            .map_err(|error| format!("sealed receipt page {}: {error}", page.key()))?;
        if held.is_empty() == children.is_empty() {
            return Err(format!(
                "sealed receipt page {} must hold either receipts or pages",
                page.key()
            ));
        }
        operations += held.len() as u64;
        read += 1;
        pending.extend(children);
    }
    Ok((operations, read))
}

pub(super) fn read(
    payload: &str,
    revision: u64,
    records: &BTreeMap<String, String>,
) -> Result<Read, String> {
    let retained: Retained = serde_json::from_str(payload).map_err(|error| error.to_string())?;
    let checkpoint = retained.nanocode_durable_state;
    checked(&checkpoint, revision)?;
    let roots = checkpoint.sealed.levels.iter().flatten().cloned().collect();
    let (sealed, pages) = pages(roots, records)?;
    if sealed != checkpoint.sealed.count {
        return Err(format!(
            "sealed receipt pages hold {sealed} operations where the head counts {}",
            checkpoint.sealed.count
        ));
    }
    Ok(Read {
        format: checkpoint.format,
        operations: checkpoint.operations.len() as u64 + sealed,
        pages,
    })
}

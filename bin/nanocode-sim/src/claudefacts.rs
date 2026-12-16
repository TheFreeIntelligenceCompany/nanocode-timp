use std::collections::BTreeMap;

use nanocode_durability_core::{Digest, Value as FactValue};
use serde_json::{Value, value::RawValue};

const WIRE_ENVELOPE: [&str; 3] = ["stream", "metadata", "effort_updates"];

pub fn normalized(mut value: Value) -> Value {
    if let Value::Object(fields) = &mut value {
        for field in WIRE_ENVELOPE {
            fields.remove(field);
        }
    }
    let mut stack = vec![&mut value];
    while let Some(value) = stack.pop() {
        match value {
            Value::Object(fields) => {
                fields.remove("cache_control");
                stack.extend(fields.values_mut());
            }
            Value::Array(items) => stack.extend(items.iter_mut()),
            _ => {}
        }
    }
    value
}

pub fn json<'a>(
    value: &'a FactValue,
    digests: &[Digest],
    blobs: &'a BTreeMap<Digest, Box<RawValue>>,
) -> Option<&'a RawValue> {
    match value {
        FactValue::Inline(json) => Some(json),
        FactValue::Blob(blob) => {
            let digest = digests.get(usize::try_from(blob.index()).ok()?)?;
            blobs.get(digest).map(|json| &**json)
        }
    }
}

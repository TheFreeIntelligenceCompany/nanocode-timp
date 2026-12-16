use nanocode_sync::{InOrder, StreamExt};
use serde_json::{Value, json};
use std::future::Future;

const MAX_INFLIGHT_CHUNKS: usize = 8;

#[derive(Debug)]
pub enum ReadError<E> {
    Unreadable(String),
    Changed(&'static str),
    Call(E),
}

impl<E: std::fmt::Display> std::fmt::Display for ReadError<E> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreadable(value) => write!(formatter, "{value}"),
            Self::Changed(value) => write!(formatter, "{value}"),
            Self::Call(value) => std::fmt::Display::fmt(value, formatter),
        }
    }
}

impl<E: std::error::Error> std::error::Error for ReadError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Call(value) => std::error::Error::source(value),
            _ => None,
        }
    }
}

fn parse_chunk<E>(
    outcome: Value,
    expected_offset: usize,
    limit: u64,
    version: &mut Option<(u64, Value)>,
) -> Result<Option<(u64, Vec<u8>)>, ReadError<E>> {
    if outcome["status"] != "completed" {
        return Err(ReadError::Changed("Hand read failed"));
    }
    let output = &outcome["output"];
    if output["success"] != true {
        let refused = output["output"].as_str().unwrap_or("Hand read refused");
        return Err(ReadError::Unreadable(refused.into()));
    }
    let piece = &output["structured_result"];
    if piece["exists"] == false {
        return match version {
            None => Ok(None),
            Some(_) => Err(ReadError::Changed("file removed while reading")),
        };
    }
    if piece["link"].is_string() {
        return Err(ReadError::Unreadable(
            "symbolic links are not followed".into(),
        ));
    }
    let size = piece["size"]
        .as_u64()
        .ok_or(ReadError::Changed("missing size"))?;
    if size > limit {
        return Err(ReadError::Unreadable("file too large".into()));
    }
    let current = (size, piece["modified_ns"].clone());
    if *version.get_or_insert_with(|| current.clone()) != current {
        return Err(ReadError::Changed("file changed while reading"));
    }
    if piece["offset"] != expected_offset {
        return Err(ReadError::Changed("unexpected offset"));
    }
    let data = nanocode_sys::base64::STANDARD
        .decode(piece["data"].as_str().unwrap_or_default())
        .map_err(|_| ReadError::Changed("chunk is not base64"))?;
    if data.is_empty() && expected_offset as u64 != size {
        return Err(ReadError::Changed("file changed while reading"));
    }
    Ok(Some((size, data)))
}

pub async fn read_whole<E, F, Fut>(
    path: &str,
    chunk: u64,
    limit: u64,
    mut read: F,
) -> Result<Option<Vec<u8>>, ReadError<E>>
where
    F: FnMut(Value) -> Fut,
    Fut: Future<Output = Result<Value, E>>,
{
    let mut version = None;
    let first_input = json!({"path": path, "offset": 0, "length": chunk});
    let first_outcome = read(first_input).await.map_err(ReadError::Call)?;
    let Some((size, first_data)) = parse_chunk(first_outcome, 0, limit, &mut version)? else {
        return Ok(None);
    };
    if first_data.len() as u64 > size {
        return Err(ReadError::Changed("file changed while reading"));
    }
    if first_data.len() as u64 == size {
        return Ok(Some(first_data));
    }
    let total =
        usize::try_from(size).map_err(|_| ReadError::Unreadable("file too large".into()))?;
    let mut bytes = Vec::with_capacity(total);
    bytes.extend_from_slice(&first_data);
    let stride = first_data.len() as u64;
    let mut next_offset = stride;
    let mut inflight = InOrder::new();
    while next_offset < size && inflight.len() < MAX_INFLIGHT_CHUNKS {
        let len = chunk.min(size - next_offset);
        let input = json!({"path": path, "offset": next_offset, "length": len});
        inflight.push(read(input));
        next_offset = next_offset.saturating_add(stride);
    }
    while let Some(result) = inflight.next().await {
        let outcome = result.map_err(ReadError::Call)?;
        let Some((chunk_size, data)) = parse_chunk(outcome, bytes.len(), limit, &mut version)?
        else {
            return Err(ReadError::Changed("file removed while reading"));
        };
        bytes.extend_from_slice(&data);
        if bytes.len() as u64 > chunk_size {
            return Err(ReadError::Changed("file changed while reading"));
        }
        if bytes.len() as u64 == chunk_size {
            return Ok(Some(bytes));
        }
        if (data.len() as u64) < stride && !inflight.is_empty() {
            inflight = InOrder::new();
            next_offset = bytes.len() as u64;
        }
        while next_offset < chunk_size && inflight.len() < MAX_INFLIGHT_CHUNKS {
            let len = chunk.min(chunk_size - next_offset);
            let input = json!({"path": path, "offset": next_offset, "length": len});
            inflight.push(read(input));
            next_offset = next_offset.saturating_add(stride);
        }
    }
    if bytes.len() as u64 == size {
        Ok(Some(bytes))
    } else {
        Err(ReadError::Changed("file changed while reading"))
    }
}

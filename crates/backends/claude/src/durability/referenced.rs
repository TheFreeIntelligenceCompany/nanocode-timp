use nanocode_durability_core::{ContentRef, Digest, EncodedPayload};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{ContentBlock, MessageResponse, Role, StopReason, Usage};

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Referenced {
    pub(crate) id: String,
    pub(crate) role: Role,
    pub(crate) model: String,
    #[serde(default)]
    pub(crate) stop_reason: Option<StopReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) stop_details: Option<Value>,
    pub(crate) usage: Usage,
    #[serde(default)]
    pub(crate) container: Option<Value>,
    pub(crate) calls: Vec<ReferencedCall>,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct ReferencedCall {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) block: u32,
}

impl Referenced {
    pub(crate) fn of(response: &MessageResponse) -> Self {
        let calls = (0_u32..)
            .zip(&response.content)
            .filter_map(|(block, content)| match content {
                ContentBlock::ToolUse { id, name, .. } => Some(ReferencedCall {
                    id: id.clone(),
                    name: name.clone(),
                    block,
                }),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(
            calls.len() <= response.content.len(),
            "a response names at most one call per block"
        );
        Self {
            id: response.id.clone(),
            role: response.role,
            model: response.model.clone(),
            stop_reason: response.stop_reason,
            stop_details: response.stop_details.clone(),
            usage: response.usage.clone(),
            container: response.container.clone(),
            calls,
        }
    }
}

pub(crate) fn content_ref(record: &EncodedPayload) -> nanocode_durability_core::Result<ContentRef> {
    let json = record.json()?;
    let content = ContentRef::Record {
        key: record.key().to_owned(),
        bytes: json.len() as u64,
        digest: Digest::of(json.as_bytes()),
    };
    assert!(!record.key().is_empty(), "an owner record has a key");
    Ok(content)
}

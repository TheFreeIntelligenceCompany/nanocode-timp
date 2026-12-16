use crate::fold::PiDecision;
use crate::types::{PiContent, PiModelResponse};
use nanocode_gatelog::{Block, Status};
use nanocode_gates::{Decided, Extract, Extracted, Intended, Summarized};
use serde_json::value::RawValue;

pub struct PiExtract {
    tools: Vec<String>,
}

impl PiExtract {
    #[must_use]
    pub fn new(mut tools: Vec<String>) -> Self {
        for name in crate::tools::HAND_TOOLS {
            if !tools.iter().any(|existing| existing == name) {
                tools.push((*name).to_owned());
            }
        }
        Self { tools }
    }

    fn tool_index(&self, name: &str) -> Option<u16> {
        self.tools
            .iter()
            .position(|entry| entry == name)
            .and_then(|pos| u16::try_from(pos).ok())
    }
}

impl Extract for PiExtract {
    fn decided(&self, decision: &RawValue) -> Decided {
        match serde_json::from_str::<PiDecision>(decision.get()) {
            Ok(PiDecision::Template(_)) => Decided::Template,
            Ok(PiDecision::Compacting { .. }) => Decided::Compaction,
            Ok(
                PiDecision::TurnStarted { .. }
                | PiDecision::UserMessage { .. }
                | PiDecision::Compacted { .. }
                | PiDecision::TurnFinished { .. }
                | PiDecision::CacheState { .. }
                | PiDecision::Settings { .. },
            ) => Decided::Turn,
            Err(_) => Decided::Template,
        }
    }

    fn compaction(&self, decision: &RawValue, response: &RawValue) -> Result<Vec<u8>, String> {
        serde_json::to_vec(&(decision, response))
            .map_err(|error| format!("a Pi compaction cannot be encoded: {error}"))
    }

    fn summary(&self, bytes: &[u8]) -> Result<Summarized, String> {
        let (decision, response) = serde_json::from_slice(bytes)
            .map_err(|error| format!("a Pi compaction cannot be read: {error}"))?;
        Ok(Summarized { decision, response })
    }

    fn blocks(&self, response: &RawValue) -> Result<Extracted, String> {
        let decoded: PiModelResponse = serde_json::from_str(response.get())
            .map_err(|error| format!("a pi reply does not decode: {error}"))?;
        let mut blocks = Vec::with_capacity(decoded.content.len() + 1);
        blocks.push(Block::Native(response.get().as_bytes().to_vec()));
        for item in &decoded.content {
            if let PiContent::ToolCall {
                id,
                name,
                arguments,
            } = item
                && let Some(tool) = self.tool_index(name)
            {
                let input = serde_json::to_vec(arguments).map_err(|error| error.to_string())?;
                blocks.push(Block::ToolUse {
                    id: id.clone(),
                    tool: u64::from(tool),
                    input,
                });
            }
        }
        Ok(Extracted {
            blocks,
            cost: decoded.usage.output_tokens,
            retrievable: false,
        })
    }

    fn response(&self, blocks: &[Block]) -> Result<Box<RawValue>, String> {
        let Some(Block::Native(raw)) = blocks.first() else {
            return Err("a pi reply starts with its raw payload".to_owned());
        };
        let text = std::str::from_utf8(raw).map_err(|error| error.to_string())?;
        RawValue::from_string(text.to_owned()).map_err(|error| error.to_string())
    }

    fn intended(&self, blocks: &[Block], block: usize) -> Option<Intended> {
        let Block::ToolUse { tool, .. } = blocks.get(block)? else {
            return None;
        };
        Some(Intended {
            tool: self.tools.get(usize::try_from(*tool).ok()?)?.clone(),
            block: u32::try_from(block.checked_sub(1)?).ok()?,
        })
    }

    fn tools(&self) -> Option<&[String]> {
        Some(&self.tools)
    }

    fn result(&self, output: &RawValue) -> Result<(Status, Vec<u8>), String> {
        let value: serde_json::Value =
            serde_json::from_str(output.get()).map_err(|error| error.to_string())?;
        let status = if value
            .get("is_error")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            Status::Error
        } else {
            Status::Ok
        };
        Ok((status, output.get().as_bytes().to_vec()))
    }
}

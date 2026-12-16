use nanocode_agent_core::{
    ClaudeModel, Lineage, ModelSelection, Origin, SessionCheckpoint, Thinking,
};

use super::Family;

pub(super) const FAMILY: Family = Family {
    name: "session_checkpoint",
    versions,
    write,
    read,
};

const VERSION: &str = "nanocode-session-checkpoint/1";
const ROOT: &str = "golden-root";
const SESSION: &str = "golden-child";

fn versions() -> Vec<String> {
    vec![VERSION.to_owned()]
}

fn failed(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn write(version: &str) -> Result<Vec<u8>, String> {
    if version != VERSION {
        return Err(format!("no writer writes session checkpoint {version}"));
    }
    let model = ModelSelection::Claude(ClaudeModel::Sonnet55);
    let thinking = Thinking::High;
    let root = Lineage::root(ROOT);
    let checkpoint = SessionCheckpoint::native(
        SESSION,
        model,
        thinking,
        Lineage::child_of(&root, ROOT, Origin::Subagent),
        "golden-conversation",
        Some("golden-turn".to_owned()),
        true,
        serde_json::json!({
            "cursor": 3,
            "messages": [{"role": "user", "text": "first\nsecond"}],
            "nested": {"b": 1, "a": [true, null, 1.5, -2]}
        }),
    );
    checkpoint.to_json().map(String::into_bytes).map_err(failed)
}

fn read(version: &str, bytes: &[u8]) -> Result<String, String> {
    let text = std::str::from_utf8(bytes).map_err(failed)?;
    let checkpoint = SessionCheckpoint::from_json(text).map_err(failed)?;
    let again = checkpoint.to_json().map_err(failed)?;
    let payload: serde_json::Value = checkpoint.payload().decode().map_err(failed)?;
    Ok(format!(
        "format {version}\nreencoded {}\nsession {}\nfamily {:?}\nmodel {:?}\nthinking {}\nreasoning_mode {:?}\nservice_tier {:?}\nlineage {:?}\nconversation {}\nturn {:?}\nhas_conversation {}\npayload {payload}\n",
        if again == text {
            "identical"
        } else {
            "changed"
        },
        checkpoint.session_id(),
        checkpoint.family(),
        checkpoint.model(),
        checkpoint.thinking().as_str(),
        checkpoint.reasoning_mode(),
        checkpoint.service_tier(),
        checkpoint.lineage(),
        checkpoint.conversation_id(),
        checkpoint.turn_id(),
        checkpoint.has_conversation(),
    ))
}

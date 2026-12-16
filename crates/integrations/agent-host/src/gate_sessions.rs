use std::sync::Arc;

use nanocode_durability::StoreError;
use nanocode_gatelog::{AtRisk, Codec, Dictionary, LEVEL_MIN, Level, Session, ThinkingRetention};
use nanocode_gates::{Extract, GateConfig, GateFacts, GateStateStore, Policy, SharedGates, Window};
use nanocode_tool_host::effects::{EffectClass, Effects};

const RESENT_TURNS: u64 = 1;

const LEVEL: Level = match Level::new(LEVEL_MIN) {
    Some(level) => level,
    None => panic!("the minimum zstd level is a level"),
};

pub(crate) const POLICY: Policy = Policy {
    codec: Codec::Zstd {
        level: LEVEL,
        dictionary: Dictionary::GATELOG_V1,
    },
    at_risk: AtRisk::STANDARD,
    seen: Window::Turns(RESENT_TURNS),
    thinking: ThinkingRetention::Session,
};

pub(crate) struct Builtin(pub(crate) Effects);

impl nanocode_gates::Tools for Builtin {
    fn effect(&self, tool: &str) -> EffectClass {
        self.0.of(tool)
    }
}

#[derive(Clone)]
pub struct GateLogs {
    gates: SharedGates,
    facts: Arc<GateFacts>,
}

impl GateLogs {
    pub async fn holds(&self, session_id: &str) -> Result<bool, StoreError> {
        Ok(self.gates.tip(&Session::new(session_id)).await?.is_some())
    }

    #[must_use]
    pub const fn facts(&self) -> &Arc<GateFacts> {
        &self.facts
    }
}

pub fn gate_sessions(gates: SharedGates, extract: Arc<dyn Extract>) -> (GateStateStore, GateLogs) {
    let facts = Arc::new(GateFacts::new(GateConfig {
        store: Arc::clone(&gates),
        policy: POLICY,
        extract,
        tools: Arc::new(Builtin(Effects::builtin())),
        workspace: None,
    }));
    (
        GateStateStore::new(Arc::clone(&facts)),
        GateLogs { gates, facts },
    )
}

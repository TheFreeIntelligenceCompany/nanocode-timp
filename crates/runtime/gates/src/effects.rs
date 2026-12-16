use std::sync::Arc;

use nanocode_gatelog::Key;
use nanocode_tool_contracts::{EffectKey, ToolOutput};
use nanocode_tool_host::effects::{EffectCall, EffectClass, EffectGate, RecordClass, Recovered};
use nanocode_tool_host::embedded::HostFuture;
use nanocode_workspace_fs::{Manifest, Store};

use crate::facts::{GateFactLog, GateFacts};
use crate::roots::GateRoots;

pub trait Tools: Send + Sync {
    fn effect(&self, tool: &str) -> EffectClass;

    fn reads(&self, _tool: &str) -> bool {
        false
    }

    fn viewed(&self, _tool: &str, _input: &[u8]) -> Option<String> {
        None
    }

    fn recover<'a>(
        &'a self,
        _tool: &'a str,
        _key: &'a Key,
    ) -> HostFuture<'a, Result<Recovered, String>> {
        Box::pin(async { Ok(Recovered::Unknown) })
    }
}

pub trait Workspace: Send + Sync {
    fn manifest(&self) -> Manifest;

    fn store(&self) -> &dyn Store;

    fn roots(&self) -> Option<&GateRoots> {
        None
    }
}

pub struct GateEffects {
    log: Arc<GateFactLog>,
}

impl GateEffects {
    #[must_use]
    pub const fn new(log: Arc<GateFactLog>) -> Self {
        Self { log }
    }
}

impl EffectGate for GateEffects {
    fn effect(&self, tool: &str) -> EffectClass {
        self.log.config.tools.effect(tool)
    }

    fn record(&self, tool: &str) -> RecordClass {
        if self.log.config.workspace.is_some() && self.log.config.tools.reads(tool) {
            RecordClass::Reproducible
        } else {
            RecordClass::Recorded
        }
    }

    fn before<'a>(&'a self, call: EffectCall<'a>) -> HostFuture<'a, Result<(), String>> {
        let call_id = call.call_id.to_owned();
        Box::pin(async move {
            self.log
                .apply(Some(call_id))
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn key(&self, call_id: &str) -> Option<EffectKey> {
        self.log.keys.get(call_id)
    }

    fn recover<'a>(
        &'a self,
        tool: &'a str,
        key: &'a EffectKey,
    ) -> HostFuture<'a, Result<Recovered, String>> {
        self.log.config.tools.recover(tool, key)
    }

    fn after<'a>(&'a self, _call_id: &'a str, _output: &'a ToolOutput) -> HostFuture<'a, ()> {
        Box::pin(async {})
    }
}

impl EffectGate for GateFacts {
    fn effect(&self, tool: &str) -> EffectClass {
        self.config().tools.effect(tool)
    }

    fn record(&self, tool: &str) -> RecordClass {
        if self.config().workspace.is_some() && self.config().tools.reads(tool) {
            RecordClass::Reproducible
        } else {
            RecordClass::Recorded
        }
    }

    fn before<'a>(&'a self, call: EffectCall<'a>) -> HostFuture<'a, Result<(), String>> {
        let call_id = call.call_id.to_owned();
        let log = self.log(call.session_id);
        self.calls
            .insert(call_id.clone(), call.session_id.to_owned());
        Box::pin(async move {
            log.apply(Some(call_id))
                .await
                .map_err(|error| error.to_string())
        })
    }

    fn key(&self, call_id: &str) -> Option<EffectKey> {
        let session = self.calls.get(call_id)?;
        self.log(&session).keys.get(call_id)
    }

    fn recover<'a>(
        &'a self,
        tool: &'a str,
        key: &'a EffectKey,
    ) -> HostFuture<'a, Result<Recovered, String>> {
        self.config().tools.recover(tool, key)
    }

    fn after<'a>(&'a self, call_id: &'a str, _output: &'a ToolOutput) -> HostFuture<'a, ()> {
        self.calls.remove_if(call_id, |_| true);
        Box::pin(async {})
    }
}

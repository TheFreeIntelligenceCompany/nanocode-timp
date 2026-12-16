use std::sync::Arc;

pub use nanocode_code_mode::remote::{Carried, RemoteBarrier};
use nanocode_sync::OnceCell;
use nanocode_tool_contracts::{CellGate, ToolCallFuture};
use nanocode_tools::{EffectKey, ToolContext, ToolInput, ToolOutput};
pub use nanocode_types_core::turn_types::{EffectClass, Effects};

use crate::embedded::HostFuture;

pub struct EffectCall<'a> {
    pub call_id: &'a str,
    pub effect: EffectClass,
    pub input: &'a ToolInput,
    pub session_id: &'a str,
    pub tool: &'a str,
    pub turn_id: Option<&'a str>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RecordClass {
    Reproducible,
    #[default]
    Recorded,
}

pub enum Recovered {
    Output(ToolOutput),
    NotDispatched,
    Unknown,
}

pub trait EffectGate: Send + Sync + 'static {
    fn effect(&self, tool: &str) -> EffectClass;

    fn record(&self, _tool: &str) -> RecordClass {
        RecordClass::Recorded
    }

    fn before<'a>(&'a self, call: EffectCall<'a>) -> HostFuture<'a, Result<(), String>>;

    fn key(&self, _call_id: &str) -> Option<EffectKey> {
        None
    }

    fn recover<'a>(
        &'a self,
        _tool: &'a str,
        _key: &'a EffectKey,
    ) -> HostFuture<'a, Result<Recovered, String>> {
        Box::pin(async { Ok(Recovered::Unknown) })
    }

    fn after<'a>(&'a self, call_id: &'a str, output: &'a ToolOutput) -> HostFuture<'a, ()>;

    fn settle(&self) -> HostFuture<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn abandon<'a>(
        &'a self,
        _call_id: &'a str,
    ) -> HostFuture<'a, Result<Option<ToolOutput>, String>> {
        Box::pin(async { Ok(None) })
    }
}

pub(crate) async fn gated<'c, E, F>(
    gate: Option<&Arc<dyn EffectGate>>,
    tool: &str,
    input: ToolInput,
    context: ToolContext<'c>,
    run: impl FnOnce(ToolInput, ToolContext<'c>) -> F,
) -> Result<ToolOutput, E>
where
    F: Future<Output = Result<ToolOutput, E>>,
{
    let Some(gate) = gate else {
        return run(input, context).await;
    };
    if !gate.effect(tool).needs_row() {
        if let Err(error) = gate.settle().await {
            return Ok(ToolOutput::error(format!(
                "tool `{tool}` was not run because the turn log could not be saved: {error}"
            )));
        }
        return run(input, context).await;
    }
    let recorded = gate
        .before(EffectCall {
            call_id: context.call_id(),
            effect: EffectClass::External,
            input: &input,
            session_id: context.session_id(),
            tool,
            turn_id: context.turn_id(),
        })
        .await;
    if let Err(error) = recorded {
        return Ok(ToolOutput::error(format!(
            "tool `{tool}` was not run because its call could not be recorded durably: {error}"
        )));
    }
    let context = context.with_effect_key(gate.key(context.call_id()));
    let output = run(input, context).await?;
    gate.after(context.call_id(), &output).await;
    Ok(output)
}

const EXEC: &str = "exec";

pub(crate) async fn ended<E>(
    deferred: Option<&Deferred>,
    execution: &Result<crate::embedded::CodeModeExecution, E>,
) {
    if let Some(deferred) = deferred {
        deferred
            .ended(execution.as_ref().is_ok_and(|execution| execution.success))
            .await;
    }
}

pub(crate) struct Deferred {
    gate: Arc<dyn EffectGate>,
    call_id: String,
    session_id: String,
    turn_id: Option<String>,
    source: String,
    gated: OnceCell<()>,
}

impl Deferred {
    pub(crate) fn new(
        gate: Option<&Arc<dyn EffectGate>>,
        context: ToolContext<'_>,
        source: &str,
    ) -> Option<Arc<Self>> {
        if context.cell_gate().is_some() || crate::sim::mutated(crate::sim::Mutation::CellsUngated)
        {
            return None;
        }
        let gate = gate.filter(|gate| gate.effect(EXEC).needs_row())?;
        Some(Arc::new(Self {
            gate: Arc::clone(gate),
            call_id: context.call_id().to_owned(),
            session_id: context.session_id().to_owned(),
            turn_id: context.turn_id().map(str::to_owned),
            source: source.to_owned(),
            gated: OnceCell::new(),
        }))
    }

    pub(crate) fn hook(self: &Arc<Self>) -> Arc<dyn CellGate> {
        Arc::clone(self) as Arc<dyn CellGate>
    }

    pub(crate) async fn ended(&self, success: bool) {
        if !self.gated.initialized() {
            return;
        }
        let output = if success {
            ToolOutput::text(String::new())
        } else {
            ToolOutput::error(String::new())
        };
        self.gate.after(&self.call_id, &output).await;
    }
}

impl CellGate for Deferred {
    fn needs_row(&self, tool: &str) -> bool {
        self.gate.effect(tool).needs_row()
    }

    fn gated(&self) -> bool {
        self.gated.initialized()
    }

    fn gate(&self) -> ToolCallFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.gated
                .get_or_try_init(|| async {
                    let input = ToolInput::Freeform(self.source.clone());
                    self.gate
                        .before(EffectCall {
                            call_id: &self.call_id,
                            effect: EffectClass::External,
                            input: &input,
                            session_id: &self.session_id,
                            tool: EXEC,
                            turn_id: self.turn_id.as_deref(),
                        })
                        .await
                })
                .await
                .map(|()| ())
        })
    }
}

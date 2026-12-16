use nanocode_sync::Atom;
use nanocode_tool_contracts::{ToolContext, ToolOutput, ToolOutputContent, ToolProcessTraceWire};
use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::sync::{Arc, LazyLock, Weak};

use serde_json::Value;

use crate::embedded::{HostFuture, NestedToolCall};

pub struct CodeModeToolObservation<'a> {
    pub call: &'a NestedToolCall,
    pub process_trace: Option<&'a ToolProcessTraceWire>,
}

pub trait CodeModeToolset: Send + Sync {
    fn nested_tool_metadata(&self) -> Vec<Value>;

    fn shared_nested_tool_metadata(&self) -> Arc<[Arc<Value>]> {
        shared_tool_metadata(self.nested_tool_metadata())
    }

    fn execute_nested<'a>(
        &'a self,
        name: &'a str,
        input: Value,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, ToolOutput>;

    fn execute_host_nested<'a>(
        &'a self,
        name: &'a str,
        input: Value,
        context: ToolContext<'a>,
    ) -> HostFuture<'a, ToolOutput> {
        self.execute_nested(name, input, context)
    }

    fn recover_nested<'a>(
        &'a self,
        _name: &'a str,
        _input: Value,
        _context: ToolContext<'a>,
    ) -> Option<HostFuture<'a, Option<ToolOutput>>> {
        None
    }

    fn cell_observed(&self, _origin_call_id: &str, _observed: bool) {}

    fn append_observation_content(
        &self,
        _calls: &[CodeModeToolObservation<'_>],
        _content: &mut Vec<ToolOutputContent>,
    ) {
    }

    fn session_notices(&self, _session_id: &str) -> Vec<String> {
        Vec::new()
    }

    fn running_output<'a>(&'a self, _call_id: &'a str) -> HostFuture<'a, Option<String>> {
        Box::pin(std::future::ready(None))
    }

    fn returns_within(&self, _name: &str, _input: &Value) -> Option<std::time::Duration> {
        None
    }

    fn session_notice<'a>(&'a self, _session_id: &'a str) -> HostFuture<'a, ()> {
        Box::pin(std::future::pending())
    }

    fn session_busy(&self, _session_id: &str) -> bool {
        false
    }
}

type Entries = HashMap<u64, Vec<Weak<Value>>>;

static ENTRIES: LazyLock<(RandomState, Atom<Entries>)> = LazyLock::new(Default::default);

fn live_entry(entries: &Entries, digest: u64, tool: &Value) -> Option<Arc<Value>> {
    entries
        .get(&digest)?
        .iter()
        .filter_map(Weak::upgrade)
        .find(|entry| **entry == *tool)
}

pub fn shared_tool_metadata(tools: impl IntoIterator<Item = Value>) -> Arc<[Arc<Value>]> {
    let (state, entries) = &*ENTRIES;
    let tools = tools
        .into_iter()
        .map(|tool| (state.hash_one(&tool), tool))
        .collect::<Vec<_>>();
    let found = entries.read(|entries| {
        tools
            .iter()
            .map(|(digest, tool)| {
                if crate::sim::mutated(crate::sim::Mutation::UnsharedToolMetadata) {
                    return None;
                }
                live_entry(entries, *digest, tool)
            })
            .collect::<Vec<_>>()
    });
    let mut built = Vec::new();
    let mut shared = Vec::with_capacity(tools.len());
    for ((digest, tool), entry) in tools.into_iter().zip(found) {
        if let Some(entry) = entry {
            shared.push(entry);
        } else {
            built.push((shared.len(), digest));
            shared.push(Arc::new(tool));
        }
    }
    if built.is_empty() {
        return shared.into();
    }
    let earlier = entries.update(|entries| {
        entries.retain(|_, live| {
            live.retain(|entry| entry.strong_count() > 0);
            !live.is_empty()
        });
        built
            .iter()
            .map(|&(index, digest)| {
                let entry = &shared[index];
                let earlier = live_entry(entries, digest, entry)
                    .filter(|_| !crate::sim::mutated(crate::sim::Mutation::UnsharedToolMetadata));
                if earlier.is_none() {
                    entries
                        .entry(digest)
                        .or_default()
                        .push(Arc::downgrade(entry));
                }
                earlier
            })
            .collect::<Vec<_>>()
    });
    for ((index, _), earlier) in built.into_iter().zip(earlier) {
        if let Some(earlier) = earlier {
            shared[index] = earlier;
        }
    }
    shared.into()
}

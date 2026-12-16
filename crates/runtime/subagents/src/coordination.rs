use std::collections::BTreeMap;

use nanocode_sync::watch;

use crate::model::{AgentId, AgentStatus, AgentUpdate};

#[cfg(not(target_family = "wasm"))]
pub type ReadFuture<'a, T> = nanocode_sync::future::BoxFuture<'a, T>;

#[cfg(target_family = "wasm")]
pub type ReadFuture<'a, T> = nanocode_sync::future::LocalBoxFuture<'a, T>;

pub type BoardAgents = BTreeMap<AgentId, Option<AgentStatus>>;

pub trait Coordination: Send + Sync {
    fn observe(&self, root_session_id: &str, update: &AgentUpdate);
    fn changes(&self) -> watch::Receiver<u64>;
    fn agents<'a>(
        &'a self,
        root_session_id: &'a str,
    ) -> ReadFuture<'a, Result<BoardAgents, String>>;
    fn brief<'a>(&'a self, _session: &'a str) -> ReadFuture<'a, Result<Option<String>, String>> {
        Box::pin(std::future::ready(Ok(None)))
    }
    fn reconcile(
        &self,
        _root_session_id: &str,
        _finished: Vec<(AgentId, AgentStatus, Option<u64>)>,
    ) {
    }
    fn steers<'a>(&'a self, _session: &'a str) -> ReadFuture<'a, Result<Vec<String>, String>> {
        Box::pin(std::future::ready(Ok(Vec::new())))
    }
    fn attach(&self, _registry: std::sync::Weak<crate::Registry>) {}
    fn detach(&self) {}
    fn release_root(&self, _root_session_id: &str) {}
}

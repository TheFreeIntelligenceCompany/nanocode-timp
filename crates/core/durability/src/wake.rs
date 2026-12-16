use crate::{StoreError, StoreFuture};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WakeSummary {
    pub next_due: Option<u64>,
    pub topics: Vec<String>,
}

pub type Statements = Vec<(&'static str, Vec<String>)>;

pub trait WakeRider: Send + Sync {
    fn host(&self) -> usize;

    fn statements(&self, scope: &str, summary: &WakeSummary) -> Statements;

    fn prepare(&self) -> StoreFuture<'_, Result<(), StoreError>>;

    fn write<'a>(
        &'a self,
        scope: &'a str,
        summary: &'a WakeSummary,
    ) -> StoreFuture<'a, Result<(), StoreError>>;
}

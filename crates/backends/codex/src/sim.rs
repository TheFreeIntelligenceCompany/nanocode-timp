use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Mutation {
    None,
    AbandonedCommitPoisons,
    IdentifiedRefused,
    NudgeReplyReplacesFinal,
    SamplingSteerPreemptsCell,
    ToolSteerWaits,
    ExtractUnshifted,
    FactsResumeExecutes,
    FactsTurnUnseeded,
    CompactionUnclassified,
    CompactionTurnUncounted,
    SettingsUnrestored,
    ContinuationUnrestored,
    ResultUntruncated,
    FactsRedispatches,
    FactsRoundUnreplayed,
    FoldedSettingsOverride,
    FactsSteerReceiptsUnsupported,
    FactsSteerUnwritten,
    FactsSteerFoldIgnored,
    FactsPlacedSteerCarried,
    FactsChildInMemory,
    DeferredJournalOnStore,
    HistoryDiffedStale,
    UndispatchedUnknown,
    FactsStaleFoldKept,
    FactsBatchInMemory,
    FactsModelUnrestored,
    FactsForkInMemory,
    FactsDeferredChildInMemory,
    FactsForkOverHistory,
    FactsChildUnrecorded,
    FactsCacheKeyUnrestored,
    FactsContextUnreinjected,
    SharedPrefixCacheKey,
    TurnEnvelopeDropped,
    UnpricedAsZero,
    ResumedDeltaCleared,
    FactsSessionIdUnrestored,
    ResumedContinuationPolicyUnseeded,
    ContinuationRestoredAfterImageRewrite,
    TailSpliceDiscontinues,
    LegacyRestoreSplicesLiveTools,
    ChildInheritsParentSessionCacheKey,
}

static MUTATION: AtomicU8 = AtomicU8::new(Mutation::None as u8);

#[doc(hidden)]
pub use crate::model::run::responses::prefix_key_for_sim;
pub use crate::model::{BudgetPhase, persistent_budget_update};

#[doc(hidden)]
pub fn compaction_decision_for_sim(
    fold: &crate::durability::CodexFold,
    logical_turn: u64,
    owner: &str,
    pre_turn: bool,
) -> crate::durability::CodexDecision {
    crate::durability::CodexDecision::Compacting(Box::new(fold.compaction(
        logical_turn,
        owner,
        None,
        pre_turn,
    )))
}

#[doc(hidden)]
pub fn compaction_state_for_sim(
    fold: &crate::durability::CodexFold,
    check_steers: &[&str],
) -> (Option<String>, bool, Vec<String>, Vec<String>, usize) {
    let open = fold.open_turn().map(ToOwned::to_owned);
    let unprepared = fold.unprepared();
    let pending = fold
        .pending_steers()
        .into_iter()
        .map(|(id, _, _)| id)
        .collect();
    let placed = check_steers
        .iter()
        .filter(|id| {
            matches!(
                fold.steer(id),
                Some(crate::durability::SteerReceipt::Placed(_))
            )
        })
        .map(|id| (*id).to_owned())
        .collect();
    (open, unprepared, pending, placed, fold.history().len())
}

pub fn mutate(mutation: Mutation) {
    MUTATION.store(mutation as u8, Ordering::SeqCst);
}

pub fn mutated(mutation: Mutation) -> bool {
    MUTATION.load(Ordering::Relaxed) == mutation as u8
}

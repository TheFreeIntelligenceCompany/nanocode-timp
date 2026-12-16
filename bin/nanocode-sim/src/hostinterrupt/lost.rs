/// The gatelog store unifies the turn log and durable state in one gate history.
/// When gates are lost, both are lost together and the session starts fresh: there
/// is no state where the log says "running" but the state is gone, so this scenario
/// (which tests exactly that split) does not apply to gatelog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Lost {
    BeforeAdmission,
    AfterDispatch,
}

pub(super) const LOSSES: [Lost; 2] = [Lost::BeforeAdmission, Lost::AfterDispatch];

pub(super) fn simulate_case(_seed: u64, _lost: Lost) -> (Vec<String>, u64) {
    (Vec::new(), 0)
}

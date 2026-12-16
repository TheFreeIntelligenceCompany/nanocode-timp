use std::{
    cell::Cell,
    sync::atomic::{AtomicU8, Ordering},
};

#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Mutation {
    #[default]
    None = 0,
    OpenMigrates = 1,
    PrepareMigrates = 2,
    ConflictSkipsReadBack = 3,
    RangesPerStatement = 4,
    RangesTextOrder = 5,
    CheckpointPlainInsert = 6,
    AppendsIntoHoles = 7,
    ExtendsPastNext = 8,
}

impl Mutation {
    pub const ALL: [Self; 8] = [
        Self::OpenMigrates,
        Self::PrepareMigrates,
        Self::ConflictSkipsReadBack,
        Self::RangesPerStatement,
        Self::RangesTextOrder,
        Self::CheckpointPlainInsert,
        Self::AppendsIntoHoles,
        Self::ExtendsPastNext,
    ];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::OpenMigrates => "open_migrates",
            Self::PrepareMigrates => "prepare_migrates",
            Self::ConflictSkipsReadBack => "conflict_skips_read_back",
            Self::RangesPerStatement => "ranges_per_statement",
            Self::RangesTextOrder => "ranges_text_order",
            Self::CheckpointPlainInsert => "checkpoint_plain_insert",
            Self::AppendsIntoHoles => "appends_into_holes",
            Self::ExtendsPastNext => "extends_past_next",
        }
    }
}

static MUTATION: AtomicU8 = AtomicU8::new(Mutation::None as u8);

thread_local! {
    static FORCED: Cell<Option<crate::Format>> = const { Cell::new(None) };
}

pub fn mutate(mutation: Mutation) {
    MUTATION.store(mutation as u8, Ordering::Relaxed);
}

pub fn mutated(mutation: Mutation) -> bool {
    MUTATION.load(Ordering::Relaxed) == mutation as u8
}

pub fn force(format: Option<crate::Format>) {
    FORCED.set(format);
}

pub(crate) fn forced() -> Option<crate::Format> {
    FORCED.get()
}

use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Mutation {
    None,
    SkipEventDedupe,
    SkipCursorAdvanceOnHeartbeat,
    SkipWebhookSigCheck,
    SkipTaskInputDedupe,
    TerminalTaskOverwritten,
}

impl Mutation {
    pub const ALL: [Self; 5] = [
        Self::SkipEventDedupe,
        Self::SkipCursorAdvanceOnHeartbeat,
        Self::SkipWebhookSigCheck,
        Self::SkipTaskInputDedupe,
        Self::TerminalTaskOverwritten,
    ];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::SkipEventDedupe => "skip_event_dedupe",
            Self::SkipCursorAdvanceOnHeartbeat => "skip_cursor_advance_on_heartbeat",
            Self::SkipWebhookSigCheck => "skip_webhook_sig_check",
            Self::SkipTaskInputDedupe => "skip_task_input_dedupe",
            Self::TerminalTaskOverwritten => "terminal_task_overwritten",
        }
    }

    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        std::iter::once(Self::None)
            .chain(Self::ALL)
            .find(|mutation| mutation.name() == name)
    }
}

static MUTATION: AtomicU8 = AtomicU8::new(Mutation::None as u8);

pub fn mutate(mutation: Mutation) {
    MUTATION.store(mutation as u8, Ordering::SeqCst);
}

#[must_use]
pub fn mutated(mutation: Mutation) -> bool {
    MUTATION.load(Ordering::Relaxed) == mutation as u8
}

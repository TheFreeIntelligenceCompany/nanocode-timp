mod audio;
pub mod bytes;
mod cell;
mod host;
#[expect(dead_code, reason = "only the build script packs the image")]
mod image;
mod memory;
mod precheck;
mod schema;
mod setup;
pub mod sim;
mod typecheck;

pub use cell::{
    CellTools, RuntimeEvent, SnapshotStore, cell_memory, embedded_snapshot_loads, set_cell_memory,
    set_snapshot_store,
};
pub use djs_embed::Interrupt;
#[cfg(target_family = "wasm")]
pub use host::DEFAULT_INTERRUPT_CHECKS;
pub use host::{EmbeddedHost, set_interrupt_checks, set_typecheck, typecheck_enabled};
pub use nanocode_cell_journal::{CellJournaling, JOURNAL_LIMIT_BYTES, JournalEntry, SharedJournal};
pub use typecheck::typecheck_source;

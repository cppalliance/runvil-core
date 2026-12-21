//! Per-run journal and replay session over SQLite.

#[cfg(panic = "abort")]
compile_error!(
    "runvil-journal replays a recorded drop by unwinding the effect's future, so it needs panic = \"unwind\""
);

mod answer;
mod broker;
mod db;
mod debug;
mod error;
mod inspect;
mod journal;
mod packs;
mod recorder;
mod session;
mod timer;
mod vfs;

pub use debug::{BreakpointHit, RecordObserver, StopCondition};
pub use error::JournalError;
pub use inspect::{
    CallUsage, MaterializedFiles, RunInfo, RunStatus, RunUsageReport, SectionSpan, SectionUsage,
    StoredRecord, TokenTotals, materialize_records, section_timeline, summarize_usage,
};
pub use journal::{ForkPoint, Journal, Launch};
pub use session::Session;

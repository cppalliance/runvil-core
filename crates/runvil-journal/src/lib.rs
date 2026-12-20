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
mod journal;
mod packs;
mod recorder;
mod session;
mod timer;
mod vfs;

pub use debug::{BreakpointHit, RecordObserver, StopCondition};
pub use error::JournalError;
pub use journal::{ForkPoint, Journal, Launch};
pub use session::Session;

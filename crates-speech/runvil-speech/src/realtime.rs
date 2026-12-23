//! Realtime transcription module root re-exporting the session, registry, and route surface.

mod input;
mod item;
mod local;
mod query;
mod registry;
mod result_mailbox;
mod route;
mod session;
mod wire;

#[cfg(feature = "test-fixtures")]
pub(crate) use input::UncommittedInput;
pub(crate) use item::CommitReceipt;
pub use local::{RealtimeInput, RealtimeSession};
pub(crate) use registry::{MAX_ACTIVE_REALTIME_SESSIONS, SessionRegistry};
#[cfg(feature = "test-fixtures")]
pub(crate) use result_mailbox::ItemResult;
#[cfg(feature = "test-fixtures")]
pub(crate) use route::ForcedPrecommitFailure;
pub(crate) use route::{RoutePolicy, open_local, routes, upgrade_realtime};
pub(crate) use session::Session;

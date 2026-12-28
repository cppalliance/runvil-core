//! Runtime Pack behavior and call contexts through the public API.
#![cfg(feature = "test-support")]
#![expect(
    clippy::expect_used,
    reason = "test helpers panic on setup failure, which is the desired behavior"
)]

mod pack;
mod test_call;

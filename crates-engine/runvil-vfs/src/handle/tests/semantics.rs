use super::{VfsError, VfsRef, access};
use crate::test_support::assert_capability_semantics;

#[test]
fn capability_semantics_hold_over_the_memory_backend() -> Result<(), VfsError> {
    assert_capability_semantics(|_| access(&VfsRef::default()))
}

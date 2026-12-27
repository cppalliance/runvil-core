use super::super::relativize_matches;
use super::{VfsError, VfsRef, access};
use crate::test_support::assert_capability_semantics;

#[test]
fn capability_semantics_hold_over_the_memory_backend() -> Result<(), VfsError> {
    assert_capability_semantics(|_| access(&VfsRef::default()))
}

#[test]
fn relative_glob_results_keep_their_buffers_and_lose_at_most_one_slash() {
    let mut paths = ["/目录/f", "/", "//x", "relative", "é", ""].map(String::from);
    let buffers = paths.each_ref().map(|path| path.as_ptr());
    relativize_matches(&mut paths);
    assert_eq!(paths, ["目录/f", "", "/x", "relative", "é", ""]);
    assert_eq!(paths.each_ref().map(|path| path.as_ptr()), buffers);
}

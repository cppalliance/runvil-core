//! The Windows arms of the real backend: an identity path spells its
//! drive as a leading segment, `std` tells apart only files,
//! directories, and links, no mode bits exist, and case folds.

use std::fs;
use std::os::windows::fs::FileTypeExt;
use std::path::Path;

use crate::stat::FileType;

/// Whether the file system treats paths that differ only in case as one
/// file: NTFS and FAT do.
pub(super) const FOLDS_CASE: bool = true;

/// Translates an identity-mode virtual path to a real path. The virtual
/// spelling of `C:\Users\x` is `/C:/Users/x`: a leading slash before a
/// drive letter is stripped.
pub(super) fn identity_to_real(virtual_path: &str) -> &Path {
    let bytes = virtual_path.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
        return Path::new(&virtual_path[1..]);
    }
    Path::new(virtual_path)
}

/// Maps a real file's type to the named POSIX kinds. Windows distinguishes
/// only files, directories, and symlinks through `std`.
pub(super) fn file_type_of(file_type: fs::FileType) -> FileType {
    if file_type.is_dir() {
        FileType::Directory
    } else if file_type.is_symlink() {
        FileType::Symlink
    } else {
        FileType::File
    }
}

/// Whether the entry is a directory link, a junction included, which
/// Windows removes with `remove_dir`: `remove_file` fails on one.
pub(super) fn is_dir_link(metadata: &fs::Metadata) -> bool {
    metadata.file_type().is_symlink_dir()
}

/// The POSIX mode bits, which Windows does not track.
pub(super) fn mode_of(_: &fs::Metadata) -> Option<u32> {
    None
}

/// No-op on Windows, where POSIX mode bits do not exist and copying the
/// readonly attribute onto a temp file would block cleanup or rename.
#[expect(
    clippy::unnecessary_wraps,
    reason = "matches the Unix implementation's Result signature"
)]
pub(super) fn copy_permissions(_dest: &Path, _file: &fs::File) -> std::io::Result<()> {
    Ok(())
}

/// Renames `from` to `to` on Windows, removing an empty target directory first
/// and restoring it if `fs::rename` fails. Returns `(blame_dest, error)` on
/// failure.
pub(super) fn rename(
    from: &Path,
    to: &Path,
    replace_empty_dir: bool,
) -> Result<(), (bool, std::io::Error)> {
    if replace_empty_dir {
        fs::remove_dir(to).map_err(|err| (true, err))?;
    }
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(err) => {
            if replace_empty_dir {
                // lint-allow(drop-call-result): best-effort directory restore after failed rename
                let _ = fs::create_dir(to);
            }
            Err((false, err))
        }
    }
}

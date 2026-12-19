//! Process identity lookup for stale detection: one platform shim per OS,
//! each answering "what binary does this pid run, and which process boot
//! owns the pid", so pid reuse cannot join separate validation observations.

#[cfg(any(target_os = "macos", target_os = "windows"))]
use std::ffi::OsString;
#[cfg(target_os = "linux")]
use std::fs;
#[cfg(target_os = "macos")]
use std::mem::{MaybeUninit, size_of};
#[cfg(target_os = "macos")]
use std::os::unix::ffi::OsStringExt as _;
#[cfg(target_os = "windows")]
use std::os::windows::ffi::OsStringExt as _;
use std::path::PathBuf;

#[cfg(target_os = "windows")]
use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};
#[cfg(target_os = "windows")]
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};

/// An OS-observed process boot, stable for one lifetime and different
/// when the pid is reused.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ProcessIdentity {
    /// The process executable observed for this boot.
    pub(crate) image: PathBuf,
    /// Platform start marker: FILETIME, proc start ticks, or timeval.
    started: u128,
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows", test))]
impl ProcessIdentity {
    /// Assembles one platform observation.
    pub(crate) const fn new(image: PathBuf, started: u128) -> Self {
        Self { image, started }
    }
}

/// The image and start tick for process `pid`, or `None` when the process
/// disappears, changes identity during observation, or `/proc` is unreadable.
#[cfg(target_os = "linux")]
pub(crate) fn process_identity(pid: u32) -> Option<ProcessIdentity> {
    let first_start = process_start(pid)?;
    // lint-allow(swallowed-error): vanished /proc/<pid>/exe means the process is gone or unreadable
    let image = fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    let second_start = process_start(pid)?;
    (first_start == second_start).then(|| ProcessIdentity::new(image, u128::from(first_start)))
}

/// Reads Linux `/proc/<pid>/stat` field 22. The command field is enclosed
/// in parentheses and may itself contain spaces or closing parentheses,
/// so fields are counted only after its final delimiter.
#[cfg(target_os = "linux")]
fn process_start(pid: u32) -> Option<u64> {
    // lint-allow(swallowed-error): vanished /proc/<pid>/stat means the process is gone or unreadable
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_command = stat.get(stat.rfind(')')? + 1..)?;
    after_command.split_whitespace().nth(19)?.parse().ok()
}

/// Buffer size for `proc_pidpath`: `PROC_PIDPATHINFO_MAXSIZE` from
/// `libproc.h` (4 * MAXPATHLEN).
#[cfg(target_os = "macos")]
const PROC_PIDPATHINFO_MAXSIZE: u32 = 4096;
/// `PROC_PIDTBSDINFO` from `libproc.h`.
#[cfg(target_os = "macos")]
const PROC_PIDTBSDINFO: i32 = 3;

/// The stable prefix and start fields of Darwin's `proc_bsdinfo`.
#[cfg(target_os = "macos")]
#[repr(C)]
struct ProcBsdInfo {
    pbi_flags: u32,
    pbi_status: u32,
    pbi_xstatus: u32,
    pbi_pid: u32,
    pbi_ppid: u32,
    pbi_uid: u32,
    pbi_gid: u32,
    pbi_ruid: u32,
    pbi_rgid: u32,
    pbi_svuid: u32,
    pbi_svgid: u32,
    rfu_1: u32,
    pbi_comm: [libc::c_char; 16],
    pbi_name: [libc::c_char; 32],
    pbi_nfiles: u32,
    pbi_pgid: u32,
    pbi_pjobc: u32,
    e_tdev: u32,
    e_tpgid: u32,
    pbi_nice: i32,
    pbi_start_tvsec: u64,
    pbi_start_tvusec: u64,
}

/// The image and start timeval for process `pid`, or `None` when the
/// process disappears, changes identity during observation, or refuses
/// either query.
#[cfg(target_os = "macos")]
pub(crate) fn process_identity(pid: u32) -> Option<ProcessIdentity> {
    let first_start = process_start(pid)?;
    let image = process_image_path(pid)?;
    let second_start = process_start(pid)?;
    (first_start == second_start).then(|| ProcessIdentity::new(image, first_start))
}

/// Reads the kernel's path for one live process.
#[cfg(target_os = "macos")]
#[expect(
    unsafe_code,
    reason = "proc_pidpath is a raw C API with no safe wrapper"
)]
fn process_image_path(pid: u32) -> Option<PathBuf> {
    let pid = i32::try_from(pid).ok()?;
    let mut buffer = vec![0u8; PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: `buffer` is a live allocation of exactly
    // PROC_PIDPATHINFO_MAXSIZE bytes and the size handed over matches it;
    // proc_pidpath writes at most that many bytes and returns the count
    // written, or a value <= 0 on error.
    let written =
        unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), PROC_PIDPATHINFO_MAXSIZE) };
    if written <= 0 {
        return None;
    }
    let written = usize::try_from(written).ok()?;
    buffer.truncate(written);
    Some(PathBuf::from(OsString::from_vec(buffer)))
}

/// Reads the process start timeval through `PROC_PIDTBSDINFO`.
#[cfg(target_os = "macos")]
#[expect(
    unsafe_code,
    reason = "proc_pidinfo is a raw C API with no safe wrapper"
)]
fn process_start(pid: u32) -> Option<u128> {
    let pid = i32::try_from(pid).ok()?;
    let buffer_size = i32::try_from(size_of::<ProcBsdInfo>()).ok()?;
    let mut info = MaybeUninit::<ProcBsdInfo>::uninit();
    // SAFETY: `info` points to writable storage of exactly `buffer_size`
    // bytes. A full-size success initializes the complete structure before
    // `assume_init`; every other result returns without reading it.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            buffer_size,
        )
    };
    if written != buffer_size {
        return None;
    }
    // SAFETY: the full-size `proc_pidinfo` success above initialized every
    // byte of the `ProcBsdInfo` output structure.
    let info = unsafe { info.assume_init() };
    Some(u128::from(info.pbi_start_tvsec) << 64 | u128::from(info.pbi_start_tvusec))
}

/// The image and creation time of process `pid`, or `None` when the
/// process is dead or refuses a limited query.
#[cfg(target_os = "windows")]
#[expect(
    unsafe_code,
    reason = "OpenProcess and CloseHandle are raw Win32 handle APIs"
)]
pub(crate) fn process_identity(pid: u32) -> Option<ProcessIdentity> {
    // SAFETY: `OpenProcess` takes a valid access mask and pid; the
    // returned handle is either null (checked) or a live process handle
    // that `CloseHandle` below releases exactly once.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let identity = query_identity(handle);
    // SAFETY: `handle` is the live process handle returned by the
    // `OpenProcess` above, closed exactly once here.
    unsafe {
        CloseHandle(handle);
    }
    identity
}

/// Reads one coherent image and creation time from an open process handle.
#[cfg(target_os = "windows")]
#[expect(
    unsafe_code,
    reason = "GetProcessTimes is a raw Win32 process query API"
)]
fn query_identity(handle: HANDLE) -> Option<ProcessIdentity> {
    let image = query_image_path(handle)?;
    let mut creation = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let mut exit = creation;
    let mut kernel = creation;
    let mut user = creation;
    // SAFETY: all pointers name initialized writable FILETIME values, and
    // `handle` remains open for the complete query.
    let ok = unsafe {
        GetProcessTimes(
            handle,
            &raw mut creation,
            &raw mut exit,
            &raw mut kernel,
            &raw mut user,
        )
    };
    if ok == 0 {
        return None;
    }
    let started = u128::from(creation.dwHighDateTime) << 32 | u128::from(creation.dwLowDateTime);
    Some(ProcessIdentity::new(image, started))
}

/// Reads the image path from an open process handle.
#[cfg(target_os = "windows")]
#[expect(
    unsafe_code,
    reason = "QueryFullProcessImageNameW is a raw Win32 process query API"
)]
fn query_image_path(handle: HANDLE) -> Option<PathBuf> {
    // The long-path ceiling: QueryFullProcessImageNameW fails rather than
    // truncates when the buffer is too small, so one max-sized buffer
    // needs no grow loop.
    const BUFFER_LEN: u32 = 32768;
    let mut buffer = vec![0u16; BUFFER_LEN as usize];
    let mut size = BUFFER_LEN;
    // SAFETY: `buffer` is valid for `size` UTF-16 code units and `size`
    // starts at its length; on success the call writes the path length
    // back into `size`, never exceeding the buffer.
    let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &raw mut size) };
    if ok == 0 {
        return None;
    }
    let length = usize::try_from(size).ok()?;
    Some(PathBuf::from(OsString::from_wide(buffer.get(..length)?)))
}

/// Every other platform fails closed: no process identity means the
/// gateway discovery file is always stale, so a reader relaunches rather than
/// attaching to an unverified process.
#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
pub(crate) fn process_identity(_pid: u32) -> Option<ProcessIdentity> {
    None
}

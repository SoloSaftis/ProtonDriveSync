//! C interface used by the Dolphin plugin (`plugin/dolphin/protondrivesync.cpp`).
//! The matching declarations are in `plugin/dolphin/pds_overlay.h`.
//!
//! Both object types are immutable once created, so a `PdsState` or `PdsScan`
//! may be read from any thread. The plugin reads the state and runs the scan
//! on a worker thread and hands the finished objects to the GUI thread.

use std::ffi::{c_char, c_int, CStr, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::panic::catch_unwind;
use std::path::Path;

use pds_status::{query, read_roots, Answer, Root, Scan};

/// The synced folders and what the engine last said about each.
pub struct PdsState {
    roots: Vec<Root>,
}

/// Folder states from one walk of every synced folder.
pub struct PdsScan {
    scan: Scan,
}

/// `pds_query` results below zero; zero and above are `pds_status::State`.
pub const PDS_NONE: c_int = -1;
pub const PDS_UNKNOWN_DIR: c_int = -2;

unsafe fn path_arg<'a>(text: *const c_char) -> Option<&'a Path> {
    if text.is_null() {
        return None;
    }
    // SAFETY: the caller passes a NUL-terminated string that outlives the call.
    let bytes = unsafe { CStr::from_ptr(text) }.to_bytes();
    Some(Path::new(OsStr::from_bytes(bytes)))
}

/// Reads the state files below `state_dir`. Never returns null.
///
/// # Safety
/// `state_dir` must be null or a valid NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn pds_state_read(state_dir: *const c_char) -> *mut PdsState {
    let dir = unsafe { path_arg(state_dir) };
    let roots = dir.and_then(|d| catch_unwind(|| read_roots(d)).ok()).unwrap_or_default();
    Box::into_raw(Box::new(PdsState { roots }))
}

/// # Safety
/// `state` must be null or a pointer from `pds_state_read` that has not been freed.
#[no_mangle]
pub unsafe extern "C" fn pds_state_free(state: *mut PdsState) {
    if !state.is_null() {
        drop(unsafe { Box::from_raw(state) });
    }
}

/// Number of synced folders.
///
/// # Safety
/// `state` must be null or a valid `PdsState`.
#[no_mangle]
pub unsafe extern "C" fn pds_state_root_count(state: *const PdsState) -> c_int {
    unsafe { state.as_ref() }.map_or(0, |s| s.roots.len() as c_int)
}

/// 1 if a run is in progress for any synced folder.
///
/// # Safety
/// `state` must be null or a valid `PdsState`.
#[no_mangle]
pub unsafe extern "C" fn pds_state_any_syncing(state: *const PdsState) -> c_int {
    unsafe { state.as_ref() }.map_or(0, |s| s.roots.iter().any(|r| r.params.syncing) as c_int)
}

/// 1 if both describe the same folders in the same state.
///
/// # Safety
/// Both arguments must be null or valid `PdsState` pointers.
#[no_mangle]
pub unsafe extern "C" fn pds_state_equal(a: *const PdsState, b: *const PdsState) -> c_int {
    match (unsafe { a.as_ref() }, unsafe { b.as_ref() }) {
        (Some(a), Some(b)) => (a.roots == b.roots) as c_int,
        (None, None) => 1,
        _ => 0,
    }
}

/// 1 if `path` (absolute, clean) is a synced folder or inside one.
///
/// # Safety
/// `state` must be null or valid; `path` null or NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn pds_state_contains(state: *const PdsState, path: *const c_char) -> c_int {
    let (Some(state), Some(path)) = (unsafe { state.as_ref() }, unsafe { path_arg(path) }) else { return 0 };
    pds_status::root_of(&state.roots, path).is_some() as c_int
}

/// Walks every synced folder. May take a while; call it off the GUI thread.
/// Never returns null.
///
/// # Safety
/// `state` must be null or a valid `PdsState`.
#[no_mangle]
pub unsafe extern "C" fn pds_scan_run(state: *const PdsState, now: i64) -> *mut PdsScan {
    let scan = unsafe { state.as_ref() }
        .and_then(|s| catch_unwind(|| Scan::run(&s.roots, now)).ok())
        .unwrap_or_default();
    Box::into_raw(Box::new(PdsScan { scan }))
}

/// # Safety
/// `scan` must be null or a pointer from `pds_scan_run` that has not been freed.
#[no_mangle]
pub unsafe extern "C" fn pds_scan_free(scan: *mut PdsScan) {
    if !scan.is_null() {
        drop(unsafe { Box::from_raw(scan) });
    }
}

/// State of `path` (absolute, clean): 0 synced, 1 syncing, 2 failed, 3 paused,
/// `PDS_NONE` for anything that gets no emblem, `PDS_UNKNOWN_DIR` for a
/// folder that is not in `scan` (which may be null).
///
/// # Safety
/// `state` and `scan` must be null or valid; `path` null or NUL-terminated.
#[no_mangle]
pub unsafe extern "C" fn pds_query(state: *const PdsState, scan: *const PdsScan, path: *const c_char, now: i64) -> c_int {
    let (Some(state), Some(path)) = (unsafe { state.as_ref() }, unsafe { path_arg(path) }) else { return PDS_NONE };
    let scan = unsafe { scan.as_ref() }.map(|s| &s.scan);
    match catch_unwind(|| query(&state.roots, scan, path, now)) {
        Ok(Answer::State(s)) => s as c_int,
        Ok(Answer::UnknownDir) => PDS_UNKNOWN_DIR,
        Ok(Answer::None) | Err(_) => PDS_NONE,
    }
}

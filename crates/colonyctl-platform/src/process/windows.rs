//! Windows: process identities from `GetProcessTimes`, recorded trees found with a
//! Toolhelp snapshot. Live trees are contained in Job Objects by `process-wrap`.

use std::collections::{HashMap, HashSet};
use std::io;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_INVALID_PARAMETER, FILETIME, HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
};

use super::{AttemptMarker, ProcessIdentity, ProcessInfo, RecordedTree};
use crate::PlatformError;

/// The exit code given to processes ended by [`kill_recorded`].
const KILLED_EXIT_CODE: u32 = 1;

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: the handle is valid and closed exactly once.
        unsafe { CloseHandle(self.0) };
    }
}

fn open(pid: u32, access: u32) -> Result<Option<OwnedHandle>, PlatformError> {
    // SAFETY: plain call; a null result is checked below.
    let handle = unsafe { OpenProcess(access, 0, pid) };
    if handle.is_null() {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            return Ok(None);
        }
        return Err(PlatformError::os("OpenProcess", error));
    }
    Ok(Some(OwnedHandle(handle)))
}

fn creation_time(handle: &OwnedHandle) -> Result<u64, PlatformError> {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: the handle is valid; the out pointers are valid FILETIMEs.
    let ok = unsafe { GetProcessTimes(handle.0, &mut creation, &mut exit, &mut kernel, &mut user) };
    if ok == 0 {
        return Err(PlatformError::last_os("GetProcessTimes"));
    }
    Ok((u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime))
}

fn is_alive(handle: &OwnedHandle) -> bool {
    // SAFETY: the handle is valid and has SYNCHRONIZE access.
    unsafe { WaitForSingleObject(handle.0, 0) == WAIT_TIMEOUT }
}

pub(super) fn query(pid: u32) -> Result<Option<ProcessInfo>, PlatformError> {
    let Some(handle) = open(pid, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE)? else {
        return Ok(None);
    };
    Ok(Some(ProcessInfo {
        start_time: creation_time(&handle)?,
        alive: is_alive(&handle),
    }))
}

/// Every process as `(pid, parent pid)`.
fn snapshot() -> Result<Vec<(u32, u32)>, PlatformError> {
    // SAFETY: plain call; the result is checked below.
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap == INVALID_HANDLE_VALUE {
        return Err(PlatformError::last_os("CreateToolhelp32Snapshot"));
    }
    let snap = OwnedHandle(snap);
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..PROCESSENTRY32W::default()
    };
    let mut out = Vec::new();
    // SAFETY: `entry` is a valid PROCESSENTRY32W with `dwSize` set.
    let mut ok = unsafe { Process32FirstW(snap.0, &mut entry) };
    while ok != 0 {
        out.push((entry.th32ProcessID, entry.th32ParentProcessID));
        // SAFETY: as above.
        ok = unsafe { Process32NextW(snap.0, &mut entry) };
    }
    Ok(out)
}

/// The root and its descendants, each created no earlier than its parent (a pid whose
/// parent pid was reused is not a descendant).
fn tree_of(root: ProcessIdentity) -> Result<Vec<u32>, PlatformError> {
    let processes = snapshot()?;
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (pid, parent) in processes {
        if pid != parent {
            children.entry(parent).or_default().push(pid);
        }
    }
    let mut tree = vec![root.pid];
    let mut seen = HashSet::from([root.pid]);
    let mut stack = vec![(root.pid, root.start_time)];
    while let Some((pid, created)) = stack.pop() {
        for &child in children.get(&pid).map(Vec::as_slice).unwrap_or(&[]) {
            if !seen.insert(child) {
                continue;
            }
            if let Ok(Some(info)) = query(child)
                && info.alive
                && info.start_time >= created
            {
                tree.push(child);
                stack.push((child, info.start_time));
            }
        }
    }
    Ok(tree)
}

pub(super) fn kill_recorded(
    root: ProcessIdentity,
    _marker: &AttemptMarker,
) -> Result<RecordedTree, PlatformError> {
    match query(root.pid)? {
        Some(info) if info.alive && info.start_time == root.start_time && root.start_time != 0 => {}
        _ => return Ok(RecordedTree::Gone),
    }
    // Leaves first, so no process can start new children after its parent is gone.
    for pid in tree_of(root)?.into_iter().rev() {
        if let Some(handle) = open(pid, PROCESS_TERMINATE | PROCESS_SYNCHRONIZE)
            .ok()
            .flatten()
        {
            // SAFETY: the handle is valid and has PROCESS_TERMINATE access. A process that
            // exited in the meantime makes the call fail, which is fine.
            unsafe { TerminateProcess(handle.0, KILLED_EXIT_CODE) };
        }
    }
    Ok(RecordedTree::Killed)
}

/// Without a recorded root there is nothing to do: the tree was in a Job Object with
/// kill-on-close, which ended it when the owner died. (Reading other processes'
/// environments is not needed on Windows.)
pub(super) fn kill_marked(_marker: &AttemptMarker) -> Result<RecordedTree, PlatformError> {
    Ok(RecordedTree::Gone)
}

pub(super) fn marked_alive(_marker: &AttemptMarker) -> Result<bool, PlatformError> {
    Ok(false)
}

pub(super) fn recorded_tree_alive(root: ProcessIdentity) -> Result<bool, PlatformError> {
    let root_alive = matches!(
        query(root.pid)?,
        Some(info) if info.alive && info.start_time == root.start_time
    );
    // `tree_of` always lists the root; anything else in it is a live descendant.
    Ok(root_alive || tree_of(root)?.len() > 1)
}

/// Job Objects are waited on as a whole by `process-wrap`; nothing to poll.
pub(super) fn group_alive(_pid: u32) -> bool {
    false
}

/// Dropping the child closes the Job Object, which kills the tree.
pub(super) fn kill_group(_pid: u32) {}

pub(super) fn is_already_gone(_error: &io::Error) -> bool {
    false
}

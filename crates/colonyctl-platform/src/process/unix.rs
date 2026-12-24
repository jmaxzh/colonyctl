//! Unix: process identities from `/proc` (Linux) or `proc_pidinfo` (macOS); trees are
//! process groups led by the root. Attempt markers are read from `/proc/<pid>/environ`
//! (Linux) or `KERN_PROCARGS2` (macOS); other Unix systems cannot read them, so their
//! recorded trees are only killed while the root is verifiably alive.

use std::io;

use super::{AttemptMarker, ProcessIdentity, ProcessInfo, RecordedTree};
use crate::PlatformError;

fn to_pid(pid: u32) -> Option<libc::pid_t> {
    libc::pid_t::try_from(pid).ok().filter(|&p| p > 0)
}

/// Sends `signal` to the process group `pgid`.
fn signal_group(pgid: u32, signal: libc::c_int) -> io::Result<()> {
    let Some(pgid) = to_pid(pgid) else {
        return Err(io::Error::from_raw_os_error(libc::ESRCH));
    };
    // SAFETY: plain system call without pointers.
    if unsafe { libc::killpg(pgid, signal) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(super) fn group_alive(pgid: u32) -> bool {
    match signal_group(pgid, 0) {
        Ok(()) => true,
        // The group exists but belongs to someone else; it is not gone.
        Err(e) => e.raw_os_error() == Some(libc::EPERM),
    }
}

pub(super) fn kill_group(pgid: u32) {
    // ESRCH (already gone) is the expected error.
    let _ = signal_group(pgid, libc::SIGKILL);
}

pub(super) fn is_already_gone(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::ESRCH)
}

pub(super) fn kill_recorded(
    root: ProcessIdentity,
    marker: &AttemptMarker,
) -> Result<RecordedTree, PlatformError> {
    match query(root.pid)? {
        // The root still runs: its group is the attempt's.
        Some(info) if info.alive && info.start_time == root.start_time && root.start_time != 0 => {
            let group = kill_group_checked(root.pid)?;
            // The root itself too: it may have moved to another group.
            let killed = to_pid(root.pid).is_some_and(|pid| {
                // SAFETY: plain system call without pointers.
                unsafe { libc::kill(pid, libc::SIGKILL) == 0 }
            });
            return Ok(if killed { RecordedTree::Killed } else { group });
        }
        // The pid belongs to another process: the recorded group cannot exist any more,
        // because a pid is not reused while it is the id of a process group with members.
        // A start time of 0 is unknown and cannot be verified, so it is not used either.
        Some(info) if info.alive => return Ok(RecordedTree::Gone),
        // The root is gone; members of its group may remain.
        _ => {}
    }
    if !can_read_environments() {
        return Ok(if group_alive(root.pid) {
            RecordedTree::Unverified
        } else {
            RecordedTree::Gone
        });
    }
    let members = group_members(root.pid)?;
    if members.is_empty() {
        return Ok(RecordedTree::Gone);
    }
    // Once the group is empty its id may be reused by another group, so only kill
    // members that are confirmed to be the attempt's.
    let entry = marker.entry();
    for &pid in &members {
        if has_env_entry(pid, &entry) != Some(true) {
            return Ok(RecordedTree::Unverified);
        }
    }
    kill_group_checked(root.pid)
}

fn kill_group_checked(pgid: u32) -> Result<RecordedTree, PlatformError> {
    match signal_group(pgid, libc::SIGKILL) {
        Ok(()) => Ok(RecordedTree::Killed),
        Err(e) if is_already_gone(&e) => Ok(RecordedTree::Gone),
        Err(e) => Err(PlatformError::os("killpg", e)),
    }
}

/// Kills every process carrying the marker (each one by pid, after reading its marker).
pub(super) fn kill_marked(marker: &AttemptMarker) -> Result<RecordedTree, PlatformError> {
    let entry = marker.entry();
    let processes = all_processes()?;
    if !can_read_environments() {
        return Ok(RecordedTree::Unverified);
    }
    let mut killed = false;
    for (pid, _) in processes {
        if has_env_entry(pid, &entry) == Some(true)
            && let Some(pid) = to_pid(pid)
        {
            // SAFETY: plain system call without pointers.
            if unsafe { libc::kill(pid, libc::SIGKILL) } == 0 {
                killed = true;
            }
        }
    }
    Ok(if killed {
        RecordedTree::Killed
    } else {
        RecordedTree::Gone
    })
}

pub(super) fn marked_alive(marker: &AttemptMarker) -> Result<bool, PlatformError> {
    let entry = marker.entry();
    Ok(all_processes()?
        .into_iter()
        .any(|(pid, _)| has_env_entry(pid, &entry) == Some(true)))
}

/// Kills group `pgid` if it has members and every one of them carries `marker`: a group
/// id can be reused once the group is empty.
pub(super) fn kill_group_if_marked(pgid: u32, marker: &AttemptMarker) {
    if !can_read_environments() {
        return;
    }
    let Ok(members) = group_members(pgid) else {
        return;
    };
    let entry = marker.entry();
    if !members.is_empty()
        && members
            .iter()
            .all(|&pid| has_env_entry(pid, &entry) == Some(true))
    {
        kill_group(pgid);
    }
}

/// Whether group `pgid` has a member carrying `marker`.
pub(super) fn group_has_marked(pgid: u32, marker: &AttemptMarker) -> bool {
    let entry = marker.entry();
    group_members(pgid).is_ok_and(|members| {
        members
            .iter()
            .any(|&pid| has_env_entry(pid, &entry) == Some(true))
    })
}

/// The live members of process group `pgid`.
fn group_members(pgid: u32) -> Result<Vec<u32>, PlatformError> {
    Ok(all_processes()?
        .into_iter()
        .filter(|&(_, group)| group == pgid)
        .map(|(pid, _)| pid)
        .collect())
}

/// Every process as `(pid, process group id)`, on Linux from `/proc`.
#[cfg(target_os = "linux")]
fn all_processes() -> Result<Vec<(u32, u32)>, PlatformError> {
    let entries = std::fs::read_dir("/proc").map_err(|e| PlatformError::io("list", "/proc", e))?;
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        // After the command name: state, ppid, pgrp.
        let Some(rest) = text.rfind(')').map(|i| &text[i + 1..]) else {
            continue;
        };
        let fields: Vec<&str> = rest.split_whitespace().collect();
        let alive = !matches!(fields.first(), Some(&("Z" | "X" | "x")) | None);
        if let (true, Some(Ok(pgrp))) = (alive, fields.get(2).map(|f| f.parse::<u32>())) {
            out.push((pid, pgrp));
        }
    }
    Ok(out)
}

/// Whether the process's environment holds `entry` (`NAME=value`); `None` if it cannot
/// be read (another user's process, or the process is gone).
#[cfg(target_os = "linux")]
fn has_env_entry(pid: u32, entry: &str) -> Option<bool> {
    let environ = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    Some(
        environ
            .split(|&b| b == 0)
            .any(|item| item == entry.as_bytes()),
    )
}

#[cfg(target_os = "linux")]
fn can_read_environments() -> bool {
    true
}

/// Every process as `(pid, process group id)`, on macOS from `proc_listallpids`.
#[cfg(target_os = "macos")]
fn all_processes() -> Result<Vec<(u32, u32)>, PlatformError> {
    // SAFETY: a null buffer asks for the number of processes.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if count <= 0 {
        return Err(PlatformError::os(
            "proc_listallpids",
            io::Error::last_os_error(),
        ));
    }
    let capacity = usize::try_from(count).unwrap_or(0) + 64;
    let mut pids: Vec<libc::pid_t> = vec![0; capacity];
    let bytes =
        libc::c_int::try_from(capacity * size_of::<libc::pid_t>()).unwrap_or(libc::c_int::MAX);
    // SAFETY: `pids` is a writable buffer of `bytes` bytes.
    let found = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast::<libc::c_void>(), bytes) };
    if found <= 0 {
        return Err(PlatformError::os(
            "proc_listallpids",
            io::Error::last_os_error(),
        ));
    }
    pids.truncate(usize::try_from(found).unwrap_or(0).min(capacity));
    let mut out = Vec::new();
    for pid in pids {
        let Ok(pid) = u32::try_from(pid) else {
            continue;
        };
        if pid == 0 {
            continue;
        }
        if let Some(info) = bsd_info(pid)
            && info.pbi_status != libc::SZOMB
        {
            out.push((pid, info.pbi_pgid));
        }
    }
    Ok(out)
}

#[cfg(target_os = "macos")]
fn bsd_info(pid: u32) -> Option<libc::proc_bsdinfo> {
    let pid = to_pid(pid)?;
    // SAFETY: `proc_bsdinfo` is a plain C struct for which all-zero bytes are valid.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = libc::c_int::try_from(size_of::<libc::proc_bsdinfo>()).unwrap_or(libc::c_int::MAX);
    // SAFETY: `info` is a writable buffer of `size` bytes.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut info).cast::<libc::c_void>(),
            size,
        )
    };
    (written >= size).then_some(info)
}

/// Whether the process's environment holds `entry`, read with `KERN_PROCARGS2`: the
/// argument count, the executable path, padding, the arguments, then the environment,
/// all NUL-terminated. `None` if it cannot be read.
#[cfg(target_os = "macos")]
fn has_env_entry(pid: u32, entry: &str) -> Option<bool> {
    let pid = libc::c_int::try_from(pid).ok()?;
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size: libc::size_t = 0;
    // SAFETY: a null buffer asks for the size.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || size < size_of::<libc::c_int>() {
        return None;
    }
    let mut buf = vec![0u8; size];
    // SAFETY: `buf` is a writable buffer of `size` bytes.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast::<libc::c_void>(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    buf.truncate(size);
    let (argc, rest) = buf.split_at_checked(size_of::<libc::c_int>())?;
    let argc = usize::try_from(i32::from_ne_bytes(argc.try_into().ok()?)).ok()?;
    let mut items = rest.split(|&b| b == 0).filter(|item| !item.is_empty());
    // The executable path, then the arguments.
    items.nth(argc)?;
    Some(items.any(|item| item == entry.as_bytes()))
}

#[cfg(target_os = "macos")]
fn can_read_environments() -> bool {
    true
}

/// Other Unix systems: only the current process group is known; environments cannot be
/// read, so marked processes are never confirmed.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn all_processes() -> Result<Vec<(u32, u32)>, PlatformError> {
    Ok(Vec::new())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn has_env_entry(_pid: u32, _entry: &str) -> Option<bool> {
    None
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn can_read_environments() -> bool {
    false
}

pub(super) fn recorded_tree_alive(root: ProcessIdentity) -> Result<bool, PlatformError> {
    // The root runs, in whatever group it is now, or its group still has members.
    let root_alive = matches!(
        query(root.pid)?,
        Some(info) if info.alive && info.start_time == root.start_time
    );
    Ok(root_alive || group_runs(root.pid))
}

/// Whether process group `pgid` has a member that runs. [`group_alive`] also says so for
/// members that ended and only wait for their parent to collect them; those use nothing
/// any more, and a parent that never collects them must not keep the tree alive for good.
/// A member whose state cannot be read counts as running.
#[cfg(not(target_os = "macos"))]
fn group_runs(pgid: u32) -> bool {
    match signal_group(pgid, 0) {
        Err(e) => e.raw_os_error() == Some(libc::EPERM),
        // Where processes cannot be listed, the group counts as running.
        Ok(()) => !can_read_environments() || group_members(pgid).map_or(true, |m| !m.is_empty()),
    }
}

/// See above. macOS answers a signal to a group whose members all ended with `EPERM`, as
/// for another user's group, so the members are asked one by one.
#[cfg(target_os = "macos")]
fn group_runs(pgid: u32) -> bool {
    let Some(group) = to_pid(pgid) else {
        return false;
    };
    if !group_alive(pgid) {
        return false;
    }
    let mut pids: Vec<libc::pid_t> = vec![0; 4096];
    let bytes =
        libc::c_int::try_from(pids.len() * size_of::<libc::pid_t>()).unwrap_or(libc::c_int::MAX);
    // SAFETY: `pids` is a writable buffer of `bytes` bytes.
    let found =
        unsafe { libc::proc_listpgrppids(group, pids.as_mut_ptr().cast::<libc::c_void>(), bytes) };
    let Ok(found) = usize::try_from(found) else {
        return true;
    };
    pids.iter()
        .take(found)
        .filter_map(|&pid| u32::try_from(pid).ok().filter(|&pid| pid != 0))
        .any(|pid| match query(pid) {
            Ok(Some(info)) => info.alive,
            Ok(None) => false,
            Err(_) => true,
        })
}

#[cfg(target_os = "linux")]
pub(super) fn query(pid: u32) -> Result<Option<ProcessInfo>, PlatformError> {
    let path = format!("/proc/{pid}/stat");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        // The process exited between listing and reading.
        Err(e) if e.raw_os_error() == Some(libc::ESRCH) => return Ok(None),
        Err(e) => return Err(PlatformError::io("read", path, e)),
    };
    // The command name (field 2) is in parentheses and may contain spaces and ')'.
    let invalid = || {
        PlatformError::os(
            "parse /proc/<pid>/stat",
            io::Error::new(io::ErrorKind::InvalidData, "unexpected format"),
        )
    };
    let rest = text
        .rfind(')')
        .map(|i| &text[i + 1..])
        .ok_or_else(invalid)?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // `fields[0]` is field 3 (state); field 22 (start time) is `fields[19]`.
    let state = fields.first().ok_or_else(invalid)?;
    let start_time = fields
        .get(19)
        .and_then(|f| f.parse::<u64>().ok())
        .ok_or_else(invalid)?;
    Ok(Some(ProcessInfo {
        start_time,
        alive: !matches!(*state, "Z" | "X" | "x"),
    }))
}

#[cfg(target_os = "macos")]
pub(super) fn query(pid: u32) -> Result<Option<ProcessInfo>, PlatformError> {
    let Some(pid) = to_pid(pid) else {
        return Ok(None);
    };
    // SAFETY: `proc_bsdinfo` is a plain C struct for which all-zero bytes are valid.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = libc::c_int::try_from(size_of::<libc::proc_bsdinfo>()).unwrap_or(libc::c_int::MAX);
    // SAFETY: `info` is a writable buffer of `size` bytes.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut info).cast::<libc::c_void>(),
            size,
        )
    };
    if written <= 0 {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ESRCH) | Some(0) | None => Ok(None),
            _ => Err(PlatformError::os("proc_pidinfo", error)),
        };
    }
    if written < size {
        return Err(PlatformError::os(
            "proc_pidinfo",
            io::Error::new(io::ErrorKind::InvalidData, "short read"),
        ));
    }
    Ok(Some(ProcessInfo {
        start_time: info
            .pbi_start_tvsec
            .saturating_mul(1_000_000)
            .saturating_add(info.pbi_start_tvusec),
        alive: info.pbi_status != libc::SZOMB,
    }))
}

/// Other Unix systems: liveness only. The start time is unknown (0), so recorded
/// identities never match and recorded trees are only killed when their root is gone.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn query(pid: u32) -> Result<Option<ProcessInfo>, PlatformError> {
    let Some(pid) = to_pid(pid) else {
        return Ok(None);
    };
    // SAFETY: plain system call without pointers.
    let alive = unsafe { libc::kill(pid, 0) } == 0
        || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    Ok(alive.then_some(ProcessInfo {
        start_time: 0,
        alive: true,
    }))
}

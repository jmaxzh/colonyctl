//! Facts about the machine the program runs on: the current boot and free disk space.
//!
//! The node reports its boot id in `hello`, heartbeats and every event, and records it
//! with each launch: process identities (pid plus start time) are only comparable within
//! one boot ([`crate::kill_recorded_tree`]). Free disk space is the node's disk
//! watermark (`[node] min_free_disk_bytes`).

use std::path::Path;

use crate::PlatformError;

/// An identifier of the machine's current boot: the same for every process during one
/// boot, different after a restart of the machine.
///
/// - Windows: the boot counter the kernel keeps in the registry
///   (`PrefetchParameters\BootId`), as `windows-<n>`.
/// - Linux: `/proc/sys/kernel/random/boot_id`.
/// - macOS: the `kern.bootsessionuuid` sysctl.
pub fn boot_id() -> Result<String, PlatformError> {
    imp::boot_id()
}

/// The bytes available to the current user on the disk holding `path` (which must
/// exist).
pub fn free_disk_bytes(path: &Path) -> Result<u64, PlatformError> {
    imp::free_disk_bytes(path)
}

#[cfg(windows)]
mod imp {
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    use windows_sys::Win32::System::Registry::{
        HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW,
    };

    use crate::PlatformError;

    const BOOT_KEY: &str =
        r"SYSTEM\CurrentControlSet\Control\Session Manager\Memory Management\PrefetchParameters";

    fn wide(text: &std::ffi::OsStr) -> Vec<u16> {
        text.encode_wide().chain(Some(0)).collect()
    }

    pub(super) fn boot_id() -> Result<String, PlatformError> {
        let key = wide(BOOT_KEY.as_ref());
        let value = wide("BootId".as_ref());
        let mut data = 0u32;
        let mut size = std::mem::size_of::<u32>() as u32;
        // SAFETY: the strings are NUL-terminated wide strings that outlive the call; `data`
        // is a writable u32 and `size` holds its size.
        let status = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_DWORD,
                std::ptr::null_mut(),
                (&raw mut data).cast(),
                &mut size,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(PlatformError::os(
                "RegGetValueW(BootId)",
                io::Error::from_raw_os_error(status as i32),
            ));
        }
        Ok(format!("windows-{data}"))
    }

    pub(super) fn free_disk_bytes(path: &Path) -> Result<u64, PlatformError> {
        let path = wide(path.as_os_str());
        let mut available = 0u64;
        // SAFETY: `path` is a NUL-terminated wide string; the out pointer is a valid u64;
        // the other out pointers may be null.
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                path.as_ptr(),
                &mut available,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(PlatformError::last_os("GetDiskFreeSpaceExW"));
        }
        Ok(available)
    }
}

#[cfg(unix)]
mod imp {
    use std::ffi::CString;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    use crate::PlatformError;

    #[cfg(target_os = "macos")]
    pub(super) fn boot_id() -> Result<String, PlatformError> {
        let name = c"kern.bootsessionuuid";
        let mut buf = [0u8; 64];
        let mut len = buf.len();
        // SAFETY: `name` is NUL-terminated; `buf` is writable for `len` bytes.
        let rc = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return Err(PlatformError::os(
                "sysctl kern.bootsessionuuid",
                io::Error::last_os_error(),
            ));
        }
        let text = &buf[..len.min(buf.len())];
        let text = text.split(|b| *b == 0).next().unwrap_or_default();
        Ok(String::from_utf8_lossy(text).trim().to_owned())
    }

    #[cfg(not(target_os = "macos"))]
    pub(super) fn boot_id() -> Result<String, PlatformError> {
        let path = "/proc/sys/kernel/random/boot_id";
        std::fs::read_to_string(path)
            .map(|text| text.trim().to_owned())
            .map_err(|e| PlatformError::io("read", path, e))
    }

    pub(super) fn free_disk_bytes(path: &Path) -> Result<u64, PlatformError> {
        let c_path = CString::new(path.as_os_str().as_bytes())
            .map_err(|e| PlatformError::io("statvfs", path, io::Error::other(e)))?;
        // SAFETY: an all-zero statvfs is a valid value for the out parameter.
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: `c_path` is NUL-terminated and `stat` is writable.
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
        if rc != 0 {
            return Err(PlatformError::io(
                "statvfs",
                path,
                io::Error::last_os_error(),
            ));
        }
        #[allow(
            clippy::useless_conversion,
            reason = "the field types differ by platform"
        )]
        let available = u64::from(stat.f_bavail).saturating_mul(u64::from(stat.f_frsize));
        Ok(available)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_boot_id_is_stable_within_a_boot() {
        let first = boot_id().unwrap_or_else(|e| panic!("{e}"));
        assert!(!first.is_empty());
        assert_eq!(boot_id().ok(), Some(first));
    }

    #[test]
    fn free_space_of_the_temp_dir() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        assert!(free_disk_bytes(dir.path()).unwrap_or_else(|e| panic!("{e}")) > 0);
    }
}

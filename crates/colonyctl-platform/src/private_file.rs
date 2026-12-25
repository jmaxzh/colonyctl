//! Files and directories only the current user can read: the data directory, the API
//! token, node tokens, the hub's key files.
//!
//! On Unix a file gets mode `0600` and a directory `0700`. On Windows they get a
//! protected DACL (no inherited entries) with a single entry granting the current user
//! full access (inherited by the contents of a directory). The permissions are part of
//! the creation itself (`open` with a mode on Unix, `CreateFileW`/`CreateDirectoryW` with
//! a security descriptor on Windows), so no other user can open the file in between and
//! keep a handle. Files are written to a temporary file that then replaces the target.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::PlatformError;

/// Writes `contents` to `path` so that only the current user can read it, replacing any
/// existing file atomically. The parent directory is created if missing.
pub fn write_private_file(path: &Path, contents: &[u8]) -> Result<(), PlatformError> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    fs::create_dir_all(&parent).map_err(|e| PlatformError::io("create directory", &parent, e))?;
    let temp = temp_path(&parent, path);
    let result = write_temp_then_rename(&temp, path, contents);
    if result.is_err() {
        // Best effort: the temporary file holds no secret unless the write succeeded.
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Creates the file `path`, which must not exist, so that only the current user can read it,
/// and returns it open for writing. For a secret written where the user says: nothing there
/// is replaced, and no other user can have the file open. The parent directory must exist.
pub fn create_private_file(path: &Path) -> Result<fs::File, PlatformError> {
    imp::create_private(path)
}

/// Whether `path` (a file or a directory) is accessible only by the current user: on Unix
/// no group or other permission bits; on Windows a protected DACL whose only entry allows
/// the current user. `doctor` uses this for token files and the data directory.
pub fn is_private_file(path: &Path) -> Result<bool, PlatformError> {
    imp::is_private(path)
}

/// Files only colonyctl puts in its data directories; an existing directory holding one
/// of them is colonyctl's.
const OWN_ENTRIES: &[&str] = &[
    "hub.lock",
    "node.lock",
    "colonyctl.db",
    "node.db",
    "colonyctl.toml",
    "node.toml",
    "api-token",
    "node-token",
];

/// Creates `path` (and missing parents) as a directory only the current user can access.
/// Used for the data directories.
///
/// An existing directory is left alone when it is private already. Otherwise it is only
/// restricted when it is colonyctl's: empty, inside a private directory, or holding one
/// of colonyctl's own files. Restricting a directory replaces the permissions of
/// everything in it (on Windows the user-only ACL is inherited by the whole tree), so a
/// data directory pointed at an existing directory of other files (a home directory, a
/// project) is refused instead.
pub fn create_private_dir(path: &Path) -> Result<(), PlatformError> {
    if path.is_dir() {
        if is_private_file(path).unwrap_or(false) {
            return Ok(());
        }
        if !is_own_directory(path)? {
            return Err(PlatformError::io(
                "restrict access to",
                path,
                std::io::Error::other(
                    "the directory already holds files colonyctl did not create, and making \
                     it private would change their permissions too; use a new or empty directory",
                ),
            ));
        }
    } else if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| PlatformError::io("create directory", parent, e))?;
    }
    imp::create_private_dir(path)
}

/// Whether an existing directory is colonyctl's to restrict (see [`create_private_dir`]).
fn is_own_directory(path: &Path) -> Result<bool, PlatformError> {
    if path
        .parent()
        .is_some_and(|parent| is_private_file(parent).unwrap_or(false))
    {
        return Ok(true);
    }
    let mut names = Vec::new();
    for entry in fs::read_dir(path).map_err(|e| PlatformError::io("list", path, e))? {
        let entry = entry.map_err(|e| PlatformError::io("list", path, e))?;
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    Ok(names.is_empty()
        || names
            .iter()
            .any(|name| OWN_ENTRIES.contains(&name.as_str())))
}

/// The current user's security identifier as text (`S-1-5-21-...`).
#[cfg(windows)]
pub(crate) fn current_user_sid() -> Result<String, PlatformError> {
    imp::current_user_sid()
}

fn temp_path(dir: &Path, target: &Path) -> PathBuf {
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_owned());
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    dir.join(format!(".{name}.{}-{nanos}.tmp", std::process::id()))
}

fn write_temp_then_rename(
    temp: &Path,
    target: &Path,
    contents: &[u8],
) -> Result<(), PlatformError> {
    let mut file = imp::create_private(temp)?;
    file.write_all(contents)
        .and_then(|()| file.sync_all())
        .map_err(|e| PlatformError::io("write", temp, e))?;
    drop(file);
    fs::rename(temp, target).map_err(|e| PlatformError::io("replace", target, e))
}

#[cfg(unix)]
mod imp {
    use std::fs::{File, OpenOptions};
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    use std::path::Path;

    use crate::PlatformError;

    pub(super) fn create_private(path: &Path) -> Result<File, PlatformError> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| PlatformError::io("create", path, e))?;
        // The umask can only remove bits; set the mode explicitly anyway.
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|e| PlatformError::io("set permissions of", path, e))?;
        Ok(file)
    }

    pub(super) fn create_private_dir(path: &Path) -> Result<(), PlatformError> {
        match std::fs::DirBuilder::new().mode(0o700).create(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && path.is_dir() => {}
            Err(e) => return Err(PlatformError::io("create directory", path, e)),
        }
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| PlatformError::io("set permissions of", path, e))
    }

    pub(super) fn is_private(path: &Path) -> Result<bool, PlatformError> {
        let metadata =
            std::fs::metadata(path).map_err(|e| PlatformError::io("inspect", path, e))?;
        Ok(metadata.permissions().mode() & 0o077 == 0)
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::fs::File;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::path::Path;
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, GENERIC_WRITE,
        HANDLE, INVALID_HANDLE_VALUE, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, GetNamedSecurityInfoW, SE_FILE_OBJECT, SetNamedSecurityInfoW,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_REVISION, AddAccessAllowedAceEx,
        CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetLengthSid,
        GetSecurityDescriptorControl, GetTokenInformation, InitializeAcl,
        InitializeSecurityDescriptor, OBJECT_INHERIT_ACE, PROTECTED_DACL_SECURITY_INFORMATION,
        PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR,
        SetSecurityDescriptorControl, SetSecurityDescriptorDacl, TOKEN_QUERY, TOKEN_USER,
        TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_ALL_ACCESS, FILE_ATTRIBUTE_NORMAL,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    use crate::PlatformError;

    /// `ACCESS_ALLOWED_ACE_TYPE` from `winnt.h`.
    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;

    /// `SECURITY_DESCRIPTOR_REVISION` from `winnt.h`.
    const SECURITY_DESCRIPTOR_REVISION: u32 = 1;

    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            // SAFETY: the handle was returned by OpenProcessToken and is closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// The current user's `TOKEN_USER`, in a buffer aligned for it.
    struct TokenUserBuf(Vec<u64>);

    impl TokenUserBuf {
        fn current() -> Result<Self, PlatformError> {
            let mut token: HANDLE = null_mut();
            // SAFETY: `token` is a valid out pointer; the pseudo handle needs no closing.
            if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
                return Err(PlatformError::last_os("OpenProcessToken"));
            }
            let token = OwnedHandle(token);
            let mut len = 0u32;
            // SAFETY: a null buffer of length 0 asks for the required length.
            let ok = unsafe { GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut len) };
            let error = io::Error::last_os_error();
            if ok == 0 && error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
                return Err(PlatformError::os("GetTokenInformation", error));
            }
            let mut buf = vec![0u64; (len as usize).div_ceil(8)];
            // SAFETY: `buf` holds at least `len` bytes and is 8-byte aligned.
            let ok = unsafe {
                GetTokenInformation(
                    token.0,
                    TokenUser,
                    buf.as_mut_ptr().cast::<c_void>(),
                    len,
                    &mut len,
                )
            };
            if ok == 0 {
                return Err(PlatformError::last_os("GetTokenInformation"));
            }
            Ok(Self(buf))
        }

        fn sid(&self) -> PSID {
            // SAFETY: the buffer was filled by GetTokenInformation(TokenUser) and is
            // aligned for TOKEN_USER; the SID it points to lives inside the buffer.
            unsafe { (*self.0.as_ptr().cast::<TOKEN_USER>()).User.Sid }
        }
    }

    pub(super) fn current_user_sid() -> Result<String, PlatformError> {
        let user = TokenUserBuf::current()?;
        let mut text = null_mut();
        // SAFETY: the SID is valid while `user` lives; `text` is a valid out pointer.
        if unsafe { ConvertSidToStringSidW(user.sid(), &mut text) } == 0 {
            return Err(PlatformError::last_os("ConvertSidToStringSidW"));
        }
        // SAFETY: on success `text` is a NUL-terminated string, freed once with LocalFree.
        unsafe {
            let len = (0..).take_while(|i| *text.add(*i) != 0).count();
            let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
            LocalFree(text.cast::<c_void>());
            Ok(sid)
        }
    }

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    /// A DACL with one entry granting the current user full access; for a directory the
    /// entry is inherited by its contents.
    struct UserOnlyAcl {
        // Owns the ACL's memory, 8-byte aligned.
        buf: Vec<u64>,
    }

    impl UserOnlyAcl {
        fn new(inherit: bool) -> Result<Self, PlatformError> {
            let user = TokenUserBuf::current()?;
            let sid = user.sid();
            // SAFETY: `sid` points to a valid SID inside `user`.
            let sid_len = unsafe { GetLengthSid(sid) } as usize;
            let acl_len =
                size_of::<ACL>() + size_of::<ACCESS_ALLOWED_ACE>() - size_of::<u32>() + sid_len;
            let acl_len = acl_len.next_multiple_of(4);
            let mut buf = vec![0u64; acl_len.div_ceil(8)];
            let acl = buf.as_mut_ptr().cast::<ACL>();
            let acl_len_u32 = u32::try_from(acl_len).map_err(|_| {
                PlatformError::os("InitializeAcl", io::Error::other("ACL too large"))
            })?;
            // SAFETY: `acl` points to a zeroed, aligned buffer of at least `acl_len` bytes.
            if unsafe { InitializeAcl(acl, acl_len_u32, ACL_REVISION) } == 0 {
                return Err(PlatformError::last_os("InitializeAcl"));
            }
            let flags = if inherit {
                OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE
            } else {
                0
            };
            // SAFETY: `acl` was initialised above with room for this entry; `sid` is valid
            // (the entry copies it, so `user` may be dropped afterwards).
            if unsafe { AddAccessAllowedAceEx(acl, ACL_REVISION, flags, FILE_ALL_ACCESS, sid) } == 0
            {
                return Err(PlatformError::last_os("AddAccessAllowedAceEx"));
            }
            Ok(Self { buf })
        }

        fn as_ptr(&mut self) -> *mut ACL {
            self.buf.as_mut_ptr().cast::<ACL>()
        }
    }

    /// Calls `create` with security attributes holding a protected user-only DACL.
    fn with_private_attributes<T>(
        inherit: bool,
        create: impl FnOnce(&SECURITY_ATTRIBUTES) -> T,
    ) -> Result<T, PlatformError> {
        let mut acl = UserOnlyAcl::new(inherit)?;
        let mut descriptor = SECURITY_DESCRIPTOR::default();
        let sd: PSECURITY_DESCRIPTOR = (&raw mut descriptor).cast::<c_void>();
        // SAFETY: `sd` points to a SECURITY_DESCRIPTOR that lives until the end of this
        // function, as does the ACL it refers to.
        unsafe {
            if InitializeSecurityDescriptor(sd, SECURITY_DESCRIPTOR_REVISION) == 0 {
                return Err(PlatformError::last_os("InitializeSecurityDescriptor"));
            }
            if SetSecurityDescriptorDacl(sd, 1, acl.as_ptr(), 0) == 0 {
                return Err(PlatformError::last_os("SetSecurityDescriptorDacl"));
            }
            if SetSecurityDescriptorControl(sd, SE_DACL_PROTECTED, SE_DACL_PROTECTED) == 0 {
                return Err(PlatformError::last_os("SetSecurityDescriptorControl"));
            }
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        Ok(create(&attributes))
    }

    pub(super) fn create_private(path: &Path) -> Result<File, PlatformError> {
        let name = wide(path);
        let handle = with_private_attributes(false, |attributes| {
            // SAFETY: `name` is NUL-terminated; `attributes` and the descriptor it points
            // to are valid for the call.
            unsafe {
                CreateFileW(
                    name.as_ptr(),
                    GENERIC_WRITE,
                    0,
                    attributes,
                    CREATE_NEW,
                    FILE_ATTRIBUTE_NORMAL,
                    null_mut(),
                )
            }
        })?;
        if handle == INVALID_HANDLE_VALUE {
            return Err(PlatformError::io(
                "create",
                path,
                io::Error::last_os_error(),
            ));
        }
        // SAFETY: `handle` is a valid file handle that nothing else owns.
        Ok(unsafe { File::from_raw_handle(handle) })
    }

    pub(super) fn create_private_dir(path: &Path) -> Result<(), PlatformError> {
        let name = wide(path);
        let created = with_private_attributes(true, |attributes| {
            // SAFETY: `name` is NUL-terminated; `attributes` is valid for the call.
            unsafe { CreateDirectoryW(name.as_ptr(), attributes) }
        })?;
        if created != 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_ALREADY_EXISTS as i32) || !path.is_dir() {
            return Err(PlatformError::io("create directory", path, error));
        }
        restrict_to_current_user(path, true)
    }

    fn restrict_to_current_user(path: &Path, inherit: bool) -> Result<(), PlatformError> {
        let mut acl = UserOnlyAcl::new(inherit)?;
        let name = wide(path);
        // SAFETY: `name` is NUL-terminated; `acl` is a valid ACL; owner, group and SACL
        // are not changed.
        let rc = unsafe {
            SetNamedSecurityInfoW(
                name.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                acl.as_ptr(),
                null(),
            )
        };
        if rc != ERROR_SUCCESS {
            return Err(PlatformError::io(
                "restrict access to",
                path,
                io::Error::from_raw_os_error(rc as i32),
            ));
        }
        Ok(())
    }

    struct LocalBox(PSECURITY_DESCRIPTOR);

    impl Drop for LocalBox {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: the descriptor was allocated by GetNamedSecurityInfoW.
                unsafe { LocalFree(self.0) };
            }
        }
    }

    pub(super) fn is_private(path: &Path) -> Result<bool, PlatformError> {
        let name = wide(path);
        let mut dacl: *mut ACL = null_mut();
        let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: `name` is NUL-terminated; the out pointers are valid.
        let rc = unsafe {
            GetNamedSecurityInfoW(
                name.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut descriptor,
            )
        };
        if rc != ERROR_SUCCESS {
            return Err(PlatformError::io(
                "inspect",
                path,
                io::Error::from_raw_os_error(rc as i32),
            ));
        }
        let descriptor = LocalBox(descriptor);
        if dacl.is_null() {
            // A null DACL grants everyone full access.
            return Ok(false);
        }
        let mut control = 0u16;
        let mut revision = 0u32;
        // SAFETY: `descriptor` is a valid security descriptor.
        if unsafe { GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) } == 0 {
            return Err(PlatformError::last_os("GetSecurityDescriptorControl"));
        }
        // SAFETY: `dacl` points into `descriptor`, which is still alive.
        let ace_count = unsafe { (*dacl).AceCount };
        if control & SE_DACL_PROTECTED == 0 || ace_count != 1 {
            return Ok(false);
        }
        let mut ace: *mut c_void = null_mut();
        // SAFETY: index 0 exists (ace_count == 1).
        if unsafe { GetAce(dacl, 0, &mut ace) } == 0 {
            return Err(PlatformError::last_os("GetAce"));
        }
        // SAFETY: `ace` points to an ACE inside the DACL.
        let header = unsafe { *ace.cast::<ACE_HEADER>() };
        if header.AceType != ACCESS_ALLOWED_ACE_TYPE {
            return Ok(false);
        }
        let allowed = ace.cast::<ACCESS_ALLOWED_ACE>();
        // SAFETY: for an allowed ACE the SID starts at `SidStart`.
        let ace_sid: PSID = unsafe { (&raw mut (*allowed).SidStart).cast::<c_void>() };
        let user = TokenUserBuf::current()?;
        // SAFETY: both SIDs are valid.
        Ok(unsafe { EqualSid(ace_sid, user.sid()) } != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_and_replaces_a_private_file() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("sub").join("api-token");
        write_private_file(&path, b"first").unwrap_or_else(|e| panic!("{e}"));
        write_private_file(&path, b"second").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(fs::read(&path).ok().as_deref(), Some(&b"second"[..]));
        assert!(is_private_file(&path).unwrap_or_else(|e| panic!("{e}")));
        // No temporary files are left behind.
        let entries = fs::read_dir(path.parent().unwrap_or(dir.path()))
            .map(|it| it.count())
            .unwrap_or(0);
        assert_eq!(entries, 1);
    }

    #[test]
    fn a_new_private_file_replaces_nothing() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("token");
        let mut file = create_private_file(&path).unwrap_or_else(|e| panic!("{e}"));
        file.write_all(b"secret").unwrap_or_else(|e| panic!("{e}"));
        drop(file);
        assert!(is_private_file(&path).unwrap_or_else(|e| panic!("{e}")));
        assert!(create_private_file(&path).is_err());
        assert_eq!(fs::read(&path).ok().as_deref(), Some(&b"secret"[..]));
    }

    #[test]
    fn private_directories() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let data = dir.path().join("data");
        create_private_dir(&data).unwrap_or_else(|e| panic!("{e}"));
        assert!(is_private_file(&data).unwrap_or_else(|e| panic!("{e}")));
        // Restricting an existing empty directory works too.
        let existing = dir.path().join("existing");
        fs::create_dir(&existing).unwrap_or_else(|e| panic!("{e}"));
        create_private_dir(&existing).unwrap_or_else(|e| panic!("{e}"));
        assert!(is_private_file(&existing).unwrap_or_else(|e| panic!("{e}")));
        // So does one holding colonyctl's own files.
        let own = dir.path().join("own");
        fs::create_dir(&own).unwrap_or_else(|e| panic!("{e}"));
        fs::write(own.join("node.lock"), b"").unwrap_or_else(|e| panic!("{e}"));
        create_private_dir(&own).unwrap_or_else(|e| panic!("{e}"));
        assert!(is_private_file(&own).unwrap_or_else(|e| panic!("{e}")));
        // A directory of other files is refused and left as it was.
        let other = dir.path().join("other");
        fs::create_dir(&other).unwrap_or_else(|e| panic!("{e}"));
        fs::write(other.join("notes.txt"), b"x").unwrap_or_else(|e| panic!("{e}"));
        assert!(create_private_dir(&other).is_err());
        assert!(!is_private_file(&other).unwrap_or(true));
        // A private directory is left alone, whatever it holds.
        fs::write(data.join("notes.txt"), b"x").unwrap_or_else(|e| panic!("{e}"));
        create_private_dir(&data).unwrap_or_else(|e| panic!("{e}"));
        write_private_file(&data.join("api-token"), b"t").unwrap_or_else(|e| panic!("{e}"));
        assert!(is_private_file(&data.join("api-token")).unwrap_or_else(|e| panic!("{e}")));
    }

    #[test]
    fn an_ordinary_file_is_not_private() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("plain");
        fs::write(&path, b"x").unwrap_or_else(|e| panic!("{e}"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644))
                .unwrap_or_else(|e| panic!("{e}"));
        }
        assert!(!is_private_file(&path).unwrap_or_else(|e| panic!("{e}")));
    }
}

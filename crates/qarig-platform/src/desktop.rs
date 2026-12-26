//! The desktop agents work on: whether anybody could see it, and keeping it on while a job
//! needs it. Neither changes a setting of the machine.

/// Whether the desktop of the session this process runs in cannot be used now: its screen is
/// locked, or another session is shown instead. `None` if that cannot be told.
pub fn screen_locked() -> Option<bool> {
    imp::screen_locked()
}

/// Keeps the machine from sleeping for as long as it lives, and with `display` its screen from
/// turning off. It cannot keep anybody from locking the screen or closing a laptop's lid, nor
/// a screen saver with a password from starting.
#[derive(Debug)]
pub struct KeepAwake {
    _held: Option<imp::Held>,
}

impl KeepAwake {
    /// Asks the operating system for it. Where that fails, or on Linux, the guard does nothing.
    pub fn new(display: bool) -> Self {
        Self {
            _held: imp::hold(display),
        }
    }

    /// Whether the operating system took the request.
    pub fn is_held(&self) -> bool {
        self._held.is_some()
    }
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Power::{
        PowerCreateRequest, PowerRequestDisplayRequired, PowerRequestSystemRequired,
        PowerSetRequest,
    };
    use windows_sys::Win32::System::RemoteDesktop::{
        WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK,
        WTS_SESSIONSTATE_UNLOCK, WTSActive, WTSFreeMemory, WTSINFOEXW, WTSQuerySessionInformationW,
        WTSSessionInfoEx,
    };
    use windows_sys::Win32::System::SystemServices::POWER_REQUEST_CONTEXT_VERSION;
    use windows_sys::Win32::System::Threading::{
        POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0,
    };

    pub(super) fn screen_locked() -> Option<bool> {
        let mut buffer = std::ptr::null_mut();
        let mut length = 0u32;
        // SAFETY: both out pointers are valid for the call; the buffer is freed below.
        let ok = unsafe {
            WTSQuerySessionInformationW(
                WTS_CURRENT_SERVER_HANDLE,
                WTS_CURRENT_SESSION,
                WTSSessionInfoEx,
                &mut buffer,
                &mut length,
            )
        };
        if ok == 0 || buffer.is_null() {
            return None;
        }
        let answer = (length as usize >= size_of::<WTSINFOEXW>()).then(|| {
            // SAFETY: the system filled at least a whole `WTSINFOEXW`; it may be unaligned.
            let info = unsafe { std::ptr::read_unaligned(buffer.cast::<WTSINFOEXW>()) };
            // SAFETY: the union has one member, plain numbers, and was read whole above.
            (info.Level == 1).then_some(unsafe { info.Data.WTSInfoExLevel1 })
        });
        // SAFETY: allocated by the call above and freed once.
        unsafe { WTSFreeMemory(buffer.cast()) };
        let session = answer.flatten()?;
        // Shown on no screen: a remote session that was disconnected, or another user's turn.
        if session.SessionState != WTSActive {
            return Some(true);
        }
        match session.SessionFlags as u32 {
            WTS_SESSIONSTATE_LOCK => Some(true),
            WTS_SESSIONSTATE_UNLOCK => Some(false),
            _ => None,
        }
    }

    /// A power request; it ends when its handle is closed, also with the process.
    #[derive(Debug)]
    pub(super) struct Held(HANDLE);

    // SAFETY: the handle belongs to this value alone, and any thread may close it.
    unsafe impl Send for Held {}
    // SAFETY: nothing can be done with a shared reference to it.
    unsafe impl Sync for Held {}

    impl Drop for Held {
        fn drop(&mut self) {
            // SAFETY: the handle is valid and closed exactly once.
            unsafe { CloseHandle(self.0) };
        }
    }

    pub(super) fn hold(display: bool) -> Option<Held> {
        let mut reason: Vec<u16> = "qarig runs a job".encode_utf16().chain([0]).collect();
        let context = REASON_CONTEXT {
            Version: POWER_REQUEST_CONTEXT_VERSION,
            Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
            Reason: REASON_CONTEXT_0 {
                SimpleReasonString: reason.as_mut_ptr(),
            },
        };
        // SAFETY: `context` and the string it points to live through the call, which copies it.
        let handle = unsafe { PowerCreateRequest(&context) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return None;
        }
        let held = Held(handle);
        // SAFETY: the handle is a valid power request.
        let system = unsafe { PowerSetRequest(held.0, PowerRequestSystemRequired) } != 0;
        // SAFETY: as above.
        let screen =
            !display || unsafe { PowerSetRequest(held.0, PowerRequestDisplayRequired) } != 0;
        (system && screen).then_some(held)
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::{CStr, c_char, c_void};
    use std::process::{Child, Command, Stdio};

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGSessionCopyCurrentDictionary() -> *const c_void;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(
            allocator: *const c_void,
            text: *const c_char,
            encoding: u32,
        ) -> *const c_void;
        fn CFDictionaryGetValue(dictionary: *const c_void, key: *const c_void) -> *const c_void;
        fn CFBooleanGetValue(boolean: *const c_void) -> u8;
        fn CFGetTypeID(value: *const c_void) -> usize;
        fn CFBooleanGetTypeID() -> usize;
        fn CFRelease(value: *const c_void);
    }

    const UTF8: u32 = 0x0800_0100;

    /// A flag in the session's dictionary; `None` if it is not there.
    ///
    /// # Safety
    ///
    /// `session` must be a valid `CFDictionary`.
    unsafe fn flag(session: *const c_void, name: &CStr) -> Option<bool> {
        // SAFETY: the name is a valid C string; the key is released below.
        let key = unsafe { CFStringCreateWithCString(std::ptr::null(), name.as_ptr(), UTF8) };
        if key.is_null() {
            return None;
        }
        // SAFETY: `session` is valid by contract and `key` was just created. The value belongs
        // to the dictionary.
        let value = unsafe { CFDictionaryGetValue(session, key) };
        // SAFETY: a value is checked to be a boolean before it is read as one.
        let answer = unsafe {
            (!value.is_null() && CFGetTypeID(value) == CFBooleanGetTypeID())
                .then(|| CFBooleanGetValue(value) != 0)
        };
        // SAFETY: created above, released once.
        unsafe { CFRelease(key) };
        answer
    }

    pub(super) fn screen_locked() -> Option<bool> {
        // SAFETY: a plain call; the result is owned by us, or null without a graphical session.
        let session = unsafe { CGSessionCopyCurrentDictionary() };
        if session.is_null() {
            return None;
        }
        // SAFETY: a valid dictionary until it is released below.
        let (locked, shown) = unsafe {
            (
                flag(session, c"CGSSessionScreenIsLocked"),
                flag(session, c"kCGSSessionOnConsoleKey"),
            )
        };
        // SAFETY: owned by us and released once.
        unsafe { CFRelease(session) };
        // The key for a locked screen is there only while it is.
        Some(locked == Some(true) || shown == Some(false))
    }

    /// macOS's own `caffeinate`, which ends with this process at the latest.
    #[derive(Debug)]
    pub(super) struct Held(Child);

    impl Drop for Held {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    pub(super) fn hold(display: bool) -> Option<Held> {
        let mut command = Command::new("/usr/bin/caffeinate");
        command.args(["-i", "-w", &std::process::id().to_string()]);
        if display {
            command.arg("-d");
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()
            .map(Held)
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod imp {
    #[derive(Debug)]
    pub(super) struct Held;

    pub(super) fn screen_locked() -> Option<bool> {
        None
    }

    pub(super) fn hold(_display: bool) -> Option<Held> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the answers are depends on the machine; that there is one does not, in a desktop
    /// session.
    #[test]
    fn the_machine_takes_the_request() {
        for display in [false, true] {
            let awake = KeepAwake::new(display);
            assert_eq!(
                awake.is_held(),
                cfg!(any(windows, target_os = "macos")),
                "{display}"
            );
        }
        #[cfg(windows)]
        assert!(screen_locked().is_some());
    }
}

//! Whether this program runs in an interactive desktop session.
//!
//! On Windows, agents must run in the logged-in user's desktop session: in session 0
//! (services, SSH logins) Codex's sandboxed command execution times out (spike S1). The
//! node reports the result in `node_info`, the Codex runtime refuses jobs that need its
//! sandbox and warns, and `doctor` checks it.

/// Whether the current process runs in an interactive session, if that can be told.
///
/// On Windows the process's session id must not be 0; `None` if it cannot be queried.
/// On other platforms this is always `Some(true)`: they have no service session that
/// breaks agents.
pub fn interactive_session() -> Option<bool> {
    imp::interactive_session()
}

/// The Windows session this process runs in (0: services and SSH logins); `None` on other
/// platforms or if it cannot be queried.
pub fn session_id() -> Option<u32> {
    imp::session_id()
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;

    pub(super) fn interactive_session() -> Option<bool> {
        session_id().map(|session| session != 0)
    }

    pub(super) fn session_id() -> Option<u32> {
        let mut session = 0u32;
        // SAFETY: `session` is a valid, writable u32 for the duration of the call.
        let ok = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) };
        (ok != 0).then_some(session)
    }
}

#[cfg(not(windows))]
mod imp {
    pub(super) fn interactive_session() -> Option<bool> {
        Some(true)
    }

    pub(super) fn session_id() -> Option<u32> {
        None
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn answers() {
        let answer = super::interactive_session();
        #[cfg(not(windows))]
        assert_eq!(answer, Some(true));
        #[cfg(windows)]
        assert!(answer.is_some());
    }
}

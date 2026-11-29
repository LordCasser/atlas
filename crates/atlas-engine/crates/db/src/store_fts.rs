//! FTS5 and locking helpers used by the Store.
//!
//! These are small utility functions factored out of store.rs
//! to keep the main store module focused on the public API.

/// Strip FTS5 special characters to prevent syntax errors.
/// Returns empty string when input contains no valid query characters.
pub(crate) fn sanitize_fts5_query(raw: &str) -> String {
    let sanitized: String = raw
        .chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace() || *c == '_')
        .collect();
    sanitized.trim().to_string()
}

/// Current time in milliseconds since Unix epoch.
pub(crate) fn chrono_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

/// Check whether a process with the given PID is still alive.
///
/// Uses in-process OS probes (`libc::kill(pid, 0)` on Unix, `OpenProcess` on
/// Windows) without spawning any external binary. On other targets, assumes
/// alive (conservative — won't steal locks).
pub(crate) fn is_process_alive(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }

    #[cfg(unix)]
    {
        let Ok(pid) = libc::pid_t::try_from(pid) else {
            return false;
        };
        // SAFETY: `kill(pid, 0)` sends no signal and only checks process existence.
        let rc = unsafe { libc::kill(pid, 0) };
        if rc == 0 {
            true
        } else {
            std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
        }
    }

    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, GetLastError};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        let Ok(pid) = u32::try_from(pid) else {
            return false;
        };
        // SAFETY: Win32 OpenProcess with query-only access right; handle closed immediately.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if !handle.is_null() {
            unsafe { CloseHandle(handle) };
            true
        } else {
            unsafe { GetLastError() == ERROR_ACCESS_DENIED }
        }
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::is_process_alive;

    #[test]
    fn current_process_is_alive_and_invalid_pids_are_not() {
        assert!(is_process_alive(i64::from(std::process::id())));
        assert!(!is_process_alive(0));
        assert!(!is_process_alive(-1));
    }
}

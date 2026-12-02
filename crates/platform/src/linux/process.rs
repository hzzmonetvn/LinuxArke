//! Linux process helpers: memory usage, liveness checks, priority and spawning.

use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

/// Process memory stats `(peak_working_set, working_set, peak_private, private)` in bytes.
pub fn memory_use() -> Option<(u64, u64, u64, u64)> {
    let mut rss_bytes = None;
    let mut peak_bytes = None;
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmHWM:") {
                if let Some(kb) = rest.split_whitespace().next().and_then(|s| s.parse::<u64>().ok()) {
                    peak_bytes = Some(kb.saturating_mul(1024));
                }
            } else if let Some(rest) = line.strip_prefix("VmRSS:")
                && let Some(kb) = rest.split_whitespace().next().and_then(|s| s.parse::<u64>().ok())
            {
                rss_bytes = Some(kb.saturating_mul(1024));
            }
        }
    }
    let rss = rss_bytes.or_else(|| {
        let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
        let rss_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
        // SAFETY: `sysconf(_SC_PAGESIZE)` has no preconditions.
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let page_size = u64::try_from(page_size).ok().filter(|&p| p > 0)?;
        Some(rss_pages.saturating_mul(page_size))
    })?;
    let peak = peak_bytes.unwrap_or(rss).max(rss);
    Some((peak, rss, peak, rss))
}

/// Whether a process with `pid` is currently running.
pub fn process_running(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: `kill(pid, 0)` probes process existence without sending a signal.
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Full path to the executable of `pid` from `/proc/<pid>/exe`.
pub fn process_exe(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}

/// Polls until `pid` exits or `timeout` elapses.
pub fn wait_for_process(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !process_running(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    !process_running(pid)
}

/// Lowers this thread's scheduling priority (nice +10, best-effort).
pub fn set_thread_background_priority() -> Result<(), crate::types::OsError> {
    // SAFETY: `setpriority(PRIO_PROCESS, 0, 10)` targets the calling thread on Linux.
    let rc = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 10) };
    if rc == 0 {
        Ok(())
    } else {
        let err = std::io::Error::last_os_error();
        Err(crate::types::OsError::from_io(&err))
    }
}

/// Lowers process scheduling priority while resident.
pub fn set_background_priority(background: bool) {
    if background {
        let _ = set_thread_background_priority();
    }
}

/// Lowers I/O priority (best-effort no-op on Linux without elevated CAP_SYS_NICE).
pub const fn lower_io_priority() {}

/// Lowers memory priority (no-op on Linux).
pub const fn set_memory_priority_low(_low: bool) {}

/// Caps working set while resident (no-op on Linux).
pub const fn cap_working_set(_cap: usize) -> Option<(usize, usize)> {
    None
}

/// Lifts working set cap (no-op on Linux).
pub const fn lift_working_set_cap(_min: usize, _max: usize) -> Result<(), std::io::Error> {
    Ok(())
}

/// Trims working set (no-op on Linux).
pub const fn trim_working_set() -> bool {
    false
}

/// Attaches to parent console (already attached on Unix).
pub const fn attach_parent_console() -> bool {
    true
}

/// Returns `command` ready to run as a background helper.
pub const fn as_background_helper(command: &mut Command) -> &mut Command {
    command
}

/// Returns `command` ready to run without creating a console window.
pub const fn without_console(command: &mut Command) -> &mut Command {
    command
}

/// Returns `command` ready to run without any console.
pub const fn without_any_console(command: &mut Command) -> &mut Command {
    command
}

/// Ties a child process's lifetime to Arke (no-op here; pipes handle child teardown).
pub const fn end_with_arke(_child: &Child) {}

/// Allows another process to take foreground focus (no-op on Wayland/X11).
pub const fn allow_foreground(_pid: u32) {}

/// Whether this process owns a visible window (fallback check).
pub const fn has_visible_window() -> bool {
    false
}

/// Registers a crash handler (no-op on Linux; standard backtraces log to stderr).
pub const fn on_crash(_handler: fn(u32, usize, &str)) {}

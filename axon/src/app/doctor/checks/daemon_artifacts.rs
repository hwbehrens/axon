//! Daemon artifact checks: the single-instance lock file and the IPC socket.
//!
//! The daemon's mutual exclusion is an OS-level `flock(2)` it holds for its
//! lifetime (axon/src/daemon/lockfile.rs), and the kernel releases it when
//! the process exits. Doctor therefore treats a *held* lock as the only
//! authoritative evidence that a daemon is running. The PID line inside the
//! file is a diagnostic publication: a live process that merely shares that
//! PID (recycled PID, unrelated holder) must never make doctor report a
//! running daemon, and malformed or dead content must never hide one.
//!
//! A lock file with no live holder is normally a stale leftover that fix mode
//! may remove, but one whose PID line names a live process is the exact state
//! the daemon's own startup backstop refuses to start beside (a pre-flock
//! daemon may still be running). Doctor reports it as manual-only and never
//! deletes the record or the socket that may belong to that daemon (DEC-028).

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::Path;

use anyhow::{Context, Result, bail};

use axon::config::AxonPaths;
use axon::daemon::{
    MAX_LOCK_PID_BYTES, path_refers_to_same_file, pid_is_alive, try_lock_exclusive,
};

use crate::app::doctor::{DoctorArgs, DoctorReport};

pub(in crate::app::doctor) fn check_daemon_artifacts(
    paths: &AxonPaths,
    args: &DoctorArgs,
    report: &mut DoctorReport,
) -> Result<()> {
    let lock_state = inspect_daemon_lock(&paths.daemon_lock)?;
    let socket_ctx = SocketCheckContext {
        daemon_running: matches!(&lock_state, DaemonLockState::Held { .. }),
        live_backstop: matches!(&lock_state, DaemonLockState::LiveBackstop { .. }),
    };
    report_lock_state(&paths.daemon_lock, lock_state, args, report)?;
    check_ipc_socket(&paths.socket, socket_ctx, args, report)
}

#[derive(Clone, Copy)]
struct SocketCheckContext {
    daemon_running: bool,
    live_backstop: bool,
}

fn report_lock_state(
    lock_path: &Path,
    lock_state: DaemonLockState,
    args: &DoctorArgs,
    report: &mut DoctorReport,
) -> Result<()> {
    match lock_state {
        DaemonLockState::Missing => report.add_check(
            "daemon_pid",
            true,
            false,
            "daemon.pid not present".to_string(),
        ),
        DaemonLockState::Held { published } => {
            report.add_check("daemon_pid", true, false, held_message(&published));
        }
        DaemonLockState::NonRegular => report.add_check(
            "daemon_pid",
            false,
            false,
            format!(
                "daemon.pid is not a regular file: {} (manual cleanup required)",
                lock_path.display()
            ),
        ),
        DaemonLockState::LiveBackstop { pid } => report.add_check(
            "daemon_pid",
            false,
            false,
            format!(
                "daemon.pid names live process {pid} that does not hold the lock: \
                 manual removal required (remove {} only if that process is not an AXON daemon)",
                lock_path.display()
            ),
        ),
        DaemonLockState::Stale(stale) => report_stale_lock(lock_path, &stale, args, report)?,
    }
    Ok(())
}

fn report_stale_lock(
    lock_path: &Path,
    stale: &StaleLock,
    args: &DoctorArgs,
    report: &mut DoctorReport,
) -> Result<()> {
    if args.fix {
        remove_stale_lock(lock_path, stale)?;
        report.add_fix(
            "daemon_pid_cleanup",
            format!("removed stale daemon.pid ({})", stale.detail),
        );
        report.add_check(
            "daemon_pid",
            true,
            true,
            "removed stale daemon.pid".to_string(),
        );
    } else {
        report.add_check(
            "daemon_pid",
            false,
            true,
            format!(
                "stale daemon.pid ({}): no process holds the lock",
                stale.detail
            ),
        );
    }
    Ok(())
}

fn check_ipc_socket(
    socket_path: &Path,
    ctx: SocketCheckContext,
    args: &DoctorArgs,
    report: &mut DoctorReport,
) -> Result<()> {
    let meta = match fs::symlink_metadata(socket_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            report_missing_socket(socket_path, ctx.daemon_running, report);
            return Ok(());
        }
        Err(err) => {
            return Err(err).with_context(|| {
                format!("failed to read socket metadata: {}", socket_path.display())
            });
        }
    };
    if !meta.file_type().is_socket() {
        report.add_check(
            "ipc_socket",
            false,
            false,
            format!(
                "socket path exists but is not a unix socket: {} (manual cleanup required)",
                socket_path.display()
            ),
        );
        return Ok(());
    }
    report_present_socket(socket_path, ctx, args, report)
}

fn report_missing_socket(socket_path: &Path, daemon_running: bool, report: &mut DoctorReport) {
    if daemon_running {
        report.add_check(
            "ipc_socket",
            false,
            false,
            format!(
                "daemon appears running but socket is missing: {}",
                socket_path.display()
            ),
        );
    } else {
        report.add_check(
            "ipc_socket",
            true,
            false,
            format!("socket not present ({})", socket_path.display()),
        );
    }
}

fn report_present_socket(
    socket_path: &Path,
    ctx: SocketCheckContext,
    args: &DoctorArgs,
    report: &mut DoctorReport,
) -> Result<()> {
    if ctx.daemon_running {
        report.add_check(
            "ipc_socket",
            true,
            false,
            format!("socket present ({})", socket_path.display()),
        );
    } else if ctx.live_backstop {
        report.add_check(
            "ipc_socket",
            false,
            false,
            format!(
                "socket present but daemon.pid names a live process that does not hold the lock: \
                 manual cleanup required ({})",
                socket_path.display()
            ),
        );
    } else if args.fix {
        fs::remove_file(socket_path)
            .with_context(|| format!("failed removing stale socket: {}", socket_path.display()))?;
        report.add_fix(
            "ipc_socket_cleanup",
            format!("removed stale socket {}", socket_path.display()),
        );
        report.add_check("ipc_socket", true, true, "removed stale socket".to_string());
    } else {
        report.add_check(
            "ipc_socket",
            false,
            true,
            format!(
                "socket exists but no daemon holds the lock: {}",
                socket_path.display()
            ),
        );
    }
    Ok(())
}

/// What the lock file currently proves about a running daemon.
enum DaemonLockState {
    Missing,
    /// A process holds the `flock`: authoritative evidence of a live daemon.
    Held {
        published: PidLine,
    },
    /// Nobody holds the `flock` and the PID line does not name a live
    /// process: the file is a leftover artifact fix mode may remove.
    Stale(StaleLock),
    /// Nobody holds the `flock`, but the PID line names a live process the
    /// daemon's own startup backstop refuses to start beside. Removing the
    /// record could admit a second daemon while a pre-flock daemon still
    /// runs, so doctor reports it as manual-only and never deletes it.
    LiveBackstop {
        pid: u32,
    },
    /// The path is not a regular file; doctor never deletes such a path.
    NonRegular,
}

/// A stale lock file whose `flock` this process holds. Keeping the
/// descriptor open until the fix completes proves no daemon can acquire the
/// lock between the probe and the unlink, mirroring the daemon's own
/// release-while-locked discipline.
struct StaleLock {
    file: File,
    detail: String,
}

/// The diagnostic PID line published inside the lock file. Never liveness
/// evidence on its own, but a live value decides fix-mode classification:
/// the daemon's startup backstop treats such a record as a possible
/// pre-flock daemon, so doctor reports it as manual-only.
enum PidLine {
    Missing,
    Invalid(String),
    Valid(u32),
}

impl PidLine {
    fn detail(&self) -> String {
        match self {
            Self::Missing => "empty pid line".to_string(),
            Self::Invalid(raw) => format!("invalid pid value '{raw}'"),
            Self::Valid(pid) => format!("pid {pid}"),
        }
    }
}

enum LockFileOpen {
    Missing,
    NonRegular,
    Opened(File),
}

fn open_lock_file_nofollow(path: &Path) -> Result<LockFileOpen> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_file() => return Ok(LockFileOpen::NonRegular),
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(LockFileOpen::Missing),
        Err(err) => {
            return Err(err).with_context(|| format!("failed to inspect {}", path.display()));
        }
    }
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(LockFileOpen::Missing),
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => return Ok(LockFileOpen::NonRegular),
        Err(err) => return Err(err).with_context(|| format!("failed to open {}", path.display())),
    };
    let meta = file
        .metadata()
        .with_context(|| format!("failed to inspect {}", path.display()))?;
    if !meta.file_type().is_file() {
        return Ok(LockFileOpen::NonRegular);
    }
    Ok(LockFileOpen::Opened(file))
}

fn inspect_daemon_lock(path: &Path) -> Result<DaemonLockState> {
    let file = match open_lock_file_nofollow(path)? {
        LockFileOpen::Missing => return Ok(DaemonLockState::Missing),
        LockFileOpen::NonRegular => return Ok(DaemonLockState::NonRegular),
        LockFileOpen::Opened(file) => file,
    };

    match try_lock_exclusive(&file) {
        Ok(()) => match read_pid_line(&file)? {
            PidLine::Valid(pid) if pid_is_alive(pid) => Ok(DaemonLockState::LiveBackstop { pid }),
            published => Ok(DaemonLockState::Stale(StaleLock {
                file,
                detail: published.detail(),
            })),
        },
        Err(err) if err.kind() == ErrorKind::WouldBlock => Ok(DaemonLockState::Held {
            published: read_pid_line(&file)?,
        }),
        Err(err) => Err(err).with_context(|| format!("failed to lock {}", path.display())),
    }
}

fn held_message(published: &PidLine) -> String {
    match published {
        // The lock holder is alive by definition; a dead or missing PID line
        // is a diagnostic hint (startup in progress, or a foreign holder),
        // never a contradiction.
        PidLine::Valid(pid) if pid_is_alive(*pid) => {
            format!("daemon.pid is locked by a running daemon (pid {pid})")
        }
        PidLine::Valid(pid) => {
            format!("daemon.pid is locked by a running daemon (published pid {pid} is not running)")
        }
        PidLine::Invalid(raw) => {
            format!("daemon.pid is locked by a running daemon (published pid is unusable: '{raw}')")
        }
        PidLine::Missing => {
            "daemon.pid is locked by a running daemon (no published pid)".to_string()
        }
    }
}

fn read_pid_line(file: &File) -> Result<PidLine> {
    let mut raw_bytes = Vec::new();
    file.take(MAX_LOCK_PID_BYTES + 1)
        .read_to_end(&mut raw_bytes)
        .context("failed to read daemon lock file")?;

    if raw_bytes.len() as u64 > MAX_LOCK_PID_BYTES {
        let preview = String::from_utf8_lossy(&raw_bytes[..MAX_LOCK_PID_BYTES as usize]);
        return Ok(PidLine::Invalid(format!("{}...", preview.trim())));
    }
    let Ok(raw) = std::str::from_utf8(&raw_bytes) else {
        return Ok(PidLine::Invalid("<non-utf8>".to_string()));
    };

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(PidLine::Missing);
    }
    match trimmed.parse::<u32>() {
        Ok(pid) => Ok(PidLine::Valid(pid)),
        Err(_) => Ok(PidLine::Invalid(compact_value(trimmed))),
    }
}

/// Remove a stale lock file while still holding its `flock`, and only if the
/// path still names the inode this process locked: if the file was replaced
/// (a daemon started concurrently), leave the new file alone.
fn remove_stale_lock(path: &Path, stale: &StaleLock) -> Result<()> {
    if !path_refers_to_same_file(&stale.file, path) {
        bail!("daemon.pid was replaced while it was being inspected; refusing to remove it");
    }
    fs::remove_file(path)
        .with_context(|| format!("failed removing stale daemon.pid: {}", path.display()))?;
    Ok(())
}

fn compact_value(value: &str) -> String {
    let max_chars = 64;
    let len = value.chars().count();
    if len <= max_chars {
        return value.to_string();
    }

    let mut prefix: String = value.chars().take(max_chars).collect();
    prefix.push_str("...");
    prefix
}

#[cfg(test)]
#[path = "daemon_artifact_tests.rs"]
mod tests;

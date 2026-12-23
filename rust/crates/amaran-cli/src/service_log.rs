//! Size-based rotation of the circadian service logs (port of `daylightSimulation/serviceLog.ts`).

use std::path::{Path, PathBuf};

/// Rotate a service log once it passes this size, keeping one previous generation (`<log>.1`).
pub const SERVICE_LOG_MAX_BYTES: u64 = 5 * 1024 * 1024;

/// Log files the launchd and systemd circadian services are known to append to.
pub fn service_log_candidates(home: &Path, config_dir: &Path) -> Vec<PathBuf> {
    let names = ["circadian.log", "circadian-error.log"];
    let logs = home.join("Library").join("Logs");
    let mut out = vec![
        logs.join("amaran-circadian-service.log"),
        logs.join("amaran-circadian-service-error.log"),
    ];
    out.extend(names.iter().map(|name| config_dir.join(name)));
    out.extend(
        names
            .iter()
            .map(|name| home.join(".config").join("amaran-cli").join(name)),
    );
    out
}

/// Services append stdout/stderr to plain files (launchd `StandardOutPath`, systemd `append:`),
/// which nothing rotates. Each run of the per-minute service reopens those files, so renaming an
/// oversized file here makes the next run start a fresh one. This run keeps writing to the
/// renamed `.1` file through its already-open descriptor.
///
/// Never fails: log housekeeping must not stop the lighting run (e.g. a read-only sandboxed home).
pub fn rotate_service_logs(fds: &[i32], max_bytes: u64, candidates: &[PathBuf]) -> Vec<PathBuf> {
    let mut rotated: Vec<PathBuf> = Vec::new();
    for &fd in fds {
        let Some(file) = log_path_for_descriptor(fd, candidates) else {
            continue;
        };
        if rotated.contains(&file) {
            continue;
        }
        let Ok(meta) = std::fs::metadata(&file) else {
            continue;
        };
        if !meta.is_file() || meta.len() <= max_bytes {
            continue;
        }
        let mut target = file.clone().into_os_string();
        target.push(".1");
        if std::fs::rename(&file, PathBuf::from(target)).is_ok() {
            rotated.push(file);
        }
    }
    rotated
}

/// Log files the BLE daemon LaunchAgent is known to append to.
pub fn ble_service_log_candidates(home: &Path) -> Vec<PathBuf> {
    let logs = home.join("Library").join("Logs").join("amaran-cli");
    vec![logs.join("ble.log"), logs.join("ble-error.log")]
}

/// Rotates oversized BLE service logs in-place for a long-running daemon: renames `<log>` to
/// `<log>.1`, opens a fresh `<log>` for append, and redirects the open descriptor via `dup2` so
/// subsequent output lands in the new file without restarting the process.
///
/// Never fails: log housekeeping must not interrupt lighting control.
#[cfg(unix)]
pub fn rotate_and_reopen_service_logs(
    fds: &[i32],
    max_bytes: u64,
    candidates: &[PathBuf],
) -> Vec<PathBuf> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    let mut matched: Vec<(i32, PathBuf)> = Vec::new();
    let mut to_rotate: Vec<PathBuf> = Vec::new();
    for &fd in fds {
        let Some(file) = log_path_for_descriptor(fd, candidates) else {
            continue;
        };
        let Ok(meta) = std::fs::metadata(&file) else {
            continue;
        };
        if !meta.is_file() || meta.len() <= max_bytes {
            continue;
        }
        if !to_rotate.contains(&file) {
            to_rotate.push(file.clone());
        }
        matched.push((fd, file));
    }

    let mut rotated: Vec<PathBuf> = Vec::new();
    for file in to_rotate {
        let mut target = file.clone().into_os_string();
        target.push(".1");
        if std::fs::rename(&file, PathBuf::from(target)).is_err() {
            continue;
        }
        let Ok(fresh) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&file)
        else {
            continue;
        };
        let mut redirected = false;
        for (fd, path) in &matched {
            if path == &file {
                // SAFETY: fresh is an open file descriptor and fd is a valid target descriptor.
                if unsafe { libc::dup2(fresh.as_raw_fd(), *fd) } >= 0 {
                    redirected = true;
                }
            }
        }
        if redirected {
            rotated.push(file);
        }
    }
    rotated
}

#[cfg(not(unix))]
pub fn rotate_and_reopen_service_logs(
    _fds: &[i32],
    _max_bytes: u64,
    _candidates: &[PathBuf],
) -> Vec<PathBuf> {
    Vec::new()
}

/// Rotates and reopens the BLE LaunchAgent logs on stdout/stderr when they pass 5 MB.
pub fn rotate_default_ble_service_logs() -> Vec<PathBuf> {
    let candidates = ble_service_log_candidates(&crate::config::home_dir());
    rotate_and_reopen_service_logs(&[1, 2], SERVICE_LOG_MAX_BYTES, &candidates)
}

/// `rotateServiceLogs()` with the defaults: stdout and stderr, 5 MB, the known log paths.
pub fn rotate_default_service_logs() -> Vec<PathBuf> {
    let candidates =
        service_log_candidates(&crate::config::home_dir(), &crate::config::config_dir());
    rotate_service_logs(&[1, 2], SERVICE_LOG_MAX_BYTES, &candidates)
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
fn log_path_for_descriptor(fd: i32, candidates: &[PathBuf]) -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: fstat only writes into the zeroed struct; an invalid descriptor yields EBADF.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut stat) } != 0 {
        return None;
    }
    if (stat.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return None;
    }
    // Only ever rotate the known service logs, never an arbitrary file output was redirected to.
    candidates
        .iter()
        .find(|candidate| {
            std::fs::metadata(candidate)
                .is_ok_and(|m| m.dev() == stat.st_dev as u64 && m.ino() == stat.st_ino as u64)
        })
        .cloned()
}

#[cfg(not(unix))]
fn log_path_for_descriptor(_fd: i32, _candidates: &[PathBuf]) -> Option<PathBuf> {
    None
}

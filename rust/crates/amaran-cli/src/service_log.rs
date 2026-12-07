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

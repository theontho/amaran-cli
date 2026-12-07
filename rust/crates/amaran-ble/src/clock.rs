//! Time, cancellation and deadline helpers (ports of `async.ts` and the
//! `AbortSignal`/`setTimeout` patterns used throughout the TypeScript daemon).
//!
//! [`now_ms`] is the system wall clock plus any virtual advance of Tokio's
//! clock, so tests running with a paused clock see backoff and override expiry
//! move exactly like `Date.now()` under Vitest fake timers.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio_util::sync::CancellationToken;

use crate::error::{BleError, Result};

/// Milliseconds since the Unix epoch.
///
/// This reads the system wall clock on every call, so NTP corrections are
/// honoured and persisted expiries stay comparable with `Date.now()` in the
/// Node.js daemon. Tokio's clock only contributes its offset from real time:
/// zero normally, and the virtual advance when a test pauses the clock, so
/// backoff and override expiry move like `Date.now()` under fake timers.
pub fn now_ms() -> i64 {
    let wall = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    let virtual_now = tokio::time::Instant::now().into_std();
    let real_now = std::time::Instant::now();
    let offset = if virtual_now >= real_now {
        virtual_now.duration_since(real_now).as_millis() as i64
    } else {
        -(real_now.duration_since(virtual_now).as_millis() as i64)
    };
    wall + offset
}

/// The ISO timestamp of [`now_ms`], like `new Date().toISOString()`.
pub fn iso_now() -> String {
    amaran_mesh::util::iso_from_millis(now_ms())
}

const DEFAULT_ABORT: &str = "This operation was aborted";

/// A cloneable cancellation signal with a reason (an `AbortController`).
#[derive(Clone, Debug, Default)]
pub struct Signal {
    token: CancellationToken,
    reason: Arc<Mutex<Option<BleError>>>,
    parent: Option<Box<Signal>>,
}

impl Signal {
    pub fn new() -> Self {
        Self::default()
    }

    /// A signal aborted when `self` is, or on its own.
    pub fn child(&self) -> Self {
        Self {
            token: self.token.child_token(),
            reason: Arc::default(),
            parent: Some(Box::new(self.clone())),
        }
    }

    /// A signal that aborts itself after `ms` (`AbortSignal.timeout`).
    pub fn timeout(ms: u64) -> Self {
        let signal = Self::new();
        let clone = signal.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = tokio::time::sleep(Duration::from_millis(ms)) => {
                    clone.abort_with(BleError::Aborted { message: "The operation was aborted due to timeout".into() });
                }
                () = clone.token.cancelled() => {}
            }
        });
        signal
    }

    /// Aborts with the default reason.
    pub fn abort(&self) {
        self.abort_with(BleError::Aborted {
            message: DEFAULT_ABORT.into(),
        });
    }

    /// Aborts with `reason`; the first reason wins.
    pub fn abort_with(&self, reason: BleError) {
        {
            let mut slot = self.reason.lock().unwrap();
            if slot.is_none() && !self.token.is_cancelled() {
                *slot = Some(reason);
            }
        }
        self.token.cancel();
    }

    pub fn is_aborted(&self) -> bool {
        self.token.is_cancelled()
    }

    /// The abort reason as an error.
    pub fn reason(&self) -> BleError {
        if let Some(reason) = self.reason.lock().unwrap().clone() {
            return reason;
        }
        if let Some(parent) = &self.parent
            && parent.is_aborted()
        {
            return parent.reason();
        }
        BleError::Aborted {
            message: DEFAULT_ABORT.into(),
        }
    }

    /// `signal.throwIfAborted()`.
    pub fn check(&self) -> Result<()> {
        if self.is_aborted() {
            Err(self.reason())
        } else {
            Ok(())
        }
    }

    pub async fn cancelled(&self) {
        self.token.cancelled().await;
    }

    /// A guard that aborts the signal with `reason` when dropped.
    pub fn abort_on_drop(&self, reason: &str) -> AbortOnDrop {
        AbortOnDrop {
            signal: self.clone(),
            reason: reason.to_owned(),
            armed: true,
        }
    }
}

/// Aborts its signal when dropped unless disarmed.
pub struct AbortOnDrop {
    signal: Signal,
    reason: String,
    armed: bool,
}

impl AbortOnDrop {
    pub fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.signal.abort_with(BleError::Aborted {
                message: self.reason.clone(),
            });
        }
    }
}

/// `checkAborted(signal)` for an optional signal.
pub fn check(signal: Option<&Signal>) -> Result<()> {
    signal.map_or(Ok(()), Signal::check)
}

/// Sleeps, failing early with the abort reason if `signal` fires.
pub async fn sleep(ms: u64, signal: Option<&Signal>) -> Result<()> {
    let Some(signal) = signal else {
        tokio::time::sleep(Duration::from_millis(ms)).await;
        return Ok(());
    };
    signal.check()?;
    tokio::select! {
        () = tokio::time::sleep(Duration::from_millis(ms)) => Ok(()),
        () = signal.cancelled() => Err(signal.reason()),
    }
}

/// Races `operation` against a timer (`deadline` from `async.ts`).
pub async fn deadline<T>(
    operation: impl Future<Output = Result<T>>,
    ms: u64,
    label: &str,
) -> Result<T> {
    match tokio::time::timeout(Duration::from_millis(ms), operation).await {
        Ok(result) => result,
        Err(_) => Err(BleError::deadline(label)),
    }
}

#[cfg(test)]
mod wall_clock_tests {
    use super::*;

    fn system_ms() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
    }

    #[tokio::test]
    async fn follows_the_system_clock_on_every_call() {
        // Not cached from the first call, so NTP corrections apply at once.
        let _ = now_ms();
        std::thread::sleep(Duration::from_millis(20));
        assert!((now_ms() - system_ms()).abs() < 50);
    }

    #[tokio::test(start_paused = true)]
    async fn advances_with_a_paused_tokio_clock() {
        let start = now_ms();
        tokio::time::advance(Duration::from_secs(1800)).await;
        let advanced = now_ms() - start;
        // Whole-millisecond rounding of the real-time drift can cost a millisecond.
        assert!((1_799_900..1_800_200).contains(&advanced), "{advanced}");
    }
}

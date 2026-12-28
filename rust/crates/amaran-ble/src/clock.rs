//! Time, cancellation and deadline helpers (ports of `async.ts` and the
//! `AbortSignal`/`setTimeout` patterns used throughout the TypeScript daemon).
//!
//! [`now_ms`] is wall-clock milliseconds that advance with Tokio's clock, so
//! tests running with a paused clock see backoff and override expiry move
//! exactly like `Date.now()` under Vitest fake timers. It follows steps of the
//! system clock (NTP corrections) larger than a second.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::stream::{self, StreamExt, TryStreamExt};
use tokio_util::sync::CancellationToken;

use crate::error::{BleError, Result};

/// Bounded BLE mesh read/config pipeline concurrency.
pub const MESH_PIPELINE_WIDTH: usize = 6;

/// Runs `f` over `items` with bounded concurrency, preserving input order.
pub async fn map_bounded<T, R, F, Fut>(items: Vec<T>, concurrency: usize, f: F) -> Vec<R>
where
    F: FnMut(T) -> Fut,
    Fut: Future<Output = R>,
{
    if items.is_empty() {
        return Vec::new();
    }
    let width = concurrency.max(1).min(items.len());
    stream::iter(items.into_iter().map(f))
        .buffered(width)
        .collect()
        .await
}

/// Runs fallible `f` over `items` with bounded concurrency, preserving input order.
pub async fn try_map_bounded<T, R, F, Fut>(
    items: Vec<T>,
    concurrency: usize,
    f: F,
) -> Result<Vec<R>>
where
    F: FnMut(T) -> Fut,
    Fut: Future<Output = Result<R>>,
{
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let width = concurrency.max(1).min(items.len());
    stream::iter(items.into_iter().map(f))
        .buffered(width)
        .try_collect()
        .await
}

/// How far the system clock may disagree with the anchor before it is taken
/// as a clock step (an NTP correction) and the anchor moves to follow it.
const STEP_MS: i64 = 1000;

fn system_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

/// The anchor after observing `wall` when the anchored clock expected
/// `expected`: unchanged for sub-second drift, moved by a clock step.
fn reanchor(anchor: i64, expected: i64, wall: i64) -> i64 {
    let step = wall - expected;
    if step.abs() > STEP_MS {
        anchor + step
    } else {
        anchor
    }
}

/// Milliseconds since the Unix epoch.
///
/// Elapsed time comes from a monotonic anchor, so it is steady between calls
/// and advances with Tokio's clock (tests with a paused clock see backoff and
/// override expiry move like `Date.now()` under fake timers). Every call also
/// compares the anchor with the system clock and follows a step of more than
/// a second, so NTP corrections reach persisted hold expiries.
pub fn now_ms() -> i64 {
    static BASE: Mutex<Option<(i64, std::time::Instant)>> = Mutex::new(None);
    let mut base = BASE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (anchor, start) = *base.get_or_insert_with(|| (system_ms(), std::time::Instant::now()));
    let real_elapsed = std::time::Instant::now()
        .saturating_duration_since(start)
        .as_millis() as i64;
    let anchor = reanchor(anchor, anchor + real_elapsed, system_ms());
    *base = Some((anchor, start));
    let elapsed = tokio::time::Instant::now()
        .into_std()
        .saturating_duration_since(start)
        .as_millis() as i64;
    anchor + elapsed
}

/// Milliseconds on a monotonic clock that advances with Tokio's clock. Use it
/// for durations and pacing (fades, timelines, queue expiry), never for
/// timestamps: unlike [`now_ms`] it ignores system-clock steps.
pub fn monotonic_ms() -> i64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let start = *START.get_or_init(std::time::Instant::now);
    tokio::time::Instant::now()
        .into_std()
        .saturating_duration_since(start)
        .as_millis() as i64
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

    #[tokio::test]
    async fn follows_the_system_clock_on_every_call() {
        // Not cached from the first call, so NTP corrections apply at once.
        let _ = now_ms();
        std::thread::sleep(Duration::from_millis(20));
        assert!((now_ms() - system_ms()).abs() < 50);
    }

    #[tokio::test(start_paused = true)]
    async fn monotonic_time_advances_with_a_paused_tokio_clock() {
        monotonic_ms();
        tokio::time::advance(Duration::from_secs(1)).await;
        let start = monotonic_ms();
        tokio::time::advance(Duration::from_millis(2500)).await;
        assert_eq!(monotonic_ms() - start, 2500);
    }

    #[test]
    fn follows_clock_steps_but_not_sub_second_drift() {
        assert_eq!(reanchor(1_000, 5_000, 5_400), 1_000);
        assert_eq!(reanchor(1_000, 5_000, 4_100), 1_000);
        // NTP steps the clock forward by an hour, then back by 30 s.
        assert_eq!(reanchor(1_000, 5_000, 3_605_000), 3_601_000);
        assert_eq!(reanchor(1_000, 5_000, -25_000), -29_000);
    }

    #[tokio::test(start_paused = true)]
    async fn advances_with_a_paused_tokio_clock() {
        // The paused clock froze when the runtime started, possibly just before
        // now_ms() set its anchor; move past the anchor before measuring.
        now_ms();
        tokio::time::advance(Duration::from_secs(1)).await;
        let start = now_ms();
        tokio::time::advance(Duration::from_secs(1800)).await;
        assert_eq!(now_ms() - start, 1_800_000);
    }
}

//! Plug-in point for the circadian scheduler and its dashboard routes.
//!
//! The TypeScript daemon runs `CircadianScheduler` in-process and serves
//! `/dashboard/circadian` and `/dashboard/circadian/settings` from it. That
//! logic lives in the circadian crate; it plugs in here through
//! [`CircadianService`]. Without one, the daemon behaves like a TypeScript
//! server created without circadian options: the routes answer 400 with
//! "Circadian dashboard status is unavailable" and the health features
//! `circadianDashboard`/`circadianSettings` are `false`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::Value;

use amaran_mesh::MeshLight;

use crate::clock::now_ms;
use crate::controller::{Args, VerifiedController};
use crate::error::{BleError, Result};

#[async_trait]
pub trait CircadianService: Send + Sync {
    /// The `CircadianDashboardStatus` JSON for `GET /dashboard/circadian`.
    async fn status(&self) -> Result<Value>;
    /// Applies `POST /dashboard/circadian/settings` and returns the new status.
    async fn update_settings(&self, _body: Args) -> Result<Value> {
        Err(BleError::msg("Circadian settings are unavailable"))
    }
    /// Runs one immediate circadian calculation and update cycle.
    async fn tick(&self) -> Result<Value> {
        Err(BleError::msg("Circadian tick is unavailable"))
    }
    /// Computes the multi-curve circadian schedule table and sun times for `GET /dashboard/circadian/table`.
    async fn schedule_table(&self, _query: &BTreeMap<String, String>) -> Result<Value> {
        Err(BleError::msg("Circadian schedule table is unavailable"))
    }
    fn supports_settings(&self) -> bool {
        true
    }
    fn supports_tick(&self) -> bool {
        false
    }
    /// Starts the in-daemon scheduler once the HTTP API is listening.
    fn start(&self) {}
    /// Re-reads settings after the dashboard changed them.
    fn refresh(&self) {}
    /// Stops the scheduler during shutdown.
    async fn stop(&self) {}
}

/// What a circadian implementation receives at daemon startup.
#[derive(Clone)]
pub struct CircadianContext {
    /// Use [`VerifiedController::automatic_cct`] to apply targets; it skips
    /// held, sleeping, overheating and stopped-fan fixtures.
    pub controller: VerifiedController,
    pub lights: Vec<MeshLight>,
    /// The app config directory (`config.json` lives here).
    pub config_dir: PathBuf,
}

/// Builds the circadian service for a daemon.
pub type CircadianFactory = Box<dyn FnOnce(CircadianContext) -> Arc<dyn CircadianService> + Send>;

#[derive(Default)]
struct CacheState {
    generation: u64,
    entry: Option<(i64, Value)>,
}

/// Caches `status()` for 30 s and refreshes it after settings changes, as `daemon.ts` does.
pub struct CachedCircadian {
    inner: Arc<dyn CircadianService>,
    cache: Mutex<CacheState>,
}

impl CachedCircadian {
    pub fn new(inner: Arc<dyn CircadianService>) -> Self {
        Self {
            inner,
            cache: Mutex::new(CacheState::default()),
        }
    }

    fn invalidate(&self) -> u64 {
        let mut state = self.cache.lock().unwrap();
        state.generation = state.generation.wrapping_add(1);
        state.entry = None;
        state.generation
    }

    async fn refresh_cached(&self, generation: u64) -> Result<Value> {
        let value = self.inner.status().await?;
        let mut state = self.cache.lock().unwrap();
        if state.generation == generation {
            state.entry = Some((now_ms() + 30_000, value.clone()));
        }
        Ok(value)
    }
}

#[async_trait]
impl CircadianService for CachedCircadian {
    async fn status(&self) -> Result<Value> {
        let generation = {
            let state = self.cache.lock().unwrap();
            if let Some((expires, value)) = &state.entry
                && *expires > now_ms()
            {
                return Ok(value.clone());
            }
            state.generation
        };
        self.refresh_cached(generation).await
    }
    async fn update_settings(&self, body: Args) -> Result<Value> {
        self.invalidate();
        self.inner.update_settings(body).await?;
        self.inner.refresh();
        let generation = self.invalidate();
        self.refresh_cached(generation).await
    }
    async fn tick(&self) -> Result<Value> {
        self.invalidate();
        self.inner.tick().await?;
        let generation = self.invalidate();
        self.refresh_cached(generation).await
    }
    async fn schedule_table(&self, query: &BTreeMap<String, String>) -> Result<Value> {
        self.inner.schedule_table(query).await
    }
    fn supports_settings(&self) -> bool {
        self.inner.supports_settings()
    }
    fn supports_tick(&self) -> bool {
        self.inner.supports_tick()
    }
    fn start(&self) {
        self.inner.start();
    }
    fn refresh(&self) {
        self.inner.refresh();
    }
    async fn stop(&self) {
        self.inner.stop().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    struct StaleRaceService {
        ticks: AtomicUsize,
        status_calls: AtomicUsize,
        release_first: Notify,
    }

    #[async_trait]
    impl CircadianService for StaleRaceService {
        async fn status(&self) -> Result<Value> {
            let call = self.status_calls.fetch_add(1, Ordering::SeqCst);
            let value = json!({ "tickCount": self.ticks.load(Ordering::SeqCst) });
            if call == 0 {
                self.release_first.notified().await;
            }
            Ok(value)
        }

        async fn tick(&self) -> Result<Value> {
            self.ticks.fetch_add(1, Ordering::SeqCst);
            Ok(Value::Null)
        }

        fn supports_tick(&self) -> bool {
            true
        }
    }

    #[tokio::test]
    async fn stale_status_read_does_not_overwrite_post_tick_cache() {
        let inner = Arc::new(StaleRaceService {
            ticks: AtomicUsize::new(0),
            status_calls: AtomicUsize::new(0),
            release_first: Notify::new(),
        });
        let cached = Arc::new(CachedCircadian::new(inner.clone()));

        let stale_reader = {
            let cached = cached.clone();
            tokio::spawn(async move { cached.status().await })
        };
        tokio::task::yield_now().await;

        let ticked = cached.tick().await.unwrap();
        assert_eq!(ticked, json!({ "tickCount": 1 }));

        inner.release_first.notify_one();
        let stale = stale_reader.await.unwrap().unwrap();
        assert_eq!(stale, json!({ "tickCount": 0 }));

        let current = cached.status().await.unwrap();
        assert_eq!(current, json!({ "tickCount": 1 }));
    }
}

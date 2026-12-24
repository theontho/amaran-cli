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
    /// Computes the multi-curve circadian schedule table and sun times for `GET /dashboard/circadian/table`.
    async fn schedule_table(&self, _query: &BTreeMap<String, String>) -> Result<Value> {
        Err(BleError::msg("Circadian schedule table is unavailable"))
    }
    fn supports_settings(&self) -> bool {
        true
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

/// Caches `status()` for 30 s and refreshes it after settings changes, as `daemon.ts` does.
pub struct CachedCircadian {
    inner: Arc<dyn CircadianService>,
    cache: Mutex<Option<(i64, Value)>>,
}

impl CachedCircadian {
    pub fn new(inner: Arc<dyn CircadianService>) -> Self {
        Self {
            inner,
            cache: Mutex::new(None),
        }
    }
}

#[async_trait]
impl CircadianService for CachedCircadian {
    async fn status(&self) -> Result<Value> {
        if let Some((expires, value)) = self.cache.lock().unwrap().clone()
            && expires > now_ms()
        {
            return Ok(value);
        }
        let value = self.inner.status().await?;
        *self.cache.lock().unwrap() = Some((now_ms() + 30_000, value.clone()));
        Ok(value)
    }
    async fn update_settings(&self, body: Args) -> Result<Value> {
        self.inner.update_settings(body).await?;
        self.inner.refresh();
        *self.cache.lock().unwrap() = None;
        let value = self.inner.status().await?;
        *self.cache.lock().unwrap() = Some((now_ms() + 30_000, value.clone()));
        Ok(value)
    }
    async fn schedule_table(&self, query: &BTreeMap<String, String>) -> Result<Value> {
        self.inner.schedule_table(query).await
    }
    fn supports_settings(&self) -> bool {
        self.inner.supports_settings()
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

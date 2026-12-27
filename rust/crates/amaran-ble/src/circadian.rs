//! Plug-in point for the circadian scheduler and its dashboard routes.
//!
//! The TypeScript daemon runs `CircadianScheduler` in-process and serves
//! `/dashboard/circadian` and `/dashboard/circadian/settings` from it. That
//! logic lives in the circadian crate; it plugs in here through
//! [`CircadianService`]. Without one, the daemon behaves like a TypeScript
//! server created without circadian options: the routes answer 400 with
//! "Circadian dashboard status is unavailable" and the health features
//! `circadianDashboard`/`circadianSettings` are `false`.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Bytes;
use indexmap::IndexMap;
use serde_json::{Value, json};
use tokio::sync::watch;

use amaran_mesh::MeshLight;

use crate::clock::now_ms;
use crate::controller::{Args, VerifiedController};
use crate::error::{BleError, Result};

const CIRCADIAN_CACHE_TTL_MS: i64 = 30_000;
const TABLE_CACHE_MAX_ENTRIES: usize = 16;

fn serialize_envelope(value: &Value) -> Result<Bytes> {
    Ok(Bytes::from(serde_json::to_vec(
        &json!({ "ok": true, "result": value }),
    )?))
}

fn unwrap_envelope(bytes: &Bytes) -> Result<Value> {
    let mut parsed: Value = serde_json::from_slice(bytes)?;
    Ok(parsed
        .get_mut("result")
        .map(Value::take)
        .unwrap_or(Value::Null))
}

fn local_calendar_date(ms: i64) -> String {
    let ts = jiff::Timestamp::from_millisecond(ms).unwrap_or_else(|_| jiff::Timestamp::now());
    let d = ts.to_zoned(jiff::tz::TimeZone::system()).date();
    format!("{:04}-{:02}-{:02}", d.year(), d.month(), d.day())
}

type TableCacheKey = BTreeMap<String, String>;

fn canonical_table_key(query: &BTreeMap<String, String>, now: i64) -> TableCacheKey {
    let mut key = BTreeMap::new();
    for (k, raw_v) in query {
        let v = raw_v.trim();
        if !v.is_empty() {
            key.insert(k.clone(), v.to_owned());
        }
    }
    key.entry("date".to_owned())
        .or_insert_with(|| local_calendar_date(now));
    key
}

#[async_trait]
pub trait CircadianService: Send + Sync {
    /// The `CircadianDashboardStatus` JSON for `GET /dashboard/circadian`.
    async fn status(&self) -> Result<Value>;
    /// Pre-serialized `{"ok":true,"result":...}` envelope for `GET /dashboard/circadian`.
    async fn status_envelope(&self) -> Result<Bytes> {
        let value = self.status().await?;
        serialize_envelope(&value)
    }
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
    /// Pre-serialized `{"ok":true,"result":...}` envelope for `GET /dashboard/circadian/table`.
    async fn schedule_table_envelope(&self, query: &BTreeMap<String, String>) -> Result<Bytes> {
        let value = self.schedule_table(query).await?;
        serialize_envelope(&value)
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

type FlightResult = Result<Bytes>;

struct InFlight {
    flight_id: u64,
    generation: u64,
    rx: watch::Receiver<Option<FlightResult>>,
}

#[derive(Default)]
struct CacheState {
    generation: u64,
    next_flight_id: u64,
    status_entry: Option<(i64, Bytes)>,
    status_inflight: Option<InFlight>,
    table_entries: IndexMap<TableCacheKey, (i64, Bytes)>,
    table_inflight: HashMap<TableCacheKey, InFlight>,
}

/// Cancel-safe guard for an in-flight status computation. If the leader future
/// is dropped before completing, only its own `(flight_id, generation)` slot is
/// removed, never a newer live peer's slot.
struct StatusFlightGuard<'a> {
    cache: &'a Mutex<CacheState>,
    flight_id: u64,
    generation: u64,
    tx: Option<watch::Sender<Option<FlightResult>>>,
}

impl StatusFlightGuard<'_> {
    fn finish(mut self, result: FlightResult) -> FlightResult {
        {
            let mut state = self.cache.lock().unwrap();
            if let Ok(bytes) = &result
                && state.generation == self.generation
            {
                state.status_entry = Some((now_ms() + CIRCADIAN_CACHE_TTL_MS, bytes.clone()));
            }
            if state
                .status_inflight
                .as_ref()
                .is_some_and(|f| f.flight_id == self.flight_id && f.generation == self.generation)
            {
                state.status_inflight = None;
            }
        }
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(result.clone()));
        }
        result
    }
}

impl Drop for StatusFlightGuard<'_> {
    fn drop(&mut self) {
        if self.tx.is_some() {
            let mut state = self.cache.lock().unwrap();
            if state
                .status_inflight
                .as_ref()
                .is_some_and(|f| f.flight_id == self.flight_id && f.generation == self.generation)
            {
                state.status_inflight = None;
            }
        }
    }
}

/// Cancel-safe guard for an in-flight schedule table computation.
struct TableFlightGuard<'a> {
    cache: &'a Mutex<CacheState>,
    key: TableCacheKey,
    flight_id: u64,
    generation: u64,
    tx: Option<watch::Sender<Option<FlightResult>>>,
}

impl TableFlightGuard<'_> {
    fn finish(mut self, result: FlightResult) -> FlightResult {
        {
            let mut state = self.cache.lock().unwrap();
            if let Ok(bytes) = &result
                && state.generation == self.generation
            {
                state.table_entries.shift_remove(&self.key);
                while state.table_entries.len() >= TABLE_CACHE_MAX_ENTRIES {
                    state.table_entries.shift_remove_index(0);
                }
                state.table_entries.insert(
                    self.key.clone(),
                    (now_ms() + CIRCADIAN_CACHE_TTL_MS, bytes.clone()),
                );
            }
            if state
                .table_inflight
                .get(&self.key)
                .is_some_and(|f| f.flight_id == self.flight_id && f.generation == self.generation)
            {
                state.table_inflight.remove(&self.key);
            }
        }
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(result.clone()));
        }
        result
    }
}

impl Drop for TableFlightGuard<'_> {
    fn drop(&mut self) {
        if self.tx.is_some() {
            let mut state = self.cache.lock().unwrap();
            if state
                .table_inflight
                .get(&self.key)
                .is_some_and(|f| f.flight_id == self.flight_id && f.generation == self.generation)
            {
                state.table_inflight.remove(&self.key);
            }
        }
    }
}

enum FlightAction<G> {
    Hit(Bytes),
    Follow(watch::Receiver<Option<FlightResult>>),
    Lead(G),
}

/// Caches pre-serialized `status()` and bounded 16-entry LRU `schedule_table()`
/// envelopes for 30 s with cancel-safe singleflight coalescing, and invalidates
/// both after settings changes or ticks.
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
        state.status_entry = None;
        state.status_inflight = None;
        state.table_entries.clear();
        state.table_inflight.clear();
        state.generation
    }

    async fn refresh_cached(&self, generation: u64) -> Result<Value> {
        let value = self.inner.status().await?;
        let bytes = serialize_envelope(&value)?;
        let mut state = self.cache.lock().unwrap();
        if state.generation == generation {
            state.status_entry = Some((now_ms() + CIRCADIAN_CACHE_TTL_MS, bytes));
        }
        Ok(value)
    }

    async fn status_bytes(&self) -> Result<Bytes> {
        loop {
            let action = {
                let mut state = self.cache.lock().unwrap();
                let now = now_ms();
                if let Some((expires, bytes)) = &state.status_entry {
                    if *expires > now {
                        FlightAction::Hit(bytes.clone())
                    } else {
                        state.status_entry = None;
                        self.begin_status_flight(&mut state)
                    }
                } else {
                    self.begin_status_flight(&mut state)
                }
            };
            match action {
                FlightAction::Hit(bytes) => return Ok(bytes),
                FlightAction::Follow(mut rx) => {
                    if rx.wait_for(Option::is_some).await.is_ok()
                        && let Some(result) = rx.borrow().clone()
                    {
                        return result;
                    }
                    // Leader dropped before sending; loop to retry or become leader.
                }
                FlightAction::Lead(guard) => {
                    let result = match self.inner.status().await {
                        Ok(value) => serialize_envelope(&value),
                        Err(error) => Err(error),
                    };
                    return guard.finish(result);
                }
            }
        }
    }

    fn begin_status_flight<'a>(
        &'a self,
        state: &mut CacheState,
    ) -> FlightAction<StatusFlightGuard<'a>> {
        if let Some(flight) = &state.status_inflight
            && flight.generation == state.generation
        {
            return FlightAction::Follow(flight.rx.clone());
        }
        state.next_flight_id = state.next_flight_id.wrapping_add(1);
        let flight_id = state.next_flight_id;
        let generation = state.generation;
        let (tx, rx) = watch::channel(None);
        state.status_inflight = Some(InFlight {
            flight_id,
            generation,
            rx,
        });
        FlightAction::Lead(StatusFlightGuard {
            cache: &self.cache,
            flight_id,
            generation,
            tx: Some(tx),
        })
    }

    async fn schedule_table_bytes(&self, query: &BTreeMap<String, String>) -> Result<Bytes> {
        loop {
            let now = now_ms();
            let cache_key = canonical_table_key(query, now);
            let action = {
                let mut state = self.cache.lock().unwrap();
                if let Some((expires, _)) = state.table_entries.get(&cache_key) {
                    if *expires > now {
                        let (_, entry) =
                            state.table_entries.shift_remove_entry(&cache_key).unwrap();
                        let bytes = entry.1.clone();
                        state.table_entries.insert(cache_key, entry);
                        FlightAction::Hit(bytes)
                    } else {
                        state.table_entries.shift_remove(&cache_key);
                        self.begin_table_flight(&mut state, cache_key)
                    }
                } else {
                    self.begin_table_flight(&mut state, cache_key)
                }
            };
            match action {
                FlightAction::Hit(bytes) => return Ok(bytes),
                FlightAction::Follow(mut rx) => {
                    if rx.wait_for(Option::is_some).await.is_ok()
                        && let Some(result) = rx.borrow().clone()
                    {
                        return result;
                    }
                    // Leader dropped before sending; loop to retry or become leader.
                }
                FlightAction::Lead(guard) => {
                    let result = match self.inner.schedule_table(query).await {
                        Ok(value) => serialize_envelope(&value),
                        Err(error) => Err(error),
                    };
                    return guard.finish(result);
                }
            }
        }
    }

    fn begin_table_flight<'a>(
        &'a self,
        state: &mut CacheState,
        key: TableCacheKey,
    ) -> FlightAction<TableFlightGuard<'a>> {
        if let Some(flight) = state.table_inflight.get(&key)
            && flight.generation == state.generation
        {
            return FlightAction::Follow(flight.rx.clone());
        }
        state.next_flight_id = state.next_flight_id.wrapping_add(1);
        let flight_id = state.next_flight_id;
        let generation = state.generation;
        let (tx, rx) = watch::channel(None);
        state.table_inflight.insert(
            key.clone(),
            InFlight {
                flight_id,
                generation,
                rx,
            },
        );
        FlightAction::Lead(TableFlightGuard {
            cache: &self.cache,
            key,
            flight_id,
            generation,
            tx: Some(tx),
        })
    }
}

#[async_trait]
impl CircadianService for CachedCircadian {
    async fn status(&self) -> Result<Value> {
        unwrap_envelope(&self.status_bytes().await?)
    }
    async fn status_envelope(&self) -> Result<Bytes> {
        self.status_bytes().await
    }
    async fn update_settings(&self, body: Args) -> Result<Value> {
        self.invalidate();
        let result = self.inner.update_settings(body).await;
        if result.is_ok() {
            self.inner.refresh();
        }
        let generation = self.invalidate();
        result?;
        self.refresh_cached(generation).await
    }
    async fn tick(&self) -> Result<Value> {
        self.invalidate();
        let result = self.inner.tick().await;
        let generation = self.invalidate();
        result?;
        self.refresh_cached(generation).await
    }
    async fn schedule_table(&self, query: &BTreeMap<String, String>) -> Result<Value> {
        unwrap_envelope(&self.schedule_table_bytes(query).await?)
    }
    async fn schedule_table_envelope(&self, query: &BTreeMap<String, String>) -> Result<Bytes> {
        self.schedule_table_bytes(query).await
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
        table_calls: AtomicUsize,
        gate_first_status: bool,
        release_first: Notify,
        entered_table: Notify,
        release_table: Notify,
    }

    #[async_trait]
    impl CircadianService for StaleRaceService {
        async fn status(&self) -> Result<Value> {
            let call = self.status_calls.fetch_add(1, Ordering::SeqCst);
            let value = json!({ "tickCount": self.ticks.load(Ordering::SeqCst) });
            if self.gate_first_status && call == 0 {
                self.release_first.notified().await;
            }
            Ok(value)
        }

        async fn tick(&self) -> Result<Value> {
            self.ticks.fetch_add(1, Ordering::SeqCst);
            Ok(Value::Null)
        }

        async fn schedule_table(&self, query: &BTreeMap<String, String>) -> Result<Value> {
            let call = self.table_calls.fetch_add(1, Ordering::SeqCst);
            if query.get("gate").is_some() && call == 0 {
                self.entered_table.notify_one();
                self.release_table.notified().await;
            }
            Ok(json!({
                "call": call,
                "tick": self.ticks.load(Ordering::SeqCst),
                "date": query.get("date").cloned().unwrap_or_default(),
                "interval": query.get("interval").cloned().unwrap_or_default(),
            }))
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
            table_calls: AtomicUsize::new(0),
            gate_first_status: true,
            release_first: Notify::new(),
            entered_table: Notify::new(),
            release_table: Notify::new(),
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

    #[tokio::test]
    async fn table_cache_coalesces_concurrent_misses_evicts_lru_and_recovers_from_dropped_leader() {
        let inner = Arc::new(StaleRaceService {
            ticks: AtomicUsize::new(0),
            status_calls: AtomicUsize::new(0),
            table_calls: AtomicUsize::new(0),
            gate_first_status: false,
            release_first: Notify::new(),
            entered_table: Notify::new(),
            release_table: Notify::new(),
        });
        let cached = Arc::new(CachedCircadian::new(inner.clone()));

        // Dropped leader: follower must take over cleanly without deleting a live peer's slot.
        let gated_q = BTreeMap::from([
            ("date".into(), "2026-06-21".into()),
            ("gate".into(), "1".into()),
        ]);
        let leader = {
            let cached = cached.clone();
            let q = gated_q.clone();
            tokio::spawn(async move { cached.schedule_table_envelope(&q).await })
        };
        inner.entered_table.notified().await;
        let follower = {
            let cached = cached.clone();
            let q = gated_q.clone();
            tokio::spawn(async move { cached.schedule_table_envelope(&q).await })
        };
        tokio::task::yield_now().await;
        leader.abort();
        let _ = leader.await;
        let follower_bytes = follower.await.unwrap().unwrap();
        let follower_json: Value = serde_json::from_slice(&follower_bytes).unwrap();
        assert_eq!(follower_json["ok"], true);
        assert_eq!(follower_json["result"]["call"], 1);
        assert_eq!(inner.table_calls.load(Ordering::SeqCst), 2);

        // Bounded 16-entry LRU: fill 16 distinct keys, touch key 0 (MRU), add key 16 -> evicts key 1 (not key 0).
        let before = inner.table_calls.load(Ordering::SeqCst);
        for i in 0..16 {
            let q = BTreeMap::from([("date".into(), format!("2026-07-{:02}", i + 1))]);
            cached.schedule_table_envelope(&q).await.unwrap();
        }
        assert_eq!(inner.table_calls.load(Ordering::SeqCst) - before, 16);
        // Touch key 0 -> moves to MRU.
        let q0 = BTreeMap::from([("date".into(), "2026-07-01".into())]);
        cached.schedule_table_envelope(&q0).await.unwrap();
        assert_eq!(inner.table_calls.load(Ordering::SeqCst) - before, 16);
        // Add 17th key -> evicts key 1 (2026-07-02).
        let q16 = BTreeMap::from([("date".into(), "2026-07-17".into())]);
        cached.schedule_table_envelope(&q16).await.unwrap();
        assert_eq!(inner.table_calls.load(Ordering::SeqCst) - before, 17);
        // Key 0 is still cached (no new call).
        cached.schedule_table_envelope(&q0).await.unwrap();
        assert_eq!(inner.table_calls.load(Ordering::SeqCst) - before, 17);
        // Key 1 was evicted (recomputed -> +1 call).
        let q1 = BTreeMap::from([("date".into(), "2026-07-02".into())]);
        cached.schedule_table_envelope(&q1).await.unwrap();
        assert_eq!(inner.table_calls.load(Ordering::SeqCst) - before, 18);

        // Tick invalidates the table cache.
        cached.tick().await.unwrap();
        let after_tick = cached.schedule_table(&q0).await.unwrap();
        assert_eq!(after_tick["tick"], 1);
    }

    #[tokio::test]
    async fn table_cache_key_prevents_delimiter_collision() {
        let inner = Arc::new(StaleRaceService {
            ticks: AtomicUsize::new(0),
            status_calls: AtomicUsize::new(0),
            table_calls: AtomicUsize::new(0),
            gate_first_status: false,
            release_first: Notify::new(),
            entered_table: Notify::new(),
            release_table: Notify::new(),
        });
        let cached = Arc::new(CachedCircadian::new(inner.clone()));

        let encoded_value_query = BTreeMap::from([
            ("date".into(), "2026-06-21".into()),
            ("foo".into(), "1&interval=15".into()),
        ]);
        let distinct_params_query = BTreeMap::from([
            ("date".into(), "2026-06-21".into()),
            ("foo".into(), "1".into()),
            ("interval".into(), "15".into()),
        ]);

        let first = cached.schedule_table(&encoded_value_query).await.unwrap();
        let second = cached.schedule_table(&distinct_params_query).await.unwrap();
        assert_eq!(first["interval"], "");
        assert_eq!(second["interval"], "15");
        assert_ne!(first["call"], second["call"]);
        assert_eq!(inner.table_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn failed_update_settings_and_tick_still_invalidate_caches() {
        struct FailingMutator {
            status_calls: AtomicUsize,
            table_calls: AtomicUsize,
            entered_mutator: Notify,
            release_mutator: Notify,
        }
        #[async_trait]
        impl CircadianService for FailingMutator {
            async fn status(&self) -> Result<Value> {
                let n = self.status_calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "statusCall": n }))
            }
            async fn schedule_table(&self, _query: &BTreeMap<String, String>) -> Result<Value> {
                let n = self.table_calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({ "tableCall": n }))
            }
            async fn update_settings(&self, _body: Args) -> Result<Value> {
                self.entered_mutator.notify_one();
                self.release_mutator.notified().await;
                Err(BleError::msg("simulated update failure"))
            }
            async fn tick(&self) -> Result<Value> {
                self.entered_mutator.notify_one();
                self.release_mutator.notified().await;
                Err(BleError::msg("simulated tick failure"))
            }
            fn supports_tick(&self) -> bool {
                true
            }
        }

        let inner = Arc::new(FailingMutator {
            status_calls: AtomicUsize::new(0),
            table_calls: AtomicUsize::new(0),
            entered_mutator: Notify::new(),
            release_mutator: Notify::new(),
        });
        let cached = Arc::new(CachedCircadian::new(inner.clone()));
        let q = BTreeMap::from([("date".into(), "2026-06-21".into())]);

        // Start a settings update that will fail, populate caches while it is in-flight, then fail it.
        let update_task = {
            let cached = cached.clone();
            tokio::spawn(async move { cached.update_settings(Args::new()).await })
        };
        inner.entered_mutator.notified().await;
        assert_eq!(cached.status().await.unwrap()["statusCall"], 0);
        assert_eq!(cached.schedule_table(&q).await.unwrap()["tableCall"], 0);
        inner.release_mutator.notify_one();
        assert!(update_task.await.unwrap().is_err());

        // Caches populated during the failed update must have been invalidated.
        assert_eq!(cached.status().await.unwrap()["statusCall"], 1);
        assert_eq!(cached.schedule_table(&q).await.unwrap()["tableCall"], 1);

        // Same check for a failing tick.
        let tick_task = {
            let cached = cached.clone();
            tokio::spawn(async move { cached.tick().await })
        };
        inner.entered_mutator.notified().await;
        assert_eq!(cached.status().await.unwrap()["statusCall"], 2);
        assert_eq!(cached.schedule_table(&q).await.unwrap()["tableCall"], 2);
        inner.release_mutator.notify_one();
        assert!(tick_task.await.unwrap().is_err());

        assert_eq!(cached.status().await.unwrap()["statusCall"], 3);
        assert_eq!(cached.schedule_table(&q).await.unwrap()["tableCall"], 3);
    }
}

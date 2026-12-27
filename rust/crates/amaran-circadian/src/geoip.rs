//! IP geolocation for circadian location fallback.
//!
//! Resolves caller or explicit IP coordinates via single-hop HTTPS (`https://ipwho.is/` or
//! `https://ipwho.is/<ip>`) with a 4-hour disk + in-memory cache, in-flight request coalescing,
//! and short offline backoff, instead of bundling a 110 MB offline GeoIP database.

use crate::error::DaylightError;
use crate::http::{self, HttpClient};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::watch;

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Location {
    pub city: Option<String>,
    pub region: Option<String>,
    pub country: Option<String>,
    /// (latitude, longitude)
    pub ll: Option<(f64, f64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip: Option<String>,
}

/// The public-IP lookup service (retained for compatibility with custom `CurrentCctDeps` mocks).
pub const PUBLIC_IP_URL: &str = "https://api.ipify.org?format=json";
/// GeoIP disk & memory cache TTL (4 hours, matching TypeScript).
pub const GEOIP_CACHE_TTL_MS: i64 = 4 * 60 * 60 * 1000;
const GEOIP_NEGATIVE_BACKOFF: Duration = Duration::from_secs(120);

/// Disk cache path inside `config_dir` (`geoipCachePath()`).
pub fn geoip_cache_path(config_dir: &Path) -> PathBuf {
    config_dir.join("geoip-cache.json")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GeoIpCacheEntry {
    timestamp: i64,
    location: Location,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct GeoIpCacheDocument {
    #[serde(default)]
    entries: HashMap<String, GeoIpCacheEntry>,
}

#[derive(Clone)]
struct DiskGeoIpCache {
    modified: Option<SystemTime>,
    len: u64,
    entries: HashMap<String, GeoIpCacheEntry>,
}

type GeoIpFetchResult = Result<Option<Location>, String>;
type GeoIpInFlightMap = HashMap<String, watch::Receiver<Option<GeoIpFetchResult>>>;

struct GeoIpMemoryState {
    disk_cache: Mutex<HashMap<PathBuf, DiskGeoIpCache>>,
    fallback_memory: Mutex<HashMap<String, GeoIpCacheEntry>>,
    in_flight: Mutex<GeoIpInFlightMap>,
    negative_backoff: Mutex<HashMap<String, Instant>>,
}

fn geoip_state() -> &'static GeoIpMemoryState {
    static STATE: OnceLock<GeoIpMemoryState> = OnceLock::new();
    STATE.get_or_init(|| GeoIpMemoryState {
        disk_cache: Mutex::new(HashMap::new()),
        fallback_memory: Mutex::new(HashMap::new()),
        in_flight: Mutex::new(HashMap::new()),
        negative_backoff: Mutex::new(HashMap::new()),
    })
}

/// Clears process-wide GeoIP in-memory caches and backoff state (intended for tests).
#[doc(hidden)]
pub fn reset_geoip_cache() {
    let state = geoip_state();
    state
        .disk_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    state
        .fallback_memory
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    state
        .in_flight
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    state
        .negative_backoff
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

struct GeoIpInFlightGuard {
    key: String,
}

impl Drop for GeoIpInFlightGuard {
    fn drop(&mut self) {
        geoip_state()
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
    }
}

fn file_signature(path: &Path) -> Option<(Option<SystemTime>, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok(), meta.len()))
}

fn read_geoip_cache_entries(path: &Path) -> HashMap<String, GeoIpCacheEntry> {
    let state = geoip_state();
    let Some((modified, len)) = file_signature(path) else {
        state
            .disk_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(path);
        return HashMap::new();
    };
    {
        let guard = state.disk_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = guard.get(path)
            && cached.modified == modified
            && cached.len == len
        {
            return cached.entries.clone();
        }
    }
    let Ok(raw) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    let Ok(doc) = serde_json::from_str::<GeoIpCacheDocument>(&raw) else {
        return HashMap::new();
    };
    let valid: HashMap<String, GeoIpCacheEntry> = doc
        .entries
        .into_iter()
        .filter(|(_, entry)| {
            entry.location.ll.is_some_and(|(lat, lon)| {
                (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon)
            })
        })
        .collect();
    state
        .disk_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            path.to_path_buf(),
            DiskGeoIpCache {
                modified,
                len,
                entries: valid.clone(),
            },
        );
    valid
}

fn write_geoip_cache_entry(
    cache_file: Option<&Path>,
    scope_key: &str,
    entry_key: &str,
    now_ms: i64,
    location: &Location,
) {
    let state = geoip_state();
    let Some(file) = cache_file else {
        state
            .fallback_memory
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                scope_key.to_owned(),
                GeoIpCacheEntry {
                    timestamp: now_ms,
                    location: location.clone(),
                },
            );
        return;
    };
    let mut entries = read_geoip_cache_entries(file);
    entries.retain(|_, entry| now_ms.saturating_sub(entry.timestamp) < GEOIP_CACHE_TTL_MS);
    entries.insert(
        entry_key.to_owned(),
        GeoIpCacheEntry {
            timestamp: now_ms,
            location: location.clone(),
        },
    );
    let doc = GeoIpCacheDocument {
        entries: entries.clone(),
    };
    let wrote = (|| -> std::io::Result<()> {
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_string(&doc).map_err(std::io::Error::other)?;
        std::fs::write(file, body)
    })();
    if wrote.is_ok() {
        if let Some((modified, len)) = file_signature(file) {
            state
                .disk_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(
                    file.to_path_buf(),
                    DiskGeoIpCache {
                        modified,
                        len,
                        entries,
                    },
                );
        }
        state
            .fallback_memory
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(scope_key);
    } else {
        state
            .fallback_memory
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                scope_key.to_owned(),
                GeoIpCacheEntry {
                    timestamp: now_ms,
                    location: location.clone(),
                },
            );
    }
}

/// Returns whether an IP address is empty, loopback, or non-routable for GeoIP.
pub fn is_local_ip(ip: Option<&str>) -> bool {
    let Some(raw) = ip.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };
    if matches!(raw, "127.0.0.1" | "::1" | "localhost") {
        return true;
    }
    raw.parse::<IpAddr>().is_ok_and(|addr| addr.is_loopback())
}

/// Builds the `ipwho.is` HTTPS lookup URL for `ip` (or self-IP if omitted).
pub fn ipwhois_url(ip: Option<&str>) -> String {
    match ip.map(str::trim).filter(|s| !s.is_empty()) {
        Some(addr) => format!("https://ipwho.is/{addr}"),
        None => "https://ipwho.is/".to_owned(),
    }
}

/// Parses an `ipwho.is` JSON payload into a [`Location`].
pub fn parse_ipwhois_response(data: &Value) -> Option<Location> {
    if data.get("success").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let lat = data.get("latitude").and_then(Value::as_f64)?;
    let lon = data.get("longitude").and_then(Value::as_f64)?;
    if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
        return None;
    }
    let text = |key: &str| {
        data.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    Some(Location {
        city: text("city"),
        region: text("region"),
        country: text("country_code").or_else(|| text("country")),
        ll: Some((lat, lon)),
        ip: text("ip"),
    })
}

/// Asynchronous single-hop HTTPS IP geolocation lookup using `ipwho.is`, with 4-hour disk + memory
/// caching, in-flight coalescing, and 2-minute offline backoff.
///
/// Passing `ip = None` resolves the caller's own location in 1 HTTPS call (`https://ipwho.is/`).
/// Passing a loopback explicit IP (e.g. `Some("127.0.0.1")`) returns `Ok(None)` without network I/O.
pub async fn lookup_location_cached<H: HttpClient>(
    http: &H,
    ip: Option<&str>,
    config_dir: Option<&Path>,
    timeout: Duration,
) -> Result<Option<Location>, DaylightError> {
    let explicit_ip = ip.map(str::trim).filter(|s| !s.is_empty());
    if let Some(addr) = explicit_ip
        && is_local_ip(Some(addr))
    {
        return Ok(None);
    }

    let entry_key = explicit_ip.unwrap_or("self");
    let cache_file = config_dir.map(geoip_cache_path);
    let scope_key = match &cache_file {
        Some(path) => format!("{}:{entry_key}", path.display()),
        None => format!("mem:{entry_key}"),
    };
    let state = geoip_state();
    let now_ms = Timestamp::now().as_millisecond();

    // Check fresh disk or fallback memory cache first.
    if let Some(file) = cache_file.as_deref() {
        let entries = read_geoip_cache_entries(file);
        if let Some(entry) = entries.get(entry_key)
            && now_ms.saturating_sub(entry.timestamp) < GEOIP_CACHE_TTL_MS
        {
            state
                .negative_backoff
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&scope_key);
            return Ok(Some(entry.location.clone()));
        }
    }
    {
        let fallback = state
            .fallback_memory
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = fallback.get(&scope_key)
            && now_ms.saturating_sub(entry.timestamp) < GEOIP_CACHE_TTL_MS
        {
            state
                .negative_backoff
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&scope_key);
            return Ok(Some(entry.location.clone()));
        }
    }

    // Check short offline backoff.
    {
        let mut backoff = state
            .negative_backoff
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(&until) = backoff.get(&scope_key) {
            if Instant::now() < until {
                return Ok(None);
            }
            backoff.remove(&scope_key);
        }
    }

    // Coalesce concurrent requests for the same scope key.
    let (tx, existing_rx) = {
        let mut guard = state.in_flight.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(rx) = guard.get(&scope_key).cloned() {
            (None, Some(rx))
        } else {
            let (tx, rx) = watch::channel(None::<GeoIpFetchResult>);
            guard.insert(scope_key.clone(), rx);
            (Some(tx), None)
        }
    };
    if let Some(mut rx) = existing_rx {
        if let Ok(result_ref) = rx.wait_for(|v| v.is_some()).await
            && let Some(res) = result_ref.as_ref()
        {
            return match res {
                Ok(loc) => Ok(loc.clone()),
                Err(msg) => Err(DaylightError::Http(msg.clone())),
            };
        }
        let (retry_tx, retry_rx) = watch::channel(None::<GeoIpFetchResult>);
        state
            .in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(scope_key.clone(), retry_rx);
        let _in_flight_guard = GeoIpInFlightGuard {
            key: scope_key.clone(),
        };
        return finish_geoip_fetch(
            http,
            explicit_ip,
            cache_file.as_deref(),
            &scope_key,
            entry_key,
            timeout,
            retry_tx,
        )
        .await;
    }

    let tx = tx.expect("leader always creates watch sender");
    let _in_flight_guard = GeoIpInFlightGuard {
        key: scope_key.clone(),
    };
    finish_geoip_fetch(
        http,
        explicit_ip,
        cache_file.as_deref(),
        &scope_key,
        entry_key,
        timeout,
        tx,
    )
    .await
}

async fn finish_geoip_fetch<H: HttpClient>(
    http: &H,
    explicit_ip: Option<&str>,
    cache_file: Option<&Path>,
    scope_key: &str,
    entry_key: &str,
    timeout: Duration,
    tx: watch::Sender<Option<GeoIpFetchResult>>,
) -> Result<Option<Location>, DaylightError> {
    let state = geoip_state();
    let url = ipwhois_url(explicit_ip);
    match http::fetch_json(http, &url, timeout).await {
        Ok(data) => {
            let mut parsed = parse_ipwhois_response(&data);
            if let Some(loc) = parsed.as_mut()
                && loc.ip.is_none()
            {
                loc.ip = explicit_ip.map(str::to_owned);
            }
            if let Some(loc) = &parsed {
                state
                    .negative_backoff
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(scope_key);
                write_geoip_cache_entry(
                    cache_file,
                    scope_key,
                    entry_key,
                    Timestamp::now().as_millisecond(),
                    loc,
                );
            } else {
                state
                    .negative_backoff
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(
                        scope_key.to_owned(),
                        Instant::now() + GEOIP_NEGATIVE_BACKOFF,
                    );
            }
            let _ = tx.send(Some(Ok(parsed.clone())));
            Ok(parsed)
        }
        Err(err) => {
            state
                .negative_backoff
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(
                    scope_key.to_owned(),
                    Instant::now() + GEOIP_NEGATIVE_BACKOFF,
                );
            let _ = tx.send(Some(Err(err.to_string())));
            Err(err)
        }
    }
}

/// Asynchronous HTTPS IP geolocation lookup using `ipwho.is` (uncached, explicit IP only).
pub async fn lookup_location_from_ip<H: HttpClient>(
    http: &H,
    ip: Option<&str>,
    timeout: Duration,
) -> Result<Option<Location>, DaylightError> {
    if is_local_ip(ip) {
        return Ok(None);
    }
    let url = ipwhois_url(ip);
    let data = http::fetch_json(http, &url, timeout).await?;
    let mut loc = parse_ipwhois_response(&data);
    if let Some(found) = loc.as_mut()
        && found.ip.is_none()
    {
        found.ip = ip
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
    }
    Ok(loc)
}

/// Synchronous placeholder retained for callers without an async HTTP client.
/// Prefer [`lookup_location_cached`] or [`crate::CurrentCctDeps::resolve_location_from_ip`].
pub fn get_location_from_ip(ip: Option<&str>) -> Result<Option<Location>, DaylightError> {
    if is_local_ip(ip) {
        Ok(None)
    } else {
        Err(DaylightError::GeoIpUnavailable)
    }
}

/// `readIp`: the `ip` string field of an ipify response.
pub fn read_ip(data: &Value) -> Option<String> {
    data.get("ip").and_then(Value::as_str).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::HttpResponse;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FakeGeoHttp {
        expected_url: String,
        body: Value,
        calls: AtomicUsize,
        fail: bool,
    }

    impl FakeGeoHttp {
        fn new(expected_url: &str, body: Value) -> Self {
            Self {
                expected_url: expected_url.to_owned(),
                body,
                calls: AtomicUsize::new(0),
                fail: false,
            }
        }

        fn failing() -> Self {
            Self {
                expected_url: String::new(),
                body: Value::Null,
                calls: AtomicUsize::new(0),
                fail: true,
            }
        }
    }

    impl HttpClient for FakeGeoHttp {
        async fn get(
            &self,
            url: &str,
            _headers: &[(&str, &str)],
        ) -> Result<HttpResponse, DaylightError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                return Err(DaylightError::Http("offline".into()));
            }
            assert_eq!(url, self.expected_url);
            Ok(HttpResponse {
                status: 200,
                status_text: "OK".into(),
                body: self.body.to_string(),
            })
        }
    }

    #[tokio::test]
    async fn resolves_public_ip_and_skips_loopback() {
        let http = FakeGeoHttp::new(
            "https://ipwho.is/8.8.8.8",
            json!({
                "success": true,
                "ip": "8.8.8.8",
                "city": "Mountain View",
                "region": "California",
                "country_code": "US",
                "latitude": 37.386,
                "longitude": -122.0838
            }),
        );
        assert_eq!(
            lookup_location_from_ip(&http, Some("127.0.0.1"), Duration::from_secs(1))
                .await
                .unwrap(),
            None
        );
        let loc = lookup_location_from_ip(&http, Some("8.8.8.8"), Duration::from_secs(1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loc.city.as_deref(), Some("Mountain View"));
        assert_eq!(loc.country.as_deref(), Some("US"));
        assert_eq!(loc.ll, Some((37.386, -122.0838)));
        assert_eq!(loc.ip.as_deref(), Some("8.8.8.8"));
    }

    #[tokio::test]
    async fn single_hop_self_lookup_caches_to_disk_and_memory() {
        let dir = tempfile::tempdir().unwrap();
        let http = FakeGeoHttp::new(
            "https://ipwho.is/",
            json!({
                "success": true,
                "ip": "203.0.113.42",
                "city": "San Francisco",
                "region": "California",
                "country_code": "US",
                "latitude": 37.7749,
                "longitude": -122.4194
            }),
        );

        let first = lookup_location_cached(&http, None, Some(dir.path()), Duration::from_secs(1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.ip.as_deref(), Some("203.0.113.42"));
        assert_eq!(first.ll, Some((37.7749, -122.4194)));
        assert!(geoip_cache_path(dir.path()).exists());

        // Subsequent calls hit cache with zero network requests.
        for _ in 0..4 {
            let cached =
                lookup_location_cached(&http, None, Some(dir.path()), Duration::from_secs(1))
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(cached.ll, Some((37.7749, -122.4194)));
        }
        assert_eq!(http.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn offline_lookup_backs_off_subsequent_calls() {
        let dir = tempfile::tempdir().unwrap();
        let http = FakeGeoHttp::failing();
        assert!(
            lookup_location_cached(&http, None, Some(dir.path()), Duration::from_secs(1))
                .await
                .is_err()
        );
        // Backoff skips network immediately and returns Ok(None).
        assert_eq!(
            lookup_location_cached(&http, None, Some(dir.path()), Duration::from_secs(1))
                .await
                .unwrap(),
            None
        );
        assert_eq!(http.calls.load(Ordering::SeqCst), 1);
    }
}

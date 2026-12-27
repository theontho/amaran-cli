//! Dashboard settings/status persistence, lux estimates and static web asset
//! loading from disk (port of `dashboard.ts`).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::SystemTime;

use axum::body::Bytes;
use flate2::Compression;
use flate2::write::GzEncoder;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};

use amaran_mesh::colors::infer_simulated_kelvin_for;
use amaran_mesh::crypto::cmac;
use amaran_mesh::storage::atomic_json;
use amaran_mesh::util::js_round;
use amaran_mesh::{FanState, FixtureState, Mode};

use crate::error::{BleError, Result};
use crate::library::{same_fixture_state, validate_saved_state};

pub const DASHBOARD_DIR_ENV: &str = "AMARAN_DASHBOARD_DIR";

/// Resolves the directory containing static dashboard web files (`dashboard.html`,
/// `dashboard.css`, `dashboard.js`, `favicon.svg`).
pub fn resolve_dashboard_dir(override_dir: Option<&Path>) -> Result<PathBuf> {
    if let Some(dir) = override_dir {
        return Ok(dir.to_path_buf());
    }
    if let Some(dir) = std::env::var_os(DASHBOARD_DIR_ENV).filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        candidates.push(exe_dir.join("dashboard"));
        if let Some(prefix) = exe_dir.parent() {
            candidates.push(prefix.join("share/amaran-cli/dashboard"));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("dashboard"));
    }
    candidates.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../dashboard"));
    for candidate in &candidates {
        if candidate.join("dashboard.html").is_file() {
            return Ok(candidate.clone());
        }
    }
    Err(BleError::msg(format!(
        "Dashboard files not found (checked {}; set --dashboard-dir or {DASHBOARD_DIR_ENV})",
        candidates
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    )))
}

/// The dashboard compiled into the binary, so a lone binary (or one installed
/// without the `dashboard/` folder) still serves the web UI.
pub fn embedded_dashboard_asset(name: &str) -> Option<&'static str> {
    match name {
        "dashboard.html" => Some(include_str!("../dashboard/dashboard.html")),
        "dashboard.css" => Some(include_str!("../dashboard/dashboard.css")),
        "dashboard.js" => Some(include_str!("../dashboard/dashboard.js")),
        "favicon.svg" => Some(include_str!("../dashboard/favicon.svg")),
        _ => None,
    }
}

/// Binary static dashboard assets (such as bundled local fonts) compiled into
/// the binary.
pub fn embedded_dashboard_binary_asset(name: &str) -> Option<&'static [u8]> {
    match name {
        "fonts/atkinson-hyperlegible-next-latin-400.woff2" => Some(include_bytes!(
            "../dashboard/fonts/atkinson-hyperlegible-next-latin-400.woff2"
        )),
        "fonts/atkinson-hyperlegible-next-latin-700.woff2" => Some(include_bytes!(
            "../dashboard/fonts/atkinson-hyperlegible-next-latin-700.woff2"
        )),
        _ => None,
    }
}

/// Cached static dashboard asset with a content-derived ETag and optional pre-compressed gzip payload.
#[derive(Debug, Clone)]
pub struct CachedDashboardAsset {
    pub bytes: Arc<[u8]>,
    pub text: Option<Arc<str>>,
    pub etag: Arc<str>,
    pub gzip: Option<Arc<[u8]>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AssetStamp {
    modified: Option<SystemTime>,
    len: u64,
    ino: u64,
}

#[derive(Debug, Clone)]
struct DiskAssetEntry {
    path: PathBuf,
    stamp: AssetStamp,
    asset: CachedDashboardAsset,
}

const ASSET_CACHE_MAX: usize = 64;

fn disk_asset_cache() -> &'static Mutex<Vec<DiskAssetEntry>> {
    static CACHE: OnceLock<Mutex<Vec<DiskAssetEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

fn embedded_asset_cache() -> &'static Mutex<Vec<(String, CachedDashboardAsset)>> {
    static CACHE: OnceLock<Mutex<Vec<(String, CachedDashboardAsset)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

fn compute_etag(bytes: &[u8]) -> Arc<str> {
    let tag = cmac(&[0u8; 16], bytes);
    let mut out = String::with_capacity(37);
    out.push_str("W/\"");
    for b in tag {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out.push('"');
    Arc::from(out)
}

fn precompress_gzip(bytes: &[u8]) -> Option<Arc<[u8]>> {
    let mut encoder = GzEncoder::new(Vec::with_capacity(bytes.len() / 2), Compression::default());
    encoder.write_all(bytes).ok()?;
    let compressed = encoder.finish().ok()?;
    if compressed.len() < bytes.len() {
        Some(Arc::from(compressed))
    } else {
        None
    }
}

fn build_cached_asset(bytes: Vec<u8>, compressible: bool) -> Result<CachedDashboardAsset> {
    let text = if compressible {
        let s = String::from_utf8(bytes.clone())
            .map_err(|e| BleError::msg(format!("Dashboard asset is not valid UTF-8: {e}")))?;
        Some(Arc::<str>::from(s))
    } else {
        None
    };
    let etag = compute_etag(&bytes);
    let gzip = if compressible {
        precompress_gzip(&bytes)
    } else {
        None
    };
    Ok(CachedDashboardAsset {
        bytes: Arc::from(bytes),
        text,
        etag,
        gzip,
    })
}

fn stat_asset(path: &Path) -> std::io::Result<(AssetStamp, bool)> {
    let meta = std::fs::metadata(path)?;
    let modified = meta.modified().ok();
    let racy = match modified {
        Some(mtime) => {
            let subsec = mtime
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0);
            let window_ms: u128 = if subsec == 0 { 1100 } else { 25 };
            let now = SystemTime::now();
            let diff_ms = now
                .duration_since(mtime)
                .or_else(|e| Ok::<_, ()>(e.duration()))
                .map(|d| d.as_millis())
                .unwrap_or(0);
            diff_ms < window_ms
        }
        None => true,
    };
    #[cfg(unix)]
    let ino = std::os::unix::fs::MetadataExt::ino(&meta);
    #[cfg(not(unix))]
    let ino = 0u64;
    Ok((
        AssetStamp {
            modified,
            len: meta.len(),
            ino,
        },
        racy,
    ))
}

fn cached_embedded(
    name: &str,
    bytes: &'static [u8],
    compressible: bool,
) -> Result<CachedDashboardAsset> {
    let key = format!("{name}:{compressible}");
    {
        let cache = embedded_asset_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, asset)) = cache.iter().find(|(k, _)| *k == key) {
            return Ok(asset.clone());
        }
    }
    let asset = build_cached_asset(bytes.to_vec(), compressible)?;
    let mut cache = embedded_asset_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !cache.iter().any(|(k, _)| *k == key) {
        cache.push((key, asset.clone()));
    }
    Ok(asset)
}

fn read_cached_disk_asset(
    path: &Path,
    compressible: bool,
) -> std::io::Result<Result<CachedDashboardAsset>> {
    let (stamp, racy) = stat_asset(path)?;
    if !racy {
        let cache = disk_asset_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = cache.iter().find(|e| {
            e.path == path && e.stamp == stamp && (!compressible || e.asset.text.is_some())
        }) {
            return Ok(Ok(entry.asset.clone()));
        }
    }
    let bytes = std::fs::read(path)?;
    let mut cache = disk_asset_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(entry) = cache
        .iter_mut()
        .find(|e| e.path == path && (!compressible || e.asset.text.is_some()))
        && entry.asset.bytes.as_ref() == bytes.as_slice()
    {
        entry.stamp = stamp;
        return Ok(Ok(entry.asset.clone()));
    }
    drop(cache);
    let built = match build_cached_asset(bytes, compressible) {
        Ok(asset) => asset,
        Err(err) => return Ok(Err(err)),
    };
    let mut cache = disk_asset_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(entry) = cache.iter_mut().find(|e| e.path == path) {
        entry.stamp = stamp;
        entry.asset = built.clone();
    } else {
        if cache.len() >= ASSET_CACHE_MAX {
            cache.remove(0);
        }
        cache.push(DiskAssetEntry {
            path: path.to_path_buf(),
            stamp,
            asset: built.clone(),
        });
    }
    Ok(Ok(built))
}

/// Reads a cached binary dashboard asset (with ETag) from disk, falling back to
/// the embedded copy when no explicit dashboard directory is configured.
pub fn read_dashboard_binary_asset_entry(
    override_dir: Option<&Path>,
    name: &str,
) -> Result<CachedDashboardAsset> {
    let explicit = override_dir.is_some()
        || std::env::var_os(DASHBOARD_DIR_ENV).is_some_and(|value| !value.is_empty());
    let dir = match resolve_dashboard_dir(override_dir) {
        Ok(dir) => dir,
        Err(error) => {
            return match embedded_dashboard_binary_asset(name) {
                Some(bytes) => cached_embedded(name, bytes, false),
                None => Err(error),
            };
        }
    };
    let path = dir.join(name);
    match read_cached_disk_asset(&path, false) {
        Ok(res) => res,
        Err(error) => {
            if !explicit && let Some(embedded) = embedded_dashboard_binary_asset(name) {
                return cached_embedded(name, embedded, false);
            }
            Err(BleError::msg(format!(
                "Failed to read dashboard asset {}: {error}",
                path.display()
            )))
        }
    }
}

/// Reads a cached text dashboard asset (with ETag and pre-compressed gzip) from
/// disk, invalidating immediately on file edits. Falls back to the embedded copy
/// when no explicit dashboard directory is configured.
pub fn read_dashboard_asset_entry(
    override_dir: Option<&Path>,
    name: &str,
) -> Result<CachedDashboardAsset> {
    let explicit = override_dir.is_some()
        || std::env::var_os(DASHBOARD_DIR_ENV).is_some_and(|value| !value.is_empty());
    let dir = match resolve_dashboard_dir(override_dir) {
        Ok(dir) => dir,
        Err(error) => {
            return match embedded_dashboard_asset(name) {
                Some(text) => cached_embedded(name, text.as_bytes(), true),
                None => Err(error),
            };
        }
    };
    let path = dir.join(name);
    match read_cached_disk_asset(&path, true) {
        Ok(res) => res,
        Err(error) => {
            if !explicit && let Some(embedded) = embedded_dashboard_asset(name) {
                return cached_embedded(name, embedded.as_bytes(), true);
            }
            Err(BleError::msg(format!(
                "Failed to read dashboard asset {}: {error}",
                path.display()
            )))
        }
    }
}

/// Reads a binary static dashboard asset from disk, falling back to the
/// embedded copy when no explicit dashboard directory is configured.
pub fn read_dashboard_binary_asset(override_dir: Option<&Path>, name: &str) -> Result<Vec<u8>> {
    Ok(read_dashboard_binary_asset_entry(override_dir, name)?
        .bytes
        .to_vec())
}

/// Reads a static dashboard asset from disk (cached by path/mtime/size so edits
/// take effect immediately on reload). An explicit directory (`--dashboard-dir`
/// or the environment variable) must hold the file; without one, a missing
/// folder or file falls back to the embedded copy.
pub fn read_dashboard_asset(override_dir: Option<&Path>, name: &str) -> Result<String> {
    let entry = read_dashboard_asset_entry(override_dir, name)?;
    Ok(entry.text.as_deref().unwrap_or_default().to_owned())
}

#[cfg(test)]
mod embedded_tests {
    use super::{embedded_dashboard_asset, embedded_dashboard_binary_asset};

    #[test]
    fn embedded_dashboard_matches_the_shared_folder() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../dashboard");
        for name in [
            "dashboard.html",
            "dashboard.css",
            "dashboard.js",
            "favicon.svg",
        ] {
            let on_disk = std::fs::read_to_string(dir.join(name)).unwrap();
            assert_eq!(
                embedded_dashboard_asset(name),
                Some(on_disk.as_str()),
                "{name}"
            );
        }
        for name in [
            "fonts/atkinson-hyperlegible-next-latin-400.woff2",
            "fonts/atkinson-hyperlegible-next-latin-700.woff2",
        ] {
            let on_disk = std::fs::read(dir.join(name)).unwrap();
            assert_eq!(
                embedded_dashboard_binary_asset(name),
                Some(on_disk.as_slice()),
                "{name}"
            );
        }
        assert_eq!(embedded_dashboard_asset("other.txt"), None);
        assert_eq!(embedded_dashboard_binary_asset("fonts/other.woff2"), None);
    }

    #[test]
    fn per_fixture_lux_and_modifier_precedence() {
        use super::{JsNumber, LuxCalibration, LuxSettings, full_output_lux};

        let mut settings = LuxSettings::default();
        settings
            .modifier_by_light
            .insert("ray".into(), "octa-dome-30".into());
        settings
            .by_light
            .insert("desk".into(), LuxCalibration::Fixed(JsNumber(9000.0)));

        // Custom per-fixture curve wins over model defaults.
        assert_eq!(
            full_output_lux(settings.for_fixture("desk", "200x-s"), 5600.0),
            Some(9000.0)
        );
        // Modifier preset applies only to the configured light, not other fixtures of the same model.
        assert_eq!(
            full_output_lux(settings.for_fixture("ray", "ray-120c"), 5600.0),
            Some(2378.0)
        );
        assert_eq!(
            full_output_lux(settings.for_fixture("other-ray", "ray-120c"), 5600.0),
            Some(6520.0)
        );
    }
}

pub const SETTINGS_FILE: &str = "dashboard-settings.json";
pub const STATUS_FILE: &str = "dashboard-status.json";

/// A number that serializes like JavaScript (`2`, not `2.0`, for integral values).
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Deserialize)]
#[serde(transparent)]
pub struct JsNumber(pub f64);

impl Serialize for JsNumber {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        if self.0.fract() == 0.0 && self.0.abs() < 9.0e15 {
            serializer.serialize_i64(self.0 as i64)
        } else {
            serializer.serialize_f64(self.0)
        }
    }
}

/// `MaxLuxCalibration`: a fixed lux value or a kelvin-keyed table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum LuxCalibration {
    Fixed(JsNumber),
    ByKelvin(IndexMap<String, JsNumber>),
}

/// Lux calibration from the app config (`maxLux`, `maxLuxByModel`,
/// `maxLuxByLight`, and `modifierByLight`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LuxSettings {
    #[serde(default, rename = "maxLux", skip_serializing_if = "Option::is_none")]
    pub max_lux: Option<LuxCalibration>,
    #[serde(default, rename = "maxLuxByModel")]
    pub by_model: IndexMap<String, LuxCalibration>,
    #[serde(default, rename = "maxLuxByLight")]
    pub by_light: IndexMap<String, LuxCalibration>,
    #[serde(default, rename = "modifierByLight")]
    pub modifier_by_light: IndexMap<String, String>,
}

impl LuxSettings {
    /// The calibration used for a fixture model (ignoring per-fixture overrides):
    /// `maxLuxByModel[model]`, then the built-in photometrics for the model, then `maxLux`.
    pub fn for_model(&self, model: &str) -> Option<&LuxCalibration> {
        self.by_model
            .get(model)
            .or_else(|| default_lux_by_model().get(model))
            .or(self.max_lux.as_ref())
    }

    /// The calibration used for a specific fixture:
    /// 1. `maxLuxByLight[key]`
    /// 2. `modifierByLight[key]` looked up in built-in photometrics for `(model, modifier)`
    /// 3. `maxLuxByModel[model]`
    /// 4. Built-in bare photometrics for `model`
    /// 5. Model-agnostic `maxLux`
    pub fn for_fixture(&self, key: &str, model: &str) -> Option<&LuxCalibration> {
        if let Some(cal) = self.by_light.get(key) {
            return Some(cal);
        }
        if let Some(modifier) = self.modifier_by_light.get(key)
            && let Some(cal) = modifier_lux_for(model, modifier)
        {
            return Some(cal);
        }
        self.for_model(model)
    }
}

type LuxCurve = &'static [(f64, f64)];
type ModifierCurve = ((&'static str, &'static str), LuxCurve);

const BARE_CURVES: &[(&str, LuxCurve)] = &[
    (
        "200x",
        &[
            (2700.0, 4650.0),
            (3200.0, 5650.0),
            (4300.0, 5670.0),
            (5600.0, 6700.0),
            (6500.0, 5950.0),
        ],
    ),
    (
        "200x-s",
        &[
            (2700.0, 4930.0),
            (3200.0, 5630.0),
            (4300.0, 5980.0),
            (5600.0, 6400.0),
            (6500.0, 6060.0),
        ],
    ),
    (
        "150c",
        &[
            (1000.0, 1730.0),
            (1200.0, 1930.0),
            (1500.0, 2280.0),
            (2000.0, 3400.0),
            (2200.0, 4170.0),
            (2400.0, 4280.0),
            (2500.0, 4160.0),
            (3200.0, 4610.0),
            (4300.0, 5120.0),
            (5600.0, 5300.0),
            (7500.0, 5600.0),
            (7600.0, 5090.0),
            (9000.0, 4980.0),
            (12000.0, 4850.0),
            (16000.0, 4570.0),
            (20000.0, 4360.0),
        ],
    ),
    (
        "ray-120c",
        &[
            (2300.0, 4770.0),
            (3200.0, 6850.0),
            (4300.0, 6770.0),
            (5600.0, 6520.0),
            (6500.0, 6370.0),
            (10000.0, 5830.0),
        ],
    ),
];

const MODIFIER_CURVES: &[ModifierCurve] = &[
    (
        ("200x", "hyper-reflector"),
        &[
            (2700.0, 34600.0),
            (3200.0, 42300.0),
            (4300.0, 43100.0),
            (5600.0, 51600.0),
            (6500.0, 46800.0),
        ],
    ),
    (
        ("200x-s", "hyper-reflector"),
        &[
            (2700.0, 35000.0),
            (3200.0, 40200.0),
            (4300.0, 42600.0),
            (5600.0, 45400.0),
            (6500.0, 42900.0),
        ],
    ),
    (
        ("150c", "hyper-reflector"),
        &[
            (2500.0, 12380.0),
            (3200.0, 13680.0),
            (4300.0, 15110.0),
            (5600.0, 15610.0),
            (7500.0, 16510.0),
        ],
    ),
    (
        ("150c", "fresnel-2x-flood"),
        &[
            (2500.0, 13020.0),
            (3200.0, 14420.0),
            (4300.0, 15960.0),
            (5600.0, 16580.0),
            (7500.0, 17490.0),
        ],
    ),
    (
        ("150c", "fresnel-2x-spot"),
        &[
            (2500.0, 26340.0),
            (3200.0, 29120.0),
            (4300.0, 32300.0),
            (5600.0, 33500.0),
            (7500.0, 35300.0),
        ],
    ),
    (
        ("150c", "spotlight-se-19"),
        &[
            (2500.0, 18740.0),
            (3200.0, 20470.0),
            (4300.0, 22160.0),
            (5600.0, 22330.0),
            (7500.0, 23910.0),
        ],
    ),
    (
        ("150c", "spotlight-se-36"),
        &[
            (2500.0, 6150.0),
            (3200.0, 6680.0),
            (4300.0, 7210.0),
            (5600.0, 7260.0),
            (7500.0, 7760.0),
        ],
    ),
    (
        ("ray-120c", "octa-dome-30"),
        &[
            (2300.0, 1968.0),
            (3200.0, 2497.0),
            (4300.0, 2470.0),
            (5600.0, 2378.0),
            (6500.0, 2326.0),
            (10000.0, 2128.0),
        ],
    ),
    (
        ("ray-120c", "mini-reflector"),
        &[
            (2300.0, 24500.0),
            (3200.0, 35600.0),
            (4300.0, 35400.0),
            (5600.0, 34000.0),
            (6500.0, 33300.0),
            (10000.0, 30500.0),
        ],
    ),
    (
        ("ray-120c", "mini-fresnel-spot-15"),
        &[
            (2300.0, 29900.0),
            (3200.0, 43100.0),
            (4300.0, 42600.0),
            (5600.0, 41100.0),
            (6500.0, 40200.0),
            (10000.0, 36800.0),
        ],
    ),
    (
        ("ray-120c", "mini-fresnel-flood-30"),
        &[
            (2300.0, 11540.0),
            (3200.0, 16620.0),
            (4300.0, 16480.0),
            (5600.0, 15840.0),
            (6500.0, 15520.0),
            (10000.0, 14190.0),
        ],
    ),
];

fn lux_calibration_from_points(points: &[(f64, f64)]) -> LuxCalibration {
    LuxCalibration::ByKelvin(
        points
            .iter()
            .map(|&(kelvin, lux)| ((kelvin as u32).to_string(), JsNumber(lux)))
            .collect(),
    )
}

fn modifier_lux_map() -> &'static IndexMap<(&'static str, &'static str), LuxCalibration> {
    static MODIFIERS: std::sync::OnceLock<IndexMap<(&'static str, &'static str), LuxCalibration>> =
        std::sync::OnceLock::new();
    MODIFIERS.get_or_init(|| {
        MODIFIER_CURVES
            .iter()
            .map(|&(key, points)| (key, lux_calibration_from_points(points)))
            .collect()
    })
}

/// Built-in 1 m modifier photometric curves from `docs/PHOTOMETRICS.md`, keyed by `(model, modifier)`.
pub fn modifier_lux_for(model: &str, modifier: &str) -> Option<&'static LuxCalibration> {
    let trimmed = modifier.trim();
    if trimmed.eq_ignore_ascii_case("bare") {
        return default_lux_by_model().get(model);
    }
    modifier_lux_map()
        .iter()
        .find(|((m, mod_name), _)| *m == model && mod_name.eq_ignore_ascii_case(trimmed))
        .map(|(_, cal)| cal)
}

/// Built-in full-output lux at 1 m per fixture model, from the manufacturer's
/// bare-head ("no accessory") photometrics (see `docs/PHOTOMETRICS.md`); the
/// 150c curve also covers its
/// calibrated simulated range. Keep in step with `DEFAULT_MAX_LUX_BY_MODEL`
/// in `src/config.ts`.
pub fn default_lux_by_model() -> &'static IndexMap<String, LuxCalibration> {
    static DEFAULTS: std::sync::OnceLock<IndexMap<String, LuxCalibration>> =
        std::sync::OnceLock::new();
    DEFAULTS.get_or_init(|| {
        BARE_CURVES
            .iter()
            .map(|&(model, points)| (model.to_owned(), lux_calibration_from_points(points)))
            .collect()
    })
}

fn builtin_sorted_curves() -> &'static [(usize, LuxCurve)] {
    static CACHE: std::sync::OnceLock<Vec<(usize, LuxCurve)>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        let mut entries = Vec::with_capacity(BARE_CURVES.len() + MODIFIER_CURVES.len());
        let defaults = default_lux_by_model();
        for &(model, points) in BARE_CURVES {
            if let Some(LuxCalibration::ByKelvin(map)) = defaults.get(model) {
                entries.push((std::ptr::from_ref(map) as usize, points));
            }
        }
        let modifiers = modifier_lux_map();
        for &(key, points) in MODIFIER_CURVES {
            if let Some(LuxCalibration::ByKelvin(map)) = modifiers.get(&key) {
                entries.push((std::ptr::from_ref(map) as usize, points));
            }
        }
        entries
    })
}

fn interpolate_sorted(cct: f64, points: &[(f64, f64)]) -> f64 {
    match points {
        [] => 0.0,
        [only] => only.1,
        [first, ..] if cct <= first.0 => first.1,
        [.., last] if cct >= last.0 => last.1,
        [.., last] if cct.is_nan() => last.1,
        _ => {
            let idx = points.partition_point(|&(k, _)| k < cct);
            let lo = points[idx - 1];
            let hi = points[idx];
            if hi.0 == lo.0 {
                return lo.1;
            }
            let t = (cct - lo.0) / (hi.0 - lo.0);
            lo.1 + t * (hi.1 - lo.1)
        }
    }
}

/// Linear interpolation over a kelvin → lux table, clamped at both ends.
pub fn interpolate_max_lux(cct: f64, map: &IndexMap<String, JsNumber>) -> f64 {
    let ptr = std::ptr::from_ref(map) as usize;
    for &(builtin_ptr, points) in builtin_sorted_curves() {
        if builtin_ptr == ptr {
            return interpolate_sorted(cct, points);
        }
    }
    if map.len() <= 32 {
        let mut stack = [(0.0f64, 0.0f64); 32];
        let mut len = 0usize;
        let mut sorted = true;
        for (key, value) in map {
            if let Ok(k) = key.trim().parse::<f64>()
                && !k.is_nan()
                && !value.0.is_nan()
            {
                if len > 0 && k < stack[len - 1].0 {
                    sorted = false;
                }
                stack[len] = (k, value.0);
                len += 1;
            }
        }
        let slice = &mut stack[..len];
        if !sorted {
            slice.sort_by(|a, b| a.0.total_cmp(&b.0));
        }
        return interpolate_sorted(cct, slice);
    }
    let mut points: Vec<(f64, f64)> = map
        .iter()
        .filter_map(|(key, value)| key.trim().parse::<f64>().ok().map(|k| (k, value.0)))
        .filter(|(k, v)| !k.is_nan() && !v.is_nan())
        .collect();
    points.sort_by(|a, b| a.0.total_cmp(&b.0));
    interpolate_sorted(cct, &points)
}

pub fn full_output_lux(calibration: Option<&LuxCalibration>, kelvin: f64) -> Option<f64> {
    match calibration? {
        LuxCalibration::Fixed(value) => Some(value.0),
        LuxCalibration::ByKelvin(map) => Some(interpolate_max_lux(kelvin, map)),
    }
}

pub fn brightness_for_lux(
    calibration: Option<&LuxCalibration>,
    kelvin: f64,
    target_lux: f64,
) -> Option<f64> {
    let full = full_output_lux(calibration, kelvin)?;
    if full <= 0.0 {
        return None;
    }
    Some(js_round(target_lux / full * 100.0).clamp(0.0, 100.0))
}

pub fn estimate_lux(
    calibration: Option<&LuxCalibration>,
    state: &FixtureState,
    simulated_cct: Option<u32>,
) -> Option<f64> {
    if state.sleep {
        return Some(0.0);
    }
    let kelvin = match state.mode {
        Mode::Cct => state.cct,
        Mode::Hsi => simulated_cct,
        Mode::Effect => None,
    }?;
    let full = full_output_lux(calibration, f64::from(kelvin))?;
    Some(js_round(full * f64::from(state.intensity) / 1000.0))
}

pub fn simulated_cct_for_state(
    state: &FixtureState,
    native_min: u32,
    native_max: u32,
    model: Option<amaran_mesh::LightModel>,
) -> Option<u32> {
    if state.mode != Mode::Hsi {
        return None;
    }
    infer_simulated_kelvin_for(
        state.hue,
        state.sat,
        f64::from(native_min),
        f64::from(native_max),
        model,
    )
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DashboardFont {
    #[default]
    System,
    AtkinsonHyperlegible,
}

impl DashboardFont {
    fn parse(value: &Value) -> Result<Self> {
        match value.as_str() {
            Some("system") => Ok(Self::System),
            Some("atkinson-hyperlegible") => Ok(Self::AtkinsonHyperlegible),
            _ => Err(BleError::msg(
                "font: Expected 'system' or 'atkinson-hyperlegible'".to_owned(),
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DashboardSettings {
    pub version: u8,
    pub title: String,
    pub refresh_seconds: u32,
    pub default_transition_seconds: JsNumber,
    pub fixture_order: Vec<String>,
    pub fixture_labels: IndexMap<String, String>,
    pub font: DashboardFont,
}

impl DashboardSettings {
    fn defaults(keys: &[String]) -> Self {
        Self {
            version: 1,
            title: "Amaran Control".into(),
            refresh_seconds: 10,
            default_transition_seconds: JsNumber(2.0),
            fixture_order: keys.to_vec(),
            fixture_labels: IndexMap::new(),
            font: DashboardFont::System,
        }
    }

    /// `DashboardSettingsSchema.parse`: strict, trims labels/title, drops the legacy `maxBrightness`.
    pub fn parse(value: &Value) -> Result<Self> {
        let invalid = |message: &str| Err(BleError::msg(message.to_owned()));
        let Some(object) = value.as_object() else {
            return invalid("Expected a dashboard settings object");
        };
        for key in object.keys() {
            if ![
                "version",
                "title",
                "refreshSeconds",
                "defaultTransitionSeconds",
                "fixtureOrder",
                "fixtureLabels",
                "font",
                "maxBrightness",
            ]
            .contains(&key.as_str())
            {
                return Err(BleError::msg(format!(
                    "Unrecognized key(s) in object: '{key}'"
                )));
            }
        }
        if object.get("version").and_then(Value::as_f64) != Some(1.0) {
            return invalid("version: Invalid literal value, expected 1");
        }
        let text = |key: &str| -> Result<String> {
            let Some(Value::String(value)) = object.get(key) else {
                return Err(BleError::msg(format!("{key}: Expected string")));
            };
            let trimmed = value.trim();
            let length = trimmed.chars().count();
            if !(1..=80).contains(&length) {
                return Err(BleError::msg(format!(
                    "{key}: String must contain between 1 and 80 character(s)"
                )));
            }
            Ok(trimmed.to_owned())
        };
        let title = text("title")?;
        let refresh = object.get("refreshSeconds").and_then(Value::as_f64);
        let refresh_seconds = match refresh {
            Some(value) if value.fract() == 0.0 && (5.0..=300.0).contains(&value) => value as u32,
            _ => return invalid("refreshSeconds: Number must be an integer between 5 and 300"),
        };
        let transition = match object
            .get("defaultTransitionSeconds")
            .and_then(Value::as_f64)
        {
            Some(value) if (0.5..=20.0).contains(&value) => value,
            _ => return invalid("defaultTransitionSeconds: Number must be between 0.5 and 20"),
        };
        let fixture_order = match object.get("fixtureOrder") {
            Some(Value::Array(items)) if items.len() <= 128 => items
                .iter()
                .map(|item| item.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| BleError::msg("fixtureOrder: Expected string"))?,
            _ => return invalid("fixtureOrder: Expected an array of at most 128 strings"),
        };
        let mut fixture_labels = IndexMap::new();
        match object.get("fixtureLabels") {
            Some(Value::Object(labels)) => {
                for (key, label) in labels {
                    let Some(label) = label.as_str() else {
                        return invalid("fixtureLabels: Expected string");
                    };
                    let trimmed = label.trim();
                    if !(1..=80).contains(&trimmed.chars().count()) {
                        return invalid(
                            "fixtureLabels: String must contain between 1 and 80 character(s)",
                        );
                    }
                    fixture_labels.insert(key.clone(), trimmed.to_owned());
                }
            }
            _ => return invalid("fixtureLabels: Expected object"),
        }
        let font = match object.get("font") {
            None => DashboardFont::System,
            Some(value) => DashboardFont::parse(value)?,
        };
        if let Some(max) = object.get("maxBrightness")
            && !max
                .as_f64()
                .is_some_and(|value| (0.0..=100.0).contains(&value))
        {
            return invalid("maxBrightness: Number must be between 0 and 100");
        }
        Ok(Self {
            version: 1,
            title,
            refresh_seconds,
            default_transition_seconds: JsNumber(transition),
            fixture_order,
            fixture_labels,
            font,
        })
    }

    fn normalize(mut self, keys: &[String]) -> Self {
        let mut order: Vec<String> = self
            .fixture_order
            .iter()
            .filter(|key| keys.contains(key))
            .cloned()
            .collect();
        for key in keys {
            if !self.fixture_order.contains(key) {
                order.push(key.clone());
            }
        }
        self.fixture_order = order;
        self.fixture_labels.retain(|key, _| keys.contains(key));
        self
    }
}

/// Cached background readback shown before Bluetooth answers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DashboardStatus {
    pub version: u8,
    pub updated_at: String,
    pub connected: bool,
    pub lighting: IndexMap<String, FixtureState>,
    pub fans: IndexMap<String, FanState>,
    #[serde(default)]
    pub simulated_cct: IndexMap<String, Option<u32>>,
    #[serde(default)]
    pub estimated_lux: IndexMap<String, Option<JsNumber>>,
}

impl DashboardStatus {
    /// Whether `other` has identical lighting, fan, lux, and connectivity state
    /// (ignoring `updated_at` and per-fixture `observed_at` timestamps).
    pub fn same_snapshot(&self, other: &Self) -> bool {
        self.version == other.version
            && self.connected == other.connected
            && self.fans == other.fans
            && self.simulated_cct == other.simulated_cct
            && self.estimated_lux == other.estimated_lux
            && self.lighting.len() == other.lighting.len()
            && self
                .lighting
                .iter()
                .zip(other.lighting.iter())
                .all(|((ak, av), (bk, bv))| ak == bk && same_fixture_state(av, bv))
    }

    pub fn validate(&self) -> Result<()> {
        if self.version != 1 {
            return Err(BleError::msg("version: Invalid literal value, expected 1"));
        }
        for state in self.lighting.values() {
            validate_saved_state(state)?;
        }
        if self
            .simulated_cct
            .values()
            .flatten()
            .any(|kelvin| !(1000..=20000).contains(kelvin))
        {
            return Err(BleError::msg(
                "simulatedCct: Number must be between 1000 and 20000",
            ));
        }
        if self.estimated_lux.values().flatten().any(|lux| lux.0 < 0.0) {
            return Err(BleError::msg("estimatedLux: Number must be nonnegative"));
        }
        Ok(())
    }
}

#[derive(Serialize)]
struct OkEnvelope<'a, T: Serialize> {
    ok: bool,
    result: &'a T,
}

#[derive(Debug)]
struct StoreState {
    settings: DashboardSettings,
    status: Option<DashboardStatus>,
    persisted_status: Option<DashboardStatus>,
    settings_generation: u64,
    settings_ok_json: Option<(u64, Bytes)>,
    status_generation: u64,
    status_ok_json: Option<(u64, Bytes)>,
    status_sse_frame: Option<(u64, Bytes)>,
}

/// Dashboard settings and last status, persisted beside the mesh state.
///
/// Concurrent readers share `state`'s `RwLock` and never block on disk commits:
/// writers serialize on `write_lock`, flush via `atomic_json` outside `state`,
/// and then update in-memory state under a brief write lock.
#[derive(Debug)]
pub struct DashboardStore {
    state: RwLock<StoreState>,
    write_lock: Mutex<()>,
    settings_file: Option<PathBuf>,
    status_file: Option<PathBuf>,
}

impl DashboardStore {
    /// Loads (or creates) the dashboard files in `directory`; `None` keeps them in memory.
    pub fn new(directory: Option<&Path>, keys: &[String]) -> Result<Self> {
        let settings_file = directory.map(|dir| dir.join(SETTINGS_FILE));
        let status_file = directory.map(|dir| dir.join(STATUS_FILE));
        let persisted: Option<Value> = match &settings_file {
            Some(file) if file.exists() => {
                Some(serde_json::from_str(&std::fs::read_to_string(file)?)?)
            }
            _ => None,
        };
        let settings = match &persisted {
            Some(value) => DashboardSettings::parse(value)?,
            None => DashboardSettings::defaults(keys),
        };
        let status = match &status_file {
            Some(file) if file.exists() => {
                let status: DashboardStatus =
                    serde_json::from_str(&std::fs::read_to_string(file)?)?;
                status.validate()?;
                Some(status)
            }
            _ => None,
        };
        let settings = settings.normalize(keys);
        if let Some(file) = &settings_file
            && persisted.as_ref() != Some(&serde_json::to_value(&settings)?)
        {
            atomic_json(file, &settings)?;
        }
        let persisted_status = status.clone();
        Ok(Self {
            state: RwLock::new(StoreState {
                settings,
                status,
                persisted_status,
                settings_generation: 1,
                settings_ok_json: None,
                status_generation: 1,
                status_ok_json: None,
                status_sse_frame: None,
            }),
            write_lock: Mutex::new(()),
            settings_file,
            status_file,
        })
    }

    pub fn settings(&self) -> DashboardSettings {
        self.state.read().unwrap().settings.clone()
    }

    /// Pre-serialized immutable `{"ok":true,"result":...}` payload for `GET /dashboard/settings`.
    pub fn settings_ok_json(&self) -> Result<Bytes> {
        {
            let state = self.state.read().unwrap();
            if let Some((generation, ref bytes)) = state.settings_ok_json
                && generation == state.settings_generation
            {
                return Ok(bytes.clone());
            }
        }
        let mut state = self.state.write().unwrap();
        if let Some((generation, ref bytes)) = state.settings_ok_json
            && generation == state.settings_generation
        {
            return Ok(bytes.clone());
        }
        let bytes = Bytes::from(serde_json::to_vec(&OkEnvelope {
            ok: true,
            result: &state.settings,
        })?);
        state.settings_ok_json = Some((state.settings_generation, bytes.clone()));
        Ok(bytes)
    }

    pub fn update_settings(
        &self,
        value: &Map<String, Value>,
        keys: &[String],
    ) -> Result<DashboardSettings> {
        let _write = self.write_lock.lock().unwrap();
        let current = self.state.read().unwrap().settings.clone();
        let mut merged = match serde_json::to_value(&current)? {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        for (key, value) in value {
            merged.insert(key.clone(), value.clone());
        }
        merged.insert("version".into(), Value::from(1));
        let next = DashboardSettings::parse(&Value::Object(merged))?;
        if next.fixture_order.iter().any(|key| !keys.contains(key)) {
            return Err(BleError::msg("Fixture order contains an unknown key"));
        }
        let mut seen = std::collections::HashSet::new();
        if !next.fixture_order.iter().all(|key| seen.insert(key)) {
            return Err(BleError::msg("Fixture order contains duplicate keys"));
        }
        if let Some(key) = next.fixture_labels.keys().find(|key| !keys.contains(key)) {
            return Err(BleError::msg(format!(
                "Fixture label contains unknown key: {key}"
            )));
        }
        let next = next.normalize(keys);
        if let Some(file) = &self.settings_file {
            atomic_json(file, &next)?;
        }
        {
            let mut state = self.state.write().unwrap();
            state.settings = next.clone();
            state.settings_generation = state.settings_generation.wrapping_add(1);
            state.settings_ok_json = None;
        }
        Ok(next)
    }

    pub fn status(&self) -> Option<DashboardStatus> {
        self.state.read().unwrap().status.clone()
    }

    /// Pre-serialized immutable `{"ok":true,"result":...}` payload for `GET /dashboard/status-cache`.
    pub fn status_ok_json(&self) -> Result<Option<Bytes>> {
        {
            let state = self.state.read().unwrap();
            let Some(status) = state.status.as_ref() else {
                return Ok(None);
            };
            if let Some((generation, ref bytes)) = state.status_ok_json
                && generation == state.status_generation
            {
                return Ok(Some(bytes.clone()));
            }
            let _ = status;
        }
        let mut state = self.state.write().unwrap();
        let Some(status) = state.status.as_ref() else {
            return Ok(None);
        };
        if let Some((generation, ref bytes)) = state.status_ok_json
            && generation == state.status_generation
        {
            return Ok(Some(bytes.clone()));
        }
        let bytes = Bytes::from(serde_json::to_vec(&OkEnvelope {
            ok: true,
            result: status,
        })?);
        state.status_ok_json = Some((state.status_generation, bytes.clone()));
        Ok(Some(bytes))
    }

    /// Pre-serialized immutable `event: status\ndata: ...\n\n` SSE frame for `/events`.
    pub fn status_sse_frame(&self) -> Option<Bytes> {
        {
            let state = self.state.read().unwrap();
            let _ = state.status.as_ref()?;
            if let Some((generation, ref bytes)) = state.status_sse_frame
                && generation == state.status_generation
            {
                return Some(bytes.clone());
            }
        }
        let mut state = self.state.write().unwrap();
        let status = state.status.as_ref()?;
        if let Some((generation, ref bytes)) = state.status_sse_frame
            && generation == state.status_generation
        {
            return Some(bytes.clone());
        }
        let mut buf = Vec::with_capacity(256);
        buf.extend_from_slice(b"event: status\ndata: ");
        serde_json::to_writer(&mut buf, status).ok()?;
        buf.extend_from_slice(b"\n\n");
        let bytes = Bytes::from(buf);
        state.status_sse_frame = Some((state.status_generation, bytes.clone()));
        Some(bytes)
    }

    pub fn save_status(&self, status: DashboardStatus) -> Result<DashboardStatus> {
        status.validate()?;
        let _write = self.write_lock.lock().unwrap();
        let changed = !self
            .state
            .read()
            .unwrap()
            .persisted_status
            .as_ref()
            .is_some_and(|previous| previous.same_snapshot(&status));
        if changed && let Some(file) = &self.status_file {
            atomic_json(file, &status)?;
        }
        let mut state = self.state.write().unwrap();
        if changed && self.status_file.is_some() {
            state.persisted_status = Some(status.clone());
        }
        state.status = Some(status.clone());
        state.status_generation = state.status_generation.wrapping_add(1);
        state.status_ok_json = None;
        state.status_sse_frame = None;
        Ok(status)
    }
}

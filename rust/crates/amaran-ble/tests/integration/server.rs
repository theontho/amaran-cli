//! HTTP API and dashboard routes (server parts of `bleStack.test.ts`,
//! `dashboard.test.ts`, `programApi.test.ts`, `intensityApi.test.ts` and
//! `meshConfiguration.test.ts`).

use crate::common;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use amaran_ble::availability::{ConnectionState, ConnectionStatus};
use amaran_ble::circadian::CircadianService;
use amaran_ble::clock::now_ms;
use amaran_ble::controller::{Args, VerifiedController};
use amaran_ble::dashboard::{DashboardStore, LuxCalibration, LuxSettings};
use amaran_ble::library::LocalLibrary;
use amaran_ble::link::MeshLink;
use amaran_ble::server::{BleServer, ServerOptions};
use amaran_ble::{BleError, shared_config};
use amaran_mesh::MeshConfig;
use common::*;

struct Api {
    router: Router,
    server: BleServer,
    link: Arc<FakeLink>,
    controller: VerifiedController,
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    text: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or_else(|_| panic!("not JSON: {}", self.text))
    }
}

fn api_with(config: MeshConfig, options: ServerOptions) -> Api {
    let link = FakeLink::new(&config);
    let controller = VerifiedController::new(
        shared_config(config),
        link.clone() as Arc<dyn MeshLink>,
        None,
    );
    let server = BleServer::new(
        controller.clone(),
        Arc::new(LocalLibrary::in_memory()),
        options,
    )
    .unwrap();
    Api {
        router: server.router(),
        server,
        link,
        controller,
    }
}

fn api() -> Api {
    api_with(config(), ServerOptions::default())
}

impl Api {
    async fn call(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        headers: &[(&str, &str)],
    ) -> Reply {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "127.0.0.1:2708");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let body = body.map_or_else(Body::empty, |body| Body::from(body.to_string()));
        let response = self
            .router
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        Reply {
            status,
            headers,
            text: String::from_utf8(bytes.to_vec()).unwrap(),
        }
    }
    async fn get(&self, path: &str) -> Reply {
        self.call("GET", path, None, &[]).await
    }
    async fn post(&self, path: &str, body: Value) -> Reply {
        self.call("POST", path, Some(body), &[]).await
    }
}

#[tokio::test(start_paused = true)]
async fn health_reports_protocol_features_lights_and_capabilities_without_device_keys() {
    let mut config = config();
    config.lights[0].device_key = Some(DEVICE_KEY.into());
    let api = api_with(config, ServerOptions::default());
    let reply = api.get("/health").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(!reply.text.contains(DEVICE_KEY));
    assert!(!reply.text.contains("deviceKey"));
    let health = reply.json();
    assert_eq!(health["ok"], true);
    assert_eq!(health["daemon"], true);
    assert_eq!(health["protocolVersion"], 2);
    assert_eq!(health["connected"], true);
    assert_eq!(health["features"]["verifiedCommands"], true);
    assert_eq!(health["features"]["circadianDashboard"], false);
    assert_eq!(health["features"]["desktopImport"], true);
    assert_eq!(health["lights"][0]["key"], "desk");
    assert_eq!(health["lights"][0]["model"], "200x-s");
    assert_eq!(health["lights"][0]["capabilities"]["hsi_support"], false);
    assert_eq!(health["lights"][1]["capabilities"]["hsi_support"], true);
    assert_eq!(health["groups"], json!([]));
    assert!(
        health.get("connection").is_none(),
        "links without backoff omit connection"
    );
    assert_eq!(api.get("/lights").await.json(), health);
    assert_eq!(api.get("/").await.json(), health);
}

#[tokio::test(start_paused = true)]
async fn health_exposes_transport_connection_state() {
    let api = api();
    *api.link.status.lock().unwrap() = Some(ConnectionStatus {
        state: ConnectionState::Offline,
        next_retry_at: 1234,
        last_error: Some("No powered mesh proxy found".into()),
        reset_required: false,
    });
    let health = api.get("/health").await.json();
    assert_eq!(
        health["connection"],
        json!({"state": "offline", "nextRetryAt": 1234, "lastError": "No powered mesh proxy found", "resetRequired": false})
    );
}

#[tokio::test(start_paused = true)]
async fn serves_the_dashboard_assets_with_security_headers() {
    let api = api();
    let page = api.get("/dashboard").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(
        page.headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
    assert!(
        page.headers["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("default-src 'self'")
    );
    assert_eq!(page.headers["x-frame-options"], "DENY");
    assert_eq!(page.headers["cache-control"], "no-store");
    let markup = page.text.to_lowercase();
    assert!(markup.contains("direct bluetooth mesh"));
    assert!(markup.contains("circadian service"));
    assert!(markup.contains("href=\"/favicon.svg\""));
    let browser = api
        .call(
            "GET",
            "/",
            None,
            &[("accept", "text/html,application/xhtml+xml")],
        )
        .await;
    assert_eq!(browser.text, page.text);
    let favicon = api.get("/favicon.svg").await;
    assert!(
        favicon.headers["content-type"]
            .to_str()
            .unwrap()
            .contains("image/svg+xml")
    );
    assert_eq!(favicon.headers["cache-control"], "public, max-age=86400");
    assert!(favicon.text.contains("<svg"));
    assert!(
        api.get("/dashboard.js").await.headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/javascript")
    );
    assert!(
        api.get("/dashboard.css").await.headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/css")
    );

    // Static files are read live from disk without recompiling or restarting.
    let custom = temp_dir();
    std::fs::write(custom.path().join("dashboard.html"), "<!doctype html>v1").unwrap();
    std::fs::write(custom.path().join("dashboard.js"), "console.log('v1');").unwrap();
    let live_api = api_with(
        config(),
        ServerOptions {
            dashboard_dir: Some(custom.path().to_path_buf()),
            ..ServerOptions::default()
        },
    );
    assert_eq!(live_api.get("/dashboard").await.text, "<!doctype html>v1");
    assert_eq!(
        live_api.get("/dashboard.js").await.text,
        "console.log('v1');"
    );
    std::fs::write(custom.path().join("dashboard.js"), "console.log('v2');").unwrap();
    assert_eq!(
        live_api.get("/dashboard.js").await.text,
        "console.log('v2');"
    );
}

#[tokio::test(start_paused = true)]
async fn rejects_cross_origin_browser_requests_and_unknown_routes() {
    let api = api();
    let foreign = api
        .call("GET", "/", None, &[("origin", "https://example.com")])
        .await;
    assert_eq!(foreign.status, StatusCode::FORBIDDEN);
    assert_eq!(
        foreign.json(),
        json!({"ok": false, "error": "Browser-origin requests are not permitted"})
    );
    let site = api
        .call("GET", "/health", None, &[("sec-fetch-site", "cross-site")])
        .await;
    assert_eq!(site.status, StatusCode::FORBIDDEN);
    let same = api
        .call(
            "POST",
            "/dashboard/settings",
            Some(json!({"title": "Studio lights"})),
            &[
                ("origin", "http://127.0.0.1:2708"),
                ("sec-fetch-site", "same-origin"),
            ],
        )
        .await;
    assert_eq!(same.status, StatusCode::OK);
    assert_eq!(same.json()["result"]["title"], "Studio lights");
    let https_without_proto = api
        .call(
            "POST",
            "/dashboard/settings",
            Some(json!({"title": "Studio lights"})),
            &[
                ("origin", "https://127.0.0.1:2708"),
                ("sec-fetch-site", "same-origin"),
            ],
        )
        .await;
    assert_eq!(https_without_proto.status, StatusCode::FORBIDDEN);
    let https_forwarded = api
        .call(
            "POST",
            "/dashboard/settings",
            Some(json!({"title": "Studio lights"})),
            &[
                ("origin", "https://127.0.0.1:2708"),
                ("x-forwarded-proto", "https"),
                ("sec-fetch-site", "same-origin"),
            ],
        )
        .await;
    assert_eq!(https_forwarded.status, StatusCode::OK);
    let https_foreign = api
        .call(
            "POST",
            "/dashboard/settings",
            Some(json!({"title": "Studio lights"})),
            &[
                ("origin", "https://example.com"),
                ("x-forwarded-proto", "https"),
                ("sec-fetch-site", "same-origin"),
            ],
        )
        .await;
    assert_eq!(https_foreign.status, StatusCode::FORBIDDEN);
    let http_with_https_proto = api
        .call(
            "POST",
            "/dashboard/settings",
            Some(json!({"title": "Studio lights"})),
            &[
                ("origin", "http://127.0.0.1:2708"),
                ("x-forwarded-proto", "https"),
            ],
        )
        .await;
    assert_eq!(http_with_https_proto.status, StatusCode::FORBIDDEN);
    let missing = api.get("/nope").await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert_eq!(
        missing.json(),
        json!({"ok": false, "error": "Unknown BLE API route"})
    );
    assert_eq!(
        api.call("PUT", "/lights/desk/on", None, &[]).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        api.get("/lights/desk/on").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test(start_paused = true)]
async fn controls_fixtures_with_verified_readback_and_reports_errors_as_400() {
    let api = api();
    let state = api.get("/lights/desk/state").await.json();
    assert_eq!(state["ok"], true);
    assert_eq!(state["verified"], true);
    assert_eq!(state["result"]["sleep"], true);
    assert_eq!(state["result"]["intensity"], 10);
    assert_eq!(state["result"]["cct"], 3200);
    let applied = api
        .post("/lights/desk/cct", json!({"kelvin": 5600}))
        .await
        .json();
    assert_eq!(applied["result"]["cct"], 5600);
    assert_eq!(applied["result"]["sleep"], false);
    let fixture = api.link.fixtures.state(6);
    assert_eq!(
        (fixture.cct, fixture.intensity, fixture.sleep),
        (Some(5600), 10, false)
    );
    let bad = api
        .post(
            "/lights/desk/hsi",
            json!({"hue": 0, "saturation": 100, "brightness": 1}),
        )
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    assert_eq!(bad.json()["ok"], false);
    let unknown = api.post("/lights/nobody/on", json!({})).await;
    assert_eq!(unknown.status, StatusCode::BAD_REQUEST);
    assert!(
        unknown.json()["error"]
            .as_str()
            .unwrap()
            .contains("Unknown fixture")
    );
    let invalid = api.call("POST", "/lights/desk/on", None, &[]).await;
    assert_eq!(
        invalid.status,
        StatusCode::OK,
        "empty bodies are empty objects"
    );
    let malformed = api.router.clone().oneshot(
        Request::post("/lights/desk/on")
            .body(Body::from("{nope"))
            .unwrap(),
    );
    assert_eq!(malformed.await.unwrap().status(), StatusCode::BAD_REQUEST);
    let large = api
        .post("/lights/desk/on", json!({"pad": "x".repeat(5000)}))
        .await;
    assert_eq!(large.status, StatusCode::BAD_REQUEST);
    assert!(large.json()["error"].as_str().unwrap().contains("4096"));
}

#[tokio::test(start_paused = true)]
async fn reports_503_with_retry_after_during_bluetooth_backoff() {
    let api = api();
    *api.link.status.lock().unwrap() = Some(ConnectionStatus {
        state: ConnectionState::Offline,
        next_retry_at: now_ms() + 9_500,
        last_error: Some("No powered mesh proxy found".into()),
        reset_required: false,
    });
    let reply = api.post("/lights/desk/on", json!({})).await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.headers["retry-after"], "10");
    assert_eq!(
        reply.json(),
        json!({"ok": false, "error": "No powered mesh proxy found"})
    );
}

#[tokio::test(start_paused = true)]
async fn manages_logical_groups_and_controls_them_as_batches() {
    let api = api();
    let group = api.post("/groups", json!({"name": "Work"})).await.json()["result"].clone();
    let id = group["id"].as_str().unwrap().to_owned();
    assert!(id.starts_with("group:"));
    let encoded = id.replace(':', "%3A");
    let added = api
        .post(
            &format!("/groups/{encoded}/members"),
            json!({"member": "desk"}),
        )
        .await
        .json();
    assert_eq!(added["result"]["members"], json!(["desk"]));
    let reserved = api.post("/groups", json!({"name": "200x desk"})).await;
    assert_eq!(reserved.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        api.post("/groups", json!({"name": "ALL"})).await.status,
        StatusCode::BAD_REQUEST
    );
    let batch = api
        .post(
            &format!("/lights/{encoded}/brightness"),
            json!({"value": 20}),
        )
        .await
        .json();
    assert_eq!(batch["result"]["delivery"], "batched-unicast");
    assert_eq!(api.link.fixtures.state(6).intensity, 200);
    assert_eq!(api.link.fixtures.state(10).intensity, 10);
    let states = api.get(&format!("/lights/{encoded}/state")).await.json();
    assert_eq!(states["result"]["desk"]["intensity"], 200);
    assert!(states["result"].get("back").is_none());
    let renamed = api
        .post(
            &format!("/groups/{encoded}/rename"),
            json!({"name": "Studio"}),
        )
        .await
        .json();
    assert_eq!(renamed["result"]["name"], "Studio");
    assert_eq!(
        api.get("/health").await.json()["groups"][0]["name"],
        "Studio"
    );
    let all = api
        .post(
            "/batch",
            json!({"targets": "all", "action": "on", "args": {}}),
        )
        .await
        .json();
    assert_eq!(all["verified"], true);
    assert_eq!(all["result"]["states"]["back"]["sleep"], false);
    let deleted = api
        .call("DELETE", &format!("/groups/{encoded}"), None, &[])
        .await
        .json();
    assert_eq!(deleted["result"]["deleted"], id);
    assert_eq!(api.get("/groups").await.json()["result"], json!([]));
}

#[tokio::test(start_paused = true)]
async fn saves_and_recalls_library_scenes() {
    let api = api();
    let saved = api
        .post("/library/scenes", json!({"name": "Baseline"}))
        .await
        .json();
    assert_eq!(saved["result"]["name"], "Baseline");
    assert_eq!(saved["result"]["states"]["back"]["gm"], 0);
    assert_eq!(
        saved["result"]["states"]["back"]["fan"],
        json!({"mode": "smart"})
    );
    let id = saved["result"]["id"].as_str().unwrap().to_owned();
    api.post("/lights/desk/brightness", json!({"value": 20}))
        .await;
    assert_eq!(api.link.fixtures.state(6).intensity, 200);
    let recalled = api
        .post(&format!("/library/scenes/{id}/recall"), json!({}))
        .await
        .json();
    assert_eq!(recalled["verified"], true);
    assert_eq!(api.link.fixtures.state(6).intensity, 10);
    let listed = api.get("/library/scenes").await.json();
    assert_eq!(listed["result"].as_array().unwrap().len(), 1);
    let retarget = api
        .post(
            &format!("/library/scenes/{id}/recall"),
            json!({"target": "desk"}),
        )
        .await;
    assert_eq!(retarget.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        api.get("/library/unknown").await.status,
        StatusCode::NOT_FOUND
    );
    let deleted = api
        .call("DELETE", &format!("/library/scenes/{id}"), None, &[])
        .await
        .json();
    assert_eq!(deleted["result"]["deleted"], id);
}

#[tokio::test(start_paused = true)]
async fn reads_and_sets_fans_for_fixtures_groups_and_all() {
    let api = api();
    let all = api.get("/fans").await.json();
    assert_eq!(all["verified"], true);
    assert_eq!(
        all["result"]["states"]["back"]["allowedModes"],
        json!(["smart", "medium"])
    );
    let set = api
        .post("/fans", json!({"targets": "all", "mode": "medium"}))
        .await
        .json();
    assert_eq!(set["result"]["states"]["desk"]["mode"], 5);
    assert_eq!(set["result"]["states"]["back"]["modeName"], "medium");
    assert_eq!(
        api.post("/fans", json!({"targets": []})).await.status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        api.post("/fans", json!({"targets": "all", "extra": 1}))
            .await
            .status,
        StatusCode::BAD_REQUEST
    );
    let one = api.get("/lights/back/fan").await.json();
    assert_eq!(one["result"]["mode"], 5);
    assert_eq!(one["result"]["temperature"], 35);
    let group = api.post("/groups", json!({"name": "Work"})).await.json()["result"]["id"].clone();
    let encoded = group.as_str().unwrap().replace(':', "%3A");
    api.post(
        &format!("/groups/{encoded}/members"),
        json!({"member": "desk"}),
    )
    .await;
    let group_fans = api
        .post(&format!("/lights/{encoded}/fan"), json!({"mode": 1}))
        .await
        .json();
    assert_eq!(group_fans["result"]["states"]["desk"]["mode"], 1);
    assert_eq!(group_fans["result"]["states"].as_object().unwrap().len(), 1);
    assert_eq!(api.link.fixtures.fan(10).mode, 5);
}

#[tokio::test(start_paused = true)]
async fn holds_overrides_and_reads_product_information() {
    let api = api();
    let held = api
        .post("/overrides", json!({"targets": ["desk"], "minutes": 10}))
        .await
        .json();
    assert_eq!(held["result"]["desk"], 600_000);
    let status = api
        .post("/overrides", json!({"targets": "all"}))
        .await
        .json();
    assert_eq!(status["result"]["back"], 0);
    let info = api.get("/lights/desk/info").await.json();
    assert_eq!(info["verified"], true);
    assert_eq!(info["result"]["cctMin"], 2500);
    let effects = api.get("/effects").await.json();
    assert!(
        effects["result"]
            .as_array()
            .unwrap()
            .contains(&json!("pulsing"))
    );
    let auto = api
        .post("/lights/desk/auto-cct", json!({"kelvin": 4000}))
        .await
        .json();
    assert_eq!(auto["verified"], false);
    assert_eq!(auto["result"]["reason"], "manual-override");

    let never = api
        .post(
            "/overrides",
            json!({"targets": ["back"], "minutes": "never"}),
        )
        .await
        .json();
    assert_eq!(never["result"]["back"], "never");
    let null_never = api
        .post("/overrides", json!({"targets": ["desk"], "minutes": null}))
        .await
        .json();
    assert_eq!(null_never["result"]["desk"], "never");
    let cleared = api
        .post("/overrides", json!({"targets": ["back"], "minutes": 0}))
        .await
        .json();
    assert_eq!(cleared["result"]["back"], 0);
}

#[tokio::test(start_paused = true)]
async fn transitions_and_fades_through_the_api() {
    let api = api();
    let fade = api
        .post(
            "/fade",
            json!({"targets": ["desk"], "brightness": 50, "seconds": 1}),
        )
        .await
        .json();
    assert_eq!(fade["result"]["states"]["desk"]["intensity"], 500);
    let transition = api
        .post(
            "/transition",
            json!({"targets": ["back"], "action": "cct", "args": {"kelvin": 5000}, "seconds": 1}),
        )
        .await
        .json();
    assert_eq!(transition["result"]["states"]["back"]["cct"], 5000);
    let invalid = api
        .post(
            "/transition",
            json!({"targets": ["back"], "action": "effect", "args": {}, "seconds": 1}),
        )
        .await;
    assert_eq!(invalid.status, StatusCode::BAD_REQUEST);
}

#[tokio::test(start_paused = true)]
async fn persists_dashboard_settings_and_caches_live_status_with_lux_estimates() {
    let dir = temp_dir();
    let store =
        Arc::new(DashboardStore::new(Some(dir.path()), &["desk".into(), "back".into()]).unwrap());
    let mut lux = LuxSettings::default();
    lux.by_model.insert(
        "200x-s".into(),
        LuxCalibration::Fixed(amaran_ble::dashboard::JsNumber(8000.0)),
    );
    let api = api_with(
        config(),
        ServerOptions {
            dashboard: Some(store.clone()),
            lux,
            ..ServerOptions::default()
        },
    );
    let missing = api.get("/dashboard/status-cache").await;
    assert_eq!(missing.status, StatusCode::BAD_REQUEST);
    let settings = api.get("/dashboard/settings").await.json();
    assert_eq!(settings["result"]["fixtureOrder"], json!(["desk", "back"]));
    let updated = api
        .post(
            "/dashboard/settings",
            json!({"fixtureOrder": ["back"], "title": " Studio "}),
        )
        .await;
    assert_eq!(
        updated.json()["result"]["fixtureOrder"],
        json!(["back", "desk"])
    );
    assert_eq!(updated.json()["result"]["title"], "Studio");
    assert_eq!(
        api.post(
            "/dashboard/settings",
            json!({"fixtureOrder": ["desk", "desk"]})
        )
        .await
        .status,
        StatusCode::BAD_REQUEST
    );
    api.post("/lights/desk/on", json!({})).await;
    let status = api.get("/dashboard/status").await.json();
    assert_eq!(status["verified"], true);
    assert_eq!(status["result"]["connected"], true);
    assert_eq!(status["result"]["lighting"]["desk"]["sleep"], false);
    assert_eq!(status["result"]["fans"]["back"]["mode"], 1);
    assert_eq!(status["result"]["estimatedLux"]["desk"], 80);
    assert_eq!(
        status["result"]["estimatedLux"]["back"], 0,
        "sleeping fixtures emit nothing"
    );
    let cached = api.get("/dashboard/status-cache").await.json();
    assert_eq!(cached["result"], status["result"]);
    let health = api.get("/health").await.json();
    assert_eq!(health["lights"][0]["luxCalibration"], 8000);
    // A model without a configured curve gets its built-in photometrics.
    assert_eq!(health["lights"][1]["luxCalibration"]["7500"], 5600);
    let reopened = DashboardStore::new(Some(dir.path()), &["desk".into(), "back".into()]).unwrap();
    assert_eq!(reopened.settings().title, "Studio");
    assert_eq!(
        serde_json::to_value(reopened.status().unwrap()).unwrap(),
        status["result"]
    );
}

#[tokio::test(start_paused = true)]
async fn coalesces_blocked_dashboard_polls_while_serving_the_page_and_health() {
    let api = api();
    let (open, gate) = tokio::sync::watch::channel(false);
    *api.link.read_gate.lock().unwrap() = Some(gate);
    let mut polls = Vec::new();
    for _ in 0..8 {
        let router = api.router.clone();
        polls.push(tokio::spawn(async move {
            router
                .oneshot(
                    Request::get("/dashboard/status")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap()
                .status()
        }));
    }
    tokio::task::yield_now().await;
    for route in [
        "/dashboard",
        "/dashboard.js",
        "/dashboard.css",
        "/health",
        "/dashboard/settings",
    ] {
        assert_eq!(api.get(route).await.status, StatusCode::OK);
    }
    for poll in polls {
        assert_eq!(poll.await.unwrap(), StatusCode::SERVICE_UNAVAILABLE);
    }
    assert_eq!(
        api.link.state_reads.load(Ordering::SeqCst),
        2,
        "one pipelined readback (2 fixtures) serves every coalesced poll"
    );
    open.send_replace(true);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let live = api.get("/dashboard/status").await.json();
    assert_eq!(live["verified"], true);
    assert_eq!(live["result"]["connected"], true);
}

#[tokio::test(start_paused = true)]
async fn serves_fresh_live_status_when_dashboard_readback_waits_on_busy_queue() {
    let api = api();
    let initial = api.get("/dashboard/status").await;
    assert_eq!(initial.status, StatusCode::OK);
    assert_eq!(initial.json()["verified"], true);

    // Read-only POST /overrides (sent by the dashboard after every poll) must
    // not invalidate live-status freshness.
    assert_eq!(
        api.post("/overrides", json!({"targets": "all"}))
            .await
            .status,
        StatusCode::OK
    );

    // Block subsequent reads (simulating a busy BLE queue during circadian writes).
    let (open, gate) = tokio::sync::watch::channel(false);
    *api.link.read_gate.lock().unwrap() = Some(gate);

    // Within the freshness window while the proxy is connected, the poll falls
    // back to the recently observed live snapshot instead of returning a false 503.
    let busy = api.get("/dashboard/status").await;
    assert_eq!(busy.status, StatusCode::OK);
    assert_eq!(busy.json()["verified"], true);
    assert_eq!(busy.json()["result"]["connected"], true);

    // If the proxy actually disconnects, fallback is disabled and 503 is returned.
    api.link.ready.store(false, Ordering::SeqCst);
    let offline = api.get("/dashboard/status").await;
    assert_eq!(offline.status, StatusCode::SERVICE_UNAVAILABLE);
    api.link.ready.store(true, Ordering::SeqCst);

    // Once the freshness window expires, a stuck readback still reports 503.
    tokio::time::advance(Duration::from_secs(16)).await;
    let stale = api.get("/dashboard/status").await;
    assert_eq!(stale.status, StatusCode::SERVICE_UNAVAILABLE);

    // Unblock, refresh cleanly, then verify a hardware mutation invalidates fallback.
    open.send_replace(true);
    *api.link.read_gate.lock().unwrap() = None;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(api.get("/dashboard/status").await.status, StatusCode::OK);
    assert_eq!(
        api.post("/lights/desk/cct", json!({"kelvin": 5600}))
            .await
            .status,
        StatusCode::OK
    );
    let (_open2, gate2) = tokio::sync::watch::channel(false);
    *api.link.read_gate.lock().unwrap() = Some(gate2);
    let after_mutation = api.get("/dashboard/status").await;
    assert_eq!(after_mutation.status, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test(start_paused = true)]
async fn dashboard_status_stays_live_when_only_some_lights_respond() {
    let api = api();
    // Simulate desk switched off at the wall while back stays powered on.
    api.link.silent.lock().unwrap().insert(6);
    let status = api.get("/dashboard/status").await;
    assert_eq!(status.status, StatusCode::OK);
    let body = status.json();
    assert_eq!(body["verified"], true);
    assert_eq!(body["result"]["connected"], true);
    assert!(body["result"]["lighting"].get("desk").is_none());
    assert_eq!(body["result"]["lighting"]["back"]["sleep"], true);
    assert!(body["result"]["fans"].get("back").is_some());

    // Controlling the powered-on light works while the silent one remains offline.
    let on = api.post("/lights/back/on", json!({})).await;
    assert_eq!(on.status, StatusCode::OK);
    assert_eq!(on.json()["result"]["sleep"], false);
}

#[tokio::test(start_paused = true)]
async fn monitor_reconnects_and_refreshes_the_dashboard_without_control_commands() {
    let config = config();
    let link = FakeLink::new(&config);
    link.ready.store(false, Ordering::SeqCst);
    link.connect_errors
        .lock()
        .unwrap()
        .push_back(BleError::unavailable("No powered proxy", 5000));
    let controller = VerifiedController::new(
        shared_config(config.clone()),
        link.clone() as Arc<dyn MeshLink>,
        None,
    );
    let dashboard = Arc::new(DashboardStore::new(None, &["desk".into(), "back".into()]).unwrap());
    let server = BleServer::new(
        controller.clone(),
        Arc::new(LocalLibrary::in_memory()),
        ServerOptions {
            dashboard: Some(dashboard.clone()),
            monitor: true,
            ..ServerOptions::default()
        },
    )
    .unwrap();
    server.start_monitoring();
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(dashboard.status().is_none());
    tokio::time::sleep(Duration::from_secs(10)).await;
    let status = dashboard.status().expect("refreshed after power returned");
    assert!(status.connected);
    assert_eq!(status.lighting.len(), 2);
    assert_eq!(link.connects.load(Ordering::SeqCst), 2);
    assert!(link.sends.lock().unwrap().is_empty());
    server.stop_monitoring();
    controller.stop().await;
}

struct FakeCircadian {
    updates: Mutex<Vec<Args>>,
    ticks: AtomicUsize,
    refreshes: AtomicUsize,
}

#[async_trait]
impl CircadianService for FakeCircadian {
    async fn status(&self) -> amaran_ble::Result<Value> {
        Ok(json!({
            "service": {
                "active": true,
                "tickCount": self.ticks.load(Ordering::SeqCst),
                "lastTarget": {"cct": 6002, "intensity": 25},
            },
            "settings": {"curve": "cie-daylight"},
            "schedule": {"intervalMinutes": 15, "intensityLimit": 25},
        }))
    }
    async fn update_settings(&self, body: Args) -> amaran_ble::Result<Value> {
        self.updates.lock().unwrap().push(body);
        self.status().await
    }
    async fn tick(&self) -> amaran_ble::Result<Value> {
        self.ticks.fetch_add(1, Ordering::SeqCst);
        self.status().await
    }
    fn supports_tick(&self) -> bool {
        true
    }
    fn refresh(&self) {
        self.refreshes.fetch_add(1, Ordering::SeqCst);
    }
}

#[tokio::test(start_paused = true)]
async fn circadian_routes_are_unavailable_without_a_scheduler_and_delegate_when_plugged_in() {
    let api = api();
    let status = api.get("/dashboard/circadian").await;
    assert_eq!(status.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        status.json()["error"],
        "Circadian dashboard status is unavailable"
    );
    let settings = api.post("/dashboard/circadian/settings", json!({})).await;
    assert_eq!(
        settings.json()["error"],
        "Circadian settings are unavailable"
    );
    let tick = api.post("/dashboard/circadian/tick", json!({})).await;
    assert_eq!(tick.json()["error"], "Circadian tick is unavailable");

    let fake = Arc::new(FakeCircadian {
        updates: Mutex::new(Vec::new()),
        ticks: AtomicUsize::new(0),
        refreshes: AtomicUsize::new(0),
    });
    let cached = Arc::new(amaran_ble::circadian::CachedCircadian::new(fake.clone()));
    let api = api_with(
        config(),
        ServerOptions {
            circadian: Some(cached),
            ..ServerOptions::default()
        },
    );
    let health = api.get("/health").await.json();
    assert_eq!(health["features"]["circadianDashboard"], true);
    assert_eq!(health["features"]["circadianSettings"], true);
    assert_eq!(health["features"]["circadianTick"], true);
    let status = api.get("/dashboard/circadian").await.json();
    assert_eq!(status["ok"], true);
    assert_eq!(status["result"]["service"]["lastTarget"]["cct"], 6002);
    let updated = api
        .post(
            "/dashboard/circadian/settings",
            json!({"curve": "physics", "weather": true}),
        )
        .await
        .json();
    assert_eq!(updated["result"]["settings"]["curve"], "cie-daylight");
    let updates = fake.updates.lock().unwrap().clone();
    assert_eq!(
        Value::Object(updates[0].clone()),
        json!({"curve": "physics", "weather": true})
    );
    assert_eq!(fake.refreshes.load(Ordering::SeqCst), 1);

    let ticked = api
        .post("/dashboard/circadian/tick", json!({}))
        .await
        .json();
    assert_eq!(ticked["ok"], true);
    assert_eq!(ticked["result"]["service"]["tickCount"], 1);
    assert_eq!(fake.ticks.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn health_wait_wakes_immediately_when_ready_and_returns_disconnected_on_timeout() {
    let api = api();
    assert_eq!(api.get("/health?wait=1000").await.json()["connected"], true);

    let invalid = api.get("/health?wait=nope").await;
    assert_eq!(invalid.status, StatusCode::BAD_REQUEST);

    api.link.set_ready(false);
    let timed_out = api.get("/health?wait=50").await.json();
    assert_eq!(timed_out["connected"], false);

    let link = api.link.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        link.set_ready(true);
    });
    let woken = api.get("/health?wait=5000").await.json();
    assert_eq!(woken["connected"], true);
}

#[tokio::test(start_paused = true)]
async fn optional_api_key_protects_the_api_but_not_the_dashboard_page() {
    let api = api_with(
        config(),
        ServerOptions {
            api_key: Some("secret".into()),
            ..ServerOptions::default()
        },
    );
    let unauth = api.get("/health").await;
    assert_eq!(unauth.status, StatusCode::UNAUTHORIZED);
    assert_eq!(unauth.json()["authRequired"], true);
    assert_eq!(
        api.call("GET", "/health", None, &[("authorization", "Bearer wrong")])
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        api.call(
            "GET",
            "/health",
            None,
            &[("authorization", "Bearer secret")]
        )
        .await
        .status,
        StatusCode::OK
    );
    assert_eq!(api.get("/dashboard").await.status, StatusCode::OK);
    assert_eq!(api.get("/favicon.svg").await.status, StatusCode::OK);

    // Dashboard session cookie flow via /dashboard/auth
    let auth_status = api.get("/dashboard/auth").await;
    assert_eq!(auth_status.status, StatusCode::OK);
    assert_eq!(auth_status.json()["result"]["authRequired"], true);
    assert_eq!(auth_status.json()["result"]["authenticated"], false);

    assert_eq!(
        api.post("/dashboard/auth", json!({ "apiKey": "wrong" }))
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    let login = api
        .post("/dashboard/auth", json!({ "apiKey": "secret" }))
        .await;
    assert_eq!(login.status, StatusCode::OK);
    let set_cookie = login
        .headers
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .unwrap();
    let cookie_pair = set_cookie.split(';').next().unwrap();
    assert_eq!(
        api.call("GET", "/health", None, &[("cookie", cookie_pair)])
            .await
            .status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn sse_events_endpoint_streams_initial_and_live_updates() {
    use http_body_util::BodyExt as _;
    use tower::ServiceExt as _;

    let api = api();
    assert_eq!(api.get("/health").await.json()["features"]["events"], true);
    let req = axum::http::Request::builder()
        .method("GET")
        .uri("/events")
        .body(axum::body::Body::empty())
        .unwrap();
    let mut response = api.server.router().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let first = response.body_mut().frame().await.unwrap().unwrap();
    let text = String::from_utf8(first.into_data().unwrap().to_vec()).unwrap();
    assert!(text.contains(": connected") || text.contains("event: status"));

    // Triggering a mutation emits a changed event on the stream.
    let _ = api.post("/lights/desk/on", json!({})).await;
    let second = tokio::time::timeout(Duration::from_secs(2), response.body_mut().frame())
        .await
        .expect("expected SSE frame")
        .unwrap()
        .unwrap();
    let second_text = String::from_utf8(second.into_data().unwrap().to_vec()).unwrap();
    assert!(second_text.contains("event: changed"));
    api.server.stop_monitoring();
}

#[tokio::test(start_paused = true)]
async fn routes_numeric_live_samples_independently_from_job_status() {
    let api = api();
    let job = api
        .post(
            "/programs",
            json!({"kind": "picker", "targets": ["back"], "duration": 2, "restore": false,
                   "source": {"kind": "samples", "media": "image"}}),
        )
        .await;
    assert_eq!(job.status, StatusCode::ACCEPTED);
    let id = job.json()["result"]["id"].as_str().unwrap().to_owned();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let status = api.get(&format!("/programs/{id}")).await.json();
    assert_eq!(
        status["result"]["state"], "failed",
        "sleeping fixtures refuse media control"
    );
    // Picker programs need an awake steady fixture.
    let mut back = api.link.fixtures.state(10);
    back.sleep = false;
    api.link.fixtures.set_state(10, &back);

    let job = api
        .post(
            "/programs",
            json!({"kind": "picker", "targets": ["back"], "duration": 2, "restore": false,
                   "source": {"kind": "samples", "media": "image"}}),
        )
        .await
        .json();
    let id = job["result"]["id"].as_str().unwrap().to_owned();
    let accepted = api
        .post(&format!("/programs/{id}/sample"), json!({"rgb": [0, 0, 0]}))
        .await;
    assert_eq!(accepted.status, StatusCode::OK);
    assert_eq!(
        accepted.json(),
        json!({"ok": true, "result": {"accepted": true}})
    );
    let invalid = api
        .post(&format!("/programs/{id}/sample"), json!({"rms": 0.5}))
        .await;
    assert_eq!(invalid.status, StatusCode::BAD_REQUEST);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        api.get(&format!("/programs/{id}")).await.json()["result"]["frames"],
        1
    );
    let stopped = api
        .call("DELETE", &format!("/programs/{id}"), None, &[])
        .await
        .json();
    assert_eq!(stopped["result"]["state"], "cancelled");
    assert_eq!(
        api.get("/programs").await.json()["result"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    api.server.stop_programs().await;
    assert_eq!(
        api.post(
            "/programs",
            json!({"kind": "timeline", "targets": "all", "duration": 1, "steps": []})
        )
        .await
        .status,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test(start_paused = true)]
async fn timeline_programs_restore_the_snapshot_and_manual_control_cancels_them() {
    let api = api();
    let job = api
        .post(
            "/programs",
            json!({"kind": "timeline", "targets": ["desk"], "duration": 2,
                   "steps": [{"at": 0, "action": "on", "args": {}}, {"at": 1, "action": "brightness", "args": {"value": 40}}]}),
        )
        .await
        .json();
    let id = job["result"]["id"].as_str().unwrap().to_owned();
    tokio::time::sleep(Duration::from_secs(5)).await;
    let status = api.get(&format!("/programs/{id}")).await.json();
    assert_eq!(status["result"]["state"], "completed", "{status}");
    assert_eq!(status["result"]["frames"], 2);
    let desk = api.link.fixtures.state(6);
    assert_eq!(
        (desk.sleep, desk.intensity),
        (true, 10),
        "the snapshot is restored"
    );

    let job = api
        .post(
            "/programs",
            json!({"kind": "timeline", "targets": ["desk"], "duration": 20,
                   "steps": [{"at": 0, "action": "on", "args": {}}]}),
        )
        .await
        .json();
    let id = job["result"]["id"].as_str().unwrap().to_owned();
    tokio::time::sleep(Duration::from_secs(2)).await;
    api.post("/lights/desk/brightness", json!({"value": 70}))
        .await;
    let status = api.get(&format!("/programs/{id}")).await.json();
    assert_eq!(status["result"]["state"], "cancelled");
    assert_eq!(
        api.link.fixtures.state(6).intensity,
        700,
        "manual control is not undone"
    );
}

#[tokio::test(start_paused = true)]
async fn mesh_configuration_routes_require_configuration_support() {
    let api = api();
    let inspect = api.get("/mesh/inspect").await;
    assert_eq!(inspect.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        inspect.json()["error"],
        "Native configuration transport is unavailable"
    );
    let keys = api
        .post("/mesh/keys", json!({"database": "/nonexistent"}))
        .await;
    assert_eq!(
        keys.json()["error"],
        "Private mesh persistence is unavailable"
    );
    let import = api.post("/desktop/import", json!({})).await;
    assert_eq!(import.status, StatusCode::BAD_REQUEST);
    assert_eq!(import.json()["error"], "database: Required");
    let _ = &api.controller;
}

/// Builds a Desktop database with the `sqlite3` tool (`None` without it).
fn desktop_database(dir: &tempfile::TempDir) -> Option<std::path::PathBuf> {
    let database = dir.path().join("amaran.db");
    let sql = r#"
CREATE TABLE fixtures (uuid TEXT, mac_address TEXT, code TEXT, device_key TEXT);
CREATE TABLE scenes (uuid TEXT, name TEXT, update_time INTEGER);
CREATE TABLE scene_detail (scene_uuid TEXT, node_name TEXT);
CREATE TABLE groups (uuid TEXT, name TEXT, scene_uuid TEXT, update_time INTEGER);
CREATE TABLE group_detail (group_uuid TEXT, node_name TEXT);
CREATE TABLE quick_shots (uuid TEXT, name TEXT, update_time INTEGER);
CREATE TABLE quickshot_detail (quick_shot_id TEXT, node_name TEXT, light_mode INTEGER, parameters TEXT, update_time INTEGER);
CREATE TABLE presets (id TEXT, category INTEGER, type INTEGER, name TEXT, data TEXT, update_time INTEGER);
INSERT INTO fixtures VALUES ('aa', 'A4:C1:38:00:00:06', '400Q5', '00'), ('ab', 'A4:C1:38:00:00:0A', '400J5', '00');
INSERT INTO scenes VALUES ('bb', 'Studio', 1);
INSERT INTO scene_detail VALUES ('bb', '400Q5-000006'), ('bb', '400J5-00000A');
INSERT INTO groups VALUES ('cc', 'Implicit', 'bb', 1);
INSERT INTO quick_shots VALUES ('dd', 'Night', 1745945502000), ('de', 'Odd', 1);
INSERT INTO quickshot_detail VALUES
  ('dd', '400J5-00000A', 0, '{"gm": 100, "cct": 2700, "intensity": 100, "sleep": false}', 0),
  ('de', '400J5-00000A', 2, '{"gm": 100, "cct": 2700, "intensity": 100, "sleep": false}', 0);
INSERT INTO presets VALUES ('ee', 2, 4, 'Flash', '{"sleep": false, "intensity": 50, "frequency": 5, "cct": 3200, "gm": 100}', NULL);
"#;
    let status = std::process::Command::new("sqlite3")
        .arg(&database)
        .arg(sql)
        .status()
        .ok()?;
    assert!(status.success());
    Some(database)
}

#[tokio::test]
async fn desktop_import_plans_then_applies_only_when_asked() {
    let dir = temp_dir();
    let Some(database) = desktop_database(&dir) else {
        eprintln!("sqlite3 is unavailable; skipping");
        return;
    };
    let mut config = config();
    config.lights[0].mac = "A4:C1:38:00:00:06".into();
    config.lights[1].mac = "A4:C1:38:00:00:0A".into();
    let api = api_with(config, ServerOptions::default());
    let database = database.to_string_lossy().into_owned();

    let preview = api
        .post("/desktop/import", json!({ "database": database }))
        .await;
    assert_eq!(preview.status, StatusCode::OK, "{}", preview.text);
    let result = &preview.json()["result"];
    assert_eq!(
        result["plan"]["groups"],
        json!([{ "id": "group:desktop:scene:bb", "name": "Desktop: workspace Studio", "members": ["desk", "back"] }])
    );
    assert_eq!(
        result["plan"]["entries"][0]["entry"]["states"]["back"],
        json!({ "sleep": false, "intensity": 100, "mode": "cct", "cct": 2700, "gm": 0, "observedAt": "2025-04-29T16:51:42.000Z" })
    );
    assert_eq!(
        result["plan"]["entries"][1]["entry"]["name"],
        "Desktop: Flash"
    );
    assert_eq!(
        result["errors"],
        json!(["Quickshot Odd: Unsupported Desktop light mode 2; no settings guessed"])
    );
    assert_eq!(result["warnings"].as_array().unwrap().len(), 2);
    assert_eq!(result["valid"], false);
    assert_eq!(
        result["changes"],
        json!({ "applied": false, "created": 3, "updated": 0, "unchanged": 0 })
    );
    let keys: Vec<&str> = result
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys, ["plan", "errors", "warnings", "valid", "changes"]);
    assert_eq!(api.get("/groups").await.json()["result"], json!([]));

    let refused = api
        .post(
            "/desktop/import",
            json!({ "database": database, "apply": true }),
        )
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        refused.json()["error"],
        "Import has unresolved entries: Quickshot Odd: Unsupported Desktop light mode 2; no settings guessed"
    );

    let applied = api
        .post(
            "/desktop/import",
            json!({ "database": database, "apply": true, "allowPartial": true, "prefix": "Old" }),
        )
        .await;
    assert_eq!(applied.status, StatusCode::OK, "{}", applied.text);
    assert_eq!(
        applied.json()["result"]["changes"],
        json!({ "applied": true, "created": 3, "updated": 0, "unchanged": 0 })
    );
    assert_eq!(
        api.get("/groups").await.json()["result"][0]["name"],
        "Old: workspace Studio"
    );

    // A dry run that would replace records reports it instead of failing.
    let conflict = api
        .post("/desktop/import", json!({ "database": database }))
        .await;
    let result = &conflict.json()["result"];
    assert_eq!(result["valid"], false);
    assert!(result.get("changes").is_none());
    assert_eq!(
        result["errors"][1],
        "Import would update Desktop: workspace Studio; explicitly enable replacement"
    );
    let failed = api
        .post(
            "/desktop/import",
            json!({ "database": database, "apply": true, "allowPartial": true }),
        )
        .await;
    assert_eq!(failed.status, StatusCode::BAD_REQUEST);

    let invalid = api
        .post(
            "/desktop/import",
            json!({ "database": database, "dry": true }),
        )
        .await;
    assert_eq!(
        invalid.json()["error"],
        "Unrecognized key(s) in object: 'dry'"
    );
}

#[tokio::test(start_paused = true)]
async fn disconnects_and_reconnects_fixtures_via_http_api() {
    let api = api();

    let initial_health = api.get("/health").await.json();
    assert_eq!(initial_health["features"]["deviceDisconnect"], true);
    assert_eq!(initial_health["lights"][0]["disconnected"], false);

    // Disconnect desk: /health reflects it, explicit command fails, bulk "all" & dashboard status skip it.
    let disc = api.post("/lights/desk/disconnect", json!({})).await;
    assert_eq!(disc.status, StatusCode::OK);
    assert_eq!(disc.json()["result"]["disconnected"], true);

    let health = api.get("/health").await.json();
    assert_eq!(health["lights"][0]["disconnected"], true);
    assert_eq!(health["lights"][1]["disconnected"], false);

    let blocked = api.post("/lights/desk/on", json!({})).await;
    assert_eq!(blocked.status, StatusCode::BAD_REQUEST);
    assert!(
        blocked.json()["error"]
            .as_str()
            .unwrap()
            .contains("marked disconnected")
    );

    let auto = api
        .post("/lights/desk/auto-cct", json!({"kelvin": 4500}))
        .await
        .json();
    assert_eq!(auto["ok"], true);
    assert_eq!(auto["verified"], false);
    assert_eq!(auto["result"]["skipped"], true);
    assert_eq!(auto["result"]["reason"], "disconnected");

    let all_batch = api
        .post(
            "/batch",
            json!({"targets": "all", "action": "on", "args": {}}),
        )
        .await
        .json();
    assert_eq!(all_batch["ok"], true);
    assert!(all_batch["result"]["states"].get("desk").is_none());
    assert_eq!(all_batch["result"]["states"]["back"]["sleep"], false);

    let dash_status = api.get("/dashboard/status").await.json();
    assert_eq!(dash_status["ok"], true);
    assert!(dash_status["result"]["lighting"].get("desk").is_none());
    assert!(dash_status["result"]["lighting"].get("back").is_some());

    // Disconnect the last remaining light too: /dashboard/status succeeds with empty maps, no BLE traffic.
    api.post("/lights/back/disconnect", json!({})).await;
    let reads_before = api.link.state_reads.load(Ordering::SeqCst);
    let empty_status = api.get("/dashboard/status").await.json();
    assert_eq!(empty_status["ok"], true);
    assert_eq!(empty_status["result"]["lighting"], json!({}));
    assert_eq!(api.link.state_reads.load(Ordering::SeqCst), reads_before);
    // /overrides with targets: "all" still works when all lights are disconnected.
    let overrides = api.post("/overrides", json!({"targets": "all"})).await;
    assert_eq!(overrides.status, StatusCode::OK);
    // Bulk "all" control fails clearly when all fixtures are away.
    let all_away = api
        .post(
            "/batch",
            json!({"targets": "all", "action": "on", "args": {}}),
        )
        .await;
    assert_eq!(all_away.status, StatusCode::BAD_REQUEST);
    assert!(
        all_away.json()["error"]
            .as_str()
            .unwrap()
            .contains("All fixtures are marked disconnected")
    );

    // Live reconnect failure leaves desk disconnected; force reconnect clears it without BLE.
    api.link.fail_state_reads.store(3, Ordering::SeqCst);
    let failed_reconnect = api.post("/lights/desk/reconnect", json!({})).await;
    assert_eq!(failed_reconnect.status, StatusCode::BAD_REQUEST);
    assert!(
        failed_reconnect.json()["error"]
            .as_str()
            .unwrap()
            .contains("--force")
    );

    let forced = api
        .post("/lights/desk/reconnect", json!({"force": true}))
        .await
        .json();
    assert_eq!(forced["ok"], true);
    assert_eq!(forced["verified"], false);
    assert_eq!(forced["result"]["disconnected"], false);

    // Verified live reconnect succeeds for back.
    api.link.fail_state_reads.store(0, Ordering::SeqCst);
    let verified = api.post("/lights/back/reconnect", json!({})).await.json();
    assert_eq!(verified["ok"], true);
    assert_eq!(verified["verified"], true);
    assert_eq!(verified["result"]["disconnected"], false);
    assert!(verified["result"]["state"].is_object());
}

#[tokio::test(start_paused = true)]
async fn serves_bundled_atkinson_hyperlegible_fonts_and_persists_font_setting() {
    let api = api();

    let defaults = api.get("/dashboard/settings").await.json();
    assert_eq!(defaults["result"]["font"], "system");

    let updated = api
        .post(
            "/dashboard/settings",
            json!({"font": "atkinson-hyperlegible"}),
        )
        .await;
    assert_eq!(updated.status, StatusCode::OK);
    assert_eq!(updated.json()["result"]["font"], "atkinson-hyperlegible");

    let bad = api
        .post("/dashboard/settings", json!({"font": "comic-sans"}))
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);

    for path in [
        "/fonts/atkinson-hyperlegible-next-latin-400.woff2",
        "/fonts/atkinson-hyperlegible-next-latin-700.woff2",
    ] {
        let response = api
            .router
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(response.headers()["content-type"], "font/woff2");
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&bytes[..4], b"wOF2", "{path} should be valid WOFF2");
    }
}

#[tokio::test(start_paused = true)]
async fn caches_static_assets_with_etag_304_gzip_live_edits_and_compresses_large_json() {
    use amaran_mesh::LightModel;
    use flate2::read::GzDecoder;
    use std::io::Read;

    let custom = temp_dir();
    let js_v1 = format!("// v1\n{}", "console.log('hello');\n".repeat(120));
    std::fs::write(custom.path().join("dashboard.js"), &js_v1).unwrap();
    std::fs::write(custom.path().join("dashboard.html"), "<!doctype html>v1").unwrap();
    std::fs::create_dir_all(custom.path().join("fonts")).unwrap();
    std::fs::write(
        custom
            .path()
            .join("fonts/atkinson-hyperlegible-next-latin-400.woff2"),
        b"wOF2mockfontbytes",
    )
    .unwrap();

    // Huge 200-light config to test large /health JSON gzip compression too.
    let mut big_cfg = config();
    big_cfg.lights = (0..200)
        .map(|i| {
            light(
                &format!("light-{i}"),
                &format!("Studio Light {i}"),
                10 + i as u16,
                if i % 3 == 0 {
                    LightModel::Amaran150c
                } else if i % 3 == 1 {
                    LightModel::AmaranRay120c
                } else {
                    LightModel::Amaran200xS
                },
            )
        })
        .collect();

    let api = api_with(
        big_cfg,
        ServerOptions {
            dashboard_dir: Some(custom.path().to_path_buf()),
            ..ServerOptions::default()
        },
    );

    // 1. Plain static asset response includes ETag, Vary, Cache-Control: no-store.
    let plain = api.get("/dashboard.js").await;
    assert_eq!(plain.status, StatusCode::OK);
    assert_eq!(plain.headers["cache-control"], "no-store");
    assert_eq!(plain.headers["vary"], "Accept-Encoding");
    assert!(plain.headers.get("content-encoding").is_none());
    let etag = plain.headers["etag"].to_str().unwrap().to_owned();
    assert!(etag.starts_with("W/\"") && etag.ends_with('"'));
    assert_eq!(plain.text, js_v1);

    // 2. If-None-Match (exact, strong, list, wildcard) returns 304 Not Modified with empty body.
    let strong = etag.trim_start_matches("W/");
    for inm in [etag.as_str(), strong, &format!("\"other\", {etag}"), "*"] {
        let hit = api
            .call("GET", "/dashboard.js", None, &[("if-none-match", inm)])
            .await;
        assert_eq!(hit.status, StatusCode::NOT_MODIFIED, "inm={inm}");
        assert!(hit.text.is_empty());
        assert_eq!(hit.headers["etag"], etag);
    }

    // 3. Mismatched or malformed If-None-Match returns 200 OK cleanly.
    for inm in ["", ",,,", "\"wrong\"", "W/\"0000\"", "not-an-etag"] {
        let miss = api
            .call("GET", "/dashboard.js", None, &[("if-none-match", inm)])
            .await;
        assert_eq!(miss.status, StatusCode::OK);
        assert_eq!(miss.text, js_v1);
    }

    // 4. Accept-Encoding: gzip returns pre-compressed payload; q=0 and garbage return plain.
    let gz_resp = api
        .router
        .clone()
        .oneshot(
            Request::get("/dashboard.js")
                .header("accept-encoding", "br, gzip;q=0.8")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(gz_resp.status(), StatusCode::OK);
    assert_eq!(gz_resp.headers()["content-encoding"], "gzip");
    let gz_bytes = gz_resp.into_body().collect().await.unwrap().to_bytes();
    assert!(gz_bytes.len() < js_v1.len());
    let mut decoded = String::new();
    GzDecoder::new(gz_bytes.as_ref())
        .read_to_string(&mut decoded)
        .unwrap();
    assert_eq!(decoded, js_v1);

    for bad_ae in ["gzip;q=0", "gzip;q=0.000", "gzip;q=bogus", "br", ";;;"] {
        let res = api
            .call("GET", "/dashboard.js", None, &[("accept-encoding", bad_ae)])
            .await;
        assert_eq!(res.status, StatusCode::OK);
        assert!(res.headers.get("content-encoding").is_none());
        assert_eq!(res.text, js_v1);
    }

    // 5. Binary font asset is NOT gzipped, still supports ETag & 304.
    let font = api
        .router
        .clone()
        .oneshot(
            Request::get("/fonts/atkinson-hyperlegible-next-latin-400.woff2")
                .header("accept-encoding", "gzip")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(font.status(), StatusCode::OK);
    assert!(font.headers().get("content-encoding").is_none());
    let font_etag = font.headers()["etag"].to_str().unwrap().to_owned();
    let font_304 = api
        .call(
            "GET",
            "/fonts/atkinson-hyperlegible-next-latin-400.woff2",
            None,
            &[("if-none-match", font_etag.as_str())],
        )
        .await;
    assert_eq!(font_304.status, StatusCode::NOT_MODIFIED);

    // 6. Live edit on disk while server is running invalidates cache & ETag immediately.
    let js_v2 = format!("// v2\n{}", "console.log('hello');\n".repeat(120));
    std::fs::write(custom.path().join("dashboard.js"), &js_v2).unwrap();
    let updated = api
        .call(
            "GET",
            "/dashboard.js",
            None,
            &[("if-none-match", etag.as_str())],
        )
        .await;
    assert_eq!(updated.status, StatusCode::OK);
    assert_ne!(updated.headers["etag"], etag);
    assert_eq!(updated.text, js_v2);

    // 7. Huge /health JSON (200 lights) compresses cleanly with gzip and stays plain without it.
    let health_plain = api.get("/health").await;
    assert!(health_plain.headers.get("content-encoding").is_none());
    assert_eq!(health_plain.headers["vary"], "Accept-Encoding");
    let health_gz = api
        .router
        .clone()
        .oneshot(
            Request::get("/health")
                .header("accept-encoding", "gzip")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health_gz.status(), StatusCode::OK);
    assert_eq!(health_gz.headers()["content-encoding"], "gzip");
    let health_gz_bytes = health_gz.into_body().collect().await.unwrap().to_bytes();
    assert!(health_gz_bytes.len() < health_plain.text.len() / 10);
    let mut health_decoded = String::new();
    GzDecoder::new(health_gz_bytes.as_ref())
        .read_to_string(&mut health_decoded)
        .unwrap();
    assert_eq!(health_decoded, health_plain.text);
}

#[tokio::test(start_paused = true)]
async fn monitor_gates_idle_ble_polls_with_zero_clients_and_wakes_immediately_on_sse() {
    let config = config();
    let link = FakeLink::new(&config);
    let controller = VerifiedController::new(
        shared_config(config.clone()),
        link.clone() as Arc<dyn MeshLink>,
        None,
    );
    let dashboard = Arc::new(DashboardStore::new(None, &["desk".into(), "back".into()]).unwrap());
    let server = BleServer::new(
        controller.clone(),
        Arc::new(LocalLibrary::in_memory()),
        ServerOptions {
            dashboard: Some(dashboard.clone()),
            monitor: true,
            ..ServerOptions::default()
        },
    )
    .unwrap();
    let router = server.router();
    server.start_monitoring();

    // Initial startup refresh populates cache once (2 lights = 2 state reads).
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(dashboard.status().is_some());
    let after_init = link.state_reads.load(Ordering::SeqCst);
    assert_eq!(after_init, 2);

    // 30s with 0 SSE clients and 0 /dashboard/* reads -> ZERO idle BLE polls!
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_eq!(
        link.state_reads.load(Ordering::SeqCst),
        after_init,
        "idle monitor must not poll BLE with 0 clients"
    );

    // Connecting GET /events wakes the monitor immediately!
    let sse = router
        .clone()
        .oneshot(Request::get("/events").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(sse.status(), StatusCode::OK);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        link.state_reads.load(Ordering::SeqCst) > after_init,
        "SSE connect must wake idle monitor immediately"
    );

    drop(sse);
    server.stop_monitoring();
    controller.stop().await;
}

#[tokio::test]
async fn program_samples_do_not_trigger_mutation_guard_or_sse_changed_storm() {
    use futures::StreamExt;

    let api = api();
    for addr in [6u16, 10u16] {
        let mut s = api.link.fixtures.state(addr);
        s.sleep = false;
        api.link.fixtures.set_state(addr, &s);
    }

    // Populate live status so last_live_at is fresh.
    let status = api.get("/dashboard/status").await;
    assert_eq!(status.status, StatusCode::OK);

    // Start a live-sample audio program.
    let started = api
        .post(
            "/programs",
            json!({
                "kind": "audio",
                "targets": "all",
                "duration": 60,
                "source": { "kind": "samples", "media": "audio" }
            }),
        )
        .await;
    assert_eq!(started.status, StatusCode::ACCEPTED);
    let id = started.json()["result"]["id"].as_str().unwrap().to_owned();
    for _ in 0..100 {
        if api.server.programs().get(&id).unwrap().state
            == amaran_ble::programs::ProgramState::Running
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Refresh live status AFTER program start so last_live_at is populated.
    let fresh_status = api.get("/dashboard/status").await;
    assert_eq!(fresh_status.status, StatusCode::OK);

    // Subscribe to /events SSE stream and drain the initial status frame.
    let sse = api
        .router
        .clone()
        .oneshot(Request::get("/events").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(sse.status(), StatusCode::OK);
    let mut stream = sse.into_body().into_data_stream();
    let initial = tokio::time::timeout(Duration::from_millis(200), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(String::from_utf8_lossy(&initial).contains("event: status"));

    // Push 20 rapid samples — POST /programs/:id/sample must NOT emit event: changed!
    for i in 0..20 {
        let res = api
            .post(
                &format!("/programs/{id}/sample"),
                json!({ "rms": (i % 10) as f64 / 10.0 }),
            )
            .await;
        assert_eq!(res.status, StatusCode::OK);
    }

    let mut changed_count = 0usize;
    while let Ok(Some(Ok(chunk))) =
        tokio::time::timeout(Duration::from_millis(60), stream.next()).await
    {
        changed_count += String::from_utf8_lossy(&chunk)
            .matches("event: changed")
            .count();
    }
    assert_eq!(
        changed_count, 0,
        "POST /programs/:id/sample must not broadcast spurious event: changed frames"
    );

    api.server.stop_programs().await;
    api.server.stop_monitoring();
}

#[tokio::test]
async fn precomputed_session_cookie_authenticates_repeated_requests_and_rejects_invalid() {
    use axum::http::header;

    let api_key = "test-secret-api-key-pr11";
    let api = api_with(
        config(),
        ServerOptions {
            api_key: Some(api_key.into()),
            ..ServerOptions::default()
        },
    );
    let router = api.router;

    // Unauthenticated request fails with 401.
    let unauth = router
        .clone()
        .oneshot(Request::get("/effects").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // Login sets deterministic session cookie.
    let login = router
        .clone()
        .oneshot(
            Request::post("/dashboard/auth")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({ "apiKey": api_key }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(login.status(), StatusCode::OK);
    let cookie = login
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();

    // Valid cookie works across repeated requests; wrong cookie is rejected.
    for _ in 0..5 {
        let res = router
            .clone()
            .oneshot(
                Request::get("/effects")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }
    let bad_cookie = router
        .clone()
        .oneshot(
            Request::get("/effects")
                .header(
                    header::COOKIE,
                    "amaran_session=00000000000000000000000000000000",
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_cookie.status(), StatusCode::UNAUTHORIZED);

    // Bearer token still accepted.
    let bearer = router
        .clone()
        .oneshot(
            Request::get("/effects")
                .header(header::AUTHORIZATION, format!("Bearer {api_key}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bearer.status(), StatusCode::OK);
}

#[tokio::test]
async fn auto_cct_batch_endpoint_and_group_all_info_routes() {
    let api = api();
    for addr in [6u16, 10u16] {
        let mut s = api.link.fixtures.state(addr);
        s.sleep = false;
        api.link.fixtures.set_state(addr, &s);
    }

    let health = api.get("/health").await.json();
    assert_eq!(health["features"]["automaticCctBatch"], true);

    let batch = api
        .post(
            "/auto-cct",
            json!({
                "targets": [
                    { "key": "desk", "kelvin": 5000, "brightness": 50 },
                    { "key": "back", "kelvin": 2000, "brightness": 20 }
                ]
            }),
        )
        .await;
    assert_eq!(batch.status, StatusCode::OK);
    let body = batch.json();
    assert_eq!(body["ok"], true);
    assert_eq!(body["verified"], true);
    assert_eq!(body["result"]["results"]["desk"]["strategy"], "cct");
    assert_eq!(body["result"]["results"]["back"]["strategy"], "hsi");

    let all_info = api.get("/lights/all/info").await;
    assert_eq!(all_info.status, StatusCode::OK);
    let all_body = all_info.json();
    assert_eq!(all_body["ok"], true);
    assert_eq!(all_body["verified"], true);
    assert!(all_body["result"].get("desk").is_some());
    assert!(all_body["result"].get("back").is_some());

    let group = api
        .post("/groups", json!({ "name": "Studio" }))
        .await
        .json();
    let group_id = group["result"]["id"].as_str().unwrap().to_owned();
    api.post(
        &format!("/groups/{group_id}/members"),
        json!({ "member": "desk" }),
    )
    .await;
    api.post(
        &format!("/groups/{group_id}/members"),
        json!({ "member": "back" }),
    )
    .await;
    let group_info = api.get(&format!("/lights/{group_id}/info")).await;
    assert_eq!(group_info.status, StatusCode::OK);
    let group_body = group_info.json();
    assert!(group_body["result"].get("desk").is_some());
    assert!(group_body["result"].get("back").is_some());
}

#[tokio::test(start_paused = true)]
async fn snapshot_caches_invalidate_immediately_on_every_mutation() {
    use amaran_ble::dashboard::DashboardStatus;
    use amaran_ble::library::{Collection, ImportEntry, ImportGroup, LibraryEntry, LibraryImport};
    use indexmap::IndexMap;

    let cfg = config();
    let link = FakeLink::new(&cfg);
    let library = Arc::new(LocalLibrary::in_memory());
    let controller = VerifiedController::new(
        shared_config(cfg),
        link.clone() as Arc<dyn MeshLink>,
        Some(library.clone()),
    );
    let server = BleServer::new(
        controller.clone(),
        library.clone(),
        ServerOptions::default(),
    )
    .unwrap();
    let api = Api {
        router: server.router(),
        server,
        link,
        controller,
    };

    // Prime all read caches.
    let h0 = api.get("/health").await.json();
    assert_eq!(h0["connected"], true);
    assert_eq!(h0["groups"].as_array().unwrap().len(), 0);
    assert_eq!(h0["lights"][0]["disconnected"], false);
    assert_eq!(
        api.get("/dashboard/settings").await.json()["result"]["title"],
        "Amaran Control"
    );
    assert_eq!(
        api.get("/library/scenes").await.json()["result"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        api.get("/groups").await.json()["result"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    // 1. Dashboard settings update invalidates /dashboard/settings.
    assert_eq!(
        api.post("/dashboard/settings", json!({"title": "Studio A"}))
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        api.get("/dashboard/settings").await.json()["result"]["title"],
        "Studio A"
    );

    // 2. Dashboard status update invalidates /dashboard/status-cache and /events initial frame.
    let make_status = |intensity: u32, ts: &str| {
        let mut lighting = IndexMap::new();
        let mut st = initial_state();
        st.intensity = intensity;
        st.observed_at = ts.into();
        lighting.insert("desk".into(), st);
        DashboardStatus {
            version: 1,
            updated_at: ts.into(),
            connected: true,
            lighting,
            fans: IndexMap::new(),
            simulated_cct: IndexMap::new(),
            estimated_lux: IndexMap::new(),
        }
    };
    api.server
        .dashboard()
        .save_status(make_status(400, "2026-01-01T12:00:00.000Z"))
        .unwrap();
    assert_eq!(
        api.get("/dashboard/status-cache").await.json()["result"]["lighting"]["desk"]["intensity"],
        400
    );
    api.server
        .dashboard()
        .save_status(make_status(750, "2026-01-01T12:00:05.000Z"))
        .unwrap();
    assert_eq!(
        api.get("/dashboard/status-cache").await.json()["result"]["lighting"]["desk"]["intensity"],
        750
    );
    let mut sse_resp = api
        .router
        .clone()
        .oneshot(
            Request::get("/events")
                .header("host", "127.0.0.1:2708")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let frame = sse_resp.body_mut().frame().await.unwrap().unwrap();
    let frame_text = String::from_utf8(frame.into_data().unwrap().to_vec()).unwrap();
    assert!(frame_text.contains("event: status\n") && frame_text.contains("\"intensity\":750"));

    // 3. Library scene save, delete, and import invalidate /library/scenes.
    let saved = api
        .post("/library/scenes", json!({"name": "Evening"}))
        .await
        .json();
    let scene_id = saved["result"]["id"].as_str().unwrap().to_string();
    assert_eq!(
        api.get("/library/scenes").await.json()["result"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        api.call("DELETE", &format!("/library/scenes/{scene_id}"), None, &[])
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        api.get("/library/scenes").await.json()["result"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    // 4. Group create, add member, rename, delete invalidate both /groups and /health.
    let grp = api.post("/groups", json!({"name": "Studio"})).await.json();
    let grp_id = grp["result"]["id"].as_str().unwrap().to_string();
    assert_eq!(
        api.get("/groups").await.json()["result"][0]["name"],
        "Studio"
    );
    assert_eq!(
        api.get("/health").await.json()["groups"][0]["name"],
        "Studio"
    );

    assert_eq!(
        api.post(
            &format!("/groups/{grp_id}/members"),
            json!({"member": "desk"})
        )
        .await
        .status,
        StatusCode::OK
    );
    assert_eq!(
        api.get("/groups").await.json()["result"][0]["members"],
        json!(["desk"])
    );
    assert_eq!(
        api.get("/health").await.json()["groups"][0]["members"],
        json!(["desk"])
    );

    assert_eq!(
        api.post(
            &format!("/groups/{grp_id}/rename"),
            json!({"name": "Stage"})
        )
        .await
        .status,
        StatusCode::OK
    );
    assert_eq!(
        api.get("/groups").await.json()["result"][0]["name"],
        "Stage"
    );
    assert_eq!(
        api.get("/health").await.json()["groups"][0]["name"],
        "Stage"
    );

    assert_eq!(
        api.call("DELETE", &format!("/groups/{grp_id}"), None, &[])
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        api.get("/groups").await.json()["result"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        api.get("/health").await.json()["groups"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    // 5. Library import invalidates /library/scenes, /groups, and /health.
    let mut imported_states = IndexMap::new();
    imported_states.insert("desk".into(), initial_state());
    library
        .import_library(
            &LibraryImport {
                groups: vec![ImportGroup {
                    id: "group:imported".into(),
                    name: "Imported Group".into(),
                    members: vec!["desk".into()],
                }],
                entries: vec![ImportEntry {
                    collection: Collection::Scenes,
                    entry: LibraryEntry {
                        id: "scene-imported".into(),
                        name: "Imported Scene".into(),
                        states: imported_states,
                    },
                }],
            },
            true,
            true,
        )
        .unwrap();
    assert_eq!(
        api.get("/library/scenes").await.json()["result"][0]["name"],
        "Imported Scene"
    );
    assert_eq!(
        api.get("/groups").await.json()["result"][0]["name"],
        "Imported Group"
    );
    assert_eq!(
        api.get("/health").await.json()["groups"][0]["name"],
        "Imported Group"
    );

    // 6. Light disconnect / reconnect invalidates /health immediately.
    assert_eq!(
        api.post("/lights/desk/disconnect", json!({})).await.status,
        StatusCode::OK
    );
    assert_eq!(
        api.get("/health").await.json()["lights"][0]["disconnected"],
        true
    );
    assert_eq!(
        api.post("/lights/desk/reconnect", json!({"force": true}))
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        api.get("/health").await.json()["lights"][0]["disconnected"],
        false
    );

    // 7. BLE connection readiness & connectionStatus changes invalidate /health immediately.
    api.link.set_ready(false);
    *api.link.status.lock().unwrap() = Some(ConnectionStatus {
        state: ConnectionState::Offline,
        next_retry_at: 42_000,
        last_error: Some("radio reset".into()),
        reset_required: false,
    });
    let offline = api.get("/health").await.json();
    assert_eq!(offline["connected"], false);
    assert_eq!(offline["connection"]["state"], "offline");
    assert_eq!(offline["connection"]["lastError"], "radio reset");

    api.link.set_ready(true);
    *api.link.status.lock().unwrap() = Some(ConnectionStatus {
        state: ConnectionState::Connected,
        next_retry_at: 0,
        last_error: None,
        reset_required: false,
    });
    let online = api.get("/health").await.json();
    assert_eq!(online["connected"], true);
    assert_eq!(online["connection"]["state"], "connected");

    api.server.stop_monitoring();
}

#[tokio::test(start_paused = true)]
async fn preset_batch_recall_validates_all_targets_before_writing_and_rejects_bad_inputs() {
    let api = api();
    let health = api.get("/health").await.json();
    assert_eq!(health["features"]["presetBatchRecall"], true);

    // Wake fixtures and save a CCT preset + an HSI preset + a 2-light scene.
    api.post(
        "/batch",
        json!({"targets": "all", "action": "on", "args": {}}),
    )
    .await;
    api.post(
        "/lights/desk/cct",
        json!({"kelvin": 4500, "brightness": 50}),
    )
    .await;
    let saved_cct = api
        .post(
            "/library/presets",
            json!({"name": "Warm", "keys": ["desk"]}),
        )
        .await;
    assert_eq!(saved_cct.status, StatusCode::OK);

    api.post(
        "/lights/back/hsi",
        json!({"hue": 180, "saturation": 100, "brightness": 40}),
    )
    .await;
    let saved_hsi = api
        .post(
            "/library/presets",
            json!({"name": "Teal", "keys": ["back"]}),
        )
        .await;
    assert_eq!(saved_hsi.status, StatusCode::OK);

    let saved_scene = api
        .post(
            "/library/scenes",
            json!({"name": "Both", "keys": ["desk", "back"]}),
        )
        .await;
    assert_eq!(saved_scene.status, StatusCode::OK);

    // Batched steady recall onto both lights succeeds.
    let recall = api
        .post(
            "/library/presets/warm/recall",
            json!({"targets": ["desk", "back"]}),
        )
        .await;
    assert_eq!(recall.status, StatusCode::OK);
    assert_eq!(recall.json()["result"]["desk"]["cct"], 4500);
    assert_eq!(recall.json()["result"]["back"]["cct"], 4500);

    // Batched transition recall onto both lights succeeds.
    let trans = api
        .post(
            "/library/presets/warm/recall",
            json!({"targets": ["desk", "back"], "seconds": 1.0}),
        )
        .await;
    assert_eq!(trans.status, StatusCode::OK);

    // Bad inputs: target + targets (400), empty targets (400), multi-fixture scene retarget (400).
    let both = api
        .post(
            "/library/presets/warm/recall",
            json!({"target": "desk", "targets": ["back"]}),
        )
        .await;
    assert_eq!(both.status, StatusCode::BAD_REQUEST);
    assert!(both.json()["error"].as_str().unwrap().contains("not both"));

    let empty = api
        .post("/library/presets/warm/recall", json!({"targets": []}))
        .await;
    assert_eq!(empty.status, StatusCode::BAD_REQUEST);

    let scene_retarget = api
        .post(
            "/library/scenes/both/recall",
            json!({"targets": ["desk", "back"]}),
        )
        .await;
    assert_eq!(scene_retarget.status, StatusCode::BAD_REQUEST);

    // Incompatible fixture in targets (HSI preset onto bi-color desk) is rejected BEFORE any BLE write
    // AND does not cancel a running program on valid sibling target `back`.
    let job = api
        .post(
            "/programs",
            json!({
                "kind": "timeline",
                "targets": ["back"],
                "duration": 20,
                "steps": [{ "at": 0, "action": "on", "args": {} }]
            }),
        )
        .await;
    assert_eq!(job.status, StatusCode::ACCEPTED);
    let job_id = job.json()["result"]["id"].as_str().unwrap().to_owned();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        api.get(&format!("/programs/{job_id}")).await.json()["result"]["state"],
        "running"
    );

    let writes_before = api.link.sends.lock().unwrap().len();
    let bad = api
        .post(
            "/library/presets/teal/recall",
            json!({"targets": ["back", "desk"]}),
        )
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    assert!(bad.json()["error"].as_str().unwrap().contains("200x desk"));
    assert_eq!(api.link.sends.lock().unwrap().len(), writes_before);
    assert_eq!(
        api.get(&format!("/programs/{job_id}")).await.json()["result"]["state"],
        "running",
        "rejected incompatible preset recall must not cancel running program on valid target"
    );

    // Nonexistent target in batch also fails before cancelling running program on `back`.
    let missing = api
        .post(
            "/library/presets/warm/recall",
            json!({"targets": ["back", "nonexistent"]}),
        )
        .await;
    assert_eq!(missing.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        api.get(&format!("/programs/{job_id}")).await.json()["result"]["state"],
        "running",
        "rejected unknown-target preset recall must not cancel running program on valid target"
    );

    api.server.stop_programs().await;
}

#[tokio::test(start_paused = true)]
async fn circadian_table_http_route_caches_coalesces_and_invalidates_on_settings_and_tick() {
    struct CountingCircadian {
        version: AtomicUsize,
        table_calls: AtomicUsize,
        status_calls: AtomicUsize,
    }
    #[async_trait]
    impl CircadianService for CountingCircadian {
        async fn status(&self) -> amaran_ble::Result<Value> {
            self.status_calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!({ "version": self.version.load(Ordering::SeqCst) }))
        }
        async fn schedule_table(
            &self,
            query: &std::collections::BTreeMap<String, String>,
        ) -> amaran_ble::Result<Value> {
            let call = self.table_calls.fetch_add(1, Ordering::SeqCst);
            tokio::task::yield_now().await;
            Ok(json!({
                "call": call,
                "version": self.version.load(Ordering::SeqCst),
                "date": query.get("date").cloned().unwrap_or_default(),
                "interval": query.get("interval").cloned().unwrap_or_else(|| "30".into()),
            }))
        }
        async fn update_settings(&self, _body: Args) -> amaran_ble::Result<Value> {
            self.version.fetch_add(1, Ordering::SeqCst);
            Ok(Value::Null)
        }
        async fn tick(&self) -> amaran_ble::Result<Value> {
            self.version.fetch_add(1, Ordering::SeqCst);
            Ok(Value::Null)
        }
        fn supports_tick(&self) -> bool {
            true
        }
    }

    let inner = Arc::new(CountingCircadian {
        version: AtomicUsize::new(0),
        table_calls: AtomicUsize::new(0),
        status_calls: AtomicUsize::new(0),
    });
    let cached = Arc::new(amaran_ble::circadian::CachedCircadian::new(inner.clone()));
    let api = api_with(
        config(),
        ServerOptions {
            circadian: Some(cached),
            ..ServerOptions::default()
        },
    );

    // Reordered query params hit the same cache entry.
    let r1 = api
        .get("/dashboard/circadian/table?interval=30&date=2026-06-21")
        .await;
    assert_eq!(r1.status, StatusCode::OK);
    let r2 = api
        .get("/dashboard/circadian/table?date=2026-06-21&interval=30")
        .await;
    assert_eq!(r2.status, StatusCode::OK);
    assert_eq!(r1.text, r2.text);
    assert_eq!(inner.table_calls.load(Ordering::SeqCst), 1);

    // 10 concurrent cold misses coalesce to 1 compute call.
    let before = inner.table_calls.load(Ordering::SeqCst);
    let mut handles = Vec::new();
    for _ in 0..10 {
        let router = api.router.clone();
        handles.push(tokio::spawn(async move {
            let req = Request::builder()
                .method("GET")
                .uri("/dashboard/circadian/table?date=2026-12-21&interval=5")
                .header("host", "127.0.0.1:2708")
                .body(Body::empty())
                .unwrap();
            let resp = router.oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
    assert_eq!(inner.table_calls.load(Ordering::SeqCst) - before, 1);

    // Settings update and tick invalidate both status and table caches.
    api.post("/dashboard/circadian/settings", json!({"curve": "physics"}))
        .await;
    let after_settings = api
        .get("/dashboard/circadian/table?date=2026-06-21&interval=30")
        .await
        .json();
    assert_eq!(after_settings["result"]["version"], 1);

    api.post("/dashboard/circadian/tick", json!({})).await;
    let after_tick = api
        .get("/dashboard/circadian/table?date=2026-06-21&interval=30")
        .await
        .json();
    assert_eq!(after_tick["result"]["version"], 2);

    // Percent-encoded '&' / '=' inside a query value must NEVER collide with separate query params.
    let calls_before_collision = inner.table_calls.load(Ordering::SeqCst);
    let encoded_resp = api
        .get("/dashboard/circadian/table?date=2026-06-21&foo=1%26interval%3D15")
        .await;
    assert_eq!(encoded_resp.status, StatusCode::OK);
    let separate_resp = api
        .get("/dashboard/circadian/table?date=2026-06-21&foo=1&interval=15")
        .await;
    assert_eq!(separate_resp.status, StatusCode::OK);
    assert_eq!(encoded_resp.json()["result"]["interval"], "30");
    assert_eq!(separate_resp.json()["result"]["interval"], "15");
    assert_ne!(
        encoded_resp.json()["result"]["call"],
        separate_resp.json()["result"]["call"]
    );
    assert_eq!(
        inner.table_calls.load(Ordering::SeqCst) - calls_before_collision,
        2
    );
}

#[tokio::test(start_paused = true)]
async fn programs_start_deduplicates_by_model_and_reports_exact_first_failing_fixture() {
    let mut cfg = config();
    cfg.lights = vec![
        light(
            "color-1",
            "Color One",
            10,
            amaran_mesh::LightModel::Amaran150c,
        ),
        light(
            "color-2",
            "Color Two",
            11,
            amaran_mesh::LightModel::Amaran150c,
        ),
        light(
            "desk-1",
            "Desk First",
            12,
            amaran_mesh::LightModel::Amaran200xS,
        ),
        light(
            "desk-2",
            "Desk Second",
            13,
            amaran_mesh::LightModel::Amaran200xS,
        ),
    ];
    let api = api_with(cfg, ServerOptions::default());

    let bad = api
        .post(
            "/programs",
            json!({
                "kind": "timeline",
                "targets": ["color-1", "color-2", "desk-1", "desk-2"],
                "duration": 2,
                "steps": [{ "at": 0, "action": "hsi", "args": { "hue": 120, "saturation": 100, "brightness": 50 } }]
            }),
        )
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    assert!(
        bad.json()["error"]
            .as_str()
            .unwrap()
            .contains("Desk First does not support HSI")
    );

    let unknown = api
        .post(
            "/programs",
            json!({
                "kind": "timeline",
                "targets": ["color-1", "color-2", "missing"],
                "duration": 2,
                "steps": [{ "at": 0, "action": "brightness", "args": { "value": 20 } }]
            }),
        )
        .await;
    assert_eq!(unknown.status, StatusCode::BAD_REQUEST);
    assert!(
        unknown.json()["error"]
            .as_str()
            .unwrap()
            .contains("Unknown fixture missing")
    );
}

#[tokio::test(start_paused = true)]
async fn manual_dedup_checks_unknown_after_same_model_and_preserves_first_failing_light_name() {
    let mut cfg = config();
    cfg.lights = vec![
        light(
            "color-1",
            "Color One",
            10,
            amaran_mesh::LightModel::Amaran150c,
        ),
        light(
            "color-2",
            "Color Two",
            11,
            amaran_mesh::LightModel::Amaran150c,
        ),
        light(
            "white-1",
            "White First",
            12,
            amaran_mesh::LightModel::Amaran200x,
        ),
        light(
            "white-2",
            "White Second",
            13,
            amaran_mesh::LightModel::Amaran200x,
        ),
    ];
    let api = api_with(cfg, ServerOptions::default());

    let unknown = api
        .post(
            "/batch",
            json!({
                "targets": ["color-1", "color-2", "missing-after-valid"],
                "action": "cct",
                "args": { "kelvin": 4000 }
            }),
        )
        .await;
    assert_eq!(unknown.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        unknown.json()["error"].as_str().unwrap(),
        "Unknown fixture missing-after-valid"
    );

    let bad = api
        .post(
            "/batch",
            json!({
                "targets": ["color-1", "color-2", "white-2", "white-1"],
                "action": "hsi",
                "args": { "hue": 120, "saturation": 80 }
            }),
        )
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        bad.json()["error"].as_str().unwrap(),
        "White Second does not support HSI"
    );
}

#[tokio::test]
async fn programs_wait_query_wakes_on_completion_disconnect_and_shutdown() {
    let api = api_with(config(), ServerOptions::default());
    let started = api
        .post(
            "/programs",
            json!({
                "kind": "timeline",
                "targets": ["back"],
                "duration": 5,
                "restore": false,
                "steps": [{ "at": 4.5, "action": "brightness", "args": { "value": 20 } }]
            }),
        )
        .await;
    assert_eq!(started.status, StatusCode::ACCEPTED);
    let id = started.json()["result"]["id"].as_str().unwrap().to_owned();

    // Invalid wait parameter returns 400
    let bad = api.get(&format!("/programs/{id}?wait=abc")).await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);

    // Waiting wakes immediately when job is stopped
    let router = api.server.router();
    let wait_id = id.clone();
    let wait_task = tokio::spawn(async move {
        let req = axum::http::Request::builder()
            .method("GET")
            .uri(format!("/programs/{wait_id}?wait=30000"))
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = tower::ServiceExt::oneshot(router, req).await.unwrap();
        let status = resp.status();
        let bytes = http_body_util::BodyExt::collect(resp.into_body())
            .await
            .unwrap()
            .to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        (status, json)
    });
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    let stop_at = std::time::Instant::now();
    let stopped = api
        .call("DELETE", &format!("/programs/{id}"), None, &[])
        .await;
    assert_eq!(stopped.status, StatusCode::OK);
    let (wait_status, wait_json) =
        tokio::time::timeout(std::time::Duration::from_secs(2), wait_task)
            .await
            .unwrap()
            .unwrap();
    assert!(stop_at.elapsed() < std::time::Duration::from_millis(200));
    assert_eq!(wait_status, StatusCode::OK);
    assert_eq!(wait_json["result"]["state"], "cancelled");

    // Client disconnect (dropping request future) and server shutdown wake ?wait= immediately
    let started2 = api
        .post(
            "/programs",
            json!({
                "kind": "timeline",
                "targets": ["back"],
                "duration": 10,
                "restore": false,
                "steps": [{ "at": 9.5, "action": "brightness", "args": { "value": 10 } }]
            }),
        )
        .await;
    let id2 = started2.json()["result"]["id"].as_str().unwrap().to_owned();

    // Drop a waiting request early (simulates client disconnect)
    {
        let router_drop = api.server.router();
        let drop_id = id2.clone();
        let handle = tokio::spawn(async move {
            let req = axum::http::Request::builder()
                .method("GET")
                .uri(format!("/programs/{drop_id}?wait=30000"))
                .body(axum::body::Body::empty())
                .unwrap();
            let _ = tower::ServiceExt::oneshot(router_drop, req).await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        handle.abort();
        let _ = handle.await;
    }

    // Server shutdown (stop_monitoring -> events_stop) wakes in-flight ?wait= immediately
    let router_shutdown = api.server.router();
    let shutdown_id = id2.clone();
    let shutdown_task = tokio::spawn(async move {
        let req = axum::http::Request::builder()
            .method("GET")
            .uri(format!("/programs/{shutdown_id}?wait=30000"))
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = tower::ServiceExt::oneshot(router_shutdown, req)
            .await
            .unwrap();
        resp.status()
    });
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    let close_at = std::time::Instant::now();
    api.server.stop_monitoring();
    let shutdown_status = tokio::time::timeout(std::time::Duration::from_secs(2), shutdown_task)
        .await
        .unwrap()
        .unwrap();
    assert!(close_at.elapsed() < std::time::Duration::from_millis(200));
    assert_eq!(shutdown_status, StatusCode::OK);
    api.server.stop_programs().await;
}

#[tokio::test(start_paused = true)]
async fn explicit_dashboard_status_and_auto_cct_wake_backoff_while_background_monitor_does_not() {
    let api = api();
    *api.link.status.lock().unwrap() = Some(ConnectionStatus {
        state: ConnectionState::Offline,
        next_retry_at: now_ms() + 20_000,
        last_error: Some("No powered mesh proxy".into()),
        reset_required: false,
    });
    api.server.start_monitoring();
    tokio::time::advance(Duration::from_millis(100)).await;
    tokio::task::yield_now().await;
    // Background monitor must NOT call wake() while offline in backoff.
    assert_eq!(api.link.wakes.load(Ordering::SeqCst), 0);
    api.server.stop_monitoring();

    // Explicit GET /dashboard/status wakes backoff.
    let _ = api.get("/dashboard/status").await;
    assert!(api.link.wakes.load(Ordering::SeqCst) >= 1);

    // Explicit POST /lights/desk/auto-cct wakes backoff.
    let before = api.link.wakes.load(Ordering::SeqCst);
    let _ = api
        .post("/lights/desk/auto-cct", json!({ "kelvin": 4000 }))
        .await;
    assert!(api.link.wakes.load(Ordering::SeqCst) > before);
}

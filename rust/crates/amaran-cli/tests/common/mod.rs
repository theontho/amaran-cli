//! Test helpers: a minimal in-process HTTP/1.1 fake of the BLE daemon and a CLI runner that
//! isolates configuration in a temporary directory.

#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{Value, json};

#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    pub method: String,
    pub url: String,
    pub body: Option<Value>,
    pub authorization: Option<String>,
    pub content_type: Option<String>,
}

pub struct Response {
    pub status: u16,
    pub body: String,
}

impl Response {
    pub fn json(value: Value) -> Self {
        Self {
            status: 200,
            body: value.to_string(),
        }
    }
    pub fn status(status: u16, body: &str) -> Self {
        Self {
            status,
            body: body.to_string(),
        }
    }
}

type Handler = dyn Fn(&Request) -> Response + Send + Sync;

pub struct FakeDaemon {
    pub url: String,
    pub requests: Arc<Mutex<Vec<Request>>>,
}

impl FakeDaemon {
    pub fn start(handler: impl Fn(&Request) -> Response + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake daemon");
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let handler: Arc<Handler> = Arc::new(handler);
        let log = requests.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let handler = handler.clone();
                let log = log.clone();
                thread::spawn(move || serve(stream, &*handler, &log));
            }
        });
        Self { url, requests }
    }

    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }

    /// Requests other than the `GET /` device refresh every command starts with.
    pub fn commands(&self) -> Vec<Request> {
        self.requests()
            .into_iter()
            .filter(|r| !(r.method == "GET" && r.url == "/"))
            .collect()
    }
}

fn serve(stream: TcpStream, handler: &Handler, log: &Mutex<Vec<Request>>) {
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_string();
        let url = parts.next().unwrap_or_default().to_string();
        let mut length = 0usize;
        let mut authorization = None;
        let mut content_type = None;
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).unwrap_or(0) == 0 {
                return;
            }
            let header = header.trim_end();
            if header.is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':') {
                let value = value.trim().to_string();
                match name.to_ascii_lowercase().as_str() {
                    "content-length" => length = value.parse().unwrap_or(0),
                    "authorization" => authorization = Some(value),
                    "content-type" => content_type = Some(value),
                    _ => {}
                }
            }
        }
        let mut raw = vec![0u8; length];
        if reader.read_exact(&mut raw).is_err() {
            return;
        }
        let body =
            (!raw.is_empty()).then(|| serde_json::from_slice(&raw).expect("request body is JSON"));
        let request = Request {
            method,
            url,
            body,
            authorization,
            content_type,
        };
        log.lock().unwrap().push(request.clone());
        let response = handler(&request);
        let reason = match response.status {
            200 => "OK",
            204 => "No Content",
            400 => "Bad Request",
            401 => "Unauthorized",
            _ => "Status",
        };
        let head = format!(
            "HTTP/1.1 {} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
            response.status,
            response.body.len()
        );
        if writer.write_all(head.as_bytes()).is_err()
            || writer.write_all(response.body.as_bytes()).is_err()
        {
            return;
        }
    }
}

/// The light inventory used by the TypeScript BleHttpController tests.
pub fn health(features: Value) -> Value {
    json!({
        "ok": true,
        "daemon": true,
        "protocolVersion": 2,
        "connected": true,
        "features": features,
        "lights": [
            { "key": "key", "name": "Key Light", "mac": "A4:C1:38:13:41:38", "address": 2 },
            { "key": "back", "name": "Back Light", "mac": "A4:C1:38:13:30:86", "address": 4 },
        ],
    })
}

/// A daemon matching `bleHttpControl.test.ts`: `/` lists two lights, `POST /lights/key/off`
/// answers 204 and everything else returns `{ ok: true, result: 'ok' }`.
pub fn basic_daemon(features: Value) -> FakeDaemon {
    FakeDaemon::start(move |req| {
        if req.method == "GET" && req.url == "/" {
            return Response::json(health(features.clone()));
        }
        if req.method == "POST" && req.url == "/lights/key/off" {
            return Response::status(204, "");
        }
        Response::json(json!({ "ok": true, "result": "ok" }))
    })
}

pub struct Cli {
    pub dir: tempfile::TempDir,
}

pub struct Run {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Run {
    pub fn output(&self) -> String {
        format!("{}{}", self.stdout, self.stderr)
    }
}

impl From<Output> for Run {
    fn from(output: Output) -> Self {
        Self {
            status: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }
}

fn temp_root() -> PathBuf {
    std::env::var_os("AMARAN_TEST_TMP").map_or_else(std::env::temp_dir, PathBuf::from)
}

impl Cli {
    pub fn new() -> Self {
        let root = temp_root();
        std::fs::create_dir_all(&root).unwrap();
        Self {
            dir: tempfile::Builder::new()
                .prefix("amaran-cli-test-")
                .tempdir_in(root)
                .unwrap(),
        }
    }

    pub fn config_dir(&self) -> PathBuf {
        self.dir.path().join("config")
    }

    pub fn config_path(&self) -> PathBuf {
        self.config_dir().join("config.json")
    }

    pub fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    pub fn write_config(&self, value: &Value) {
        std::fs::create_dir_all(self.config_dir()).unwrap();
        std::fs::write(self.config_path(), value.to_string()).unwrap();
    }

    pub fn read_config(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.config_path()).unwrap()).unwrap()
    }

    fn base_command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_amaran-cli"));
        command
            .env("HOME", self.home())
            .env("XDG_CONFIG_HOME", self.home().join(".config"))
            .env("APPDATA", self.home().join("AppData").join("Roaming"))
            .env("FORCE_COLOR", "0")
            .env_remove("NO_COLOR")
            .env_remove("AMARAN_CLI_CONFIG_DIR");
        command
    }

    pub fn bin_dir(&self) -> PathBuf {
        self.dir.path().join("bin")
    }

    /// Installs a fake `lsof` on `bin_dir()` that prints `output`.
    pub fn fake_lsof(&self, output: &str) {
        let bin = self.bin_dir();
        std::fs::create_dir_all(&bin).unwrap();
        let path = bin.join("lsof");
        std::fs::write(&path, format!("#!/bin/sh\ncat <<'EOF'\n{output}\nEOF\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    pub fn path_with_bin(&self) -> String {
        let system = std::env::var("PATH").unwrap_or_default();
        format!("{}:{system}", self.bin_dir().display())
    }

    /// Runs with `AMARAN_CLI_CONFIG_DIR` pointing into the temp dir.
    pub fn run(&self, args: &[&str]) -> Run {
        self.run_with_config_dir(args, &self.config_dir())
    }

    pub fn run_with_config_dir(&self, args: &[&str], dir: &Path) -> Run {
        self.base_command()
            .env("AMARAN_CLI_CONFIG_DIR", dir)
            .args(args)
            .output()
            .unwrap()
            .into()
    }

    /// Runs with extra environment variables, optionally in another working directory.
    pub fn run_env(&self, args: &[&str], envs: &[(&str, &str)], cwd: Option<&Path>) -> Run {
        let mut command = self.base_command();
        command
            .env("AMARAN_CLI_CONFIG_DIR", self.config_dir())
            .args(args);
        for (key, value) in envs {
            command.env(key, value);
        }
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        command.output().unwrap().into()
    }

    /// Runs without the override, so the platform path under the temp HOME is used.
    pub fn run_platform(&self, args: &[&str]) -> Run {
        self.base_command().args(args).output().unwrap().into()
    }
}

/// A mock `BleAdapter` whose adapter is always powered off (for in-process daemon tests).
pub struct PoweredOff;

#[async_trait::async_trait]
impl amaran_ble::backend::BleAdapter for PoweredOff {
    async fn wait_powered_on(&self) -> amaran_ble::Result<()> {
        Err(amaran_ble::BleError::msg("Bluetooth is poweredOff"))
    }
    async fn powered_on(&self) -> bool {
        false
    }
    async fn start_scan(
        &self,
        _service: u16,
    ) -> amaran_ble::Result<tokio::sync::mpsc::UnboundedReceiver<amaran_ble::backend::Advertisement>>
    {
        Err(amaran_ble::BleError::msg("Bluetooth is poweredOff"))
    }
    async fn stop_scan(&self) -> amaran_ble::Result<()> {
        Ok(())
    }
    async fn peripheral(
        &self,
        _id: &str,
    ) -> amaran_ble::Result<Arc<dyn amaran_ble::backend::BlePeripheral>> {
        Err(amaran_ble::BleError::msg("Bluetooth is poweredOff"))
    }
}

/// Sends one HTTP/1.1 JSON request to a local daemon port and parses its JSON body.
pub async fn daemon_request(port: u16, method: &str, path: &str, body: Option<&Value>) -> Value {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let body = body.map(Value::to_string).unwrap_or_default();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(body.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    let text = String::from_utf8_lossy(&response);
    let (_, body) = text.split_once("\r\n\r\n").unwrap();
    serde_json::from_str(body).unwrap_or_else(|_| panic!("{text}"))
}

/// Imports a two-light (`desk`, `back`) mesh fixture into `ble_dir`.
pub fn import_two_light_mesh(root: &Path, ble_dir: &Path) {
    let lights = root.join("lights.json");
    std::fs::write(
        &lights,
        json!({
            "netKey": "00112233445566778899aabbccddeeff",
            "appKey": "ffeeddccbbaa99887766554433221100",
            "lights": [
                { "key": "desk", "name": "200x desk", "mac": "", "address": 6 },
                { "key": "back", "name": "150c back", "mac": "", "address": 10 },
            ],
        })
        .to_string(),
    )
    .unwrap();
    amaran_ble::setup::import_mesh(&lights, 32766, ble_dir).unwrap();
}

/// Spawns `amaran_ble::daemon::run` with `PoweredOff` and `DaemonCircadian`, returning the
/// bound port, shutdown sender, and daemon join handle.
pub async fn spawn_powered_off_daemon(
    config_dir: Option<PathBuf>,
    circadian: Option<amaran_ble::circadian::CircadianFactory>,
) -> (
    u16,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<amaran_ble::Result<amaran_ble::daemon::DaemonExit>>,
) {
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let (bound, address) = tokio::sync::oneshot::channel();
    let daemon = tokio::spawn(amaran_ble::daemon::run(
        amaran_ble::daemon::DaemonOptions {
            port: 0,
            adapter: Some(Arc::new(PoweredOff)),
            monitor: false,
            config_dir,
            circadian,
            ..amaran_ble::daemon::DaemonOptions::default()
        },
        async move {
            let _ = stopped.await;
        },
        move |addr| {
            let _ = bound.send(addr);
        },
    ));
    let port = address.await.unwrap().port();
    (port, stop, daemon)
}

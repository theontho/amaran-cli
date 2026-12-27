//! Port of `src/deviceControl/discovery.ts`: finds the local Amaran Desktop WebSocket with
//! `lsof` and probes candidate ports in parallel.

use std::collections::HashSet;
use std::time::Duration;

use futures_util::SinkExt;
use serde_json::{Value, json};
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::Message;

use crate::js;

/// How long a candidate port gets to accept a WebSocket handshake.
const PROBE_TIMEOUT: Duration = Duration::from_millis(1200);
const CLOSE_TIMEOUT: Duration = Duration::from_millis(50);
const FILTERED_LSOF_ARGS: &[&str] = &["-nP", "-c", "/^amaran/i", "-a", "-iTCP", "-sTCP:LISTEN"];
const FALLBACK_LSOF_ARGS: &[&str] = &["-i", "-P", "-n"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub port: u16,
    pub process: String,
    /// `127.0.0.1` or `::1`.
    pub iface: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryResult {
    pub url: String,
    pub port: u16,
    pub process: String,
}

/// The digits after the first `needle` in `line`, as `parseInt` would read them.
fn port_after(line: &str, needle: &str) -> Option<u16> {
    let mut rest = line;
    while let Some(index) = rest.find(needle) {
        let after = &rest[index + needle.len()..];
        let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
        if !digits.is_empty() {
            return digits.parse().ok();
        }
        rest = after;
    }
    None
}

/// `parseAmaranPorts`: localhost ports of processes whose name starts with `amaran`, with
/// LISTEN sockets moved to the front.
pub fn parse_amaran_ports(lsof_output: &str) -> Vec<Candidate> {
    let mut results: Vec<Candidate> = Vec::new();
    for line in lsof_output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || !trimmed
                .get(..6)
                .is_some_and(|p| p.eq_ignore_ascii_case("amaran"))
        {
            continue;
        }
        let (port, iface) = match port_after(trimmed, "127.0.0.1:") {
            Some(port) => (port, "127.0.0.1"),
            None => match port_after(trimmed, "[::1]:") {
                Some(port) => (port, "::1"),
                None => continue,
            },
        };
        let is_listen = trimmed.contains("(LISTEN)");
        if !results.iter().any(|r| r.port == port && r.iface == iface) {
            results.push(Candidate {
                port,
                process: trimmed
                    .split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .to_string(),
                iface,
            });
        }
        if is_listen
            && let Some(index) = results
                .iter()
                .position(|r| r.port == port && r.iface == iface)
            && index > 0
        {
            let item = results.remove(index);
            results.insert(0, item);
        }
    }
    results
}

/// `probeWebSocket`: whether a WebSocket handshake succeeds within the timeout.
pub async fn probe_websocket(url: &str) -> bool {
    probe_websocket_with_timeout(url, PROBE_TIMEOUT).await
}

async fn probe_websocket_with_timeout(url: &str, timeout: Duration) -> bool {
    match tokio::time::timeout(timeout, super::open_socket(url)).await {
        Ok(Ok(mut socket)) => {
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, socket.send(Message::Close(None))).await;
            true
        }
        _ => false,
    }
}

/// Probes all unique candidate URLs concurrently, returning the first WebSocket that opens and
/// aborting all remaining probe tasks so their sockets are dropped immediately.
pub async fn probe_candidates(candidates: Vec<Candidate>) -> Option<DiscoveryResult> {
    probe_candidates_with_timeout(candidates, PROBE_TIMEOUT).await
}

pub async fn probe_candidates_with_timeout(
    candidates: Vec<Candidate>,
    timeout: Duration,
) -> Option<DiscoveryResult> {
    let mut seen = HashSet::new();
    let mut set = JoinSet::new();
    for candidate in candidates {
        let url = format!("ws://127.0.0.1:{}", candidate.port);
        if !seen.insert(url.clone()) {
            continue;
        }
        set.spawn(async move {
            if probe_websocket_with_timeout(&url, timeout).await {
                Some(DiscoveryResult {
                    url,
                    port: candidate.port,
                    process: candidate.process,
                })
            } else {
                None
            }
        });
    }
    while let Some(joined) = set.join_next().await {
        if let Ok(Some(found)) = joined {
            set.abort_all();
            while set.join_next().await.is_some() {}
            return Some(found);
        }
    }
    None
}

fn candidates_value(candidates: &[Candidate]) -> Value {
    Value::Array(
        candidates
            .iter()
            .map(|c| json!({ "port": c.port, "process": c.process, "iface": c.iface }))
            .collect(),
    )
}

/// Runs filtered `lsof` for Amaran TCP LISTEN sockets, falling back to `lsof -i -P -n` only
/// when the platform's `lsof` rejects the filter flags.
fn run_lsof() -> Result<String, String> {
    let output = std::process::Command::new("lsof")
        .args(FILTERED_LSOF_ARGS)
        .output()
        .map_err(|e| format!("Error: /bin/sh: lsof: {e}"))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !stdout.trim().is_empty() {
        return Ok(stdout.into_owned());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    // `lsof` exits 1 with empty stderr when no sockets match the filter.
    if stderr.trim().is_empty() {
        return Ok(String::new());
    }
    let fallback = std::process::Command::new("lsof")
        .args(FALLBACK_LSOF_ARGS)
        .output()
        .map_err(|e| format!("Error: /bin/sh: lsof: {e}"))?;
    if !fallback.status.success() {
        return Err(format!(
            "Error: Command failed: lsof -i -P -n\n{}",
            String::from_utf8_lossy(&fallback.stderr)
        ));
    }
    Ok(String::from_utf8_lossy(&fallback.stdout).into_owned())
}

/// `discoverLocalWebSocket('127.0.0.1', debug)`.
pub async fn discover_local_websocket(debug: bool) -> Option<DiscoveryResult> {
    match run_lsof() {
        Ok(stdout) => {
            let candidates = parse_amaran_ports(&stdout);
            if debug {
                println!(
                    "[discovery] lsof candidates: {}",
                    js::inspect(&candidates_value(&candidates))
                );
            }
            return probe_candidates(candidates).await;
        }
        Err(error) => {
            if debug {
                println!("[discovery] lsof failed: {error}");
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(port: u16, process: &str, iface: &'static str) -> Candidate {
        Candidate {
            port,
            process: process.into(),
            iface,
        }
    }

    #[test]
    fn parses_localhost_ports_of_amaran_processes_listen_first() {
        let output = "COMMAND PID USER FD TYPE DEVICE SIZE/OFF NODE NAME\n\
            amaran   1234 mac  12u  IPv4 0x1 0t0 TCP 127.0.0.1:60124->127.0.0.1:65000 (ESTABLISHED)\n\
            Google   99 mac  10u  IPv4 0x2 0t0 TCP 127.0.0.1:9222 (LISTEN)\n\
            amaran\\x20 1234 mac  11u  IPv6 0x3 0t0 TCP [::1]:60125 (LISTEN)\n\
            amaran   1234 mac  10u  IPv4 0x4 0t0 TCP 127.0.0.1:60126 (LISTEN)\n\
            amaran   1234 mac  13u  IPv4 0x5 0t0 TCP 127.0.0.1:60124 (LISTEN)\n\
            AMARAN   1 mac  1u  IPv4 0x6 0t0 TCP 192.168.1.2:5000 (LISTEN)\n";
        assert_eq!(
            parse_amaran_ports(output),
            vec![
                candidate(60124, "amaran", "127.0.0.1"),
                candidate(60126, "amaran", "127.0.0.1"),
                candidate(60125, "amaran\\x20", "::1"),
            ]
        );
    }

    #[test]
    fn ignores_empty_and_unrelated_output() {
        assert!(parse_amaran_ports("").is_empty());
        assert!(parse_amaran_ports("\n  \nnode 1 mac 1u IPv4 TCP 127.0.0.1:1 (LISTEN)").is_empty());
    }

    #[tokio::test]
    async fn probes_stalling_ports_in_parallel_and_closes_losing_sockets() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tokio::io::AsyncReadExt;
        use tokio::net::TcpListener;

        let open_stallers = Arc::new(AtomicUsize::new(0));
        let mut staller_ports = Vec::new();
        for _ in 0..3 {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            staller_ports.push(listener.local_addr().unwrap().port());
            let open = open_stallers.clone();
            tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let open = open.clone();
                    open.fetch_add(1, Ordering::SeqCst);
                    tokio::spawn(async move {
                        let mut buf = [0u8; 64];
                        loop {
                            match stream.read(&mut buf).await {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {}
                            }
                        }
                        open.fetch_sub(1, Ordering::SeqCst);
                    });
                }
            });
        }

        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_port = ws_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((stream, _)) = ws_listener.accept().await {
                let _ = tokio_tungstenite::accept_async(stream).await;
            }
        });

        let mut candidates: Vec<Candidate> = staller_ports
            .iter()
            .map(|&port| candidate(port, "amaran", "127.0.0.1"))
            .collect();
        candidates.push(candidate(ws_port, "amaran", "127.0.0.1"));

        let start = tokio::time::Instant::now();
        let found = probe_candidates(candidates).await;
        let elapsed = start.elapsed();

        assert_eq!(
            found,
            Some(DiscoveryResult {
                url: format!("ws://127.0.0.1:{ws_port}"),
                port: ws_port,
                process: "amaran".into(),
            })
        );
        assert!(elapsed < Duration::from_millis(800), "elapsed={elapsed:?}");

        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        while open_stallers.load(Ordering::SeqCst) > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(open_stallers.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn times_out_all_stalling_ports_in_parallel() {
        use tokio::net::TcpListener;

        let mut candidates = Vec::new();
        for _ in 0..3 {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                let _accepted = listener.accept().await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            });
            candidates.push(candidate(port, "amaran", "127.0.0.1"));
        }

        let start = tokio::time::Instant::now();
        let found = probe_candidates_with_timeout(candidates, Duration::from_millis(250)).await;
        let elapsed = start.elapsed();

        assert!(found.is_none());
        assert!(elapsed < Duration::from_millis(600), "elapsed={elapsed:?}");
    }
}

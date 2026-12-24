//! Minimal HTTP abstraction so network access can be replaced in tests.

use crate::error::DaylightError;
use serde_json::Value;
use std::future::Future;
use std::time::Duration;

/// A fully read HTTP response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub status_text: String,
    pub body: String,
}

impl HttpResponse {
    /// `response.ok`.
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// A GET-only HTTP client. Callers enforce their own timeout around the returned future, so an implementation that
/// never answers cannot hang them.
pub trait HttpClient: Send + Sync {
    fn get(
        &self,
        url: &str,
        headers: &[(&str, &str)],
    ) -> impl Future<Output = Result<HttpResponse, DaylightError>> + Send;
}

/// [`HttpClient`] backed by `reqwest` with rustls (`ring` crypto provider).
#[derive(Debug, Clone)]
pub struct ReqwestClient {
    client: reqwest::Client,
}

impl Default for ReqwestClient {
    fn default() -> Self {
        Self::new()
    }
}

impl ReqwestClient {
    pub fn new() -> Self {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        Self {
            client: reqwest::Client::new(),
        }
    }

    pub fn from_client(client: reqwest::Client) -> Self {
        Self { client }
    }
}

impl HttpClient for ReqwestClient {
    async fn get(
        &self,
        url: &str,
        headers: &[(&str, &str)],
    ) -> Result<HttpResponse, DaylightError> {
        let mut request = self.client.get(url);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = request
            .send()
            .await
            .map_err(|e| DaylightError::Http(e.to_string()))?;
        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|e| DaylightError::Http(e.to_string()))?;
        Ok(HttpResponse {
            status: status.as_u16(),
            status_text: status.canonical_reason().unwrap_or("").to_string(),
            body,
        })
    }
}

/// GET with a hard timeout around the whole request, including reading the body (`AbortSignal.timeout`).
pub async fn get_with_timeout<H: HttpClient>(
    http: &H,
    url: &str,
    headers: &[(&str, &str)],
    timeout: Duration,
) -> Result<HttpResponse, DaylightError> {
    match tokio::time::timeout(timeout, http.get(url, headers)).await {
        Ok(result) => result,
        Err(_) => Err(DaylightError::Http(format!(
            "Request to {url} timed out after {}ms",
            timeout.as_millis()
        ))),
    }
}

/// `fetchJson` from `currentCct.ts`: GET, require a 2xx status and a non-empty JSON body.
pub async fn fetch_json<H: HttpClient>(
    http: &H,
    url: &str,
    timeout: Duration,
) -> Result<Value, DaylightError> {
    let response = get_with_timeout(http, url, &[], timeout).await?;
    if !response.ok() {
        return Err(DaylightError::Http(format!(
            "HTTP {} {} while fetching {url}",
            response.status, response.status_text
        )));
    }
    if response.body.is_empty() {
        return Err(DaylightError::Http(format!(
            "Empty JSON response while fetching {url}"
        )));
    }
    serde_json::from_str(&response.body).map_err(|e| {
        DaylightError::Http(format!("Invalid JSON response while fetching {url}: {e}"))
    })
}

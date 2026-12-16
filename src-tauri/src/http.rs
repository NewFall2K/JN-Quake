//! A tiny allow-listed HTTP bridge for the UI.
//!
//! The Electron build turned off web security so `fetch()` could call servers that send no CORS headers. A Tauri webview
//! keeps CORS on, so those requests go through here instead: the UI's `fetch()` is wrapped in `ui/src/platform.js`.
//! Only the hosts the app actually uses are reachable, so a bug (or injected markup) in the page cannot turn this into a
//! general-purpose proxy into the user's network.

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::time::Duration;

pub const ALLOWED_HOSTS: &[&str] =
    &["api.p2pquake.net", "api.wolfx.jp", "www.jma.go.jp", "kwatch-24h.net", "raw.githubusercontent.com"];
const MAX_BODY: usize = 32 * 1024 * 1024;

pub fn is_allowed(url: &reqwest::Url) -> bool {
    matches!(url.scheme(), "http" | "https") && url.host_str().is_some_and(|h| ALLOWED_HOSTS.contains(&h.to_ascii_lowercase().as_str()))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FetchRequest {
    pub url: String,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct FetchResponse {
    pub status: u16,
    pub status_text: String,
    pub headers: Vec<(String, String)>,
    /// base64
    pub body: String,
    pub url: String,
}

pub fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent("JN-Quake")
        .redirect(reqwest::redirect::Policy::custom(|a| {
            if a.previous().len() >= 5 {
                a.error("too many redirects")
            } else if is_allowed(a.url()) {
                a.follow()
            } else {
                a.stop()
            }
        }))
        .build()
        .expect("HTTP client")
}

pub async fn fetch(client: &reqwest::Client, req: FetchRequest) -> Result<FetchResponse, String> {
    let url = reqwest::Url::parse(&req.url).map_err(|e| format!("bad URL: {e}"))?;
    if !is_allowed(&url) {
        return Err(format!("host not allowed: {}", url.host_str().unwrap_or("?")));
    }
    let method = match req.method.as_deref().unwrap_or("GET").to_ascii_uppercase().as_str() {
        "GET" => reqwest::Method::GET,
        "POST" => reqwest::Method::POST,
        "HEAD" => reqwest::Method::HEAD,
        m => return Err(format!("method not allowed: {m}")),
    };
    let mut rb = client.request(method, url).timeout(Duration::from_millis(req.timeout_ms.unwrap_or(15_000).clamp(1_000, 60_000)));
    for (k, v) in &req.headers {
        // the webview knows nothing about the target's cookies/credentials, and these are set by the HTTP stack itself
        if matches!(k.to_ascii_lowercase().as_str(), "host" | "cookie" | "origin" | "referer" | "content-length" | "connection") {
            continue;
        }
        rb = rb.header(k, v);
    }
    if let Some(b) = req.body {
        rb = rb.body(b);
    }
    let resp = rb.send().await.map_err(|e| e.to_string())?;
    let status = resp.status();
    let final_url = resp.url().to_string();
    let headers = resp.headers().iter().filter_map(|(k, v)| v.to_str().ok().map(|v| (k.to_string(), v.to_string()))).collect();
    if resp.content_length().is_some_and(|n| n as usize > MAX_BODY) {
        return Err("response too large".into());
    }
    let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
    if bytes.len() > MAX_BODY {
        return Err("response too large".into());
    }
    Ok(FetchResponse {
        status: status.as_u16(),
        status_text: status.canonical_reason().unwrap_or("").to_string(),
        headers,
        body: base64::engine::general_purpose::STANDARD.encode(&bytes),
        url: final_url,
    })
}

/// Only web links may be opened in the user's browser.
pub fn is_openable_url(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> reqwest::Url {
        reqwest::Url::parse(s).unwrap()
    }

    #[test]
    fn only_the_apps_own_hosts_are_reachable() {
        assert!(is_allowed(&u("https://api.p2pquake.net/v2/history?codes=551&limit=100")));
        assert!(is_allowed(&u("https://api.wolfx.jp/jma_eew.json?_=1")));
        assert!(is_allowed(&u("https://www.jma.go.jp/bosai/quake/data/list.json")));
        assert!(is_allowed(&u("https://API.WOLFX.JP/x")));
        for bad in [
            "https://evil.example/", "http://127.0.0.1:8080/", "http://localhost/", "http://192.168.0.1/", "http://169.254.169.254/latest/meta-data",
            "file:///C:/Windows/win.ini", "ftp://api.wolfx.jp/", "https://api.wolfx.jp.evil.example/", "https://evil.example/@api.wolfx.jp",
            "https://wolfx.jp/", "http://[::1]/",
        ] {
            assert!(!is_allowed(&u(bad)), "{bad} must be blocked");
        }
    }

    #[test]
    fn open_url_accepts_only_web_links() {
        assert!(is_openable_url("https://leafletjs.com"));
        assert!(is_openable_url("http://example.com/x?y=1"));
        for bad in ["file:///C:/Windows/System32/calc.exe", "javascript:alert(1)", "calc.exe", "ms-msdt:/id", "\\\\server\\share", "", "https://"] {
            assert!(!is_openable_url(bad), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn rejects_before_touching_the_network() {
        let c = client();
        let r = fetch(&c, FetchRequest { url: "http://127.0.0.1:1/".into(), method: None, headers: vec![], body: None, timeout_ms: None }).await;
        assert!(r.unwrap_err().contains("not allowed"));
        let r = fetch(&c, FetchRequest { url: "https://api.wolfx.jp/".into(), method: Some("DELETE".into()), headers: vec![], body: None, timeout_ms: None }).await;
        assert!(r.unwrap_err().contains("method"));
    }
}

//! Which port 9router is actually on.
//!
//! `upstream` in config.json used to be the only answer, `127.0.0.1:20128`, and every
//! request died with "upstream unreachable" the moment 9router came back on another port
//! (a second copy, a reinstall, the default port already taken) until the file was edited
//! by hand. This module probes for it instead: 9router answers `/v1/models` with an OpenAI
//! model list carrying at least one model id, and that is what `looks_like_router` accepts.
//!
//! Order: `HOP_UPSTREAM`, the configured url, then the ports 9router is known to pick. A
//! non-loopback configured url is never second-guessed - someone pointing at a box on the
//! LAN did that on purpose, and a local router is not a replacement for it.

use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

/// 9router's default port, then the ones it lands on when that one is taken.
/// WHY: the generic dev ports (3000, 8080, 11434) are gone. Ollama, a llama.cpp server or
/// Steam's debug port answer /v1/models with the same {"data":[...]} shape, so the probe
/// could adopt a stranger as upstream and hand it the api key.
pub const PORTS: [u16; 3] = [20128, 20127, 20130];

/// /v1/models on a cold 9router took 1.5-4s here; 8s leaves room without hiding a hang.
const PROBE_MS: u64 = 8_000;
/// Cheap liveness gate before the slow HTTP probe.
const CONNECT_MS: u64 = 400;
/// A request that failed may ask for a new port, but a dead router must not cost a full
/// sweep per request: one scan every few seconds is enough to notice it came back.
const RESCAN_SECS: i64 = 15;

fn unix() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// "http://host:port/v1" -> ("host", port). None when the string carries no port.
pub fn host_port(base: &str) -> Option<(String, u16)> {
    let rest = base.trim();
    let rest = rest.strip_prefix("http://").or_else(|| rest.strip_prefix("https://")).unwrap_or(rest);
    let authority = rest.split('/').next().unwrap_or("");
    let (host, port) = authority.rsplit_once(':')?;
    Some((host.to_string(), port.parse().ok()?))
}

pub fn is_loopback(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "0.0.0.0" | "::1" | "[::1]")
}

fn add(out: &mut Vec<String>, url: &str) {
    let url = url.trim().trim_end_matches('/');
    if url.is_empty() || url == "auto" || out.iter().any(|u| u == url) {
        return;
    }
    out.push(url.to_string());
}

/// Everything worth probing, configured address first.
pub fn candidates(configured: &str, own_port: u16) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Ok(env) = std::env::var("HOP_UPSTREAM") {
        add(&mut out, &env);
    }
    add(&mut out, configured);
    let local = host_port(configured).map(|(h, _)| is_loopback(&h)).unwrap_or(true);
    if local {
        for port in PORTS {
            if port == own_port {
                continue;
            }
            add(&mut out, &format!("http://127.0.0.1:{port}/v1"));
        }
    }
    out
}

/// The OpenAI model list 9router serves. A 401 means "something is there but the key is
/// wrong", which is not a router we can route through, so it does not count.
pub fn looks_like_router(status: u16, body: &str) -> bool {
    if status != 200 {
        return false;
    }
    let Ok(v) = serde_json::from_str::<Value>(body) else { return false };
    if v.get("object").and_then(Value::as_str) != Some("list") {
        return false;
    }
    // WHY: `{"data":[...]}` alone is not a router. Ollama answers the same shape, and a bare
    // array of models without `object:"list"` is any local runner; 9router always names a model.
    v.get("data")
        .and_then(Value::as_array)
        .and_then(|models| models.first())
        .and_then(|m| m.get("id"))
        .and_then(Value::as_str)
        .is_some_and(|id| !id.is_empty())
}

pub async fn probe(http: &reqwest::Client, base: &str, key: &str) -> bool {
    if let Some((host, port)) = host_port(base) {
        let addr = format!("{host}:{port}");
        let live = tokio::time::timeout(Duration::from_millis(CONNECT_MS), tokio::net::TcpStream::connect(&addr)).await;
        if !matches!(live, Ok(Ok(_))) {
            return false;
        }
    }
    let mut req = http.get(format!("{}/models", base.trim_end_matches('/'))).timeout(Duration::from_millis(PROBE_MS));
    if !key.is_empty() {
        req = req.bearer_auth(key);
    }
    match req.send().await {
        Ok(r) => {
            let status = r.status().as_u16();
            let body = r.text().await.unwrap_or_default();
            looks_like_router(status, &body)
        }
        Err(_) => false,
    }
}

/// The upstream in use, and when it was last looked for.
pub struct Router {
    upstream: Mutex<String>,
    scanned: Mutex<i64>,
}

impl Router {
    pub fn new(configured: &str) -> Self {
        let url = std::env::var("HOP_UPSTREAM")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| configured.to_string());
        Self { upstream: Mutex::new(url.trim().trim_end_matches('/').to_string()), scanned: Mutex::new(0) }
    }

    pub fn url(&self) -> String {
        self.upstream.lock().unwrap().clone()
    }

    fn set(&self, base: &str) {
        *self.upstream.lock().unwrap() = base.trim_end_matches('/').to_string();
    }

    /// Probe every candidate once and keep the first that answers.
    pub async fn discover(&self, http: &reqwest::Client, configured: &str, own_port: u16, key: &str) -> Option<String> {
        for base in candidates(configured, own_port) {
            if probe(http, &base, key).await {
                self.set(&base);
                return Some(base);
            }
        }
        None
    }

    /// After a connect error: true when a different, live upstream was found.
    pub async fn relocate(&self, http: &reqwest::Client, configured: &str, own_port: u16, key: &str) -> bool {
        {
            let now = unix();
            let mut last = self.scanned.lock().unwrap();
            if now - *last < RESCAN_SECS {
                return false;
            }
            *last = now;
        }
        let before = self.url();
        match self.discover(http, configured, own_port, key).await {
            Some(found) => found != before,
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_host_and_port() {
        assert_eq!(host_port("http://127.0.0.1:20128/v1"), Some(("127.0.0.1".into(), 20128)));
        assert_eq!(host_port("https://box.lan:8443"), Some(("box.lan".into(), 8443)));
        assert_eq!(host_port("http://127.0.0.1/v1"), None);
        assert_eq!(host_port(""), None);
    }

    #[test]
    fn configured_address_comes_first_and_is_not_repeated() {
        let got = candidates("http://127.0.0.1:20128/v1", 20129);
        assert_eq!(got[0], "http://127.0.0.1:20128/v1");
        assert_eq!(got.iter().filter(|u| *u == "http://127.0.0.1:20128/v1").count(), 1);
    }

    #[test]
    fn never_probes_our_own_listener() {
        let got = candidates("", 20128);
        assert!(!got.iter().any(|u| u.ends_with(":20128/v1")), "{got:?}");
        assert!(got.iter().any(|u| u.ends_with(":20127/v1")), "{got:?}");
    }

    #[test]
    fn auto_is_not_an_address() {
        let got = candidates("auto", 20129);
        assert!(!got.iter().any(|u| u == "auto"), "{got:?}");
        assert!(!got.is_empty(), "a fresh config still knows where to look");
    }

    #[test]
    fn a_lan_upstream_is_not_second_guessed() {
        let got = candidates("http://192.168.1.9:20128/v1", 20129);
        assert_eq!(got, vec!["http://192.168.1.9:20128/v1".to_string()]);
    }

    #[test]
    fn stays_inside_9routers_own_ports() {
        let got = candidates("http://127.0.0.1:29999/v1", 20129);
        for generic in [3000, 8080, 11434] {
            assert!(!got.iter().any(|u| u.ends_with(&format!(":{generic}/v1"))), "{got:?}");
        }
        assert!(got.iter().any(|u| u.ends_with(":20128/v1")), "{got:?}");
    }

    #[test]
    fn recognises_a_model_list() {
        assert!(looks_like_router(200, r#"{"object":"list","data":[{"id":"gweh"}]}"#));
        assert!(looks_like_router(200, r#"{"object":"list","data":[{"id":"gweh","owned_by":"combo"}]}"#));
    }

    #[test]
    fn rejects_a_model_list_without_a_name() {
        assert!(!looks_like_router(200, r#"{"data":[{"id":"gweh"}]}"#), "no object field");
        assert!(!looks_like_router(200, r#"{"object":"list","data":[]}"#), "empty pool");
        assert!(!looks_like_router(200, r#"{"object":"list","data":[{"name":"llama3"}]}"#), "ollama has no id");
        assert!(!looks_like_router(200, r#"{"object":"list","data":[{"id":""}]}"#), "blank id");
    }

    #[test]
    fn rejects_what_is_not_a_router() {
        assert!(!looks_like_router(401, r#"{"error":{"message":"no key"}}"#));
        assert!(!looks_like_router(404, r#"<html>not found</html>"#));
        assert!(!looks_like_router(200, r#"{"object":"error","data":[]}"#));
        assert!(!looks_like_router(200, "plain text"));
    }

    #[test]
    fn starts_from_the_configured_url() {
        let r = Router::new("http://127.0.0.1:20128/v1/");
        assert_eq!(r.url(), "http://127.0.0.1:20128/v1");
    }
}

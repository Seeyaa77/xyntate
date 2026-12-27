// No console window in release: the window mode is the UI, headless logs to hop.log.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

// xyntate - one binary, two modes:
//
//   xyntate.exe --headless   proxy on :20129 (autostart, no window)
//   xyntate.exe              native window showing the proxy's live state
//
// opencode -> 127.0.0.1:20129/v1 -> 9router :20128/v1 -> provider
//
// On a limit reply the proxy moves to the next model in the pool and, when the limit is a
// real one rather than a cached replay, rotates the Cloudflare WARP egress before retrying.
// The client only ever sees a normal answer.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;

// Tool locations are found at boot instead of being one machine's literal paths.
mod paths;
// The 9router port is found the same way: probed, not assumed.
mod router;

const INSTANT_MS: u128 = 400;
const EVENT_KEEP: usize = 200;

// ---------------------------------------------------------------- config

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Config {
    #[serde(default = "d_port")]
    port: u16,
    #[serde(default = "d_host")]
    host: String,
    upstream: String,
    #[serde(default)]
    api_key: String,
    #[serde(default)]
    models: Vec<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default = "d_true")]
    force_model: bool,
    #[serde(default = "d_max_hops")]
    max_hops: u32,
    /// Pauses per hop that should rotate at most 6 times: Cloudflare hands back blocks that are
    /// already spent for today, and stopping on the first new /64 was the whole bug.
    #[serde(default = "d_tries")]
    hop_tries: u32,
    /// openhop's Turbo list: salted hashes of the exits already spent today, shared by its users.
    #[serde(default = "d_turbo")]
    turbo_file: String,
    /// The service that list comes from: asked directly when the file above is missing, so
    /// the skip list works on a machine that never installed openhop. Empty = local file only.
    #[serde(default = "d_turbo_url")]
    turbo_url: String,
    #[serde(default = "d_gap")]
    hop_gap_ms: u64,
    #[serde(default = "d_warp")]
    warp_cli: String,
    #[serde(default = "d_egress")]
    egress_url: String,
    #[serde(default = "d_sqlite")]
    router_db: String,
    /// Where releases come from: `owner/repo` on GitHub. Empty = no update check at all.
    #[serde(default = "d_repo")]
    repo: String,
    /// Check on boot and every 6 hours, and install a newer release when the proxy is idle.
    /// false = still check and show it, but only install when asked.
    #[serde(default = "d_true")]
    auto_update: bool,
}

fn d_port() -> u16 { 20129 }
fn d_host() -> String { "127.0.0.1".into() }
fn d_true() -> bool { true }
fn d_max_hops() -> u32 { 4 }
fn d_tries() -> u32 { 6 }
fn d_turbo() -> String { "%LOCALAPPDATA%/openhop/guard/turbo.json".into() }
fn d_turbo_url() -> String { "https://openhop.cfd".into() }
fn d_gap() -> u64 { 15000 }
fn d_warp() -> String { String::new() }
fn d_egress() -> String { "http://cloudflare.com/cdn-cgi/trace".into() }
fn d_sqlite() -> String { String::new() }
fn d_repo() -> String { "Seeyaa77/xyntate".into() }

impl Config {
    fn pool(&self) -> Vec<String> {
        if !self.models.is_empty() {
            self.models.clone()
        } else {
            self.model.clone().into_iter().collect()
        }
    }
}

/// Where the log, usage.json, burned.json and config.json live. Normally next to the exe, but a
/// copy installed under Program Files cannot be written by a normal user, and the log, the stats
/// and the updater all silently died there. Fall back to %LOCALAPPDATA%\xyntate in that case.
fn base_dir() -> std::path::PathBuf {
    static DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|x| x.to_path_buf()))
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        let probe = exe_dir.join(".xyntate-write-test");
        if std::fs::write(&probe, b"x").is_ok() {
            let _ = std::fs::remove_file(&probe);
            return exe_dir;
        }
        let local = std::env::var("LOCALAPPDATA")
            .map(|d| std::path::PathBuf::from(d).join("xyntate"))
            .unwrap_or_else(|_| exe_dir.clone());
        let _ = std::fs::create_dir_all(&local);
        local
    })
    .clone()
}

impl Default for Config {
    fn default() -> Self {
        Self {
            port: d_port(),
            host: d_host(),
            upstream: "http://127.0.0.1:20128/v1".into(),
            api_key: String::new(),
            // A fresh download has to be able to route before anyone edits a file.
            models: vec!["oc/deepseek-v4.1-flash-free".into(), "a1/deepseek-v4.1-flash".into(), "oc/big-pickle".into()],
            model: None,
            force_model: true,
            max_hops: d_max_hops(),
            hop_tries: d_tries(),
            turbo_file: d_turbo(),
            turbo_url: d_turbo_url(),
            hop_gap_ms: d_gap(),
            warp_cli: d_warp(),
            egress_url: d_egress(),
            router_db: d_sqlite(),
            repo: d_repo(),
            auto_update: true,
        }
    }
}

fn save_config(cfg: &Config, path: &str) {
    if let Ok(text) = serde_json::to_string_pretty(cfg) {
        let _ = std::fs::write(path, text + "\n");
    }
}

/// The file `load_config` reads and every later rewrite goes back to.
fn config_path() -> String {
    std::env::var("HOP_CONFIG").unwrap_or_else(|_| base_dir().join("config.json").to_string_lossy().to_string())
}

/// A missing or broken config used to panic here, which on a window app means: no window,
/// no console, no message. Start on defaults, write the file so it can be edited, and say so.
fn load_config() -> Config {
    let path = config_path();
    // The installer ships a config.json next to the exe; when runtime files live elsewhere, take
    // that file once so an installed build keeps the pool and port it was packaged with.
    if !std::path::Path::new(&path).exists() {
        if let Some(shipped) = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join("config.json"))) {
            if shipped.exists() {
                let _ = std::fs::copy(&shipped, &path);
            }
        }
    }
    let log = base_dir().join("xyntate.log").to_string_lossy().to_string();
    let mut cfg = match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str::<Config>(&text) {
            Ok(cfg) => cfg,
            Err(e) => {
                let _ = std::fs::copy(&path, format!("{path}.broken"));
                log_line(&log, &format!("config {path} does not parse ({e}); running on defaults, old file kept as .broken"));
                let cfg = Config::default();
                save_config(&cfg, &path);
                cfg
            }
        },
        Err(_) => {
            let cfg = Config::default();
            save_config(&cfg, &path);
            log_line(&log, &format!("no config at {path}; wrote a default one"));
            cfg
        }
    };

    // Paths in the file were written for one machine. Keep a value that still resolves,
    // find the rest, and remember what was found so the file shows it next boot.
    let (db_before, warp_before, turbo_before) = (cfg.router_db.clone(), cfg.warp_cli.clone(), cfg.turbo_file.clone());
    cfg.router_db = paths::router_db(&cfg.router_db);
    cfg.warp_cli = paths::warp_cli(&cfg.warp_cli);
    cfg.turbo_file = paths::turbo_file(&cfg.turbo_file);
    if cfg.router_db.is_empty() {
        log_line(&log, "9router database not found (looked in %APPDATA%, %LOCALAPPDATA%, %USERPROFILE%); usage stays empty, set routerDb in config.json to point at it");
    } else if cfg.router_db != db_before {
        log_line(&log, &format!("9router database found at {}", cfg.router_db));
    }
    if cfg.warp_cli != warp_before && !cfg.warp_cli.is_empty() {
        log_line(&log, &format!("warp-cli found at {}", cfg.warp_cli));
    }
    if cfg.turbo_file != turbo_before {
        log_line(&log, &format!("turbo list path is {}", cfg.turbo_file));
    }
    if cfg.router_db != db_before || cfg.warp_cli != warp_before || cfg.turbo_file != turbo_before {
        save_config(&cfg, &path);
    }
    cfg
}

/// Nothing else can report a crash: the release has no console.
fn message_box(title: &str, text: &str) {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        unsafe extern "system" {
            fn MessageBoxW(hwnd: isize, text: *const u16, caption: *const u16, utype: u32) -> i32;
        }
        let wide = |s: &str| std::ffi::OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect::<Vec<u16>>();
        let (t, c) = (wide(text), wide(title));
        unsafe { MessageBoxW(0, t.as_ptr(), c.as_ptr(), 0x10) };
    }
}

// ---------------------------------------------------------------- stats

#[derive(Default, Serialize, Deserialize, Clone)]
#[serde(default)]
struct IpUsage {
    requests: u64,
    ok: u64,
    limits: u64,
    hops: u64,
    prompt: u64,
    completion: u64,
    first: i64,
    last: i64,
    /// Answers served since this ip last hit a limit: how much of its quota is spent.
    since_limit: u64,
    /// Longest run of answers this ip ever got before a limit — the floor of its real cap.
    best_burn: u64,
    limit_at: i64,
    limit_model: String,
}

#[derive(Default, Serialize, Deserialize, Clone)]
struct ModelUsage {
    requests: u64,
    limits: u64,
    prompt: u64,
    completion: u64,
}

#[derive(Default, Serialize, Deserialize, Clone)]
struct Stats {
    started: i64,
    requests: u64,
    ok: u64,
    failed: u64,
    limits: u64,
    hops: u64,
    prompt: u64,
    completion: u64,
    by_ip: BTreeMap<String, IpUsage>,
    by_model: BTreeMap<String, ModelUsage>,
    last_hop: Option<HopInfo>,
    last_error: Option<String>,
}

#[derive(Serialize, Deserialize, Clone)]
struct HopInfo {
    at: i64,
    ok: bool,
    before: String,
    after: String,
    reason: String,
}

/// Live rotation progress, so the window shows what is happening instead of a
/// button frozen on "rotating".
#[derive(Default, Clone, Serialize)]
struct HopState {
    running: bool,
    step: String,
    started: i64,
}

/// What one finished attempt did. Drives the colour of a live-feed row.
#[derive(Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Ev {
    Ok,
    Limit,
    Fail,
}

#[derive(Clone, Serialize, Deserialize)]
struct Event {
    t: i64,
    model: String,
    prompt: u64,
    completion: u64,
    ms: u64,
    kind: Ev,
    note: String,
}

fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

// ---------------------------------------------------------------- app

/// The newest release seen on GitHub, and what the updater is doing about it.
#[derive(Clone, Default)]
struct Upd {
    latest: String,
    url: String,
    size: u64,
    checked: i64,
    error: String,
    /// "", "downloading", "installing" — empty means nothing in flight.
    state: String,
}

struct App {
    cfg: Config,
    pool: Vec<String>,
    http: reqwest::Client,
    /// The 9router base url in use, found by probing at boot and again if it goes away.
    router: router::Router,
    stats: Mutex<Stats>,
    events: Mutex<VecDeque<Event>>,
    real: Mutex<Value>,
    hop_lock: tokio::sync::Mutex<()>,
    hop: Mutex<HopState>,
    warp_job: Mutex<HopState>,
    egress: Mutex<String>,
    /// Full cdn-cgi/trace reply for the current exit: block, country, colo, warp flag.
    trace: Mutex<Value>,
    warp: Mutex<String>,
    dirty: AtomicBool,
    state_path: String,
    log_path: String,
    /// Block -> unix expiry: exits that already answered a real limit today.
    burned: Mutex<BTreeMap<String, i64>>,
    burned_path: String,
    /// (loaded at, day, hashes) for openhop's Turbo list, refreshed once a minute.
    turbo: Mutex<(i64, String, HashSet<String>)>,
    /// The same list pulled straight from the service, refreshed in the background.
    turbo_remote: Mutex<(String, HashSet<String>)>,
    update: Mutex<Upd>,
}

fn log_line(path: &str, msg: &str) {
    use std::io::Write;
    let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let line = format!("[{ts}] {msg}");
    // WHY: the release runs as a window app with no console and may inherit a stdout pipe
    // nobody drains; a blocking println! there froze the whole rotation mid-hop. The file
    // is the only sink now.
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{line}");
    }
}

impl App {
    fn log(&self, msg: &str) {
        log_line(&self.log_path, msg);
    }

    /// Record where a rotation currently is: the window reads it, the log keeps it.
    fn hop_step(&self, step: &str) {
        {
            let mut h = self.hop.lock().unwrap();
            h.step = step.to_string();
        }
        self.log(&format!("HOP {step}"));
    }

    /// warp-cli lives where the installer put it; if the configured path is stale, fall
    /// back to the standard one before deciding WARP is missing.
    fn warp_bin(&self) -> String {
        const ALT: &str = "C:/Program Files/Cloudflare/Cloudflare WARP/warp-cli.exe";
        if std::path::Path::new(&self.cfg.warp_cli).exists() {
            self.cfg.warp_cli.clone()
        } else if std::path::Path::new(ALT).exists() {
            ALT.to_string()
        } else {
            self.cfg.warp_cli.clone()
        }
    }

    fn warp_installed(&self) -> bool {
        std::path::Path::new(&self.warp_bin()).exists()
    }

    fn ip_key(&self) -> String {
        let ip = self.egress.lock().unwrap().clone();
        if ip.is_empty() { "unknown".into() } else { ip }
    }

    fn load_burned(path: &str) -> BTreeMap<String, i64> {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str::<BTreeMap<String, i64>>(&t).ok())
            .unwrap_or_default()
    }

    fn save_burned(&self) {
        let t = now();
        let map = self.burned.lock().unwrap();
        let live: BTreeMap<&String, &i64> = map.iter().filter(|(_, e)| **e > t).collect();
        if let Ok(txt) = serde_json::to_string(&live) {
            let _ = std::fs::write(&self.burned_path, txt);
        }
    }

    /// Burned = this exit already answered a real limit today, here or (via openhop's Turbo)
    /// on another machine. Rotating onto one of those is a rotation that changes nothing.
    fn burned(&self, ip: &str) -> bool {
        let block = block_key(ip);
        if block.is_empty() {
            return false;
        }
        if matches!(self.burned.lock().unwrap().get(&block), Some(e) if *e > now()) {
            return true;
        }
        self.turbo_hashes().contains(&turbo_key(&utc_day(), &block))
    }

    fn mark_burned(&self, ip: &str) {
        let block = block_key(ip);
        if block.is_empty() {
            return;
        }
        self.burned.lock().unwrap().insert(block.clone(), burned_expiry());
        self.save_burned();
        self.log(&format!("BURN {block} said no to a real request today"));
    }

    fn burned_count(&self) -> usize {
        let t = now();
        self.burned.lock().unwrap().values().filter(|e| **e > t).count()
    }

    fn turbo_hashes(&self) -> HashSet<String> {
        let day = utc_day();
        {
            let c = self.turbo.lock().unwrap();
            if c.1 == day && now() - c.0 < 60 {
                return c.2.clone();
            }
        }
        let mut set = load_turbo(&self.cfg.turbo_file, &day);
        {
            let r = self.turbo_remote.lock().unwrap();
            if r.0 == day {
                set.extend(r.1.iter().cloned());
            }
        }
        let mut c = self.turbo.lock().unwrap();
        c.0 = now();
        c.1 = day;
        c.2 = set.clone();
        set
    }

    /// Record one finished attempt: counters, the per-IP and per-model split, and one
    /// row in the live feed.
    fn record(&self, model: &str, ip: &str, prompt: u64, completion: u64, kind: Ev, note: &str, ms: u64) {
        let t = now();
        let limit = kind == Ev::Limit;
        let ok = kind == Ev::Ok;
        {
            let mut st = self.stats.lock().unwrap();
            st.requests += 1;
            if ok { st.ok += 1 } else { st.failed += 1 }
            if limit { st.limits += 1 }
            st.prompt += prompt;
            st.completion += completion;

            let ipu = st.by_ip.entry(ip.to_string()).or_insert_with(|| IpUsage { first: t, ..Default::default() });
            ipu.requests += 1;
            if ok {
                ipu.ok += 1;
                ipu.since_limit += 1;
            }
            if limit {
                ipu.limits += 1;
                ipu.best_burn = ipu.best_burn.max(ipu.since_limit);
                ipu.since_limit = 0;
                ipu.limit_at = t;
                ipu.limit_model = model.to_string();
            }
            ipu.prompt += prompt;
            ipu.completion += completion;
            ipu.last = t;

            let mu = st.by_model.entry(model.to_string()).or_default();
            mu.requests += 1;
            if limit { mu.limits += 1 }
            mu.prompt += prompt;
            mu.completion += completion;
        }
        {
            let mut ev = self.events.lock().unwrap();
            ev.push_back(Event { t, model: model.to_string(), prompt, completion, ms, kind, note: note.to_string() });
            while ev.len() > EVENT_KEEP {
                ev.pop_front();
            }
        }
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// Milliseconds still owed to the hop gap; 0 when a hop may start now.
    fn gap_wait_ms(&self) -> u64 {
        let st = self.stats.lock().unwrap();
        let Some(h) = &st.last_hop else { return 0 };
        let gap = self.cfg.hop_gap_ms as i64; // already milliseconds: the old *1000 asked for 15000s
        let since = (now() - h.at) * 1000;
        if since < gap { (gap - since) as u64 } else { 0 }
    }

    fn note_hop(&self, ok: bool, before: &str, after: &str, reason: &str) {
        let mut st = self.stats.lock().unwrap();
        if ok {
            st.hops += 1;
        }
        st.last_hop = Some(HopInfo { at: now(), ok, before: before.into(), after: after.into(), reason: reason.into() });
        if ok {
            st.by_ip.entry(after.to_string()).or_insert_with(|| IpUsage { first: now(), ..Default::default() }).hops += 1;
        }
        drop(st);
        self.dirty.store(true, Ordering::Relaxed);
    }

    fn set_error(&self, msg: &str) {
        self.stats.lock().unwrap().last_error = Some(msg.chars().take(300).collect());
        self.dirty.store(true, Ordering::Relaxed);
    }

    fn summary(&self) -> (Option<HopInfo>, String) {
        let st = self.stats.lock().unwrap();
        (st.last_hop.clone(), self.egress.lock().unwrap().clone())
    }

    fn persist(&self) {
        if !self.dirty.swap(false, Ordering::Relaxed) {
            return;
        }
        let st = self.stats.lock().unwrap().clone();
        if let Ok(txt) = serde_json::to_string(&st) {
            let _ = std::fs::write(&self.state_path, txt);
        }
    }
}

// ---------------------------------------------------------------- helpers

// A model id the upstream has never heard of. OpenBot and opencode hand the provider-stripped
// id to the proxy ("deepseek-v4.1-flash-free"), while 9router only knows the prefixed form.
fn unknown_model(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    ["not a valid model id", "model_not_found", "does not exist", "model is unavailable", "no such model"]
        .iter()
        .any(|h| t.contains(h))
}

fn is_limit(text: &str, status: u16) -> bool {
    let t = text.to_ascii_lowercase();
    const HARD: [&str; 8] = ["paid model", "buy a plan", "not licensed", "invalid api key", "model is unavailable", "deprecated", "model_not_found", "does not exist"];
    if HARD.iter().any(|h| t.contains(h)) {
        return false;
    }
    if status == 429 || status == 402 {
        return true;
    }
    const SOFT: [&str; 10] = ["rate limit", "rate_limit", "too many requests", "quota", "usage limit", "limit reached", "limit exceeded", "free limit", "capacity", "overloaded"];
    SOFT.iter().any(|s| t.contains(s))
}

fn same_block(a: &str, b: &str) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if !a.contains(':') || !b.contains(':') {
        return a == b;
    }
    let head = |ip: &str| ip.split(':').take(4).collect::<Vec<_>>().join(":");
    head(a) == head(b)
}

/// opencode resets its free budget at 01:05 UTC, so nothing learned before that still counts.
const RESET_AFTER_MIDNIGHT: i64 = 3900;

/// The block the free limit counts by, spelled exactly like openhop does it: an IPv4 address
/// as itself, an IPv6 address as its /64. The low 64 bits vary between connections; only this
/// prefix is the bucket the wall sits in.
fn block_key(ip: &str) -> String {
    let clean = ip.trim().trim_start_matches('[').trim_end_matches(']').split('%').next().unwrap_or("");
    if clean.is_empty() {
        return String::new();
    }
    if !clean.contains(':') {
        return clean.to_string();
    }
    let (left, right) = match clean.split_once("::") {
        Some((l, r)) => (l, Some(r)),
        None => (clean, None),
    };
    let norm = |g: &str| {
        let t = g.trim_start_matches('0');
        if t.is_empty() { "0".to_string() } else { t.to_string() }
    };
    let mut groups: Vec<String> = left.split(':').filter(|g| !g.is_empty()).map(norm).collect();
    if let Some(r) = right {
        let tail: Vec<String> = r.split(':').filter(|g| !g.is_empty()).map(norm).collect();
        while groups.len() + tail.len() < 8 {
            groups.push("0".into());
        }
        groups.extend(tail);
    }
    groups.truncate(4);
    while groups.len() < 4 {
        groups.push("0".into());
    }
    format!("{}::/64", groups.join(":"))
}

fn utc_day() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

fn burned_expiry() -> i64 {
    let midnight = chrono::Utc::now().date_naive().and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp();
    midnight + 86_400 + RESET_AFTER_MIDNIGHT
}

/// Turbo's key: a day-salted hash, so the shared list never holds an address.
fn turbo_key(day: &str, block: &str) -> String {
    let mut h = Sha256::new();
    h.update(format!("openhop-turbo:{day}:{block}").as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>()[..16].to_string()
}

/// Turbo ships the whole day's spent exits as hashes keyed by block; only today's rows count.
fn load_turbo(path: &str, day: &str) -> HashSet<String> {
    let mut set = HashSet::new();
    let Ok(text) = std::fs::read_to_string(path) else { return set };
    let Ok(v) = serde_json::from_str::<Value>(&text) else { return set };
    let Some(entries) = v.get("entries").and_then(Value::as_object) else { return set };
    for (hash, row) in entries {
        if row.get(0).and_then(Value::as_str) == Some(day) && hash.len() == 16 {
            set.insert(hash.clone());
        }
    }
    set
}

/// Ask openhop.cfd for the shared list itself. Turbo's own client keeps it in the file above;
/// a machine without openhop asks the service and gets the same hashed /64s.
fn fetch_turbo(url: &str, day: &str) -> HashSet<String> {
    #[cfg(windows)]
    use std::os::windows::process::CommandExt;
    let mut set = HashSet::new();
    let full = format!("{}/api/turbo/list?since=0", url.trim_end_matches('/'));
    let out = std::process::Command::new("curl.exe")
        .args(["-s", "-m", "20", "-A", "openhop/4.0", "-H", "Accept: application/json", &full])
        .creation_flags(0x0800_0000)
        .output();
    let Ok(out) = out else { return set };
    let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) else { return set };
    let Some(rows) = v.get("entries").and_then(Value::as_array) else { return set };
    for row in rows {
        let Some(k) = row.get(0).and_then(Value::as_str) else { continue };
        if k.len() == 16 && row.get(1).and_then(Value::as_str) == Some(day) {
            set.insert(k.to_string());
        }
    }
    set
}

/// Pull token counts out of a JSON body or an SSE tail.
fn usage_of(text: &str) -> (u64, u64) {
    let mut prompt = 0u64;
    let mut completion = 0u64;
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        if let Some(u) = v.get("usage") {
            prompt = u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
            completion = u.get("completion_tokens").and_then(Value::as_u64).unwrap_or(0);
            return (prompt, completion);
        }
    }
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("data:") else { continue };
        let Ok(v) = serde_json::from_str::<Value>(rest.trim()) else { continue };
        if let Some(u) = v.get("usage") {
            prompt = u.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(prompt);
            completion = u.get("completion_tokens").and_then(Value::as_u64).unwrap_or(completion);
        }
    }
    (prompt, completion)
}

fn err_json(status: u16, msg: &str, extra: Value) -> Response {
    let mut e = json!({ "error": { "message": msg.chars().take(1000).collect::<String>(), "type": "upstream_error" } });
    if let (Some(o), Some(x)) = (e.as_object_mut(), extra.as_object()) {
        for (k, v) in x {
            o.insert(k.clone(), v.clone());
        }
    }
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    (code, Json(e)).into_response()
}

// ---------------------------------------------------------------- warp

const WARP_TIMEOUT: Duration = Duration::from_secs(20);
// One rotation is ~11s; six tries of a spent block pool must still fit.
const HOP_DEADLINE: Duration = Duration::from_secs(200);

/// warp-cli can sit on a prompt or a daemon that never answers, so every call is capped
/// and gets a null stdin: no inherited console, no waiting for input, no zombie child.
async fn warp_cli(app: &App, args: &[&str]) -> String {
    let run = tokio::process::Command::new(app.warp_bin())
        .args(args)
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .output();
    let out = match tokio::time::timeout(WARP_TIMEOUT, run).await {
        Ok(v) => v,
        Err(_) => return format!("warp-cli {} timed out", args.join(" ")),
    };
    match out {
        Ok(o) => {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            let e = String::from_utf8_lossy(&o.stderr).trim().to_string();
            if s.is_empty() { e } else { s }
        }
        Err(e) => format!("warp-cli error: {e}"),
    }
}

/// The free limit is counted per /64, so the exit is more than its address: keep the whole
/// trace reply (block, country, colo, warp flag) for the window.
/// Reads the exit without committing it, so a rotation can inspect an exit before it
/// replaces the one in use. Returns (ip, warp_on).
async fn probe_egress(app: &App) -> (String, bool) {
    let Ok(r) = app.http.get(&app.cfg.egress_url).timeout(Duration::from_secs(8)).send().await else {
        return (String::new(), false);
    };
    let body = r.text().await.unwrap_or_default();
    let mut ip = String::new();
    let mut loc = String::new();
    let mut colo = String::new();
    let mut warp_flag = String::new();
    for line in body.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        match k.trim() {
            "ip" => ip = v.trim().to_string(),
            "loc" => loc = v.trim().to_string(),
            "colo" => colo = v.trim().to_string(),
            "warp" => warp_flag = v.trim().to_string(),
            _ => {}
        }
    }
    *app.trace.lock().unwrap() = json!({
        "ip": ip,
        "block": block_key(&ip),
        "loc": loc,
        "colo": colo,
        "warp": warp_flag,
        "at": now(),
    });
    let on = warp_flag.eq_ignore_ascii_case("on") || warp_flag.eq_ignore_ascii_case("plus");
    (ip, on)
}

async fn egress_ip(app: &App) -> String {
    let (ip, _) = probe_egress(app).await;
    if ip.is_empty() {
        return app.egress.lock().unwrap().clone();
    }
    *app.egress.lock().unwrap() = ip.clone();
    ip
}

/// This machine's lan address. connect() on a udp socket sends no packet; it only asks the
/// routing table which source it would use.
fn local_ip() -> String {
    std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("1.1.1.1:53")?;
            s.local_addr()
        })
        .map(|a| a.ip().to_string())
        .unwrap_or_default()
}

async fn refresh_warp(app: &App) {
    let st = warp_cli(app, &["status"]).await;
    *app.warp.lock().unwrap() = st.lines().next().unwrap_or("unknown").to_string();
}

/// True only when warp-cli reports an active connection.
/// `"Status update: Disconnected"` contains the substring `"connected"`, so a naive
/// `.contains("connected")` treats a disconnected client as connected.
fn warp_is_connected(s: &str) -> bool {
    let low = s.to_ascii_lowercase();
    if low.contains("disconnected") || low.contains("connecting") {
        return false;
    }
    low.contains("status update: connected")
        || low.lines().any(|l| {
            let t = l.trim();
            t == "connected" || t.ends_with(": connected")
        })
}

async fn hop(app: &App, reason: &str) -> bool {
    // A rotation that wedged must never wedge the next one: take the lock or give up.
    let guard = match tokio::time::timeout(Duration::from_secs(2), app.hop_lock.lock()).await {
        Ok(g) => g,
        Err(_) => {
            app.set_error("a rotation is already running");
            return false;
        }
    };
    {
        let mut h = app.hop.lock().unwrap();
        h.running = true;
        h.started = now();
        h.step = "starting".into();
    }
    let ok = match tokio::time::timeout(HOP_DEADLINE, hop_run(app, reason)).await {
        Ok(v) => v,
        Err(_) => {
            app.log("HOP timeout - gave up");
            false
        }
    };
    {
        let mut h = app.hop.lock().unwrap();
        h.running = false;
        h.step = if ok { "done".into() } else { "failed".into() };
    }
    drop(guard);
    ok
}

async fn hop_run(app: &App, reason: &str) -> bool {
    let before = {
        let cur = app.egress.lock().unwrap().clone();
        if cur.is_empty() { egress_ip(app).await } else { cur }
    };
    // Only pace automatic hops when the current IP wasn't just burned by a real 429;
    // waiting several seconds while holding a known-dead IP just stalls the user.
    let wait = if reason == "manual" || app.burned(&before) { 0 } else { app.gap_wait_ms() };
    if wait > 0 {
        app.hop_step(&format!("waiting {}s for the hop gap", wait.div_ceil(1000)));
        tokio::time::sleep(Duration::from_millis(wait)).await;
    }
    // Cloudflare hands out a /64 that is often already spent for today, and the free limit is
    // per /64. A rotation onto a spent block looks exactly like a rotation that did nothing, so
    // keep rotating until the block is new *and* unknown to both our own ledger and Turbo.
    let tries = app.cfg.hop_tries.max(1);
    let mut from = before.clone();
    let mut tried: HashSet<String> = HashSet::new();
    tried.insert(block_key(&before));
    for round in 1..=tries {
        let tag = if round > 1 { format!(" ({round}/{tries})") } else { String::new() };
        app.hop_step(&format!("rotating from {from}{tag}"));

        warp_cli(app, &["tunnel", "rotate-keys"]).await;
        warp_cli(app, &["tunnel", "endpoint", "reset"]).await;
        warp_cli(app, &["disconnect"]).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
        warp_cli(app, &["connect"]).await;

        let mut landed = String::new();
        for i in 1..=28 {
            // Step text only: polling at 500ms detects a fresh WARP IP ~3x faster.
            app.hop.lock().unwrap().step = format!("waiting for a new ip ({i}/28)");
            tokio::time::sleep(Duration::from_millis(500)).await;
            let st = warp_cli(app, &["status"]).await;
            if !warp_is_connected(&st) {
                continue;
            }
            // Probe only: the exit is committed once it is accepted below, so a slow
            // Windows route switch can never write the raw ISP address into app.egress.
            let (ip, warp_on) = probe_egress(app).await;
            if ip.is_empty() || !warp_on {
                continue;
            }
            let blk = block_key(&ip);
            if same_block(&ip, &from) || same_block(&ip, &before) || tried.contains(&blk) {
                continue;
            }
            landed = ip;
            break;
        }

        if landed.is_empty() {
            app.log(&format!("HOP failed - cloudflare kept the same block ({round}/{tries})"));
            continue;
        }

        tried.insert(block_key(&landed));
        *app.egress.lock().unwrap() = landed.clone();
        if app.burned(&landed) {
            app.log(&format!("HOP skipping burned {} ({round}/{tries})", block_key(&landed)));
            from = landed;
            continue;
        }

        app.note_hop(true, &before, &landed, reason);
        app.log(&format!("HOP ok egress={landed} ({round}/{tries})"));
        return true;
    }

    // Every candidate was spent or unchanged. Report the address we are actually on, because
    // that is what the caller's next request will leave from.
    let now_ip = app.egress.lock().unwrap().clone();
    app.note_hop(false, &before, &now_ip, reason);
    app.log(&format!("HOP failed - {tries} tries, every block was burned or unchanged"));
    false
}

// ---------------------------------------------------------------- 9router usage

fn router_usage(path: &str) -> Value {
    if path.trim().is_empty() {
        return json!({ "error": "9router database not found (set routerDb in config.json, or install 9router)" });
    }
    // usageHistory timestamps are UTC ISO; a local-midnight filter silently drops the
    // current evening's rows, so the window is a rolling 24h instead.
    let since = (chrono::Utc::now() - chrono::Duration::hours(24)).format("%Y-%m-%dT%H:%M:%S").to_string();
    let conn = match rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) {
        Ok(c) => c,
        Err(e) => return json!({ "error": e.to_string() }),
    };
    let _ = conn.busy_timeout(Duration::from_millis(1500));

    let mut by_model: Vec<Value> = Vec::new();
    let mut totals = json!({ "requests": 0, "prompt": 0, "completion": 0, "cost": 0.0 });
    let sql = "select provider, model, count(*), coalesce(sum(promptTokens),0), coalesce(sum(completionTokens),0), coalesce(sum(cost),0) \
               from usageHistory where timestamp >= ?1 group by provider, model order by 3 desc limit 12";
    if let Ok(mut stmt) = conn.prepare(sql) {
        if let Ok(rows) = stmt.query_map([&since], |r| {
            Ok(json!({
                "provider": r.get::<_, String>(0)?,
                "model": r.get::<_, String>(1)?,
                "requests": r.get::<_, i64>(2)?,
                "prompt": r.get::<_, i64>(3)?,
                "completion": r.get::<_, i64>(4)?,
                "cost": r.get::<_, f64>(5)?,
            }))
        }) {
            for row in rows.flatten() {
                by_model.push(row);
            }
        }
    }
    if let Ok(mut stmt) = conn.prepare(
        "select count(*), coalesce(sum(promptTokens),0), coalesce(sum(completionTokens),0), coalesce(sum(cost),0) \
         from usageHistory where timestamp >= ?1",
    ) {
        if let Ok(row) = stmt.query_row([&since], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, f64>(3)?))
        }) {
            totals = json!({ "requests": row.0, "prompt": row.1, "completion": row.2, "cost": row.3 });
        }
    }

    let mut recent: Vec<Value> = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "select timestamp, provider, model, promptTokens, completionTokens, cost, status \
         from usageHistory order by id desc limit 40",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            let ts: String = r.get(0)?;
            let at = chrono::DateTime::parse_from_rfc3339(&ts)
                .map(|d| d.timestamp())
                .unwrap_or(0);
            Ok(json!({
                "at": at,
                "provider": r.get::<_, Option<String>>(1)?,
                "model": r.get::<_, Option<String>>(2)?,
                "prompt": r.get::<_, i64>(3)?,
                "completion": r.get::<_, i64>(4)?,
                "cost": r.get::<_, f64>(5)?,
                "status": r.get::<_, Option<String>>(6)?,
            }))
        }) {
            for row in rows.flatten() {
                recent.push(row);
            }
        }
    }

    let mut daily: Vec<Value> = Vec::new();
    if let Ok(mut stmt) = conn.prepare("select dateKey, data from usageDaily order by dateKey desc limit 7") {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        }) {
            for (k, d) in rows.flatten() {
                let parsed: Value = serde_json::from_str(&d).unwrap_or(Value::Null);
                daily.push(json!({
                    "date": k,
                    "requests": parsed.get("requests").and_then(Value::as_i64).unwrap_or(0),
                    "cost": parsed.get("cost").and_then(Value::as_f64).unwrap_or(0.0),
                }));
            }
        }
    }

    json!({ "totals": totals, "byModel": by_model, "daily": daily, "recent": recent })
}

// ---------------------------------------------------------------- handlers

/// The window talks to the proxy over reqwest: no Origin, no Sec-Fetch-Site, loopback Host.
/// A web page off the machine sends an Origin (or Sec-Fetch-Site: cross-site) and a foreign
/// Host on rebinding, so it is refused on every control endpoint.
fn local_only(headers: &HeaderMap, cfg_host: &str) -> bool {
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase();
    let is_loop = |h: &str| h == "127.0.0.1" || h.starts_with("127.0.0.1:") || h == "localhost" || h.starts_with("localhost:") || h == "[::1]" || h.starts_with("[::1]:");
    let host_ok = is_loop(&host) || (!cfg_host.is_empty() && (host == cfg_host.to_ascii_lowercase() || host.starts_with(&format!("{}:", cfg_host.to_ascii_lowercase()))));
    if !host_ok || headers.contains_key(header::ORIGIN) {
        return false;
    }
    matches!(headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()), None | Some("none") | Some("same-origin"))
}

async fn state(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    if !local_only(&headers, &app.cfg.host) {
        return err_json(403, "control API is local only", json!({}));
    }
    let st = app.stats.lock().unwrap().clone();
    let events: Vec<Event> = app.events.lock().unwrap().iter().rev().take(80).cloned().collect();
    let egress = app.egress.lock().unwrap().clone();
    let warp = app.warp.lock().unwrap().clone();
    let real = app.real.lock().unwrap().clone();
    let hop = app.hop.lock().unwrap().clone();

    let ips: Vec<Value> = st.by_ip.iter().map(|(ip, u)| json!({
        "ip": ip, "requests": u.requests, "ok": u.ok, "limits": u.limits, "hops": u.hops,
        "prompt": u.prompt, "completion": u.completion, "first": u.first, "last": u.last,
        "sinceLimit": u.since_limit, "bestBurn": u.best_burn, "limitAt": u.limit_at, "limitModel": u.limit_model,
        "block": block_key(ip), "burned": app.burned(ip),
    })).collect();
    let models: Vec<Value> = st.by_model.iter().map(|(m, u)| json!({
        "model": m, "requests": u.requests, "limits": u.limits, "prompt": u.prompt, "completion": u.completion,
    })).collect();

    Json(json!({
        "hop": hop,
        "egress": egress,
        "trace": app.trace.lock().unwrap().clone(),
        "localIp": local_ip(),
        "warp": warp,
        "pool": app.pool,
        "now": now(),
        "uptime": now() - st.started,
        "stats": {
            "requests": st.requests, "ok": st.ok, "failed": st.failed, "limits": st.limits, "hops": st.hops,
            "prompt": st.prompt, "completion": st.completion,
        },
        "lastHop": st.last_hop,
        "lastError": st.last_error,
        "events": events,
        "ips": ips,
        "models": models,
        "router": real,
        "warpInstalled": app.warp_installed(),
        "warpCli": app.warp_bin(),
        "warpJob": app.warp_job.lock().unwrap().clone(),
        "burned": app.burned_count(),
        "turbo": app.turbo_remote.lock().unwrap().1.len(),
        "version": env!("CARGO_PKG_VERSION"),
        "update": update_json(&app),
        "config": {
            "upstream": app.router.url(),
            "upstreamConfigured": app.cfg.upstream,
            "maxHops": app.cfg.max_hops,
            "hopGapMs": app.cfg.hop_gap_ms,
            "hopTries": app.cfg.hop_tries,
            "autoUpdate": app.cfg.auto_update,
        },
    }))
    .into_response()
}

async fn api_hop(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    if !local_only(&headers, &app.cfg.host) {
        return err_json(403, "control API is local only", json!({}));
    }
    let ok = hop(&app, "manual").await;
    let (last_hop, egress) = app.summary();
    let hop = app.hop.lock().unwrap().clone();
    Json(json!({ "ok": ok, "lastHop": last_hop, "egress": egress, "hop": hop })).into_response()
}

/// Cloudflare controls for the window: connect, disconnect, install, status.
async fn api_warp(State(app): State<Arc<App>>, headers: HeaderMap, body: Bytes) -> Response {
    if !local_only(&headers, &app.cfg.host) {
        return err_json(403, "control API is local only", json!({}));
    }
    let req: Value = serde_json::from_slice(&body).unwrap_or(json!({}));
    let action = req.get("action").and_then(Value::as_str).unwrap_or("status").to_string();

    if action == "install" {
        {
            let mut j = app.warp_job.lock().unwrap();
            if j.running {
                return Json(json!({ "ok": false, "step": "install already running" })).into_response();
            }
            j.running = true;
            j.started = now();
            j.step = "downloading installer".into();
        }
        let app2 = app.clone();
        tokio::spawn(async move {
            let msg = warp_install(&app2).await;
            let ok = app2.warp_installed();
            {
                let mut j = app2.warp_job.lock().unwrap();
                j.running = false;
                j.step = msg;
            }
            app2.log(&format!("WARP install: {}", if ok { "installed" } else { "failed" }));
            if ok {
                refresh_warp(&app2).await;
            }
        });
        return Json(json!({ "ok": true, "step": "downloading installer" })).into_response();
    }

    if !app.warp_installed() {
        return Json(json!({ "ok": false, "installed": false, "step": "cloudflare warp is not installed" })).into_response();
    }

    let msg = match action.as_str() {
        "connect" => warp_cli(&app, &["connect"]).await,
        "disconnect" => warp_cli(&app, &["disconnect"]).await,
        "rotate" => {
            let ok = hop(&app, "manual").await;
            let egress = app.egress.lock().unwrap().clone();
            return Json(json!({ "ok": ok, "installed": true, "step": if ok { "rotated" } else { "rotation failed" }, "egress": egress })).into_response();
        }
        _ => warp_cli(&app, &["status"]).await,
    };
    refresh_warp(&app).await;
    let status = app.warp.lock().unwrap().clone();
    Json(json!({ "ok": true, "installed": true, "step": msg, "status": status })).into_response()
}

/// Downloads and installs the WARP client. curl.exe does the TLS (this binary has none)
/// and msiexec runs the installer quietly; both are on every Windows box.
async fn warp_install(app: &App) -> String {
    const URL: &str = "https://downloads.cloudflareclient.com/v1/download/windows/ga";
    let msi = std::env::temp_dir().join("cloudflare-warp.msi");
    let _ = std::fs::remove_file(&msi);
    let dl = tokio::process::Command::new("curl.exe")
        .args(["-L", "-sS", "--max-time", "600", "-o"])
        .arg(&msi)
        .arg(URL)
        .creation_flags(0x0800_0000)
        .stdin(std::process::Stdio::null())
        .output();
    match tokio::time::timeout(Duration::from_secs(620), dl).await {
        Ok(Ok(o)) if msi.exists() => {
            let size = std::fs::metadata(&msi).map(|m| m.len()).unwrap_or(0);
            if size < 1_000_000 {
                return format!("download too small ({size} bytes): {}", String::from_utf8_lossy(&o.stderr).chars().take(80).collect::<String>());
            }
        }
        Ok(Err(e)) => return format!("curl failed: {e}"),
        _ => return "download timed out".into(),
    }
    app.warp_job.lock().unwrap().step = "installing".into();
    let inst = tokio::process::Command::new("msiexec.exe")
        .arg("/i")
        .arg(&msi)
        .args(["/qn", "/norestart"])
        .creation_flags(0x0800_0000)
        .stdin(std::process::Stdio::null())
        .output();
    let _ = tokio::time::timeout(Duration::from_secs(600), inst).await;
    for _ in 0..20 {
        if app.warp_installed() {
            return "installed".into();
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    "installer finished but warp-cli is still missing".into()
}

// ---------------------------------------------------------------- updates

/// Newest published tag, read from the plain web redirect instead of the API:
/// api.github.com allows 60 anonymous calls per hour *per IP*, and a Cloudflare exit is
/// shared with strangers, so that budget is usually already spent. github.com itself has
/// no such quota.
fn latest_tag_web(repo: &str) -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    let url = format!("https://github.com/{repo}/releases/latest");
    let out = std::process::Command::new("curl.exe")
        .args(["-sS", "-L", "-o", "NUL", "--max-time", "20", "-A", "xyntate", "-w", "%{url_effective}"])
        .arg(&url)
        .creation_flags(0x0800_0000)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("curl: {e}"))?;
    if !out.status.success() {
        return Err(format!("curl exit {}", out.status.code().unwrap_or(-1)));
    }
    let end = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let tag = end.rsplit('/').next().unwrap_or("").to_string();
    if tag.starts_with('v') && tag.chars().any(|c| c.is_ascii_digit()) {
        Ok(tag)
    } else {
        Err(format!("no tag in {end}"))
    }
}

/// Size of the published exe, so a truncated download is caught before it replaces anything.
fn asset_size(url: &str) -> u64 {
    use std::os::windows::process::CommandExt;
    let out = std::process::Command::new("curl.exe")
        .args(["-sI", "-L", "--max-time", "20", "-A", "xyntate"])
        .arg(url)
        .creation_flags(0x0800_0000)
        .stdin(std::process::Stdio::null())
        .output();
    let text = out.map(|o| String::from_utf8_lossy(&o.stdout).to_lowercase()).unwrap_or_default();
    text.lines()
        .filter_map(|l| l.strip_prefix("content-length:"))
        .filter_map(|v| v.trim().parse::<u64>().ok())
        .last()
        .unwrap_or(0)
}

/// Expected sha256 of the published exe: the `xyntate.exe.sha256` asset when the release
/// ships one (no API quota), otherwise the `digest` GitHub records on the release asset.
fn release_sha256(repo: &str, tag: &str) -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    let url = format!("https://github.com/{repo}/releases/download/{tag}/xyntate.exe.sha256");
    if let Ok(out) = std::process::Command::new("curl.exe")
        .args(["-sS", "-L", "--max-time", "20", "-A", "xyntate"])
        .arg(&url)
        .creation_flags(0x0800_0000)
        .stdin(std::process::Stdio::null())
        .output()
    {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout).trim().to_ascii_lowercase();
            if text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Ok(text);
            }
        }
    }
    api_sha256(repo, tag)
}

/// The sha256 GitHub records for the release asset (`digest` field, anonymous API).
fn api_sha256(repo: &str, tag: &str) -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    let url = format!("https://api.github.com/repos/{repo}/releases/tags/{tag}");
    let out = std::process::Command::new("curl.exe")
        .args(["-sS", "--max-time", "20", "-H", "Accept: application/vnd.github+json", "-A", "xyntate"])
        .arg(&url)
        .creation_flags(0x0800_0000)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("curl: {e}"))?;
    if !out.status.success() {
        return Err(format!("curl exit {}", out.status.code().unwrap_or(-1)));
    }
    let v: Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("bad json: {e}"))?;
    if let Some(m) = v.get("message").and_then(Value::as_str) {
        return Err(m.to_string());
    }
    let asset = v
        .get("assets")
        .and_then(Value::as_array)
        .and_then(|a| a.iter().find(|x| x.get("name").and_then(Value::as_str) == Some("xyntate.exe")));
    let digest = asset.and_then(|a| a.get("digest")).and_then(Value::as_str).unwrap_or("");
    match digest.strip_prefix("sha256:") {
        Some(hex) if hex.len() == 64 => Ok(hex.to_ascii_lowercase()),
        _ => Err("release asset carries no sha256 digest".into()),
    }
}

fn file_sha256(path: &std::path::Path) -> Result<String, String> {
    use sha2::Digest;
    use std::io::Read;
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut h = sha2::Sha256::new();
    let mut buf = [0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Newest published release, read through curl.exe (this binary has no TLS stack).
/// Returns (tag, exe url, exe size in bytes).
fn latest_release(repo: &str) -> Result<(String, String, u64), String> {
    if let Ok(tag) = latest_tag_web(repo) {
        let url = format!("https://github.com/{repo}/releases/download/{tag}/xyntate.exe");
        let size = asset_size(&url);
        return Ok((tag, url, size));
    }
    use std::os::windows::process::CommandExt;
    let url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let out = std::process::Command::new("curl.exe")
        .args(["-sS", "--max-time", "20", "-H", "Accept: application/vnd.github+json", "-A", "xyntate"])
        .arg(&url)
        .creation_flags(0x0800_0000)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("curl: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "curl exit {}: {}",
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stderr).chars().take(120).collect::<String>()
        ));
    }
    let v: Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("bad json: {e}"))?;
    if let Some(m) = v.get("message").and_then(Value::as_str) {
        return Err(m.to_string());
    }
    let tag = v.get("tag_name").and_then(Value::as_str).unwrap_or_default().to_string();
    let asset = v
        .get("assets")
        .and_then(Value::as_array)
        .and_then(|a| a.iter().find(|x| x.get("name").and_then(Value::as_str) == Some("xyntate.exe")));
    let url = asset.and_then(|a| a.get("browser_download_url")).and_then(Value::as_str).unwrap_or_default().to_string();
    let size = asset.and_then(|a| a.get("size")).and_then(Value::as_u64).unwrap_or(0);
    if tag.is_empty() || url.is_empty() {
        return Err("release carries no xyntate.exe".into());
    }
    Ok((tag, url, size))
}

/// Only a strictly higher remote version counts: a local build that is already ahead of the
/// last release must never be replaced by it (and auto-update must never become a downgrade).
fn is_newer(remote: &str, local: &str) -> bool {
    let parts = |s: &str| -> Vec<u64> {
        s.trim_start_matches(['v', 'V'])
            .split(|c: char| !c.is_ascii_digit())
            .filter(|x| !x.is_empty())
            .filter_map(|x| x.parse().ok())
            .collect()
    };
    let (a, b) = (parts(remote), parts(local));
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (a.get(i).copied().unwrap_or(0), b.get(i).copied().unwrap_or(0));
        if x != y {
            return x > y;
        }
    }
    false
}

#[cfg(test)]
mod newer {
    use super::is_newer;
    #[test]
    fn sha256_of_a_known_file() {
        let p = std::env::temp_dir().join("xyntate-sha-test.txt");
        std::fs::write(&p, b"abc").unwrap();
        let got = super::file_sha256(&p).unwrap();
        let _ = std::fs::remove_file(&p);
        // sha256("abc")
        assert_eq!(got, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn only_strictly_higher_counts() {
        assert!(is_newer("v0.2.0", "0.1.3"));
        assert!(is_newer("v0.10.0", "0.9.9"));
        assert!(!is_newer("v0.1.3", "0.2.0"));
        assert!(!is_newer("v0.2.0", "0.2.0"));
        assert!(!is_newer("", "0.2.0"));
    }
}

fn update_json(app: &App) -> Value {
    let u = app.update.lock().unwrap().clone();
    let current = env!("CARGO_PKG_VERSION");
    json!({
        "current": current,
        "latest": u.latest,
        "available": is_newer(&u.latest, current),
        "url": u.url,
        "size": u.size,
        "checked": u.checked,
        "error": u.error,
        "state": u.state,
        "auto": app.cfg.auto_update,
    })
}

fn update_cache_path() -> std::path::PathBuf {
    base_dir().join("update.json")
}

/// Keep the last good answer on disk, so a start without network still names the release it
/// saw instead of looking like it never checked.
fn save_update(app: &App) {
    let u = app.update.lock().unwrap().clone();
    if u.latest.is_empty() {
        return;
    }
    let v = json!({ "latest": u.latest, "url": u.url, "size": u.size, "checked": u.checked });
    let _ = std::fs::write(update_cache_path(), serde_json::to_string_pretty(&v).unwrap_or_default());
}

fn load_update(app: &App) {
    let text = std::fs::read_to_string(update_cache_path()).unwrap_or_default();
    let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    let latest = v.get("latest").and_then(Value::as_str).unwrap_or("").to_string();
    if latest.is_empty() {
        return;
    }
    let mut u = app.update.lock().unwrap();
    if !u.latest.is_empty() {
        return;
    }
    u.latest = latest;
    u.url = v.get("url").and_then(Value::as_str).unwrap_or("").to_string();
    u.size = v.get("size").and_then(Value::as_u64).unwrap_or(0);
    u.checked = v.get("checked").and_then(Value::as_i64).unwrap_or(0);
}

/// Put the published exe in place of the running one. Windows lets a running image be
/// renamed but not overwritten, so the order is: download, rename self to .old, move the new
/// file in, then let a detached shell start it once this process is gone.
fn swap_exe(app: &App) -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    let (url, want, tag) = {
        let u = app.update.lock().unwrap();
        (u.url.clone(), u.size, u.latest.clone())
    };
    if url.is_empty() {
        return Err("no release url".into());
    }
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    // A running image can be renamed, but only inside a folder this user may write.
    let probe = exe.with_file_name(".xyntate-write-test");
    let writable = std::fs::write(&probe, b"x").is_ok();
    let _ = std::fs::remove_file(&probe);
    if !writable {
        return Err("this copy sits in a folder a normal user cannot write, so it cannot replace itself - run the setup exe to update".into());
    }
    app.update.lock().unwrap().state = "downloading".into();
    let new = exe.with_file_name("xyntate.new.exe");
    let _ = std::fs::remove_file(&new);
    let dl = std::process::Command::new("curl.exe")
        .args(["-L", "-sS", "--max-time", "600", "-o"])
        .arg(&new)
        .arg(&url)
        .creation_flags(0x0800_0000)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("curl: {e}"))?;
    let got = std::fs::metadata(&new).map(|m| m.len()).unwrap_or(0);
    if !dl.status.success() || got < 3_000_000 || (want > 0 && got != want) {
        let _ = std::fs::remove_file(&new);
        return Err(format!(
            "download failed ({got} of {want} bytes): {}",
            String::from_utf8_lossy(&dl.stderr).chars().take(90).collect::<String>()
        ));
    }
    // Refuse to run bytes that do not match the digest GitHub publishes for the asset.
    // Fail closed: no digest, no update.
    let repo = app.cfg.repo.trim().to_string();
    let sha = if repo.is_empty() {
        Err("repo is empty, cannot verify".to_string())
    } else {
        release_sha256(&repo, &tag)
    };
    let check = sha.and_then(|want_sha| {
        let got = file_sha256(&new)?;
        if got == want_sha { Ok(()) } else { Err(format!("sha256 mismatch: expected {want_sha}, got {got}")) }
    });
    if let Err(e) = check {
        let _ = std::fs::remove_file(&new);
        return Err(format!("cannot verify download: {e}"));
    }
    app.update.lock().unwrap().state = "installing".into();
    let old = exe.with_file_name("xyntate.old.exe");
    let _ = std::fs::remove_file(&old);
    std::fs::rename(&exe, &old).map_err(|e| format!("rename self: {e}"))?;
    if let Err(e) = std::fs::rename(&new, &exe) {
        let _ = std::fs::rename(&old, &exe);
        return Err(format!("rename new: {e}"));
    }
    app.log(&format!("UPDATE {tag} installed, restarting"));
    // WHY: this always passed --headless, so updating from the window closed it for good.
    // The new image starts the way the old one did.
    let args = if headless() { " --headless" } else { "" };
    let cmd = format!("ping -n 3 127.0.0.1 >nul & start \"\" \"{}\"{}", exe.display(), args);
    let _ = std::process::Command::new("cmd.exe")
        .args(["/c", &cmd])
        .creation_flags(0x0800_0000)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    Ok(format!("{tag} installed"))
}

fn headless() -> bool {
    std::env::args().any(|a| a == "--headless")
}

fn start_install(app: &Arc<App>) -> Response {
    app.update.lock().unwrap().state = "downloading".into();
    let app2 = app.clone();
    tokio::spawn(async move {
        let app_for_swap = app2.clone();
        let res = tokio::task::spawn_blocking(move || swap_exe(&app_for_swap)).await.unwrap_or_else(|e| Err(format!("{e}")));
        match res {
            Ok(msg) => {
                app2.log(&format!("UPDATE {msg}"));
                tokio::time::sleep(Duration::from_millis(400)).await;
                std::process::exit(0);
            }
            Err(e) => {
                app2.log(&format!("UPDATE failed: {e}"));
                let mut u = app2.update.lock().unwrap();
                u.state = String::new();
                u.error = e;
            }
        }
    });
    Json(json!({ "ok": true, "step": "downloading" })).into_response()
}

async fn api_update(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    if !local_only(&headers, &app.cfg.host) {
        return err_json(403, "control API is local only", json!({}));
    }
    start_install(&app)
}

/// Looks for a newer release on boot and every half hour. Installs it only when the proxy
/// has been quiet for two minutes, so the swap never lands in the middle of a request.
async fn update_loop(app: Arc<App>) {
    load_update(&app);
    tokio::time::sleep(Duration::from_secs(15)).await;
    loop {
        let repo = app.cfg.repo.trim().to_string();
        if repo.is_empty() {
            return;
        }
        let check = tokio::task::spawn_blocking(move || latest_release(&repo)).await.unwrap_or_else(|e| Err(format!("{e}")));
        let mut go = false;
        match check {
            Ok((tag, url, size)) => {
                let fresh = is_newer(&tag, env!("CARGO_PKG_VERSION"));
                {
                    let mut u = app.update.lock().unwrap();
                    u.latest = tag.clone();
                    u.url = url;
                    u.size = size;
                    u.checked = now();
                    u.error = String::new();
                }
                save_update(&app);
                if fresh {
                    let quiet = app.events.lock().unwrap().back().map(|e| now() - e.t > 120).unwrap_or(true);
                    go = app.cfg.auto_update && quiet && app.update.lock().unwrap().state.is_empty();
                    app.log(&format!("UPDATE {tag} out{}", if go { ", installing while idle" } else { "" }));
                }
            }
            Err(e) => {
                // A failed check keeps the last known release and its timestamp: only the
                // error text changes, so the header never loses the version it knows.
                let mut u = app.update.lock().unwrap();
                u.error = e;
            }
        }
        if go {
            let res = tokio::task::spawn_blocking({
                let a = app.clone();
                move || swap_exe(&a)
            })
            .await
            .unwrap_or_else(|e| Err(format!("{e}")));
            match res {
                Ok(msg) => {
                    app.log(&format!("UPDATE {msg}"));
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    std::process::exit(0);
                }
                Err(e) => {
                    app.log(&format!("UPDATE failed: {e}"));
                    let mut u = app.update.lock().unwrap();
                    u.state = String::new();
                    u.error = e;
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(1800)).await;
    }
}

async fn models(State(app): State<Arc<App>>) -> Response {
    let data: Vec<Value> = app.pool.iter().map(|m| json!({ "id": m, "object": "model", "owned_by": "xyntate" })).collect();
    Json(json!({ "object": "list", "data": data })).into_response()
}

async fn health() -> Response {
    Json(json!({ "ok": true })).into_response()
}

async fn chat(State(app): State<Arc<App>>, body: Bytes) -> Response {
    let mut req: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return err_json(400, &format!("invalid JSON: {e}"), json!({})),
    };
    if app.pool.is_empty() {
        return err_json(500, "no models configured", json!({}));
    }
    let stream = req.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let mut last = (0u16, String::new());

    // Attempt 0 honours the model the caller asked for, so a harness like pi keeps its own
    // model; a placeholder ("hop", or nothing) starts on the pool. Retries always walk the
    // pool, which is what makes a limit disappear instead of reaching the caller.
    let asked = req.get("model").and_then(Value::as_str).unwrap_or_default().to_string();
    // A bare id that matches the tail of a pool entry ("beam-free" -> "oc/beam-free") is mapped
    // onto the prefixed one, so a caller that only knows the provider-stripped name still works.
    let bare = asked.strip_prefix("custom:").unwrap_or(&asked);
    let tail_name = bare.rsplit('/').next().unwrap_or(bare);
    let tail = app
        .pool
        .iter()
        .find(|m| m.rsplit('/').next() == Some(tail_name))
        .cloned();
    let first = if bare.is_empty() || bare == "hop" || bare == "xyntate" {
        app.pool[0].clone()
    } else if let Some(m) = tail {
        m
    } else {
        bare.to_string()
    };
    // Set after a limit. A fresh ip is usually enough for the same model to work again, so the
    // next attempt repeats it; only a cached 9router failure forces a different model.
    let mut retry_model = String::new();

    for attempt in 0..=app.cfg.max_hops {
        let model = if app.cfg.force_model {
            app.pool[(attempt as usize) % app.pool.len()].clone()
        } else if attempt == 0 {
            first.clone()
        } else if retry_model.is_empty() {
            app.pool[(attempt as usize) % app.pool.len()].clone()
        } else {
            retry_model.clone()
        };
        req["model"] = json!(model);
        let ip = app.ip_key();
        let started = std::time::Instant::now();

        // 9router can come back on a different port. One relocation try per failed connect,
        // rate limited inside relocate(), before calling it unreachable.
        let mut sent = app
            .http
            .post(format!("{}/chat/completions", app.router.url()))
            .bearer_auth(&app.cfg.api_key)
            .json(&req)
            .send()
            .await;
        if sent.is_err() && app.router.relocate(&app.http, &app.cfg.upstream, app.cfg.port, &app.cfg.api_key).await {
            let moved = app.router.url();
            app.log(&format!("ROUTER 9router moved to {moved}"));
            sent = app
                .http
                .post(format!("{moved}/chat/completions"))
                .bearer_auth(&app.cfg.api_key)
                .json(&req)
                .send()
                .await;
        }

        let resp = match sent {
            Ok(r) => r,
            Err(e) => {
                let ms = started.elapsed().as_millis() as u64;
                app.record(&model, &ip, 0, 0, Ev::Fail, "upstream unreachable", ms);
                let msg = format!("upstream unreachable: {e}");
                app.set_error(&msg);
                return err_json(502, &msg, json!({ "hops": attempt }));
            }
        };

        let status = resp.status();
        if !status.is_success() {
            let code = status.as_u16();
            let text = resp.text().await.unwrap_or_default();
            let ms = started.elapsed().as_millis();
            if is_limit(&text, code) && attempt < app.cfg.max_hops {
                // An instant rejection is 9router replaying its own cached failure for this
                // (connection, model) pair, but the reason it cached one is the ip limit — so
                // rotate either way. The cache, not the ip, is what forces a model change.
                let cooled = ms < INSTANT_MS;
                app.record(&model, &ip, 0, 0, Ev::Limit, if cooled { "cached replay + hop" } else { "rotating ip" }, ms as u64);
                app.log(&format!(
                    "LIMIT {code} {model}{} {}",
                    if cooled { " (cooldown replay)" } else { "" },
                    text.chars().take(120).collect::<String>().replace('\n', " ")
                ));
                last = (code, text);
                // Only a real upstream limit spends the exit. A sub-ms reply is 9router
                // replaying its own cached failure and says nothing about the address.
                if !cooled {
                    app.mark_burned(&ip);
                }
                hop(&app, "limit").await;
                retry_model = if cooled {
                    app.pool[(attempt as usize + 1) % app.pool.len()].clone()
                } else {
                    first.clone()
                };
                continue;
            }
            // An unknown bare id is not fatal: fall back to the head of the pool once, so a
            // caller sending "deepseek-v4.1-flash-free" gets an answer instead of a 400.
            if attempt == 0 && !asked.contains('/') && unknown_model(&text) {
                app.log(&format!("MODEL {model} unknown upstream, retrying on {}", app.pool[0]));
                retry_model = app.pool[0].clone();
                continue;
            }
            app.record(&model, &ip, 0, 0, Ev::Fail, "upstream error", ms as u64);
            app.set_error(&text);
            return err_json(code, &text, json!({ "hops": attempt }));
        }

        let ctype = resp.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        if !stream {
            let text = resp.text().await.unwrap_or_default();
            let (p, c) = usage_of(&text);
            let ms = started.elapsed().as_millis() as u64;
            app.record(&model, &ip, p, c, Ev::Ok, "", ms);
            app.log(&format!("OK {ms}ms {model} prompt={p} completion={c}"));
            let ct = if ctype.is_empty() { "application/json".to_string() } else { ctype };
            return (
                [
                    (header::CONTENT_TYPE, ct),
                    (header::HeaderName::from_static("x-hop-model"), model),
                ],
                text,
            )
                .into_response();
        }

        // stream: forward chunks, tally usage when the body ends
        let model_for_log = model.clone();
        let app2 = app.clone();
        let acc = Arc::new(Mutex::new(String::new()));
        let acc2 = acc.clone();
        let ip2 = ip.clone();
        let started_ms = started;
        let body_stream = futures_util::stream::unfold(resp.bytes_stream(), move |mut s| {
            let app = app2.clone();
            let acc = acc2.clone();
            let model = model_for_log.clone();
            let ip = ip2.clone();
            async move {
                match s.next().await {
                    Some(Ok(chunk)) => {
                        {
                            let mut a = acc.lock().unwrap();
                            if a.len() < 4_000_000 {
                                a.push_str(&String::from_utf8_lossy(&chunk));
                            }
                        }
                        Some((Ok::<_, std::io::Error>(chunk), s))
                    }
                    Some(Err(e)) => Some((Err(std::io::Error::other(e.to_string())), s)),
                    None => {
                        let text = acc.lock().unwrap().clone();
                        let (p, c) = usage_of(&text);
                        let ms = started_ms.elapsed().as_millis() as u64;
                        app.record(&model, &ip, p, c, Ev::Ok, "", ms);
                        app.log(&format!("OK stream {model} prompt={p} completion={c}"));
                        None
                    }
                }
            }
        });
        let ct = if ctype.is_empty() { "text/event-stream".to_string() } else { ctype };
        return (
            [
                (header::CONTENT_TYPE, ct),
                (header::CACHE_CONTROL, "no-cache, no-transform".to_string()),
                (header::HeaderName::from_static("x-accel-buffering"), "no".to_string()),
                (header::HeaderName::from_static("x-hop-model"), model),
            ],
            Body::from_stream(body_stream),
        )
            .into_response();
    }

    err_json(503, &format!("still limited after {} retries: {}", app.cfg.max_hops, last.1), json!({ "hops": app.cfg.max_hops }))
}

// ---------------------------------------------------------------- proxy mode

async fn serve() {
    let cfg = load_config();
    let base = base_dir();
    let pool = cfg.pool();
    let state_path = base.join("usage.json").to_string_lossy().to_string();
    let log_path = base.join("xyntate.log").to_string_lossy().to_string();
    let burned_path = base.join("burned.json").to_string_lossy().to_string();

    let mut stats: Stats = std::fs::read_to_string(&state_path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    if stats.started == 0 {
        stats.started = now();
    }

    let app = Arc::new(App {
        cfg: cfg.clone(),
        pool,
        http: reqwest::Client::builder().timeout(Duration::from_secs(600)).build().expect("http client"),
        router: router::Router::new(&cfg.upstream),
        stats: Mutex::new(stats),
        events: Mutex::new(VecDeque::new()),
        real: Mutex::new(Value::Null),
        hop_lock: tokio::sync::Mutex::new(()),
        hop: Mutex::new(HopState::default()),
        warp_job: Mutex::new(HopState::default()),
        egress: Mutex::new(String::new()),
        trace: Mutex::new(Value::Null),
        warp: Mutex::new("unknown".into()),
        dirty: AtomicBool::new(false),
        state_path,
        log_path,
        burned: Mutex::new(App::load_burned(&burned_path)),
        burned_path,
        turbo: Mutex::new((0, String::new(), HashSet::new())),
        turbo_remote: Mutex::new((String::new(), HashSet::new())),
        update: Mutex::new(Upd::default()),
    });

    // Probe before the first request: a moved 9router must not look like a dead network.
    match app.router.discover(&app.http, &app.cfg.upstream, app.cfg.port, &app.cfg.api_key).await {
        Some(found) => {
            let configured = app.cfg.upstream.trim_end_matches('/').to_string();
            app.log(&format!("ROUTER 9router at {found}"));
            if found != configured {
                app.log(&format!("ROUTER config says {configured}, using what answered"));
                // Write the port that answered back into config.json, so the next boot starts
                // there and the file names what is really in use. HOP_UPSTREAM is a one-run
                // override, never a reason to rewrite the file.
                if std::env::var("HOP_UPSTREAM").is_err() {
                    let mut next = app.cfg.clone();
                    next.upstream = found.clone();
                    save_config(&next, &config_path());
                    app.log(&format!("ROUTER saved {found} to {}", config_path()));
                }
            }
        }
        None => app.log(&format!("ROUTER no 9router answered; using {}", app.router.url())),
    }

    *app.egress.lock().unwrap() = egress_ip(&app).await;
    refresh_warp(&app).await;
    app.log(&format!(
        "xyntate on http://{}:{}/v1 -> {} pool={:?} egress={}",
        cfg.host, cfg.port, app.router.url(), app.pool,
        app.egress.lock().unwrap().clone()
    ));

    {
        let db = app.cfg.router_db.clone();
        if let Ok(v) = tokio::task::spawn_blocking(move || router_usage(&db)).await {
            *app.real.lock().unwrap() = v;
        }
    }

    {
        // Usage comes from 9router's own database, so it also covers traffic that never
        // touches this proxy (pi, opencode pointed straight at 9router).
        let app = app.clone();
        tokio::spawn(async move {
            let mut db = app.cfg.router_db.clone();
            let mut ticks = 0u64;
            loop {
                tokio::time::sleep(Duration::from_millis(2000)).await;
                ticks += 1;
                if db.is_empty() && ticks % 15 == 0 {
                    // 9router is often started after us; look again for its database.
                    db = paths::router_db("");
                    if !db.is_empty() {
                        app.log(&format!("9router database found at {db}"));
                    }
                }
                let d = db.clone();
                if let Ok(v) = tokio::task::spawn_blocking(move || router_usage(&d)).await {
                    *app.real.lock().unwrap() = v;
                }
            }
        });
    }

    {
        // The shared spent list, straight from the service: no openhop install needed.
        let app = app.clone();
        tokio::spawn(async move {
            let mut last = usize::MAX;
            loop {
                let url = app.cfg.turbo_url.trim_end_matches('/').to_string();
                if !url.is_empty() {
                    let day = utc_day();
                    let d = day.clone();
                    let set = tokio::task::spawn_blocking(move || fetch_turbo(&url, &d)).await.unwrap_or_default();
                    let n = set.len();
                    if n > 0 && n != last {
                        last = n;
                        app.log(&format!("TURBO {n} spent exits in the shared list"));
                    }
                    *app.turbo_remote.lock().unwrap() = (day, set);
                }
                tokio::time::sleep(Duration::from_secs(600)).await;
            }
        });
    }

    {
        // Releases: checked on boot and every half hour, installed while the proxy is idle.
        let app = app.clone();
        tokio::spawn(update_loop(app));
    }

    {
        let app = app.clone();
        tokio::spawn(async move {
            let mut tick = 0u64;
            loop {
                tokio::time::sleep(Duration::from_secs(10)).await;
                tick += 1;
                app.persist();
                let hopping = app.hop.lock().unwrap().running;
                if tick % 3 == 0 && !hopping {
                    let ip = egress_ip(&app).await;
                    if !ip.is_empty() {
                        *app.egress.lock().unwrap() = ip;
                    }
                }
                if tick % 6 == 0 {
                    refresh_warp(&app).await;
                }

            }
        });
    }

    let router = Router::new()
        .route("/api/state", get(state))
        .route("/api/hop", post(api_hop))
        .route("/api/warp", post(api_warp))
        .route("/api/update", post(api_update))
        .route("/healthz", get(health))
        .route("/v1/models", get(models))
        .route("/models", get(models))
        .route("/v1/chat/completions", post(chat))
        .route("/chat/completions", post(chat))
        // Long chats with tool output can pass axum's 2 MB default; give them headroom.
        .layer(DefaultBodyLimit::max(64 * 1024 * 1024))
        .with_state(app.clone());

    let addr = format!("{}:{}", cfg.host, cfg.port);
    let listener = match TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(e) => {
            app.log(&format!("cannot bind {addr}: {e} - already running?"));
            return;
        }
    };
    axum::serve(listener, router).await.expect("server");
}

// ---------------------------------------------------------------- window mode

mod gui {
    use super::*;
    use chrono::TimeZone;
    use eframe::egui::{self, Align, Color32, CornerRadius, Frame, Layout, Margin, RichText, Stroke};
    use std::os::windows::process::CommandExt;
    use std::sync::mpsc::{Receiver, Sender};

    const BG: Color32 = Color32::from_rgb(12, 14, 18);
    const CARD: Color32 = Color32::from_rgb(20, 23, 29);
    const CARD2: Color32 = Color32::from_rgb(26, 30, 38);
    const BORDER: Color32 = Color32::from_rgb(34, 39, 47);
    const TEXT: Color32 = Color32::from_rgb(232, 236, 242);
    const DIM: Color32 = Color32::from_rgb(152, 162, 176);
    // 4.9:1 on BG and 4.6:1 on CARD, so 10-11px captions stay legible (WCAG AA).
    const MUTE: Color32 = Color32::from_rgb(138, 148, 161);
    const DISABLED: Color32 = Color32::from_rgb(92, 100, 111);
    const OK: Color32 = Color32::from_rgb(88, 214, 146);
    const LIMIT: Color32 = Color32::from_rgb(242, 180, 78);
    const FAIL: Color32 = Color32::from_rgb(240, 116, 108);
    const ACCENT: Color32 = Color32::from_rgb(126, 174, 255);

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Tab {
        Live,
        Usage,
        Ip,
        Warp,
    }

    enum Cmd {
        Hop,
        StartProxy,
        Update,
        Warp(&'static str),
    }

    #[derive(Default)]
    struct Shared {
        state: Option<Value>,
        err: String,
        /// Unix seconds of the last good poll, so a dropped poll can show "stale" instead of
        /// blanking every card to zero.
        ok_at: i64,
        hop_busy: bool,
        warp_step: String,
    }

    pub fn run() {
        let cfg = load_config();
        let base = format!("http://{}:{}", cfg.host, cfg.port);
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (tx, rx) = std::sync::mpsc::channel::<Cmd>();
        {
            let base = base.clone();
            let shared = shared.clone();
            std::thread::spawn(move || poll(base, shared, rx));
        }

        let opts = eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_inner_size([1180.0, 780.0])
                .with_min_inner_size([980.0, 620.0])
                .with_title("xyntate")
                // same mark as the exe, so the taskbar and the title bar agree
                .with_icon(egui::IconData {
                    rgba: include_bytes!("../../assets/icon64.rgba").to_vec(),
                    width: 64,
                    height: 64,
                }),
            ..Default::default()
        };
        let _ = eframe::run_native(
            "xyntate",
            opts,
            Box::new(move |cc| {
                fonts(&cc.egui_ctx);
                theme(&cc.egui_ctx);
                Ok(Box::new(Win {
                    shared,
                    tx,
                    tab: Tab::Live,
                    copied: None,
                    endpoint: format!("http://{}:{}/v1", cfg.host, cfg.port),
                    dismissed_update: None,
                }) as Box<dyn eframe::App>)
            }),
        );
    }

    /// Segoe UI for prose, Consolas for the tables. Both ship with Windows; a missing file
    /// just leaves egui's built-in font in place.
    fn fonts(ctx: &egui::Context) {
        let mut defs = egui::FontDefinitions::default();
        let mut ui = false;
        let mut mono = false;
        for (key, path) in [
            ("segoe", "C:/Windows/Fonts/segoeui.ttf"),
            ("segoe-sb", "C:/Windows/Fonts/seguisb.ttf"),
            ("consola", "C:/Windows/Fonts/consola.ttf"),
        ] {
            let Ok(bytes) = std::fs::read(path) else { continue };
            defs.font_data.insert(key.to_owned(), std::sync::Arc::new(egui::FontData::from_owned(bytes)));
            if key == "consola" { mono = true } else { ui = true }
        }
        if ui {
            defs.families.entry(egui::FontFamily::Proportional).or_default().insert(0, "segoe".to_owned());
        }
        if mono {
            defs.families.entry(egui::FontFamily::Monospace).or_default().insert(0, "consola".to_owned());
        }
        ctx.set_fonts(defs);
    }

    fn theme(ctx: &egui::Context) {
        let mut v = egui::Visuals::dark();
        v.panel_fill = BG;
        v.window_fill = BG;
        v.extreme_bg_color = Color32::from_rgb(10, 12, 15);
        v.faint_bg_color = CARD;
        // No global text override: it also paints disabled widgets in full brightness, which
        // made busy buttons look clickable. Each widget state carries its own colour instead.
        v.override_text_color = None;
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
        v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
        v.widgets.noninteractive.weak_bg_fill = Color32::from_rgb(22, 26, 32);
        v.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT);
        v.widgets.hovered.fg_stroke = Stroke::new(1.0, TEXT);
        v.widgets.active.fg_stroke = Stroke::new(1.0, TEXT);
        v.widgets.open.fg_stroke = Stroke::new(1.0, TEXT);
        v.widgets.inactive.weak_bg_fill = Color32::from_rgb(28, 32, 39);
        v.widgets.hovered.weak_bg_fill = Color32::from_rgb(40, 46, 55);
        v.widgets.active.weak_bg_fill = Color32::from_rgb(52, 60, 71);
        v.widgets.inactive.corner_radius = CornerRadius::same(8);
        v.widgets.hovered.corner_radius = CornerRadius::same(8);
        v.widgets.active.corner_radius = CornerRadius::same(8);
        v.selection.bg_fill = ACCENT.gamma_multiply(0.35);
        ctx.set_visuals(v);
        ctx.all_styles_mut(|s| s.spacing.item_spacing = egui::vec2(8.0, 6.0));
    }

    /// Polls state five times a second. Rotations and installs run on their own thread, so
    /// the window keeps ticking while WARP reconnects.
    fn poll(base: String, shared: Arc<Mutex<Shared>>, rx: Receiver<Cmd>) {
        let Ok(client) = reqwest::blocking::Client::builder().timeout(Duration::from_secs(5)).build() else {
            return;
        };
        loop {
            for cmd in rx.try_iter() {
                match cmd {
                    Cmd::Hop => {
                        shared.lock().unwrap().hop_busy = true;
                        let base = base.clone();
                        let shared = shared.clone();
                        let client = client.clone();
                        std::thread::spawn(move || {
                            let _ = client.post(format!("{base}/api/hop")).timeout(Duration::from_secs(150)).send();
                            shared.lock().unwrap().hop_busy = false;
                        });
                    }
                    Cmd::StartProxy => {
                        if let Ok(exe) = std::env::current_exe() {
                            let _ = std::process::Command::new(exe)
                                .arg("--headless")
                                .creation_flags(0x0800_0000)
                                .spawn();
                        }
                    }
                    Cmd::Update => {
                        let base = base.clone();
                        let client = client.clone();
                        std::thread::spawn(move || {
                            let _ = client.post(format!("{base}/api/update")).timeout(Duration::from_secs(30)).send();
                        });
                    }
                    Cmd::Warp(action) => {
                        let base = base.clone();
                        let shared = shared.clone();
                        let client = client.clone();
                        std::thread::spawn(move || {
                            let body = serde_json::json!({ "action": action });
                            let step = match client
                                .post(format!("{base}/api/warp"))
                                .json(&body)
                                .timeout(Duration::from_secs(200))
                                .send()
                                .and_then(|r| r.json::<Value>())
                            {
                                Ok(v) => v.get("step").and_then(Value::as_str).unwrap_or("").to_string(),
                                Err(e) => e.to_string(),
                            };
                            shared.lock().unwrap().warp_step = step;
                        });
                    }
                }
            }
            match client.get(format!("{base}/api/state")).send().and_then(|r| r.json::<Value>()) {
                Ok(v) => {
                    let mut s = shared.lock().unwrap();
                    s.state = Some(v);
                    s.err.clear();
                    s.ok_at = now();
                }
                Err(e) => {
                    // Keep the last snapshot: one missed poll is not an empty proxy.
                    let mut s = shared.lock().unwrap();
                    s.err = e.to_string();
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn human(n: f64) -> String {
        if n >= 1_000_000.0 {
            format!("{:.1}M", n / 1_000_000.0)
        } else if n >= 1_000.0 {
            format!("{:.1}k", n / 1_000.0)
        } else {
            format!("{n:.0}")
        }
    }

    /// How much of this ip's quota is spent. best is only what we have watched, so it is
    /// shown as a floor ("~"), never as the provider's real cap.
    fn burn_text(since: f64, best: f64, limit_at: f64) -> String {
        if best > 0.0 {
            format!("burned {} of ~{} · limit {} ago", human(since), human(best), ago(limit_at as i64))
        } else if since > 0.0 {
            format!("burned {} · no limit hit yet", human(since))
        } else {
            "untouched".into()
        }
    }

    fn ago(t: i64) -> String {
        if t <= 0 {
            return "never".into();
        }
        let d = (now() - t).max(0);
        if d < 60 {
            format!("{d}s")
        } else if d < 3600 {
            format!("{}m", d / 60)
        } else if d < 86_400 {
            format!("{}h", d / 3600)
        } else {
            format!("{}d", d / 86_400)
        }
    }

    fn clock(t: i64) -> String {
        chrono::Local.timestamp_opt(t, 0).single().map(|d| d.format("%H:%M:%S").to_string()).unwrap_or_default()
    }

    fn num(v: &Value, key: &str) -> f64 {
        v.get(key).and_then(Value::as_f64).unwrap_or(0.0)
    }

    fn short(s: &str, n: usize) -> String {
        if s.chars().count() <= n {
            s.to_string()
        } else {
            let mut t: String = s.chars().take(n.saturating_sub(1)).collect();
            t.push('\u{2026}');
            t
        }
    }

    fn dur(secs: f64) -> String {
        let d = secs.max(0.0) as i64;
        if d < 60 {
            format!("{d}s")
        } else if d < 3600 {
            format!("{}m", d / 60)
        } else if d < 86400 {
            format!("{}h {}m", d / 3600, (d % 3600) / 60)
        } else {
            format!("{}d {}h", d / 86400, (d % 86400) / 3600)
        }
    }

    fn ip_short(ip: &str) -> String {
        if ip.is_empty() {
            return "no ip".into();
        }
        let parts: Vec<&str> = ip.split(':').filter(|p| !p.is_empty()).collect();
        match (parts.first(), parts.last()) {
            (Some(a), Some(b)) if parts.len() > 1 => format!("{a}\u{2026}{b}"),
            _ => ip.to_string(),
        }
    }

    fn card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
        Frame::NONE
            .fill(CARD)
            .stroke(Stroke::new(1.0, BORDER))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(Margin::same(14))
            .show(ui, add)
            .inner
    }

    const SUPPORT_URL: &str = "https://saweria.co/skirtorc";

    fn open_url(url: &str) {
        // The default browser, through cmd so any handler works, with no console flash.
        let _ = std::process::Command::new("cmd")
            .args(["/c", "start", "", url])
            .creation_flags(0x0800_0000)
            .spawn();
    }

    fn heart(p: &egui::Painter, c: egui::Pos2, r: f32, col: Color32) {
        p.circle_filled(c + egui::vec2(-r * 0.46, -r * 0.26), r * 0.62, col);
        p.circle_filled(c + egui::vec2(r * 0.46, -r * 0.26), r * 0.62, col);
        p.add(egui::Shape::convex_polygon(
            vec![c + egui::vec2(-r, -0.02), c + egui::vec2(r, -0.02), c + egui::vec2(0.0, r * 1.22)],
            col,
            Stroke::NONE,
        ));
    }

    fn support_button(ui: &mut egui::Ui) {
        // Focusable and keyboard-activatable: a painted box with Sense::click alone cannot be
        // reached with Tab, which made the only outbound link mouse-only.
        let (rect, resp) = ui.allocate_exact_size(
            egui::vec2(86.0, 24.0),
            egui::Sense::click(),
        );
        let hot = Color32::from_rgb(255, 108, 148);
        let col = if resp.hovered() || resp.has_focus() { hot } else { Color32::from_rgb(219, 86, 124) };
        let bg = if resp.hovered() { Color32::from_rgb(41, 24, 31) } else { Color32::from_rgb(32, 21, 27) };
        ui.painter().rect(
            rect,
            CornerRadius::same(7),
            bg,
            Stroke::new(if resp.has_focus() { 2.0 } else { 1.0 }, if resp.has_focus() { hot } else { col.gamma_multiply(0.5) }),
            egui::StrokeKind::Inside,
        );
        heart(ui.painter(), rect.left_center() + egui::vec2(14.0, 0.0), 5.4, col);
        ui.painter().text(
            rect.left_top() + egui::vec2(25.0, 5.0),
            egui::Align2::LEFT_TOP,
            "Support",
            egui::FontId::proportional(11.5),
            col,
        );
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let enter = ui.input(|i| i.key_pressed(egui::Key::Enter) || i.key_pressed(egui::Key::Space));
        if resp.clicked() || (resp.has_focus() && enter) {
            open_url(SUPPORT_URL);
        }
        resp.on_hover_text("support this project - saweria.co/skirtorc");
    }

    fn cap(ui: &mut egui::Ui, text: &str) {
        ui.label(RichText::new(text.to_uppercase()).size(10.0).color(MUTE));
    }

    fn pill(ui: &mut egui::Ui, text: &str, color: Color32) {
        Frame::NONE
            .fill(color.gamma_multiply(0.15))
            .stroke(Stroke::new(1.0, color.gamma_multiply(0.35)))
            .corner_radius(CornerRadius::same(9))
            .inner_margin(Margin::symmetric(9, 3))
            .show(ui, |ui| {
                ui.label(RichText::new(text).size(11.5).color(color));
            });
    }

    fn dot(ui: &mut egui::Ui, color: Color32, t: f32) {
        let a = 0.30 + 0.70 * ((t * 2.4).sin() * 0.5 + 0.5);
        let (rect, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
        ui.painter().circle_filled(rect.center(), 4.0, color.gamma_multiply(a));
    }

    fn bar(ui: &mut egui::Ui, frac: f32, color: Color32, width: f32) {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 6.0), egui::Sense::hover());
        ui.painter().rect_filled(rect, CornerRadius::same(3), color.gamma_multiply(0.18));
        let mut filled = rect;
        filled.set_width((width * frac.clamp(0.0, 1.0)).max(2.0));
        ui.painter().rect_filled(filled, CornerRadius::same(3), color);
    }

    /// Indeterminate progress: a band sliding along a track. A WARP reconnect has no stage
    /// percentages to report, so the old elapsed/70s fill was guessing; this admits it.
    fn pulse(ui: &mut egui::Ui, color: Color32, width: f32, time: f32) {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(width.max(60.0), 4.0), egui::Sense::hover());
        let p = ui.painter().with_clip_rect(rect);
        p.rect_filled(rect, CornerRadius::same(2), color.gamma_multiply(0.20));
        let seg = (rect.width() * 0.32).clamp(36.0, 150.0);
        let x = rect.left() - seg + (time * 0.55).fract() * (rect.width() + seg);
        let band = egui::Rect::from_min_max(egui::pos2(x, rect.top()), egui::pos2(x + seg, rect.bottom()));
        p.rect_filled(band.intersect(rect), CornerRadius::same(2), color);
    }

    /// The version you run, the version github publishes, and the click that closes the gap.
    /// Every press re-checks the release, so a stale "latest" cannot hide a fresh build.
    fn version_chip(ui: &mut egui::Ui, u: &Value, ver: &str, tx: &Sender<Cmd>) {
        let ready = u.get("available").and_then(Value::as_bool).unwrap_or(false);
        let busy = u.get("state").and_then(Value::as_str).unwrap_or("");
        let latest = u.get("latest").and_then(Value::as_str).unwrap_or("");
        let err = u.get("error").and_then(Value::as_str).unwrap_or("");
        let checked = u.get("checked").and_then(Value::as_i64).unwrap_or(0);
        let (text, fill, col, stroke, hover) = if ready {
            (
                format!("Update to {latest}"),
                LIMIT,
                BG,
                Stroke::NONE,
                format!("you run v{ver}. click to download {latest} and restart"),
            )
        } else if !busy.is_empty() {
            (
                format!("{busy} {latest}"),
                CARD2,
                LIMIT,
                Stroke::new(1.0, BORDER),
                "installing. the proxy restarts itself when the swap is done".to_string(),
            )
        } else if checked == 0 {
            (
                format!("v{ver}"),
                CARD2,
                MUTE,
                Stroke::new(1.0, BORDER),
                "asking github for the newest release".to_string(),
            )
        } else if !err.is_empty() {
            (
                format!("v{ver}  github?"),
                CARD2,
                MUTE,
                Stroke::new(1.0, BORDER),
                format!("last check failed: {} (click to try again)", short(err, 140)),
            )
        } else {
            (
                format!("v{ver}  latest"),
                CARD2,
                OK,
                Stroke::new(1.0, BORDER),
                format!("newest release is {latest}, checked {} ago (click to check again)", ago(checked)),
            )
        };
        let btn = egui::Button::new(RichText::new(text).size(11.5).strong().color(col)).fill(fill).stroke(stroke);
        let resp = ui.add(btn).on_hover_text(hover);
        if resp.clicked() {
            let _ = tx.send(Cmd::Update);
        }
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
    }

    /// A secondary button whose text really dims when it cannot be pressed. The theme used to
    /// override every text colour, which left busy buttons looking live.
    fn act(ui: &mut egui::Ui, enabled: bool, label: &str, size: f32) -> egui::Response {
        let text = RichText::new(label).size(size).color(if enabled { TEXT } else { DISABLED });
        let btn = egui::Button::new(text)
            .fill(if enabled { Color32::from_rgb(28, 32, 39) } else { Color32::from_rgb(19, 22, 27) })
            .stroke(Stroke::new(1.0, if enabled { BORDER } else { Color32::from_rgb(26, 30, 37) }));
        ui.add_enabled(enabled, btn)
    }

    /// Inline copy action with a short confirmation, for the endpoint and for exit ips.
    fn copy_chip(ui: &mut egui::Ui, text: &str, label: &str, key: &str, copied: &mut Option<(String, f64)>) {
        let btn = egui::Button::new(RichText::new(label).size(10.5).color(MUTE)).frame(false);
        if ui.add(btn).on_hover_text("copy").clicked() {
            ui.ctx().copy_text(text.to_string());
            *copied = Some((key.to_string(), now() as f64));
        }
        if copied.as_ref().map(|(k, t)| k == key && now() as f64 - t < 1.6).unwrap_or(false) {
            ui.label(RichText::new("copied").size(10.5).color(OK));
        }
    }

    /// Fixed-size card: exact allocation, painted background, child ui for the text, so a
    /// long caption can never stretch the row or shove the neighbours around.
    fn stat_card(ui: &mut egui::Ui, width: f32, label: &str, value: String, color: Color32, sub: &str) {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 78.0), egui::Sense::hover());
        ui.painter()
            .rect(rect, CornerRadius::same(12), CARD, Stroke::new(1.0, BORDER), egui::StrokeKind::Inside);
        let mut inner = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect.shrink(14.0))
                .layout(Layout::top_down(Align::LEFT)),
        );
        inner.spacing_mut().item_spacing.y = 2.0;
        inner.label(RichText::new(label.to_uppercase()).size(10.0).color(MUTE));
        inner.label(RichText::new(value).size(22.0).strong().color(color));
        inner.label(RichText::new(sub).size(10.5).color(MUTE));
    }

    fn row(ui: &mut egui::Ui, widths: &[f32], cells: Vec<(String, Color32, bool)>) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            for (i, (text, color, mono)) in cells.into_iter().enumerate() {
                let w = widths.get(i).copied().unwrap_or(80.0);
                ui.allocate_ui_with_layout(egui::vec2(w, 16.0), Layout::left_to_right(Align::Center), |ui| {
                    let mut rt = RichText::new(text).size(12.5).color(color);
                    if mono {
                        rt = rt.monospace();
                    }
                    ui.label(rt);
                });
            }
        });
    }

    struct Win {
        shared: Arc<Mutex<Shared>>,
        tx: Sender<Cmd>,
        tab: Tab,
        copied: Option<(String, f64)>,
        /// Where a client points at, shown verbatim in the top strip.
        endpoint: String,
        /// Tag the user hid the "new build" strip for. The header chip still offers it.
        dismissed_update: Option<String>,
    }

    impl eframe::App for Win {
        fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
            let ctx = ui.ctx().clone();
            ctx.request_repaint_after(Duration::from_millis(200));
            let time = ctx.input(|i| i.time) as f32;
            let (state, err, ok_at, hop_busy, warp_step) = {
                let s = self.shared.lock().unwrap();
                (s.state.clone(), s.err.clone(), s.ok_at, s.hop_busy, s.warp_step.clone())
            };
            let tx = self.tx.clone();

            // alt+1..4 jumps between tabs, so the window is usable without the mouse.
            if ctx.input(|i| i.modifiers.alt) {
                for (key, tab) in [
                    (egui::Key::Num1, Tab::Live),
                    (egui::Key::Num2, Tab::Usage),
                    (egui::Key::Num3, Tab::Ip),
                    (egui::Key::Num4, Tab::Warp),
                ] {
                    if ctx.input(|i| i.key_pressed(key)) {
                        self.tab = tab;
                    }
                }
            }

            let st = state.as_ref().and_then(|v| v.get("stats").cloned()).unwrap_or(Value::Null);
            let hop = state.as_ref().and_then(|v| v.get("hop").cloned()).unwrap_or(Value::Null);
            let requests = num(&st, "requests");
            let rate = if requests > 0.0 { num(&st, "ok") / requests * 100.0 } else { 0.0 };
            let hop_running = hop_busy || hop.get("running").and_then(Value::as_bool).unwrap_or(false);
            let hop_started = hop.get("started").and_then(Value::as_i64).unwrap_or(0);
            let hop_elapsed = if hop_running && hop_started > 0 { (now() - hop_started).max(0) } else { 0 };

            let update = state.as_ref().and_then(|v| v.get("update")).cloned().unwrap_or(Value::Null);
            let up_ready = update.get("available").and_then(Value::as_bool).unwrap_or(false);
            let up_state = update.get("state").and_then(Value::as_str).unwrap_or("").to_string();
            let up_latest = update.get("latest").and_then(Value::as_str).unwrap_or("").to_string();
            let ver = state
                .as_ref()
                .and_then(|v| v.get("version"))
                .and_then(Value::as_str)
                .unwrap_or(env!("CARGO_PKG_VERSION"))
                .to_string();
            let stale = state.is_some() && !err.is_empty();
            let stale_age = if stale { (now() - ok_at).max(0) } else { 0 };

            // Header: brand, tabs, then the two actions that matter. Everything that used to
            // crowd this row (subtitle, exit ip, hop step) moved to the strip below, so nothing
            // clips at the 980px minimum width.
            egui::Panel::top("head").show(ui, |ui| {
                let narrow = ui.available_width() < 1080.0;
                ui.add_space(9.0);
                ui.horizontal(|ui| {
                    ui.add_space(12.0);
                    dot(ui, if stale { LIMIT } else if state.is_some() { OK } else { FAIL }, time);
                    ui.label(RichText::new("xyntate").size(18.0).strong().color(TEXT));
                    if !narrow {
                        ui.label(RichText::new("auto failover").size(10.5).color(MUTE));
                    }
                    ui.add_space(if narrow { 8.0 } else { 18.0 });
                    for (i, (tab, name)) in [
                        (Tab::Live, "Overview"),
                        (Tab::Usage, "Usage"),
                        (Tab::Ip, "IP"),
                        (Tab::Warp, "WARP"),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        let on = self.tab == tab;
                        let text = RichText::new(name).size(13.0).color(if on { TEXT } else { MUTE });
                        let r = ui
                            .add(egui::Button::new(text).fill(Color32::TRANSPARENT).stroke(Stroke::NONE))
                            .on_hover_text(format!("alt+{}", i + 1));
                        if r.clicked() {
                            self.tab = tab;
                        }
                        if r.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if on {
                            ui.painter().rect_filled(
                                egui::Rect::from_min_max(
                                    egui::pos2(r.rect.left() + 2.0, r.rect.bottom() - 1.0),
                                    egui::pos2(r.rect.right() - 2.0, r.rect.bottom()),
                                ),
                                CornerRadius::same(1),
                                ACCENT,
                            );
                        }
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add_space(12.0);
                        version_chip(ui, &update, &ver, &tx);
                        ui.add_space(6.0);
                        let label = if hop_running { format!("Changing  {}s", hop_elapsed) } else { "Change IP".to_string() };
                        let btn = egui::Button::new(
                            RichText::new(label).size(12.5).strong().color(if hop_running { DISABLED } else { BG }),
                        )
                        .fill(if hop_running { ACCENT.gamma_multiply(0.16) } else { ACCENT })
                        .stroke(Stroke::NONE);
                        if ui
                            .add_enabled(!hop_running, btn)
                            .on_hover_text("rotate the cloudflare warp exit ip now")
                            .clicked()
                        {
                            let _ = tx.send(Cmd::Hop);
                        }
                        ui.add_space(6.0);
                        support_button(ui);
                    });
                });
                ui.add_space(9.0);
            });

            // A new build gets its own line, not a corner hint: it is the one thing a user
            // must not miss, and it carries both the version pair and the action.
            if (up_ready && self.dismissed_update.as_deref() != Some(up_latest.as_str())) || !up_state.is_empty() {
                let mut later = false;
                egui::Panel::top("updatebar").show(ui, |ui| {
                    Frame::NONE.fill(LIMIT.gamma_multiply(0.10)).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.add_space(12.0);
                            if up_state.is_empty() {
                                ui.label(RichText::new("build on github").size(11.5).strong().color(LIMIT));
                                ui.label(RichText::new(format!("{up_latest} is out, you run v{ver}")).size(11.5).color(TEXT));
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.add_space(12.0);
                                    let go = egui::Button::new(RichText::new("Download & restart").size(11.5).strong().color(BG))
                                        .fill(LIMIT)
                                        .stroke(Stroke::NONE);
                                    if ui
                                        .add(go)
                                        .on_hover_text("replace this exe with the published one, keep the old copy as xyntate.old.exe")
                                        .clicked()
                                    {
                                        let _ = tx.send(Cmd::Update);
                                    }
                                    ui.add_space(4.0);
                                    if ui
                                        .add(egui::Button::new(RichText::new("Later").size(11.5).color(MUTE)).frame(false))
                                        .clicked()
                                    {
                                        later = true;
                                    }
                                });
                            } else {
                                ui.label(RichText::new(format!("installing {up_latest}")).size(11.5).strong().color(LIMIT));
                                ui.label(RichText::new("proxy restarts itself, this window reconnects").size(11.5).color(DIM));
                                pulse(ui, LIMIT, 120.0, time);
                            }
                        });
                        ui.add_space(6.0);
                    });
                });
                if later {
                    self.dismissed_update = Some(up_latest.clone());
                }
            }

            // One strip for the things a client needs: the endpoint you point at, and the
            // live exit. It replaced the 10.5px footer hint nobody could copy.
            egui::Panel::top("bar").exact_size(32.0).show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.add_space(12.0);
                    ui.label(RichText::new("API URL").size(10.0).color(MUTE));
                    ui.label(RichText::new(self.endpoint.clone()).monospace().size(11.5).color(ACCENT));
                    copy_chip(ui, &self.endpoint, "copy", "endpoint", &mut self.copied);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add_space(12.0);
                        if hop_running {
                            let step = hop.get("step").and_then(Value::as_str).unwrap_or("starting");
                            ui.label(RichText::new(format!("{}  {}s", short(step, 26), hop_elapsed)).size(11.0).color(LIMIT));
                            pulse(ui, LIMIT, 110.0, time);
                        } else if let Some(v) = state.as_ref() {
                            let warp = v.get("warp").and_then(Value::as_str).unwrap_or("");
                            let on = crate::warp_is_connected(warp);
                            pill(ui, if on { "WARP ON" } else { "WARP OFF" }, if on { OK } else { FAIL });
                            let ip = v.get("egress").and_then(Value::as_str).unwrap_or("");
                            if !ip.is_empty() {
                                ui.label(RichText::new(ip).monospace().size(11.5).color(ACCENT));
                            }
                            if stale {
                                pill(ui, &format!("reconnecting  {}", ago(stale_age)), LIMIT);
                            }
                        } else {
                            pill(ui, "proxy offline", FAIL);
                            if ui.button(RichText::new("Start proxy").size(11.5)).clicked() {
                                let _ = tx.send(Cmd::StartProxy);
                            }
                        }
                    });
                });
            });

            egui::Panel::top("stats").show(ui, |ui| {
                let w = ((ui.available_width() - 60.0) / 4.0).max(150.0);
                ui.horizontal(|ui| {
                    ui.add_space(12.0);
                    ui.spacing_mut().item_spacing.x = 12.0;
                    let r = ctx.animate_value_with_time(egui::Id::unique("n_req"), requests as f32, 0.4);
                    let l = ctx.animate_value_with_time(egui::Id::unique("n_lim"), num(&st, "limits") as f32, 0.4);
                    let h = ctx.animate_value_with_time(egui::Id::unique("n_hop"), num(&st, "hops") as f32, 0.4);
                    let pin = ctx.animate_value_with_time(egui::Id::unique("n_in"), num(&st, "prompt") as f32, 0.4);
                    let pout = ctx.animate_value_with_time(egui::Id::unique("n_out"), num(&st, "completion") as f32, 0.4);
                    stat_card(ui, w, "requests", human(r as f64), TEXT, &format!("{:.0}% ok", rate));
                    stat_card(ui, w, "limits bypassed", human(l as f64), LIMIT, "auto retried");
                    stat_card(ui, w, "ip changes", human(h as f64), ACCENT, "via WARP");
                    stat_card(ui, w, "tokens", format!("{} → {}", human(pin as f64), human(pout as f64)), OK, "in → out");
                });
                ui.add_space(12.0);
            });

            egui::Panel::bottom("foot").exact_size(24.0).show(ui, |ui| {
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    ui.add_space(12.0);
                    ui.label(RichText::new(self.endpoint.trim_start_matches("http://").to_string()).monospace().size(10.5).color(MUTE));
                    ui.label(RichText::new("·").size(10.5).color(MUTE));
                    ui.label(RichText::new(format!("pool {} models", state.as_ref().and_then(|v| v.get("pool")).and_then(Value::as_array).map(|a| a.len()).unwrap_or(0))).size(10.5).color(MUTE));
                    ui.label(RichText::new("·").size(10.5).color(MUTE));
                    ui.label(RichText::new(if hop_running { "rotating ip…".to_string() } else { format!("last {}", ago(state.as_ref().and_then(|v| v.get("lastHop").and_then(|h| h.get("at")).and_then(Value::as_i64)).unwrap_or(0))) }).size(10.5).color(if hop_running { LIMIT } else { MUTE }));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add_space(12.0);
                        let up = state.as_ref().map(|v| num(v, "uptime")).unwrap_or(0.0);
                        ui.label(RichText::new(format!("up {}", dur(up))).size(10.5).color(MUTE));
                    });
                });
            });

            match self.tab {
                Tab::Live => {
                    if let Some(v) = &state {
                        egui::Panel::right("side").exact_size(330.0).show(ui, |ui| {
                            ui.add_space(10.0);
                            ui.horizontal(|ui| {
                                ui.add_space(12.0);
                                ui.vertical(|ui| {
                                    ui.set_width(296.0);
                                    router_feed(ui, v, time);
                                    ui.add_space(10.0);
                                    ip_cards(ui, v);
                                });
                            });
                        });
                    }
                    egui::CentralPanel::default().show(ui, |ui| {
                        traffic(ui, &state, time);
                    });
                }
                Tab::Usage => {
                    egui::CentralPanel::default().show(ui, |ui| {
                        usage(ui, &state, time);
                    });
                }
                Tab::Ip => {
                    egui::CentralPanel::default().show(ui, |ui| {
                        ip_page(ui, &state, &tx, &warp_step, time, &mut self.copied, &self.endpoint);
                    });
                }
                Tab::Warp => {
                    egui::CentralPanel::default().show(ui, |ui| {
                        warp(ui, &state, &tx, &warp_step, time, &self.endpoint);
                    });
                }
            }
        }
    }

    /// Live rows straight out of 9router's database, so traffic that never touches the
    /// proxy (pi, a direct opencode) still shows up here within two seconds.
    fn router_feed(ui: &mut egui::Ui, v: &Value, _time: f32) {
        cap(ui, "9router usage · live");
        ui.add_space(4.0);
        card(ui, |ui| {
            let router = v.get("router").cloned().unwrap_or(Value::Null);
            if let Some(e) = router.get("error").and_then(Value::as_str) {
                ui.label(RichText::new(short(e, 40)).size(11.5).color(FAIL));
                return;
            }
            let t = router.get("totals").cloned().unwrap_or(Value::Null);
            ui.horizontal(|ui| {
                ui.label(RichText::new(human(num(&t, "requests"))).size(19.0).strong());
                ui.label(RichText::new("req / 24h").size(11.0).color(MUTE));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new(format!("${:.4}", num(&t, "cost"))).size(13.0).color(OK));
                });
            });
            ui.label(
                RichText::new(format!("{} in / {} out", human(num(&t, "prompt")), human(num(&t, "completion"))))
                    .size(11.0)
                    .color(DIM),
            );
            ui.add_space(8.0);
            let recent = router.get("recent").and_then(Value::as_array).cloned().unwrap_or_default();
            if recent.is_empty() {
                ui.label(RichText::new("no usage rows yet").size(11.5).color(MUTE));
            }
            for (i, r) in recent.iter().take(7).enumerate() {
                let at = r.get("at").and_then(Value::as_i64).unwrap_or(0);
                let model = r.get("model").and_then(Value::as_str).unwrap_or("");
                let fresh = i == 0 && now() - at < 3;
                let color = if fresh { OK } else { DIM };
                ui.horizontal(|ui| {
                    ui.label(RichText::new(ago(at)).size(10.5).color(MUTE));
                    ui.label(RichText::new(short(model, 24)).size(11.0).color(color));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!(
                                "{} · {}→{}",
                                format!("${:.4}", num(r, "cost")),
                                human(num(r, "prompt")),
                                human(num(r, "completion"))
                            ))
                            .size(10.5)
                            .color(MUTE),
                        );
                    });
                });
            }
        });
    }

    fn ip_cards(ui: &mut egui::Ui, v: &Value) {
        cap(ui, "usage per ip");
        ui.add_space(4.0);
        card(ui, |ui| {
            let mut ips: Vec<&Value> = v.get("ips").and_then(Value::as_array).map(|a| a.iter().collect()).unwrap_or_default();
            ips.sort_by_key(|x| -(num(x, "requests") as i64));
            let cur = v.get("egress").and_then(Value::as_str).unwrap_or("");
            if ips.is_empty() {
                ui.label(RichText::new("no traffic yet").size(12.0).color(MUTE));
            }
            for ip in ips.iter().take(4) {
                let addr = ip.get("ip").and_then(Value::as_str).unwrap_or("");
                let here = !cur.is_empty() && addr == cur;
                ui.horizontal(|ui| {
                    if here {
                        dot(ui, ACCENT, 0.0);
                    }
                    ui.label(RichText::new(ip_short(addr)).monospace().size(12.0).color(if here { ACCENT } else { TEXT }));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("{} tok", human(num(ip, "prompt") + num(ip, "completion"))))
                                .size(11.0)
                                .color(MUTE),
                        );
                    });
                });
                ui.label(
                    RichText::new(format!(
                        "{} req · {} limit · {} hop · last {} ago",
                        human(num(ip, "requests")),
                        human(num(ip, "limits")),
                        human(num(ip, "hops")),
                        ago(ip.get("last").and_then(Value::as_i64).unwrap_or(0))
                    ))
                    .size(11.0)
                    .color(DIM),
                );
                let since = num(ip, "sinceLimit");
                let best = num(ip, "bestBurn");
                let used = if best > 0.0 { (since / best) as f32 } else { 0.0 };
                ui.add_space(3.0);
                bar(ui, used.min(1.0), if used >= 0.99 { LIMIT } else { OK }, 250.0);
                ui.label(RichText::new(burn_text(since, best, num(ip, "limitAt"))).size(10.5).color(MUTE));
                ui.add_space(6.0);
            }
        });
    }

    fn traffic(ui: &mut egui::Ui, state: &Option<Value>, _time: f32) {
        ui.add_space(10.0);
        let events = state.as_ref().and_then(|v| v.get("events")).and_then(Value::as_array).cloned().unwrap_or_default();
        let widths = [62.0f32, 196.0, 54.0, 54.0, 70.0, 52.0, 44.0];

        ui.horizontal(|ui| {
            ui.add_space(12.0);
            ui.label(RichText::new("LIVE TRAFFIC").size(11.0).strong().color(TEXT));
            let sub = if events.len() > 200 {
                format!("newest 200 of {} events", events.len())
            } else {
                format!("{} events, newest first", events.len())
            };
            ui.label(RichText::new(sub).size(11.0).color(MUTE));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_space(12.0);
                if !events.is_empty() {
                    let ok = events
                        .iter()
                        .filter(|e| e.get("kind").and_then(Value::as_str).unwrap_or("ok") == "ok")
                        .count();
                    ui.label(RichText::new(format!("{} ok / {} limited or failed", ok, events.len() - ok)).size(10.5).color(MUTE));
                }
            });
        });
        ui.add_space(6.0);

        ui.horizontal(|ui| {
            ui.add_space(12.0);
            let head = vec![
                ("time".to_string(), MUTE, false),
                ("model".to_string(), MUTE, false),
                ("in".to_string(), MUTE, false),
                ("out".to_string(), MUTE, false),
                ("result".to_string(), MUTE, false),
                ("took".to_string(), MUTE, false),
                ("ago".to_string(), MUTE, false),
            ];
            row(ui, &widths, head);
        });
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            ui.separator();
        });
        ui.add_space(2.0);

        if events.is_empty() {
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.add_space(12.0);
                ui.label(RichText::new("waiting for traffic - send a prompt").size(12.5).color(MUTE));
            });
            return;
        }

        // Fixed row height plus show_rows: only the visible slice is laid out, so a long
        // session no longer rebuilds hundreds of rows on every frame.
        let rows = events.len().min(200);
        const ROW: f32 = 24.0;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show_rows(ui, ROW, rows, |ui, range| {
            for i in range {
                let e = &events[i];
                let kind = e.get("kind").and_then(Value::as_str).unwrap_or("ok");
                let (color, status) = match kind {
                    "limit" => (LIMIT, "limit"),
                    "fail" => (FAIL, "failed"),
                    _ => (OK, "ok"),
                };
                let t = e.get("t").and_then(Value::as_i64).unwrap_or(0);
                let age = (now() - t).max(0);
                let tint = if age < 2 {
                    color.gamma_multiply(0.20)
                } else if age < 6 {
                    color.gamma_multiply(0.09)
                } else if i % 2 == 1 {
                    Color32::from_rgb(24, 27, 33)
                } else {
                    Color32::TRANSPARENT
                };
                let model = e.get("model").and_then(Value::as_str).unwrap_or("");
                let note = e.get("note").and_then(Value::as_str).unwrap_or("");
                let model_cell = if note.is_empty() {
                    short(model, 30)
                } else {
                    format!("{}  {}", short(model, 22), short(note, 8))
                };
                let cells = vec![
                    (clock(t), MUTE, true),
                    (model_cell, TEXT, true),
                    (human(num(e, "prompt")), DIM, false),
                    (human(num(e, "completion")), DIM, false),
                    (status.to_string(), color, false),
                    (format!("{:.1}s", num(e, "ms") / 1000.0), MUTE, false),
                    (ago(t), MUTE, false),
                ];
                let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), ROW), egui::Sense::hover());
                if tint != Color32::TRANSPARENT {
                    ui.painter().rect_filled(rect.shrink2(egui::vec2(0.0, 1.0)), CornerRadius::same(6), tint);
                }
                if !note.is_empty() || !model.is_empty() {
                    let tip = if note.is_empty() { model.to_string() } else { format!("{model}\n{note}") };
                    let _ = resp.on_hover_text(tip);
                }
                let mut inner = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(rect.shrink2(egui::vec2(10.0, 4.0)))
                        .layout(Layout::left_to_right(Align::Center)),
                );
                row(&mut inner, &widths, cells);
            }
        });
    }

    fn usage(ui: &mut egui::Ui, state: &Option<Value>, time: f32) {
        let Some(v) = state else {
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.add_space(12.0);
                ui.label(RichText::new("proxy offline").size(13.0).color(FAIL));
            });
            return;
        };
        let router = v.get("router").cloned().unwrap_or(Value::Null);
        let t = router.get("totals").cloned().unwrap_or(Value::Null);

        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            ui.label(RichText::new("INFO USAGE").size(11.0).strong());
            ui.label(RichText::new("9router database · rolling 24h").size(11.0).color(MUTE));
            dot(ui, OK, time);
        });
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            let w = ((ui.available_width() - 48.0) / 3.0).max(150.0);
            ui.spacing_mut().item_spacing.x = 12.0;
            stat_card(ui, w, "requests 24h", human(num(&t, "requests")), TEXT, "every provider 9router saw");
            stat_card(ui, w, "tokens 24h", format!("{} → {}", human(num(&t, "prompt")), human(num(&t, "completion"))), OK, "in → out");
            stat_card(ui, w, "cost 24h", format!("${:.4}", num(&t, "cost")), ACCENT, "9router accounting");
        });
        ui.add_space(12.0);

        let full = ui.available_width() - 24.0;
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            ui.vertical(|ui| {
                ui.set_width(full * 0.56);
                cap(ui, "quota burn · per ip");
                ui.add_space(4.0);
                card(ui, |ui| {
                    ui.label(RichText::new("answers an ip served before it hit a limit again — ~ is the most we have watched, not the provider's cap").size(10.5).color(MUTE));
                    ui.add_space(6.0);
                    let mut ips: Vec<&Value> = v.get("ips").and_then(Value::as_array).map(|a| a.iter().collect()).unwrap_or_default();
                    ips.sort_by_key(|x| -(num(x, "limitAt") as i64));
                    if ips.is_empty() {
                        ui.label(RichText::new("no traffic yet").size(12.0).color(MUTE));
                    }
                    for ip in ips.iter().take(6) {
                        let addr = ip.get("ip").and_then(Value::as_str).unwrap_or("");
                        let since = num(ip, "sinceLimit");
                        let best = num(ip, "bestBurn");
                        let used = if best > 0.0 { (since / best) as f32 } else { 0.0 };
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(ip_short(addr)).monospace().size(11.5).color(TEXT));
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(RichText::new(burn_text(since, best, num(ip, "limitAt"))).size(10.5).color(if used >= 0.99 { LIMIT } else { MUTE }));
                            });
                        });
                        bar(ui, used.min(1.0), if used >= 0.99 { LIMIT } else { OK }, 340.0);
                        let lm = ip.get("limitModel").and_then(Value::as_str).unwrap_or("");
                        let hit = num(ip, "limitAt");
                        let tail = if hit > 0.0 {
                            format!(" · last limit {} ago · {}", ago(hit as i64), short(lm, 30))
                        } else {
                            String::new()
                        };
                        ui.label(
                            RichText::new(format!(
                                "{} req · {} limit · {} hop{}",
                                human(num(ip, "requests")),
                                human(num(ip, "limits")),
                                human(num(ip, "hops")),
                                tail
                            ))
                            .size(10.0)
                            .color(MUTE),
                        );
                        ui.add_space(5.0);
                    }
                });
                ui.add_space(10.0);
                cap(ui, "by model · 24h");
                ui.add_space(4.0);
                card(ui, |ui| {
                    let models = router.get("byModel").and_then(Value::as_array).cloned().unwrap_or_default();
                    if models.is_empty() {
                        ui.label(RichText::new("no usage yet").size(12.0).color(MUTE));
                    }
                    let max = models.iter().map(|m| num(m, "requests")).fold(1.0, f64::max) as f32;
                    let widths = [150.0f32, 46.0, 56.0, 56.0, 60.0];
                    row(ui, &widths, vec![("model".into(), MUTE, false), ("req".into(), MUTE, false), ("in".into(), MUTE, false), ("out".into(), MUTE, false), ("cost".into(), MUTE, false)]);
                    ui.add_space(2.0);
                    for m in models.iter().take(9) {
                        let name = m.get("model").and_then(Value::as_str).unwrap_or("");
                        let reqs = num(m, "requests");
                        let color = if m.get("provider").and_then(Value::as_str) == Some("opencode") { ACCENT } else { OK };
                        row(
                            ui,
                            &widths,
                            vec![
                                (short(name, 26), TEXT, false),
                                (human(reqs), DIM, false),
                                (human(num(m, "prompt")), DIM, false),
                                (human(num(m, "completion")), DIM, false),
                                (format!("${:.4}", num(m, "cost")), MUTE, false),
                            ],
                        );
                        bar(ui, reqs as f32 / max, color, 340.0);
                        ui.add_space(4.0);
                    }
                });
                ui.add_space(10.0);
                cap(ui, "last 7 days");
                ui.add_space(4.0);
                card(ui, |ui| {
                    let daily = router.get("daily").and_then(Value::as_array).cloned().unwrap_or_default();
                    let max = daily.iter().map(|d| num(d, "requests")).fold(1.0, f64::max) as f32;
                    for d in daily.iter().rev() {
                        let day = d.get("date").and_then(Value::as_str).unwrap_or("");
                        let reqs = num(d, "requests");
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(day).size(11.0).color(DIM));
                            ui.label(RichText::new(human(reqs)).size(11.0).color(TEXT));
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(RichText::new(format!("${:.4}", num(d, "cost"))).size(10.5).color(MUTE));
                            });
                        });
                        bar(ui, reqs as f32 / max, ACCENT, 300.0);
                        ui.add_space(3.0);
                    }
                });
            });

            ui.add_space(12.0);
            ui.vertical(|ui| {
                ui.set_width(full * 0.40);
                cap(ui, "latest requests · live");
                ui.add_space(4.0);
                card(ui, |ui| {
                    let recent = router.get("recent").and_then(Value::as_array).cloned().unwrap_or_default();
                    if recent.is_empty() {
                        ui.label(RichText::new("no usage rows yet").size(12.0).color(MUTE));
                    }
                    let widths = [52.0f32, 140.0, 46.0, 46.0, 54.0, 40.0];
                    row(ui, &widths, vec![("time".into(), MUTE, false), ("model".into(), MUTE, false), ("in".into(), MUTE, false), ("out".into(), MUTE, false), ("cost".into(), MUTE, false), ("ago".into(), MUTE, false)]);
                    ui.add_space(2.0);
                    for (i, r) in recent.iter().take(18).enumerate() {
                        let at = r.get("at").and_then(Value::as_i64).unwrap_or(0);
                        let fresh = i == 0 && now() - at < 3;
                        let model = r.get("model").and_then(Value::as_str).unwrap_or("");
                        let prov = r.get("provider").and_then(Value::as_str).unwrap_or("");
                        row(
                            ui,
                            &widths,
                            vec![
                                (clock(at), MUTE, true),
                                (short(model, 22), if fresh { OK } else { TEXT }, true),
                                (human(num(r, "prompt")), DIM, false),
                                (human(num(r, "completion")), DIM, false),
                                (format!("${:.4}", num(r, "cost")), MUTE, false),
                                (ago(at), MUTE, false),
                            ],
                        );
                        if !prov.is_empty() {
                            ui.label(RichText::new(prov).size(9.5).color(MUTE));
                        }
                        ui.add_space(2.0);
                    }
                });
            });
        });
        });
    }

    /// Where we leave from, and where we have been: the exit ip, the /64 the free limit is
    /// counted against, and every previous exit with what it cost.
    fn ip_page(ui: &mut egui::Ui, state: &Option<Value>, tx: &Sender<Cmd>, step: &str, time: f32, copied: &mut Option<(String, f64)>, endpoint: &str) {
        let Some(v) = state else {
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.add_space(12.0);
                ui.label(RichText::new(format!("proxy offline — nothing answers on {endpoint}")).size(13.0).color(FAIL));
            });
            return;
        };
        let trace = v.get("trace").cloned().unwrap_or(Value::Null);
        let ip = v.get("egress").and_then(Value::as_str).unwrap_or("").to_string();
        let block = trace.get("block").and_then(Value::as_str).unwrap_or("").to_string();
        let loc = trace.get("loc").and_then(Value::as_str).unwrap_or("").to_string();
        let colo = trace.get("colo").and_then(Value::as_str).unwrap_or("").to_string();
        let seen = trace.get("at").and_then(Value::as_i64).unwrap_or(0);
        let local = v.get("localIp").and_then(Value::as_str).unwrap_or("").to_string();
        let warp = v.get("warp").and_then(Value::as_str).unwrap_or("unknown").to_string();
        let on = crate::warp_is_connected(&warp);
        let installed = v.get("warpInstalled").and_then(Value::as_bool).unwrap_or(false);
        let hop = v.get("hop").cloned().unwrap_or(Value::Null);
        let busy = hop.get("running").and_then(Value::as_bool).unwrap_or(false);

        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.add_space(12.0);
                ui.label(RichText::new("YOUR EXIT IP").size(11.0).strong());
                dot(ui, if on { OK } else { FAIL }, time);
                ui.label(RichText::new("every request leaves from here · the free limit is counted per /64").size(11.0).color(MUTE));
            });
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                ui.add_space(12.0);
                ui.vertical(|ui| {
                    ui.set_width((ui.available_width() - 12.0).max(320.0));
                    card(ui, |ui| {
                        ui.label(
                            RichText::new(if ip.is_empty() { "no ip yet" } else { ip.as_str() })
                                .monospace()
                                .size(24.0)
                                .strong()
                                .color(if ip.is_empty() { MUTE } else { TEXT }),
                        );
                        ui.add_space(2.0);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(format!("block  {}", if block.is_empty() { "?" } else { block.as_str() })).monospace().size(12.0).color(ACCENT));
                            ui.label(RichText::new("·").size(12.0).color(MUTE));
                            ui.label(RichText::new(format!("{} · colo {}", if loc.is_empty() { "?" } else { loc.as_str() }, if colo.is_empty() { "?" } else { colo.as_str() })).size(12.0).color(DIM));
                            ui.label(RichText::new("·").size(12.0).color(MUTE));
                            ui.label(RichText::new(format!("lan {}", if local.is_empty() { "?" } else { local.as_str() })).monospace().size(11.5).color(MUTE));
                            ui.label(RichText::new("·").size(12.0).color(MUTE));
                            ui.label(RichText::new(format!("checked {} ago", ago(seen))).size(11.0).color(MUTE));
                        });
                        ui.add_space(12.0);
                        ui.horizontal(|ui| {
                            let label = if busy { "Rotating…".to_string() } else { "New exit".to_string() };
                            let btn = egui::Button::new(RichText::new(label).size(12.5).strong().color(if busy { DISABLED } else { BG }))
                                .fill(if busy { ACCENT.gamma_multiply(0.16) } else { ACCENT })
                                .stroke(Stroke::NONE);
                            if ui.add_enabled(!busy, btn).clicked() {
                                let _ = tx.send(Cmd::Hop);
                            }
                            if act(ui, installed && !on, "Connect WARP", 12.0).clicked() {
                                let _ = tx.send(Cmd::Warp("connect"));
                            }
                            if act(ui, installed && on, "Disconnect", 12.0).clicked() {
                                let _ = tx.send(Cmd::Warp("disconnect"));
                            }
                            if act(ui, installed, "Refresh", 12.0).clicked() {
                                let _ = tx.send(Cmd::Warp("status"));
                            }
                            if ip.is_empty() {
                                ui.label(RichText::new("no ip yet").size(10.5).color(MUTE));
                            } else {
                                copy_chip(ui, &ip, "Copy IP", "ip", copied);
                            }
                        });
                        if !step.is_empty() || busy {
                            ui.add_space(6.0);
                            let s = if !step.is_empty() { step.to_string() } else { hop.get("step").and_then(Value::as_str).unwrap_or("starting").to_string() };
                            ui.label(RichText::new(short(&s, 80)).size(11.0).color(if busy { LIMIT } else { DIM }));
                            if busy {
                                ui.add_space(4.0);
                                pulse(ui, LIMIT, (ui.available_width() - 4.0).max(120.0), time);
                            }
                        }
                    });
                });
            });

            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.add_space(12.0);
                ui.vertical(|ui| {
                    ui.set_width((ui.available_width() - 352.0).max(360.0));
                    cap(ui, "ip history");
                    ui.add_space(4.0);
                    card(ui, |ui| {
                        let widths = [224.0f32, 152.0, 44.0, 40.0, 60.0, 46.0, 54.0];
                        row(ui, &widths, vec![
                            ("ip".to_string(), MUTE, false),
                            ("block".to_string(), MUTE, false),
                            ("req".to_string(), MUTE, false),
                            ("lim".to_string(), MUTE, false),
                            ("tokens".to_string(), MUTE, false),
                            ("last".to_string(), MUTE, false),
                            ("state".to_string(), MUTE, false),
                        ]);
                        ui.add_space(3.0);
                        ui.separator();
                        let mut ips: Vec<&Value> = v.get("ips").and_then(Value::as_array).map(|a| a.iter().collect()).unwrap_or_default();
                        ips.sort_by_key(|x| -(x.get("last").and_then(Value::as_i64).unwrap_or(0)));
                        if ips.is_empty() {
                            ui.add_space(3.0);
                            ui.label(RichText::new("no traffic yet").size(12.0).color(MUTE));
                        }
                        for (i, u) in ips.iter().enumerate() {
                            let addr = u.get("ip").and_then(Value::as_str).unwrap_or("");
                            let here = !ip.is_empty() && addr == ip;
                            let burned = u.get("burned").and_then(Value::as_bool).unwrap_or(false);
                            let (state_text, color) = if here {
                                ("active", ACCENT)
                            } else if burned {
                                ("spent", LIMIT)
                            } else {
                                ("clean", OK)
                            };
                            let bg = if i % 2 == 1 { CARD2 } else { Color32::TRANSPARENT };
                            Frame::NONE.fill(bg).inner_margin(Margin::symmetric(0, 3)).show(ui, |ui| {
                                row(ui, &widths, vec![
                                    (short(addr, 30), if here { ACCENT } else { TEXT }, true),
                                    (short(u.get("block").and_then(Value::as_str).unwrap_or(""), 26), DIM, true),
                                    (human(num(u, "requests")), DIM, false),
                                    (human(num(u, "limits")), if num(u, "limits") > 0.0 { LIMIT } else { DIM }, false),
                                    (human(num(u, "prompt") + num(u, "completion")), DIM, false),
                                    (ago(u.get("last").and_then(Value::as_i64).unwrap_or(0)), MUTE, false),
                                    (state_text.to_string(), color, false),
                                ]);
                            });
                        }
                    });
                });
                ui.add_space(12.0);
                ui.vertical(|ui| {
                    ui.set_width(320.0);
                    ip_cards(ui, v);
                });
            });
            ui.add_space(12.0);
        });
    }

    fn warp(ui: &mut egui::Ui, state: &Option<Value>, tx: &Sender<Cmd>, step: &str, time: f32, endpoint: &str) {
        let Some(v) = state else {
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.add_space(12.0);
                ui.label(RichText::new(format!("proxy offline — start it from the header ({endpoint})")).size(13.0).color(FAIL));
            });
            return;
        };
        let installed = v.get("warpInstalled").and_then(Value::as_bool).unwrap_or(false);
        let cli = v.get("warpCli").and_then(Value::as_str).unwrap_or("");
        let status = v.get("warp").and_then(Value::as_str).unwrap_or("unknown").to_string();
        let ip = v.get("egress").and_then(Value::as_str).unwrap_or("");
        let job = v.get("warpJob").cloned().unwrap_or(Value::Null);
        let installing = job.get("running").and_then(Value::as_bool).unwrap_or(false);
        let job_step = job.get("step").and_then(Value::as_str).unwrap_or("");
        let on = crate::warp_is_connected(&status);
        let hop_busy = v.get("hop").and_then(|h| h.get("running")).and_then(Value::as_bool).unwrap_or(false);

        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            ui.label(RichText::new("CLOUDFLARE WARP").size(11.0).strong());
            dot(ui, if on { OK } else { FAIL }, time);
        });
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            ui.vertical(|ui| {
                ui.set_width(420.0);
                card(ui, |ui| {
                    ui.label(RichText::new(if on { "connected" } else { "not connected" }).size(20.0).strong().color(if on { OK } else { FAIL }));
                    ui.label(RichText::new(&status).size(11.5).color(DIM));
                    ui.add_space(6.0);
                    ui.label(RichText::new(format!("exit ip  {}", if ip.is_empty() { "unknown" } else { ip })).monospace().size(12.0).color(ACCENT));
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if act(ui, installed && !on, "Connect", 12.0).clicked() {
                            let _ = tx.send(Cmd::Warp("connect"));
                        }
                        if act(ui, installed && on, "Disconnect", 12.0).clicked() {
                            let _ = tx.send(Cmd::Warp("disconnect"));
                        }
                        if act(ui, installed && on, "Reconnect", 12.0)
                            .on_hover_text("drop and re-raise the tunnel, which usually hands out a new exit ip")
                            .clicked()
                        {
                            let _ = tx.send(Cmd::Warp("rotate"));
                        }
                        if act(ui, installed, "Refresh", 12.0).clicked() {
                            let _ = tx.send(Cmd::Warp("status"));
                        }

                        // A proxy hop is the button that actually changes the address the
                        // provider sees; keep it next to the raw tunnel controls.
                        if act(ui, installed && on && !hop_busy, "New exit", 12.0).clicked() {
                            let _ = tx.send(Cmd::Hop);
                        }
                    });
                    if !step.is_empty() {
                        ui.add_space(6.0);
                        ui.label(RichText::new(short(step, 70)).size(11.0).color(DIM));
                    }
                });

                ui.add_space(10.0);
                {
                    cap(ui, "client");
                    ui.add_space(4.0);
                    card(ui, |ui| {
                        if installing {
                            ui.label(RichText::new("installing cloudflare warp").size(14.0).strong().color(LIMIT));
                            ui.label(RichText::new(short(job_step, 70)).size(11.5).color(DIM));
                            bar(ui, 0.5, LIMIT, 380.0);
                        } else if installed {
                            ui.label(RichText::new("cloudflare warp detected").size(14.0).strong().color(OK));
                            ui.label(RichText::new(short(cli, 70)).monospace().size(11.0).color(MUTE));
                        } else {
                            ui.label(RichText::new("cloudflare warp is not installed").size(14.0).strong().color(FAIL));
                            ui.label(RichText::new("the proxy needs it for ip rotation").size(11.5).color(DIM));
                            ui.add_space(8.0);
                            if ui.button("Download & install").clicked() {
                                let _ = tx.send(Cmd::Warp("install"));
                            }
                        }
                    });
                }

                ui.add_space(10.0);
                cap(ui, "model pool");
                ui.add_space(4.0);
                card(ui, |ui| {
                    for m in v.get("pool").and_then(Value::as_array).map(|a| a.iter()).into_iter().flatten() {
                        ui.label(RichText::new(short(m.as_str().unwrap_or(""), 44)).monospace().size(11.5).color(DIM));
                    }
                });
            });
            ui.add_space(12.0);
            ui.vertical(|ui| {
                ui.set_width(340.0);
                cap(ui, "proxy");
                ui.add_space(4.0);
                card(ui, |ui| {
                    let cfg = v.get("config").cloned().unwrap_or(Value::Null);
                    for (k, val) in [
                        ("upstream", cfg.get("upstream").and_then(Value::as_str).unwrap_or("").to_string()),
                        ("max hops", cfg.get("maxHops").map(|x| x.to_string()).unwrap_or_default()),
                        ("hop gap", format!("{}s", cfg.get("hopGapMs").and_then(Value::as_f64).unwrap_or(0.0) / 1000.0)),
                        ("rotations per hop", cfg.get("hopTries").map(|x| x.to_string()).unwrap_or_default()),
                        ("spent exits today", v.get("burned").map(|x| x.to_string()).unwrap_or_default()),
                        ("shared spent list", v.get("turbo").map(|x| x.to_string()).unwrap_or_default()),
                    ] {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(k).size(11.0).color(MUTE));
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(RichText::new(val).size(11.0).color(DIM));
                            });
                        });
                    }
                });
            });
        });
    }
}

// ---------------------------------------------------------------- main

/// `xyntate.exe --ip`: the current exit without opening the window. Same plain-http trace
/// endpoint the proxy uses (this binary carries no TLS stack).
fn print_ip() {
    let cfg = load_config();
    let body = reqwest::blocking::get(&cfg.egress_url).ok().and_then(|r| r.text().ok()).unwrap_or_default();
    let field = |k: &str| -> String {
        body.lines()
            .filter_map(|l| l.split_once('='))
            .find(|(a, _)| a.trim() == k)
            .map(|(_, v)| v.trim().to_string())
            .unwrap_or_default()
    };
    let ip = field("ip");
    println!("exit ip   {}", if ip.is_empty() { "unknown" } else { ip.as_str() });
    println!("block     {}", block_key(&ip));
    println!("location  {} · colo {}", field("loc"), field("colo"));
    println!("warp      {}", if field("warp") == "on" { "on" } else { "off" });
    println!("lan       {}", local_ip());
}

fn main() {
    std::panic::set_hook(Box::new(|info| {
        use std::io::Write;
        let msg = info.to_string();
        log_line(&base_dir().join("xyntate.log").to_string_lossy(), &format!("PANIC {msg}"));
        let _ = std::io::stderr().write_all(format!("{msg}\n").as_bytes());
        if std::thread::current().name() == Some("main") {
            message_box("xyntate stopped", &msg);
        }
    }));
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--ip") {
        print_ip();
        return;
    }
    let headless = args.iter().any(|a| a == "--headless");
    if headless {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        rt.block_on(serve());
    } else {
        // A desktop user launches only the window, so it brings the proxy up itself when
        // nothing is serving the port yet, and backs off to polling when the autostart
        // headless copy already owns it.
        let cfg = load_config();
        let addr = format!("{}:{}", cfg.host, cfg.port);
        let busy = addr
            .parse()
            .ok()
            .map(|a| std::net::TcpStream::connect_timeout(&a, Duration::from_millis(300)).is_ok())
            .unwrap_or(false);
        if !busy {
            std::thread::spawn(|| {
                if let Ok(rt) = tokio::runtime::Builder::new_multi_thread().enable_all().build() {
                    rt.block_on(serve());
                }
            });
        }
        gui::run();
        if !busy {
            // The window held the only copy of the proxy. Closing it must not stop serving
            // clients, so hand the port to a detached headless copy once this process is gone.
            use std::os::windows::process::CommandExt;
            if let Ok(exe) = std::env::current_exe() {
                let exe = format!("\"{}\"", exe.to_string_lossy());
                let _ = std::process::Command::new("cmd")
                    .args(["/c", "timeout", "/t", "2", "/nobreak", ">nul", "&", "start", "", &exe, "--headless"])
                    .creation_flags(0x0800_0000)
                    .spawn();
            }
        }
    }
}

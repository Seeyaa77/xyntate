//! Where the other tools on this machine actually live.
//!
//! Every path here used to be a constant with one developer's home directory baked
//! in (`C:/Users/fakeg/AppData/Roaming/9router/db/data.sqlite`), so on any other
//! account the usage tab stayed empty and the log said "unable to open database
//! file". Resolution order is the same for each item:
//!
//!   1. `HOP_ROUTER_DB` / `HOP_WARP_CLI` / `HOP_TURBO_FILE` from the environment,
//!   2. the path in config.json, if it still exists (that is the manual override),
//!   3. the usual install locations, with `%APPDATA%`-style variables expanded,
//!   4. a shallow scan of the per-user folders for a directory with the right name.
//!
//! Nothing here writes: a path that cannot be found stays as it was, and the caller
//! reports that instead of failing silently.

use std::path::{Path, PathBuf};

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn home() -> PathBuf {
    env("USERPROFILE")
        .or_else(|| env("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// `%APPDATA%/9router/...` and `~/9router/...` -> a real path. An unknown variable is
/// left alone rather than dropped, so a typo shows up as a missing file, not a bad one.
pub fn expand(p: &str) -> String {
    let mut s = p.trim().to_string();
    if let Some(rest) = s.strip_prefix('~') {
        s = format!("{}{}", home().to_string_lossy(), rest);
    }
    let mut out = String::new();
    let mut rest = s.as_str();
    while let Some(open) = rest.find('%') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        match after.find('%') {
            Some(close) => {
                let var = &after[..close];
                match env(var) {
                    Some(v) => out.push_str(&v),
                    None => {
                        out.push('%');
                        out.push_str(var);
                        out.push('%');
                    }
                }
                rest = &after[close + 1..];
            }
            None => {
                // No closing `%`: keep the remainder verbatim, once, and stop.
                out.push_str(&rest[open..]);
                return out;
            }
        }
    }
    out.push_str(rest);
    out
}

/// A path from the config, but only if it names a file that is really there. The
/// shipped example still carries `C:/Users/<you>/...`, and that is not an answer.
pub fn existing(p: &str) -> Option<PathBuf> {
    if p.trim().is_empty() || p.contains('<') || p.contains("put-your") {
        return None;
    }
    let pb = PathBuf::from(expand(p));
    if pb.is_file() { Some(pb) } else { None }
}

fn roots() -> Vec<PathBuf> {
    let mut v = Vec::new();
    for k in ["APPDATA", "LOCALAPPDATA", "PROGRAMDATA", "PROGRAMFILES", "PROGRAMFILES(X86)"] {
        if let Some(p) = env(k) {
            v.push(PathBuf::from(p));
        }
    }
    v.push(home());
    v
}

/// Directories under `root` whose name contains `needle` (case-insensitive), searched
/// breadth-first to `depth`, deepest scan capped so a huge %APPDATA% stays cheap.
fn dirs_named(root: &Path, needle: &str, depth: usize) -> Vec<PathBuf> {
    let needle = needle.to_ascii_lowercase();
    let mut hits = Vec::new();
    let mut level = vec![root.to_path_buf()];
    for _ in 0..depth {
        let mut next = Vec::new();
        for dir in level {
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            for e in rd.flatten() {
                let path = e.path();
                if !path.is_dir() {
                    continue;
                }
                let name = e.file_name().to_string_lossy().to_ascii_lowercase();
                if name.contains(&needle) {
                    hits.push(path.clone());
                } else if next.len() < 4000 {
                    // node_modules trees are deep and mostly noise; skip the obvious ones.
                    if name != "node_modules" && name != "cache" && name != "caches" {
                        next.push(path);
                    }
                }
            }
        }
        level = next;
    }
    hits
}

/// First existing `leaf` inside any directory that looks like the product.
fn find_dir_leaf(root: &Path, needle: &str, leaf: &str) -> Option<PathBuf> {
    dirs_named(root, needle, 3).into_iter().map(|d| d.join(leaf)).find(|p| p.is_file())
}

fn first_file(list: Vec<String>) -> Option<PathBuf> {
    list.into_iter().find_map(|p| existing(&p))
}

/// 9router keeps `data.sqlite` beside its settings in `%APPDATA%\9router\db`, but the
/// layout has moved between versions, and a portable/global-npm install keeps it under
/// the package instead. Try the known shapes, then look for the folder by name.
pub fn router_db(hint: &str) -> String {
    if let Some(v) = env("HOP_ROUTER_DB") {
        if Path::new(&expand(&v)).is_file() {
            return expand(&v);
        }
    }
    if let Some(p) = existing(hint) {
        return p.to_string_lossy().to_string();
    }
    let mut cands = Vec::new();
    for var in ["APPDATA", "LOCALAPPDATA", "USERPROFILE"] {
        if let Some(base) = env(var) {
            for leaf in [
                "9router/db/data.sqlite",
                "9router/data.sqlite",
                "9router/data/db/data.sqlite",
                ".9router/db/data.sqlite",
                ".config/9router/db/data.sqlite",
                "npm/node_modules/9router/db/data.sqlite",
                "npm/node_modules/9router/data.sqlite",
            ] {
                cands.push(format!("{base}/{leaf}"));
            }
        }
    }
    if let Some(p) = first_file(cands) {
        return p.to_string_lossy().to_string();
    }
    for root in roots() {
        for leaf in ["db/data.sqlite", "data.sqlite", "data/db/data.sqlite"] {
            if let Some(p) = find_dir_leaf(&root, "9router", leaf) {
                return p.to_string_lossy().to_string();
            }
        }
    }
    String::new()
}

pub fn warp_cli(hint: &str) -> String {
    if let Some(v) = env("HOP_WARP_CLI") {
        if Path::new(&expand(&v)).is_file() {
            return expand(&v);
        }
    }
    if let Some(p) = existing(hint) {
        return p.to_string_lossy().to_string();
    }
    let mut cands = Vec::new();
    for var in ["PROGRAMFILES", "PROGRAMFILES(X86)", "LOCALAPPDATA"] {
        if let Some(base) = env(var) {
            for leaf in [
                "Cloudflare/Cloudflare WARP/warp-cli.exe",
                "Programs/Cloudflare/Cloudflare WARP/warp-cli.exe",
                "Cloudflare WARP/warp-cli.exe",
            ] {
                cands.push(format!("{base}/{leaf}"));
            }
        }
    }
    if let Some(p) = first_file(cands) {
        return p.to_string_lossy().to_string();
    }
    for root in roots() {
        if let Some(p) = find_dir_leaf(&root, "cloudflare warp", "warp-cli.exe") {
            return p.to_string_lossy().to_string();
        }
    }
    // Last resort: the bare name, so a warp-cli on PATH still works.
    if hint.trim().is_empty() { "warp-cli.exe".into() } else { hint.trim().to_string() }
}

/// openhop's Turbo list is optional: when it is missing the proxy just runs without
/// the shared spent-exit list, so an unfound path is kept as-is rather than guessed.
pub fn turbo_file(hint: &str) -> String {
    if let Some(v) = env("HOP_TURBO_FILE") {
        if Path::new(&expand(&v)).is_file() {
            return expand(&v);
        }
    }
    if let Some(p) = existing(hint) {
        return p.to_string_lossy().to_string();
    }
    let mut cands = Vec::new();
    for var in ["LOCALAPPDATA", "APPDATA", "USERPROFILE"] {
        if let Some(base) = env(var) {
            cands.push(format!("{base}/openhop/guard/turbo.json"));
            cands.push(format!("{base}/.openhop/guard/turbo.json"));
            cands.push(format!("{base}/openhop/turbo.json"));
        }
    }
    first_file(cands).map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|| hint.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_known_variables() {
        if let Some(appdata) = env("APPDATA") {
            let got = expand("%APPDATA%/9router/db/data.sqlite");
            assert!(got.starts_with(&appdata), "{got} should start with {appdata}");
            assert!(!got.contains('%'));
        }
    }

    #[test]
    fn keeps_unknown_variables_visible() {
        assert_eq!(expand("%NOT_A_REAL_VAR%/x"), "%NOT_A_REAL_VAR%/x");
    }

    #[test]
    fn unclosed_percent_is_not_duplicated() {
        assert_eq!(expand("abc%NOT_CLOSED"), "abc%NOT_CLOSED");
        assert_eq!(expand("C:/a%/b"), "C:/a%/b");
    }

    #[test]
    fn placeholders_are_not_paths() {
        assert!(existing("C:/Users/<you>/AppData/Roaming/9router/db/data.sqlite").is_none());
        assert!(existing("").is_none());
        assert!(existing("   ").is_none());
    }

    #[test]
    fn finds_a_file_that_exists() {
        let me = std::env::current_exe().unwrap();
        let p = me.to_string_lossy().to_string();
        assert_eq!(existing(&p).map(|x| x.to_string_lossy().to_string()), Some(p));
    }

    #[test]
    fn missing_hint_still_returns_something_usable() {
        // No assertion on the machine's layout: warp-cli may or may not be installed.
        let got = warp_cli("");
        assert!(!got.is_empty(), "warp_cli always names a command to try");
    }
}

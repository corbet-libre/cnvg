// SPDX-License-Identifier: LGPL-3.0-only WITH LGPL-3.0-linking-exception
//! Configuration: environment variables, optionally backed by a `KEY=VALUE` file.

use std::collections::HashMap;
use std::path::PathBuf;

/// Default for [`Config::timeout_secs`], approved for now (it stays configurable). MOTIS's own routing timeout
/// is 90 s, so this is shorter than the engine's.
pub const DEFAULT_TIMEOUT_SECS: u64 = 60;

/// Default for [`Config::cache_mem_bytes`]: 64 MiB of page cache for the store.
pub const DEFAULT_CACHE_MEM_BYTES: usize = 64 << 20;

/// Public default for [`Config::google_cache_ttl_secs`]: 30 days. Operators set their own value.
pub const DEFAULT_GOOGLE_CACHE_TTL_SECS: u64 = 30 * 24 * 3600;

const KEYS: [&str; 13] = [
    "CNVG_MOTIS_URL",
    "CNVG_LISTEN",
    "CNVG_GOOGLE_KEY_FILE",
    "CNVG_TOKEN_FILE",
    "CNVG_AUTH",
    "CNVG_TIMEOUT_SECS",
    "CNVG_CACHE_PATH",
    "CNVG_SERVING_PATH",
    "CNVG_MANIFEST_PATH",
    "CNVG_GOOGLE_CACHE_TTL",
    "CNVG_GOOGLE_NO_STORE",
    "CNVG_GOOGLE_ROUTES",
    "CNVG_CACHE_MEM_BYTES",
];

/// Everything cnvg needs at runtime. Secrets are file paths, never values.
#[derive(Clone, Debug)]
pub struct Config {
    /// Base URL of the MOTIS server, without a trailing slash.
    pub motis_url: String,
    /// Address to listen on, `host:port`.
    pub listen: String,
    /// File holding the Google API key. `None` disables the Google fallback.
    pub google_key_file: Option<PathBuf>,
    /// File holding accepted bearer tokens, one per line. `None` disables authentication.
    pub token_file: Option<PathBuf>,
    /// Timeout for every call to MOTIS and Google, in seconds. A timeout answers 504.
    pub timeout_secs: u64,
    /// Path of the persistent cache (an embedded database file). `None` disables caching altogether.
    pub cache_path: Option<PathBuf>,
    /// The file nixgeo's `nixgeo-serve` writes once MOTIS answers: `{"data_version", "bundle", "started_at"}`.
    /// `data_version` is the version MOTIS answers are cached under, re-read when the file changes. Without it
    /// MOTIS answers are not cached (the version is unknown).
    pub serving_path: Option<PathBuf>,
    /// The bundle manifest to read the timetable window and gap days from. Defaults to `<bundle>/manifest.json`
    /// of the serving file. Without a window, plan times are never shifted.
    pub manifest_path: Option<PathBuf>,
    /// How long a cached Google answer lives, in seconds. Operators set this and comply with their
    /// provider's terms; the public default is 30 days.
    pub google_cache_ttl_secs: u64,
    /// Send `Cache-Control: no-store` on Google answers. Off by default.
    pub google_no_store: bool,
    /// Call the Google Routes API for route misses. Off by default: with it off, route misses go straight to
    /// the MOTIS variants. The geocode fallback does not depend on it.
    pub google_routes: bool,
    /// Page cache the store may keep in memory, in bytes.
    pub cache_mem_bytes: usize,
    /// Google Routes API endpoint (tests point this at a fake).
    pub google_routes_url: String,
    /// Google Geocoding API endpoint (tests point this at a fake).
    pub google_geocode_url: String,
}

impl Config {
    /// A configuration with defaults and the given MOTIS URL (no authentication, no Google).
    pub fn new(motis_url: &str) -> Self {
        Config {
            motis_url: motis_url.trim_end_matches('/').to_string(),
            listen: "127.0.0.1:8081".into(),
            google_key_file: None,
            token_file: None,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            cache_path: None,
            serving_path: None,
            manifest_path: None,
            google_cache_ttl_secs: DEFAULT_GOOGLE_CACHE_TTL_SECS,
            google_no_store: false,
            google_routes: false,
            cache_mem_bytes: DEFAULT_CACHE_MEM_BYTES,
            google_routes_url: "https://routes.googleapis.com/directions/v2:computeRoutes".into(),
            google_geocode_url: "https://maps.googleapis.com/maps/api/geocode/json".into(),
        }
    }

    /// Reads the file named by `CNVG_CONFIG` (if set), then lets the environment override it.
    pub fn load() -> Result<Self, String> {
        let mut vars: HashMap<String, String> = HashMap::new();
        if let Ok(path) = std::env::var("CNVG_CONFIG") {
            let text =
                std::fs::read_to_string(&path).map_err(|e| format!("config file {path}: {e}"))?;
            vars.extend(parse_file(&text));
        }
        for key in KEYS {
            if let Ok(v) = std::env::var(key) {
                vars.insert(key.into(), v);
            }
        }
        Self::from_vars(&vars)
    }

    /// Builds the configuration from collected variables. Fails closed:
    ///
    /// - a variable that is set but empty is an error (an unrendered template must not switch a feature off);
    /// - authentication needs `CNVG_TOKEN_FILE`, or the explicit opt-out `CNVG_AUTH=off`;
    /// - Google needs authentication, so nobody can spend its quota anonymously.
    pub fn from_vars(vars: &HashMap<String, String>) -> Result<Self, String> {
        for k in KEYS {
            if vars.get(k).is_some_and(|v| v.trim().is_empty()) {
                return Err(format!("{k} is set but empty"));
            }
        }
        let motis = vars
            .get("CNVG_MOTIS_URL")
            .ok_or("CNVG_MOTIS_URL is required")?;
        let mut cfg = Config::new(motis);
        if let Some(v) = vars.get("CNVG_LISTEN") {
            cfg.listen = v.clone();
        }
        cfg.google_key_file = vars.get("CNVG_GOOGLE_KEY_FILE").map(PathBuf::from);
        cfg.token_file = vars.get("CNVG_TOKEN_FILE").map(PathBuf::from);
        if let Some(v) = vars.get("CNVG_TIMEOUT_SECS") {
            cfg.timeout_secs = v
                .trim()
                .parse()
                .ok()
                .filter(|n| *n > 0)
                .ok_or("CNVG_TIMEOUT_SECS must be a positive integer")?;
        }
        cfg.cache_path = vars.get("CNVG_CACHE_PATH").map(PathBuf::from);
        cfg.manifest_path = vars.get("CNVG_MANIFEST_PATH").map(PathBuf::from);
        cfg.serving_path = vars.get("CNVG_SERVING_PATH").map(PathBuf::from);
        if cfg.serving_path.is_some() && cfg.cache_path.is_none() {
            return Err("CNVG_SERVING_PATH needs CNVG_CACHE_PATH".into());
        }
        if let Some(v) = vars.get("CNVG_GOOGLE_CACHE_TTL") {
            cfg.google_cache_ttl_secs = parse_duration(v).ok_or(
                "CNVG_GOOGLE_CACHE_TTL must be a positive duration such as 30d, 12h, 90m or 3600s",
            )?;
        }
        if let Some(v) = vars.get("CNVG_GOOGLE_NO_STORE") {
            cfg.google_no_store = match v.trim() {
                "true" => true,
                "false" => false,
                _ => return Err("CNVG_GOOGLE_NO_STORE must be true or false".into()),
            };
        }
        if let Some(v) = vars.get("CNVG_GOOGLE_ROUTES") {
            cfg.google_routes = match v.trim() {
                "true" => true,
                "false" => false,
                _ => return Err("CNVG_GOOGLE_ROUTES must be true or false".into()),
            };
            if cfg.google_routes && !vars.contains_key("CNVG_GOOGLE_KEY_FILE") {
                return Err("CNVG_GOOGLE_ROUTES=true needs CNVG_GOOGLE_KEY_FILE".into());
            }
        }
        if let Some(v) = vars.get("CNVG_CACHE_MEM_BYTES") {
            cfg.cache_mem_bytes = parse_bytes(v).ok_or(
                "CNVG_CACHE_MEM_BYTES must be a positive size such as 67108864, 64M or 1G",
            )?;
        }
        let auth_off = match vars.get("CNVG_AUTH").map(|v| v.trim()) {
            None => false,
            Some("off") => true,
            Some(other) => return Err(format!("CNVG_AUTH must be `off` or unset, not `{other}`")),
        };
        match (&cfg.token_file, auth_off) {
            (Some(_), true) => {
                return Err("CNVG_TOKEN_FILE and CNVG_AUTH=off contradict each other".into());
            }
            (None, false) => {
                return Err(
                    "set CNVG_TOKEN_FILE, or CNVG_AUTH=off to run without authentication".into(),
                );
            }
            _ => {}
        }
        if cfg.google_key_file.is_some() && cfg.token_file.is_none() {
            return Err("CNVG_GOOGLE_KEY_FILE needs CNVG_TOKEN_FILE: Google calls cost money and must not be anonymous".into());
        }
        Ok(cfg)
    }
}

/// Parses a positive size in bytes: plain, or with the suffix `k`, `m` or `g` (powers of 1024).
pub fn parse_bytes(v: &str) -> Option<usize> {
    let v = v.trim();
    let (n, unit) = match v.chars().last()?.to_ascii_lowercase() {
        'g' => (&v[..v.len() - 1], 1usize << 30),
        'm' => (&v[..v.len() - 1], 1 << 20),
        'k' => (&v[..v.len() - 1], 1 << 10),
        _ => (v, 1),
    };
    n.trim()
        .parse::<usize>()
        .ok()
        .filter(|n| *n > 0)
        .and_then(|n| n.checked_mul(unit))
}

/// Parses a positive duration: plain seconds, or a number with the suffix `s`, `m`, `h` or `d`.
pub fn parse_duration(v: &str) -> Option<u64> {
    let v = v.trim();
    let (n, unit) = match v.chars().last()? {
        'd' => (&v[..v.len() - 1], 86_400),
        'h' => (&v[..v.len() - 1], 3_600),
        'm' => (&v[..v.len() - 1], 60),
        's' => (&v[..v.len() - 1], 1),
        _ => (v, 1),
    };
    n.trim()
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
        .map(|n| n * unit)
}

/// Parses `KEY=VALUE` lines; blank lines and `#` comments are skipped, quotes around values are stripped.
pub fn parse_file(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let v = v.trim().trim_matches('"').trim_matches('\'');
            out.insert(k.trim().to_string(), v.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(s: &str) -> Result<Config, String> {
        Config::from_vars(&parse_file(s))
    }

    #[test]
    fn file_parsing_and_defaults() {
        let cfg =
            vars("# c\nCNVG_MOTIS_URL=\"http://m:8080/\"\n\nCNVG_TOKEN_FILE = /run/t\n").unwrap();
        assert_eq!(cfg.motis_url, "http://m:8080");
        assert_eq!(cfg.listen, "127.0.0.1:8081");
        assert_eq!(cfg.timeout_secs, DEFAULT_TIMEOUT_SECS);
        assert!(cfg.google_key_file.is_none());
        assert_eq!(cfg.token_file.unwrap().to_str(), Some("/run/t"));
    }

    #[test]
    fn motis_url_is_required() {
        assert!(vars("CNVG_AUTH=off").is_err());
    }

    #[test]
    fn empty_values_fail_closed() {
        assert!(vars("CNVG_MOTIS_URL=http://m\nCNVG_TOKEN_FILE=\n").is_err());
        assert!(vars("CNVG_MOTIS_URL=http://m\nCNVG_TOKEN_FILE=\nCNVG_AUTH=off\n").is_err());
        assert!(vars("CNVG_MOTIS_URL=http://m\nCNVG_AUTH=off\nCNVG_GOOGLE_KEY_FILE=\n").is_err());
    }

    #[test]
    fn auth_is_explicit() {
        assert!(
            vars("CNVG_MOTIS_URL=http://m\n").is_err(),
            "neither a token file nor the opt-out"
        );
        assert!(
            vars("CNVG_MOTIS_URL=http://m\nCNVG_AUTH=off\n")
                .unwrap()
                .token_file
                .is_none()
        );
        assert!(vars("CNVG_MOTIS_URL=http://m\nCNVG_AUTH=on\n").is_err());
        assert!(vars("CNVG_MOTIS_URL=http://m\nCNVG_AUTH=off\nCNVG_TOKEN_FILE=/t\n").is_err());
    }

    #[test]
    fn google_needs_a_token_file() {
        assert!(vars("CNVG_MOTIS_URL=http://m\nCNVG_AUTH=off\nCNVG_GOOGLE_KEY_FILE=/k\n").is_err());
        assert!(
            vars("CNVG_MOTIS_URL=http://m\nCNVG_TOKEN_FILE=/t\nCNVG_GOOGLE_KEY_FILE=/k\n").is_ok()
        );
    }

    #[test]
    fn cache_settings() {
        let base = "CNVG_MOTIS_URL=http://m\nCNVG_AUTH=off\n";
        let cfg = vars(base).unwrap();
        assert_eq!(
            (
                cfg.cache_path,
                cfg.google_cache_ttl_secs,
                cfg.google_no_store
            ),
            (None, DEFAULT_GOOGLE_CACHE_TTL_SECS, false)
        );
        let cfg = vars(&format!("{base}CNVG_CACHE_PATH=/c.redb\nCNVG_SERVING_PATH=/s.json\nCNVG_MANIFEST_PATH=/m.json\nCNVG_GOOGLE_CACHE_TTL=7d\nCNVG_GOOGLE_NO_STORE=true\n")).unwrap();
        assert_eq!(
            (
                cfg.google_cache_ttl_secs,
                cfg.google_no_store,
                cfg.manifest_path.is_some()
            ),
            (7 * 86_400, true, true)
        );
        assert!(
            vars(&format!("{base}CNVG_SERVING_PATH=/s.json\n")).is_err(),
            "a serving file needs a cache"
        );
        assert!(
            vars(&format!("{base}CNVG_MANIFEST_PATH=/m.json\n")).is_ok(),
            "the window does not need a cache"
        );
        assert!(vars(&format!("{base}CNVG_CACHE_PATH=\n")).is_err());
        assert!(vars(&format!("{base}CNVG_GOOGLE_CACHE_TTL=0\n")).is_err());
        assert!(vars(&format!("{base}CNVG_GOOGLE_NO_STORE=maybe\n")).is_err());
        assert_eq!(
            (
                parse_duration("90m"),
                parse_duration("3600"),
                parse_duration("12h"),
                parse_duration("x")
            ),
            (Some(5400), Some(3600), Some(43_200), None)
        );
    }

    #[test]
    fn routes_and_memory_settings() {
        let base = "CNVG_MOTIS_URL=http://m\nCNVG_TOKEN_FILE=/t\n";
        let cfg = vars(base).unwrap();
        assert_eq!((cfg.google_routes, cfg.cache_mem_bytes), (false, 64 << 20));
        let cfg = vars(&format!(
            "{base}CNVG_GOOGLE_KEY_FILE=/k\nCNVG_GOOGLE_ROUTES=true\nCNVG_CACHE_MEM_BYTES=128M\n"
        ))
        .unwrap();
        assert_eq!((cfg.google_routes, cfg.cache_mem_bytes), (true, 128 << 20));
        assert!(
            vars(&format!("{base}CNVG_GOOGLE_ROUTES=true\n")).is_err(),
            "routes need a key"
        );
        assert!(vars(&format!("{base}CNVG_GOOGLE_ROUTES=yes\n")).is_err());
        assert!(vars(&format!("{base}CNVG_CACHE_MEM_BYTES=0\n")).is_err());
        assert_eq!(
            (
                parse_bytes("64M"),
                parse_bytes("1g"),
                parse_bytes("4096"),
                parse_bytes("x")
            ),
            (Some(64 << 20), Some(1 << 30), Some(4096), None)
        );
    }

    #[test]
    fn timeout_is_validated() {
        assert_eq!(
            vars("CNVG_MOTIS_URL=http://m\nCNVG_AUTH=off\nCNVG_TIMEOUT_SECS=90\n")
                .unwrap()
                .timeout_secs,
            90
        );
        assert!(vars("CNVG_MOTIS_URL=http://m\nCNVG_AUTH=off\nCNVG_TIMEOUT_SECS=0\n").is_err());
        assert!(vars("CNVG_MOTIS_URL=http://m\nCNVG_AUTH=off\nCNVG_TIMEOUT_SECS=x\n").is_err());
    }
}

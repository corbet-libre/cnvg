//! Configuration: environment variables, optionally backed by a `KEY=VALUE` file.

use std::collections::HashMap;
use std::path::PathBuf;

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
    /// Google Routes API endpoint (tests point this at a fake).
    pub google_routes_url: String,
    /// Google Geocoding API endpoint (tests point this at a fake).
    pub google_geocode_url: String,
}

impl Config {
    /// A configuration with defaults and the given MOTIS URL.
    pub fn new(motis_url: &str) -> Self {
        Config {
            motis_url: motis_url.trim_end_matches('/').to_string(),
            listen: "127.0.0.1:8081".into(),
            google_key_file: None,
            token_file: None,
            google_routes_url: "https://routes.googleapis.com/directions/v2:computeRoutes".into(),
            google_geocode_url: "https://maps.googleapis.com/maps/api/geocode/json".into(),
        }
    }

    /// Reads the file named by `CNVG_CONFIG` (if set), then lets the environment override it.
    ///
    /// Keys: `CNVG_MOTIS_URL` (required), `CNVG_LISTEN`, `CNVG_GOOGLE_KEY_FILE`, `CNVG_TOKEN_FILE`.
    pub fn load() -> Result<Self, String> {
        let mut vars: HashMap<String, String> = HashMap::new();
        if let Ok(path) = std::env::var("CNVG_CONFIG") {
            let text =
                std::fs::read_to_string(&path).map_err(|e| format!("config file {path}: {e}"))?;
            vars.extend(parse_file(&text));
        }
        for key in [
            "CNVG_MOTIS_URL",
            "CNVG_LISTEN",
            "CNVG_GOOGLE_KEY_FILE",
            "CNVG_TOKEN_FILE",
        ] {
            if let Ok(v) = std::env::var(key) {
                vars.insert(key.into(), v);
            }
        }
        Self::from_vars(&vars)
    }

    /// Builds the configuration from already collected variables.
    pub fn from_vars(vars: &HashMap<String, String>) -> Result<Self, String> {
        let motis = vars
            .get("CNVG_MOTIS_URL")
            .filter(|v| !v.is_empty())
            .ok_or("CNVG_MOTIS_URL is required")?;
        let mut cfg = Config::new(motis);
        if let Some(v) = vars.get("CNVG_LISTEN").filter(|v| !v.is_empty()) {
            cfg.listen = v.clone();
        }
        cfg.google_key_file = vars
            .get("CNVG_GOOGLE_KEY_FILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        cfg.token_file = vars
            .get("CNVG_TOKEN_FILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        Ok(cfg)
    }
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

    #[test]
    fn file_parsing_and_defaults() {
        let vars =
            parse_file("# c\nCNVG_MOTIS_URL=\"http://m:8080/\"\n\nCNVG_TOKEN_FILE = /run/t\n");
        let cfg = Config::from_vars(&vars).unwrap();
        assert_eq!(cfg.motis_url, "http://m:8080");
        assert_eq!(cfg.listen, "127.0.0.1:8081");
        assert!(cfg.google_key_file.is_none());
        assert_eq!(cfg.token_file.unwrap().to_str(), Some("/run/t"));
    }

    #[test]
    fn motis_url_is_required() {
        assert!(Config::from_vars(&HashMap::new()).is_err());
    }
}

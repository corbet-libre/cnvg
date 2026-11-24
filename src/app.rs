//! The HTTP service: routing, authentication, pass-through, fallback and cache.

use crate::config::Config;
use crate::google::{self, Outcome};
use crate::query::{PlanKind, Query};
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::Response;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Google's terms allow caching for at most 30 days; this is the only expiry.
pub const CACHE_TTL: Duration = Duration::from_secs(30 * 24 * 3600);

const PLAN: &str = "/api/v6/plan";
const GEOCODE: &str = "/api/v1/geocode";
const REVERSE: &str = "/api/v1/reverse-geocode";
const ONE_TO_MANY: &str = "/api/v1/one-to-many";

/// Where an answer came from, sent as the `cnvg-source` header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// MOTIS, unchanged.
    Motis,
    /// Google fallback (live or cached).
    Google,
    /// MOTIS with `CAR` replaced by `CAR_DROPOFF`.
    MotisCarDropoff,
    /// MOTIS with bike access and egress.
    MotisBikeAccess,
}

impl Source {
    fn as_str(self) -> &'static str {
        match self {
            Source::Motis => "motis",
            Source::Google => "google",
            Source::MotisCarDropoff => "motis-car-dropoff",
            Source::MotisBikeAccess => "motis-bike-access",
        }
    }
}

type Cache = Mutex<HashMap<String, (Instant, Arc<Vec<u8>>)>>;

struct State {
    cfg: Config,
    http: reqwest::Client,
    cache: Cache,
}

/// A MOTIS answer: status, content type and the untouched body.
struct Upstream {
    status: StatusCode,
    content_type: Option<HeaderValue>,
    body: Vec<u8>,
}

/// Builds the router. Everything that is not one of our endpoints is a 404.
pub fn router(cfg: Config) -> Router {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .expect("http client");
    let state = Arc::new(State {
        cfg,
        http,
        cache: Mutex::new(HashMap::new()),
    });
    Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap| {
        let state = state.clone();
        async move { handle(&state, method, uri, headers).await }
    })
}

async fn handle(st: &State, method: Method, uri: Uri, headers: HeaderMap) -> Response {
    let path = uri.path();
    if ![PLAN, GEOCODE, REVERSE, ONE_TO_MANY].contains(&path) {
        return plain(StatusCode::NOT_FOUND, "not found\n");
    }
    if method != Method::GET {
        return plain(StatusCode::METHOD_NOT_ALLOWED, "method not allowed\n");
    }
    if !authorised(&st.cfg, &headers) {
        let mut r = plain(StatusCode::UNAUTHORIZED, "unauthorized\n");
        r.headers_mut()
            .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        return r;
    }
    let q = Query::parse(uri.query());
    let first = match fetch(st, path, uri.query()).await {
        Ok(u) => u,
        Err(()) => return plain(StatusCode::BAD_GATEWAY, "motis unreachable\n"),
    };
    let (up, source) = match path {
        PLAN if first.status == StatusCode::OK => plan_fallback(st, &q, first).await,
        GEOCODE if first.status == StatusCode::OK => geocode_fallback(st, &q, first).await,
        _ => (first, Source::Motis),
    };
    eprintln!("cnvg: {path} {} {}", up.status.as_u16(), source.as_str());
    respond(up, source)
}

fn plain(status: StatusCode, msg: &'static str) -> Response {
    let mut r = Response::new(Body::from(msg));
    *r.status_mut() = status;
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    r
}

fn respond(up: Upstream, source: Source) -> Response {
    let mut r = Response::new(Body::from(up.body));
    *r.status_mut() = up.status;
    if let Some(ct) = up.content_type {
        r.headers_mut().insert(header::CONTENT_TYPE, ct);
    }
    r.headers_mut()
        .insert("cnvg-source", HeaderValue::from_static(source.as_str()));
    r
}

async fn fetch(st: &State, path: &str, query: Option<&str>) -> Result<Upstream, ()> {
    let mut url = format!("{}{}", st.cfg.motis_url, path);
    if let Some(q) = query {
        url.push('?');
        url.push_str(q);
    }
    let resp = st.http.get(url).send().await.map_err(|_| ())?;
    let status = StatusCode::from_u16(resp.status().as_u16()).map_err(|_| ())?;
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| HeaderValue::from_bytes(v.as_bytes()).ok());
    let body = resp.bytes().await.map_err(|_| ())?.to_vec();
    Ok(Upstream {
        status,
        content_type,
        body,
    })
}

fn read_secret(path: &std::path::Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn eq_const_time(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Bearer check against the token file (one token per line, `#` comments). Off when no file is configured.
/// The file is re-read per request, so rotating it needs no restart. An unreadable file denies everyone.
fn authorised(cfg: &Config, headers: &HeaderMap) -> bool {
    let Some(path) = &cfg.token_file else {
        return true;
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let Some(given) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    else {
        return false;
    };
    let given = given.trim().as_bytes();
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .fold(false, |ok, tok| eq_const_time(tok.as_bytes(), given) | ok)
}

/// True when a plan answer is a miss for this kind of request.
pub fn plan_missed(body: &[u8], kind: PlanKind) -> bool {
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let key = if kind == PlanKind::Transit {
        "itineraries"
    } else {
        "direct"
    };
    v.get(key)
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty)
}

/// True when a geocode answer has no hit.
pub fn geocode_missed(body: &[u8]) -> bool {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v.as_array().map(Vec::is_empty))
        .unwrap_or(false)
}

fn cache_get(st: &State, key: &str) -> Option<Arc<Vec<u8>>> {
    let mut c = st.cache.lock().ok()?;
    match c.get(key) {
        Some((at, body)) if at.elapsed() < CACHE_TTL => Some(body.clone()),
        Some(_) => {
            c.remove(key);
            None
        }
        None => None,
    }
}

fn cache_put(st: &State, key: String, body: &[u8]) {
    if let Ok(mut c) = st.cache.lock() {
        // Dropping expired entries on write keeps memory honest without a cap or a timer.
        if c.len() % 256 == 255 {
            c.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
        }
        c.insert(key, (Instant::now(), Arc::new(body.to_vec())));
    }
}

fn json_upstream(body: Vec<u8>) -> Upstream {
    Upstream {
        status: StatusCode::OK,
        content_type: Some(HeaderValue::from_static("application/json")),
        body,
    }
}

/// Google first (if configured), cached by the normalised request.
async fn google_answer(
    st: &State,
    key: String,
    call: impl std::future::Future<Output = Outcome>,
) -> Option<Arc<Vec<u8>>> {
    if let Some(hit) = cache_get(st, &key) {
        return Some(hit);
    }
    match call.await {
        Outcome::Found(body) => {
            cache_put(st, key, &body);
            Some(Arc::new(body))
        }
        Outcome::Nothing | Outcome::Unavailable => None,
    }
}

/// MOTIS's degraded variant of a plan request, if there is one.
///
/// Direct `CAR` becomes `CAR_DROPOFF`. A transit request gets bike access and egress; the bike alone does not
/// reach every stop within the default 15 minute access time, so the access and egress time is raised to 60
/// minutes (the value the failing bench pairs were verified with; MOTIS caps it server-side), unless the request
/// sets its own.
pub fn degraded_plan(q: &Query) -> Option<(Query, Source)> {
    let mut alt = q.clone();
    match q.plan_kind() {
        PlanKind::Transit => {
            alt.set("preTransitModes", "BIKE");
            alt.set("postTransitModes", "BIKE");
            for k in ["maxPreTransitTime", "maxPostTransitTime"] {
                if q.get(k).is_none() {
                    alt.set(k, "3600");
                }
            }
            Some((alt, Source::MotisBikeAccess))
        }
        PlanKind::Direct => {
            let modes = q.list("directModes").unwrap_or_default();
            if !modes.iter().any(|m| m == "CAR") {
                return None;
            }
            let swapped: Vec<String> = modes
                .into_iter()
                .map(|m| if m == "CAR" { "CAR_DROPOFF".into() } else { m })
                .collect();
            alt.set("directModes", &swapped.join(","));
            Some((alt, Source::MotisCarDropoff))
        }
    }
}

async fn plan_fallback(st: &State, q: &Query, first: Upstream) -> (Upstream, Source) {
    let kind = q.plan_kind();
    if !plan_missed(&first.body, kind) {
        return (first, Source::Motis);
    }
    if let Some(keyfile) = &st.cfg.google_key_file {
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        if let Some(req) = google::plan_request(q, now) {
            let key = q.cache_key(PLAN);
            // A cache hit needs no key; a live call needs the key file to be readable.
            let live = async {
                match read_secret(keyfile) {
                    Some(k) => google::plan(&st.http, &st.cfg, &k, &req).await,
                    None => Outcome::Unavailable,
                }
            };
            if let Some(body) = google_answer(st, key, live).await {
                return (json_upstream(body.to_vec()), Source::Google);
            }
        }
    }
    let Some((alt, source)) = degraded_plan(q) else {
        return (first, Source::Motis);
    };
    match fetch(st, PLAN, Some(&alt.encode())).await {
        Ok(u) if u.status == StatusCode::OK && !plan_missed(&u.body, kind) => (u, source),
        _ => (first, Source::Motis),
    }
}

async fn geocode_fallback(st: &State, q: &Query, first: Upstream) -> (Upstream, Source) {
    if !geocode_missed(&first.body) {
        return (first, Source::Motis);
    }
    if let Some(keyfile) = &st.cfg.google_key_file {
        let live = async {
            match read_secret(keyfile) {
                Some(k) => google::geocode(&st.http, &st.cfg, &k, q).await,
                None => Outcome::Unavailable,
            }
        };
        if let Some(body) = google_answer(st, q.cache_key(GEOCODE), live).await {
            return (json_upstream(body.to_vec()), Source::Google);
        }
    }
    (first, Source::Motis)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn miss_detection() {
        assert!(plan_missed(
            br#"{"itineraries":[],"direct":[{"x":1}]}"#,
            PlanKind::Transit
        ));
        assert!(!plan_missed(
            br#"{"itineraries":[{"x":1}],"direct":[]}"#,
            PlanKind::Transit
        ));
        assert!(plan_missed(
            br#"{"itineraries":[{"x":1}],"direct":[]}"#,
            PlanKind::Direct
        ));
        assert!(!plan_missed(b"not json", PlanKind::Direct));
        assert!(geocode_missed(b"[]"));
        assert!(!geocode_missed(br#"[{"id":"x"}]"#));
    }

    #[test]
    fn degraded_variants() {
        let (alt, src) = degraded_plan(&Query::parse(Some(
            "fromPlace=1,1&toPlace=2,2&transitModes=&directModes=CAR,BIKE",
        )))
        .unwrap();
        assert_eq!(
            (src, alt.list("directModes").unwrap()),
            (
                Source::MotisCarDropoff,
                vec!["CAR_DROPOFF".to_string(), "BIKE".to_string()]
            )
        );
        assert!(degraded_plan(&Query::parse(Some("transitModes=&directModes=BIKE"))).is_none());
        assert!(
            degraded_plan(&Query::parse(Some("transitModes=&directModes=CAR_DROPOFF"))).is_none()
        );
        let (alt, src) = degraded_plan(&Query::parse(Some(
            "fromPlace=1,1&toPlace=2,2&preTransitModes=WALK",
        )))
        .unwrap();
        assert_eq!(src, Source::MotisBikeAccess);
        assert_eq!(
            (
                alt.get("preTransitModes"),
                alt.get("postTransitModes"),
                alt.get("maxPreTransitTime")
            ),
            (Some("BIKE"), Some("BIKE"), Some("3600"))
        );
        let (alt, _) = degraded_plan(&Query::parse(Some("maxPostTransitTime=900"))).unwrap();
        assert_eq!(alt.get("maxPostTransitTime"), Some("900"));
    }

    #[test]
    fn token_check() {
        let dir = std::env::temp_dir().join(format!("cnvg-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("tokens");
        std::fs::write(&f, "# comment\nalpha\n\nbeta\n").unwrap();
        let mut cfg = Config::new("http://x");
        let hdr = |v: &str| {
            let mut h = HeaderMap::new();
            h.insert(header::AUTHORIZATION, HeaderValue::from_str(v).unwrap());
            h
        };
        assert!(authorised(&cfg, &HeaderMap::new()), "off without a file");
        cfg.token_file = Some(f.clone());
        assert!(authorised(&cfg, &hdr("Bearer beta")));
        assert!(!authorised(&cfg, &hdr("Bearer gamma")));
        assert!(!authorised(&cfg, &hdr("Basic beta")));
        assert!(!authorised(&cfg, &HeaderMap::new()));
        cfg.token_file = Some(dir.join("missing"));
        assert!(
            !authorised(&cfg, &hdr("Bearer alpha")),
            "unreadable file denies"
        );
        std::fs::remove_dir_all(dir).ok();
    }
}

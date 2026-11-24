// SPDX-License-Identifier: LGPL-3.0-only WITH LGPL-3.0-linking-exception
//! The HTTP service: routing, authentication, pass-through and fallback. Nothing from Google is kept.

use crate::cache::{Cache, Entry};
use crate::config::Config;
use crate::google::{self, Outcome};
use crate::query::{PlanKind, Query};
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::Response;
use serde::Deserialize;
use serde::de::IgnoredAny;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PLAN: &str = "/api/v6/plan";
const GEOCODE: &str = "/api/v1/geocode";
const REVERSE: &str = "/api/v1/reverse-geocode";
const ONE_TO_MANY: &str = "/api/v1/one-to-many";
const HEALTH: &str = "/health";
const ATTRIBUTION: &str = "/attribution";

/// The notices apps must show next to what cnvg returns. Static, public, never touches MOTIS or Google.
pub const ATTRIBUTION_JSON: &str = r#"{"notices":[
{"id":"osm","applies":"always","text":"© OpenStreetMap contributors","licence":"ODbL 1.0","url":"https://www.openstreetmap.org/copyright"},
{"id":"swisstopo","applies":"always","text":"© swisstopo","url":"https://www.swisstopo.admin.ch"},
{"id":"opentransportdata","applies":"always","text":"opentransportdata.swiss","url":"https://opentransportdata.swiss"},
{"id":"google","applies":"when the answer carries the header cnvg-source: google","text":"Google","url":"https://developers.google.com/maps/documentation/routes/policies","note":"Show Google's attribution and logo as its policies require; transit legs carry agencyName and agencyUrl, which must be shown too. Google content must not be shown on a non-Google map and must not be stored."}
]}"#;

/// Where an answer came from, sent as the `cnvg-source` header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// MOTIS, unchanged.
    Motis,
    /// Google fallback.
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

struct State {
    cfg: Config,
    http: reqwest::Client,
    cache: Option<Cache>,
    version: Option<Version>,
}

/// The data version: a hash of the bundle's manifest, re-read when the file changes. MOTIS answers are cached
/// under it, so a new bundle makes every old entry unreachable (and prunes them).
struct Version {
    path: PathBuf,
    seen: Mutex<Option<(SystemTime, String)>>,
}

/// FNV-1a 64 over the manifest bytes: stable across builds, no dependency.
pub fn data_version(bytes: &[u8]) -> String {
    let h = bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    format!("{h:016x}")
}

impl Version {
    async fn current(&self, cache: &Cache) -> Option<String> {
        let mtime = tokio::fs::metadata(&self.path)
            .await
            .ok()?
            .modified()
            .ok()?;
        if let Some((t, v)) = self.seen.lock().ok()?.as_ref()
            && *t == mtime
        {
            return Some(v.clone());
        }
        let v = data_version(&tokio::fs::read(&self.path).await.ok()?);
        let prev = self.seen.lock().ok()?.replace((mtime, v.clone()));
        if prev.is_some_and(|(_, old)| old != v) {
            let (c, keep) = (cache.clone(), v.clone());
            let gone = tokio::task::spawn_blocking(move || c.prune(Some(&keep)))
                .await
                .unwrap_or(0);
            eprintln!("cnvg: data version changed, pruned {gone} cached answers");
        }
        Some(v)
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A MOTIS (or Google) answer: status, a few headers and the untouched body.
struct Upstream {
    status: StatusCode,
    headers: Vec<(HeaderName, HeaderValue)>,
    body: Vec<u8>,
    /// `Some(true)` served from the cache, `Some(false)` the cache was consulted and missed, `None` no cache.
    cached: Option<bool>,
}

/// Why a call to MOTIS failed.
enum Failure {
    Timeout,
    Other,
}

/// MOTIS response headers that are passed on (content type, caching, CORS).
const PASSED_HEADERS: [&str; 8] = [
    "content-type",
    "cache-control",
    "etag",
    "last-modified",
    "expires",
    "vary",
    "content-language",
    "access-control-allow-origin",
];

/// Builds the router, or says why not (an unusable cache file). Everything that is not one of our endpoints is a 404.
pub fn try_router(cfg: Config) -> Result<Router, String> {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(cfg.timeout_secs))
        .build()
        .map_err(|e| e.to_string())?;
    let cache = cfg.cache_path.as_deref().map(Cache::open).transpose()?;
    let version = cfg.manifest_path.clone().map(|path| Version {
        path,
        seen: Mutex::new(None),
    });
    if let Some(c) = &cache {
        // Startup housekeeping: drop MOTIS answers of other data versions and expired Google answers.
        let keep = version
            .as_ref()
            .and_then(|v| std::fs::read(&v.path).ok())
            .map(|b| data_version(&b));
        eprintln!(
            "cnvg: cache pruned {} entries at startup",
            c.prune(keep.as_deref())
        );
    }
    let state = Arc::new(State {
        cfg,
        http,
        cache,
        version,
    });
    Ok(
        Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap| {
            let state = state.clone();
            async move { handle(&state, method, uri, headers).await }
        }),
    )
}

/// Like [`try_router`], for callers that cannot continue without one.
pub fn router(cfg: Config) -> Router {
    try_router(cfg).expect("router")
}

async fn handle(st: &State, method: Method, uri: Uri, headers: HeaderMap) -> Response {
    let path = uri.path();
    if ![PLAN, GEOCODE, REVERSE, ONE_TO_MANY, HEALTH, ATTRIBUTION].contains(&path) {
        return plain(StatusCode::NOT_FOUND, "not found\n");
    }
    if method != Method::GET {
        return plain(StatusCode::METHOD_NOT_ALLOWED, "method not allowed\n");
    }
    // Probes and the notice list are open: no MOTIS, no Google, nothing secret.
    if path == HEALTH {
        return plain(StatusCode::OK, "ok\n");
    }
    if path == ATTRIBUTION {
        let mut r = Response::new(Body::from(ATTRIBUTION_JSON));
        r.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        return r;
    }
    if !authorised(&st.cfg, &headers).await {
        let mut r = plain(StatusCode::UNAUTHORIZED, "unauthorized\n");
        r.headers_mut()
            .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        return r;
    }
    let mut q = Query::parse(uri.query());
    // `cnvgFinal=true` marks a finished search (not a keystroke); it is ours and is not sent to MOTIS.
    let final_search = q.get("cnvgFinal") == Some("true");
    let forwarded = if q.get("cnvgFinal").is_some() {
        q.without("cnvgFinal");
        Some(q.encode())
    } else {
        uri.query().map(str::to_string)
    };
    let first = match fetch(st, path, &q, forwarded.as_deref()).await {
        Ok(u) => u,
        Err(Failure::Timeout) => return plain(StatusCode::GATEWAY_TIMEOUT, "motis timed out\n"),
        Err(Failure::Other) => return plain(StatusCode::BAD_GATEWAY, "motis unreachable\n"),
    };
    let (up, source) = match path {
        PLAN if first.status == StatusCode::OK => plan_fallback(st, &q, first).await,
        GEOCODE if first.status == StatusCode::OK && final_search => {
            geocode_fallback(st, &q, first).await
        }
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
    let cached = up.cached;
    let mut r = Response::new(Body::from(up.body));
    *r.status_mut() = up.status;
    for (k, v) in up.headers {
        r.headers_mut().insert(k, v);
    }
    r.headers_mut()
        .insert("cnvg-source", HeaderValue::from_static(source.as_str()));
    if let Some(hit) = cached {
        r.headers_mut().insert(
            "cnvg-cache",
            HeaderValue::from_static(if hit { "hit" } else { "miss" }),
        );
    }
    r
}

/// Whether an answer to this request may be cached at all: a plan without `time` means "now", which changes.
fn cacheable(path: &str, q: &Query) -> bool {
    path != PLAN || q.get("time").is_some()
}

fn to_entry(up: &Upstream, expiry: u64) -> Entry {
    Entry {
        expiry,
        headers: up
            .headers
            .iter()
            .filter_map(|(k, v)| Some((k.as_str().to_string(), v.to_str().ok()?.to_string())))
            .collect(),
        body: up.body.clone(),
    }
}

fn from_entry(e: Entry, cached: Option<bool>) -> Upstream {
    let headers = e
        .headers
        .iter()
        .filter_map(|(k, v)| {
            Some((
                HeaderName::from_bytes(k.as_bytes()).ok()?,
                HeaderValue::from_str(v).ok()?,
            ))
        })
        .collect();
    Upstream {
        status: StatusCode::OK,
        headers,
        body: e.body,
        cached,
    }
}

/// A MOTIS call, through the cache when there is one, the data version is known and the request is cacheable.
/// Entries have no expiry: they die with the data version.
async fn fetch(st: &State, path: &str, q: &Query, raw: Option<&str>) -> Result<Upstream, Failure> {
    let (Some(cache), Some(ver)) = (&st.cache, &st.version) else {
        return fetch_raw(st, path, raw).await;
    };
    let key = match ver.current(cache).await {
        Some(v) if cacheable(path, q) => Some(format!("m|{v}|{}", q.cache_key(path))),
        _ => None,
    };
    let Some(key) = key else {
        return fetch_raw(st, path, raw).await;
    };
    if let Some(e) = cache.get(key.clone()).await {
        return Ok(from_entry(e, Some(true)));
    }
    let mut up = fetch_raw(st, path, raw).await?;
    up.cached = Some(false);
    if up.status == StatusCode::OK {
        cache.put(key, to_entry(&up, 0)).await;
    }
    Ok(up)
}

async fn fetch_raw(st: &State, path: &str, query: Option<&str>) -> Result<Upstream, Failure> {
    let mut url = format!("{}{}", st.cfg.motis_url, path);
    if let Some(q) = query {
        url.push('?');
        url.push_str(q);
    }
    let fail = |e: reqwest::Error| {
        if e.is_timeout() {
            Failure::Timeout
        } else {
            Failure::Other
        }
    };
    let resp = st.http.get(url).send().await.map_err(fail)?;
    let status = StatusCode::from_u16(resp.status().as_u16()).map_err(|_| Failure::Other)?;
    let headers = PASSED_HEADERS
        .iter()
        .filter_map(|n| {
            let v = resp.headers().get(*n)?;
            Some((
                HeaderName::from_static(n),
                HeaderValue::from_bytes(v.as_bytes()).ok()?,
            ))
        })
        .collect();
    let body = resp.bytes().await.map_err(fail)?.to_vec();
    Ok(Upstream {
        status,
        headers,
        body,
        cached: None,
    })
}

async fn read_secret(path: &std::path::Path) -> Option<String> {
    tokio::fs::read_to_string(path)
        .await
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn eq_const_time(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Bearer check against the token file (one token per line, `#` comments). Off when no file is configured
/// (the configuration only allows that with an explicit `CNVG_AUTH=off`). The file is re-read per request, so
/// rotating it needs no restart. An unreadable file denies everyone.
async fn authorised(cfg: &Config, headers: &HeaderMap) -> bool {
    let Some(path) = &cfg.token_file else {
        return true;
    };
    let Ok(text) = tokio::fs::read_to_string(path).await else {
        return false;
    };
    let given = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, t)| t.trim());
    let Some(given) = given else { return false };
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .fold(false, |ok, tok| {
            eq_const_time(tok.as_bytes(), given.as_bytes()) | ok
        })
}

#[derive(Deserialize)]
struct PlanProbe {
    direct: Option<Vec<IgnoredAny>>,
    itineraries: Option<Vec<IgnoredAny>>,
}

/// True when a plan answer is a miss for this kind of request: street-only requests look at `direct` only; a
/// transit request is a miss when it has neither `itineraries` nor `direct`. Only the two array lengths are
/// read, nothing is built from the body.
pub fn plan_missed(body: &[u8], kind: PlanKind) -> bool {
    let Ok(p) = serde_json::from_slice::<PlanProbe>(body) else {
        return false;
    };
    let (Some(direct), Some(itineraries)) = (p.direct, p.itineraries) else {
        return false;
    };
    match kind {
        PlanKind::Direct => direct.is_empty(),
        PlanKind::Transit => direct.is_empty() && itineraries.is_empty(),
    }
}

/// True when a geocode answer has no hit.
pub fn geocode_missed(body: &[u8]) -> bool {
    serde_json::from_slice::<Vec<IgnoredAny>>(body).is_ok_and(|v| v.is_empty())
}

/// The headers of a Google answer: JSON, and for downstream caches either `no-store` (when configured) or a
/// `max-age` that cannot outlive the cached entry.
fn google_headers(cfg: &Config, cache: bool, remaining: u64) -> Vec<(HeaderName, HeaderValue)> {
    let mut h = vec![(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    )];
    if cfg.google_no_store {
        h.push((header::CACHE_CONTROL, HeaderValue::from_static("no-store")));
    } else if cache && let Ok(v) = HeaderValue::from_str(&format!("max-age={remaining}")) {
        h.push((header::CACHE_CONTROL, v));
    }
    h
}

/// Runs one Google call, through the cache. The answer is keyed by the normalised request and lives for the
/// configured TTL. The outcome class is logged (never a payload).
async fn google_call(
    st: &State,
    path: &str,
    q: &Query,
    call: impl std::future::Future<Output = Outcome>,
) -> Option<Upstream> {
    let key = st
        .cache
        .as_ref()
        .filter(|_| cacheable(path, q))
        .map(|_| format!("g|{}", q.cache_key(path)));
    if let (Some(c), Some(k)) = (&st.cache, &key)
        && let Some(e) = c.get(k.clone()).await
    {
        let remaining = e.expiry.saturating_sub(now_secs());
        return Some(Upstream {
            status: StatusCode::OK,
            headers: google_headers(&st.cfg, true, remaining),
            body: e.body,
            cached: Some(true),
        });
    }
    match call.await {
        Outcome::Found(body) => {
            let ttl = st.cfg.google_cache_ttl_secs;
            if let (Some(c), Some(k)) = (&st.cache, key) {
                let entry = Entry {
                    expiry: now_secs() + ttl,
                    headers: vec![],
                    body: body.clone(),
                };
                c.put(k, entry).await;
            }
            let cached = st.cache.is_some().then_some(false);
            Some(Upstream {
                status: StatusCode::OK,
                headers: google_headers(&st.cfg, st.cache.is_some(), ttl),
                body,
                cached,
            })
        }
        Outcome::Nothing => {
            eprintln!("cnvg: google found nothing");
            None
        }
        Outcome::Unavailable(why) => {
            eprintln!("cnvg: google unavailable: {why}");
            None
        }
    }
}

/// MOTIS's degraded variant of a plan request, if there is one.
///
/// Direct `CAR` becomes `CAR_DROPOFF`. A transit request gets bike access and egress, with the access and
/// egress time raised to 60 minutes unless the request sets it (the bike alone does not reach every stop within
/// the default 15 minutes; the value the failing bench pairs were verified with, and MOTIS caps it server-side).
/// A request that sets its own access modes or a pedestrian profile (a wheelchair, say) gets no variant.
pub fn degraded_plan(q: &Query) -> Option<(Query, Source)> {
    let mut alt = q.clone();
    match q.plan_kind() {
        PlanKind::Transit => {
            if ["preTransitModes", "postTransitModes", "pedestrianProfile"]
                .iter()
                .any(|k| q.get(k).is_some())
            {
                return None;
            }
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
    if let Some(keyfile) = &st.cfg.google_key_file
        && let Some(req) = google::plan_request(q, time::OffsetDateTime::now_utc().unix_timestamp())
    {
        let live = async {
            match read_secret(keyfile).await {
                Some(k) => google::plan(&st.http, &st.cfg, &k, &req).await,
                None => Outcome::Unavailable("key file unreadable"),
            }
        };
        if let Some(up) = google_call(st, PLAN, q, live).await {
            return (up, Source::Google);
        }
    }
    let Some((alt, source)) = degraded_plan(q) else {
        return (first, Source::Motis);
    };
    match fetch(st, PLAN, &alt, Some(&alt.encode())).await {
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
            match read_secret(keyfile).await {
                Some(k) => google::geocode(&st.http, &st.cfg, &k, q).await,
                None => Outcome::Unavailable("key file unreadable"),
            }
        };
        if let Some(up) = google_call(st, GEOCODE, q, live).await {
            return (up, Source::Google);
        }
    }
    (first, Source::Motis)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn miss_detection() {
        let miss = |b: &str, k| plan_missed(b.as_bytes(), k);
        assert!(miss(r#"{"itineraries":[],"direct":[]}"#, PlanKind::Transit));
        assert!(!miss(
            r#"{"itineraries":[{"x":1}],"direct":[]}"#,
            PlanKind::Transit
        ));
        assert!(
            !miss(
                r#"{"itineraries":[],"direct":[{"x":1}]}"#,
                PlanKind::Transit
            ),
            "a street answer is an answer"
        );
        assert!(
            miss(r#"{"itineraries":[{"x":1}],"direct":[]}"#, PlanKind::Direct),
            "street-only never looks at itineraries"
        );
        assert!(!miss(
            r#"{"itineraries":[],"direct":[{"x":1}]}"#,
            PlanKind::Direct
        ));
        assert!(!miss("not json", PlanKind::Direct));
        assert!(!miss("{}", PlanKind::Direct));
        assert!(geocode_missed(b"[]"));
        assert!(!geocode_missed(br#"[{"id":"x"}]"#));
        assert!(!geocode_missed(b"nope"));
    }

    #[test]
    fn degraded_variants() {
        let p = |s: &str| degraded_plan(&Query::parse(Some(s)));
        let (alt, src) = p("fromPlace=1,1&toPlace=2,2&transitModes=&directModes=CAR,BIKE").unwrap();
        assert_eq!(
            (src, alt.list("directModes").unwrap()),
            (
                Source::MotisCarDropoff,
                vec!["CAR_DROPOFF".to_string(), "BIKE".to_string()]
            )
        );
        assert!(p("transitModes=&directModes=BIKE").is_none());
        assert!(p("transitModes=&directModes=CAR_DROPOFF").is_none());
        let (alt, src) = p("fromPlace=1,1&toPlace=2,2").unwrap();
        assert_eq!(src, Source::MotisBikeAccess);
        assert_eq!(
            (
                alt.get("preTransitModes"),
                alt.get("postTransitModes"),
                alt.get("maxPreTransitTime")
            ),
            (Some("BIKE"), Some("BIKE"), Some("3600"))
        );
        assert_eq!(
            p("maxPostTransitTime=900")
                .unwrap()
                .0
                .get("maxPostTransitTime"),
            Some("900")
        );
        for own in [
            "preTransitModes=WALK",
            "preTransitModes=CAR_PARKING",
            "postTransitModes=WALK",
            "pedestrianProfile=WHEELCHAIR",
        ] {
            assert!(
                p(&format!("fromPlace=1,1&toPlace=2,2&{own}")).is_none(),
                "{own}: the caller's own access setting is kept"
            );
        }
    }

    #[test]
    fn attribution_is_valid_json_with_the_required_notices() {
        let v: serde_json::Value = serde_json::from_str(ATTRIBUTION_JSON).unwrap();
        let ids: Vec<&str> = v["notices"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["osm", "swisstopo", "opentransportdata", "google"]);
    }

    #[tokio::test]
    async fn token_check() {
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
        assert!(
            authorised(&cfg, &HeaderMap::new()).await,
            "off without a file"
        );
        cfg.token_file = Some(f.clone());
        assert!(authorised(&cfg, &hdr("Bearer beta")).await);
        assert!(
            authorised(&cfg, &hdr("bearer beta")).await,
            "the scheme is case-insensitive"
        );
        assert!(!authorised(&cfg, &hdr("Bearer gamma")).await);
        assert!(!authorised(&cfg, &hdr("Basic beta")).await);
        assert!(!authorised(&cfg, &HeaderMap::new()).await);
        cfg.token_file = Some(dir.join("missing"));
        assert!(
            !authorised(&cfg, &hdr("Bearer alpha")).await,
            "unreadable file denies"
        );
        std::fs::remove_dir_all(dir).ok();
    }
}

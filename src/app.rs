// SPDX-License-Identifier: LGPL-3.0-only WITH LGPL-3.0-linking-exception
//! The HTTP service: routing, authentication, pass-through, fallback, the cache and single-flight.

use crate::cache::{Cache, Entry};
use crate::config::Config;
use crate::google::{self, Outcome};
use crate::query::{PlanKind, Query};
use crate::window::{self, Window};
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::Response;
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::Value;
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::sync::OnceCell;

const PLAN: &str = "/api/v6/plan";
const GEOCODE: &str = "/api/v1/geocode";
const REVERSE: &str = "/api/v1/reverse-geocode";
const ONE_TO_MANY: &str = "/api/v1/one-to-many";
const HEALTH: &str = "/health";
const ATTRIBUTION: &str = "/attribution";
/// Marks a cache entry that records "Google found nothing" (no body).
const NOTHING_MARK: &str = "x-cnvg-nothing";

/// The notices apps must show next to what cnvg returns. Static, public, never touches MOTIS or Google.
pub const ATTRIBUTION_JSON: &str = r#"{"notices":[
{"id":"osm","applies":"always","text":"© OpenStreetMap contributors","licence":"ODbL 1.0","url":"https://www.openstreetmap.org/copyright"},
{"id":"swisstopo","applies":"always","text":"© swisstopo","url":"https://www.swisstopo.admin.ch"},
{"id":"opentransportdata","applies":"always","text":"opentransportdata.swiss","url":"https://opentransportdata.swiss"},
{"id":"google","applies":"when the answer carries the header cnvg-source: google","text":"Google","url":"https://developers.google.com/maps/documentation/routes/policies","note":"Show Google's attribution as its policies require; transit legs carry agencyName and agencyUrl, which are shown too."}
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

/// Identical in-flight requests share one upstream call.
type Flights<T> = Mutex<HashMap<String, Arc<OnceCell<T>>>>;

struct State {
    cfg: Config,
    http: reqwest::Client,
    cache: Option<Cache>,
    serving: Option<Serving>,
    manifest: Mutex<Option<(PathBuf, SystemTime, Option<Window>)>>,
    motis_flights: Flights<Result<Upstream, Failure>>,
    google_flights: Flights<Option<Upstream>>,
}

/// What MOTIS really serves, as `nixgeo-serve` reports it once MOTIS answers (`CNVG_SERVING_PATH`).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Served {
    version: String,
    bundle: Option<PathBuf>,
}

fn read_served(path: &Path) -> Option<(SystemTime, Served)> {
    let mtime = std::fs::metadata(path).ok()?.modified().ok()?;
    let v: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let version = v.get("data_version")?.as_str()?.trim().to_string();
    let bundle = v.get("bundle").and_then(Value::as_str).map(PathBuf::from);
    (!version.is_empty()).then_some((mtime, Served { version, bundle }))
}

/// The serving file, re-read when it changes. MOTIS answers are cached under its `data_version`, so a new
/// bundle makes every old entry unreachable (and prunes them).
struct Serving {
    path: PathBuf,
    seen: Mutex<Option<(SystemTime, Served)>>,
}

impl Serving {
    /// The current data version, or `None` when the file is missing or unreadable (nothing is then cached).
    async fn current(&self, cache: &Cache) -> Option<Served> {
        let path = self.path.clone();
        let mtime = tokio::fs::metadata(&path).await.ok()?.modified().ok()?;
        if let Some((t, s)) = self.seen.lock().ok()?.as_ref()
            && *t == mtime
        {
            return Some(s.clone());
        }
        let (mtime, now) = tokio::task::spawn_blocking(move || read_served(&path))
            .await
            .ok()??;
        let prev = self.seen.lock().ok()?.replace((mtime, now.clone()));
        if prev.is_some_and(|(_, old)| old.version != now.version) {
            // The sweep runs in the background: no request waits for it.
            let (c, keep) = (cache.clone(), now.version.clone());
            tokio::task::spawn_blocking(move || {
                eprintln!(
                    "cnvg: data version changed, pruned {} cached answers",
                    c.prune(Some(&keep))
                );
            });
        }
        Some(now)
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A MOTIS (or Google) answer: status, a few headers and the untouched body.
#[derive(Clone)]
struct Upstream {
    status: StatusCode,
    headers: Vec<(HeaderName, HeaderValue)>,
    body: Vec<u8>,
    /// `Some(true)` served from the cache, `Some(false)` the cache was consulted and missed, `None` not cached.
    cached: Option<bool>,
}

/// Why a call to MOTIS failed.
#[derive(Clone, Copy)]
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

/// Validators and freshness headers are not replayed from the cache: they described the moment of storage.
const NOT_REPLAYED: [&str; 4] = ["cache-control", "etag", "last-modified", "expires"];

/// Builds the router, or says why not: an unusable cache file (corrupt, unwritable, or held open by another
/// process) is an error, and the binary exits with status 2 at startup. Everything that is not one of our
/// endpoints is a 404.
pub fn try_router(cfg: Config) -> Result<Router, String> {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(cfg.timeout_secs))
        .build()
        .map_err(|e| e.to_string())?;
    let cache = cfg
        .cache_path
        .as_deref()
        .map(|p| Cache::open_with(p, cfg.cache_mem_bytes))
        .transpose()?;
    let serving = cfg.serving_path.clone().map(|path| Serving {
        seen: Mutex::new(read_served(&path)),
        path,
    });
    if let Some(c) = &cache {
        // Startup housekeeping: drop MOTIS answers of other data versions and expired Google answers. With no
        // readable serving file the version is unknown, and MOTIS answers are left alone (and unused).
        let keep = serving
            .as_ref()
            .and_then(|s| s.seen.lock().ok()?.as_ref().map(|(_, v)| v.version.clone()));
        eprintln!(
            "cnvg: cache pruned {} entries at startup",
            c.prune(keep.as_deref())
        );
    }
    let state = Arc::new(State {
        cfg,
        http,
        cache,
        serving,
        manifest: Mutex::new(None),
        motis_flights: Mutex::new(HashMap::new()),
        google_flights: Mutex::new(HashMap::new()),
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

/// Runs `work` once for all concurrent callers with the same key; the others wait and get a copy of its result.
/// The entry is removed when the call is done, so this is deduplication of work in flight, not a cache.
async fn single<T: Clone>(flights: &Flights<T>, key: String, work: impl Future<Output = T>) -> T {
    let cell = flights
        .lock()
        .ok()
        .map(|mut m| m.entry(key.clone()).or_default().clone());
    let Some(cell) = cell else { return work.await };
    let out = cell.get_or_init(|| work).await.clone();
    if let Ok(mut m) = flights.lock()
        && m.get(&key).is_some_and(|c| Arc::ptr_eq(c, &cell))
    {
        m.remove(&key);
    }
    out
}

/// The bundle's timetable window, from the configured manifest or `<bundle>/manifest.json` of the serving file.
/// Re-read when the file changes. `None` means plan times are never shifted.
async fn window(st: &State) -> Option<Window> {
    let path = match &st.cfg.manifest_path {
        Some(p) => p.clone(),
        None => {
            let (s, c) = (st.serving.as_ref()?, st.cache.as_ref()?);
            s.current(c).await?.bundle?.join("manifest.json")
        }
    };
    let mtime = tokio::fs::metadata(&path).await.ok()?.modified().ok()?;
    if let Some((p, t, w)) = st.manifest.lock().ok()?.as_ref()
        && *p == path
        && *t == mtime
    {
        return w.clone();
    }
    let w = tokio::fs::read(&path)
        .await
        .ok()
        .and_then(|b| Window::from_manifest(&b));
    *st.manifest.lock().ok()? = Some((path, mtime, w.clone()));
    w
}

fn rfc3339(t: i64) -> Option<String> {
    OffsetDateTime::from_unix_timestamp(t)
        .ok()?
        .format(&Rfc3339)
        .ok()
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
    let q = Query::parse(uri.query());
    // `cnvgFinal=true` marks a finished search (not a keystroke); it is ours and is not sent to MOTIS.
    let final_search = q.get("cnvgFinal") == Some("true");
    let mut qm = q.clone();
    qm.without("cnvgFinal");
    // A transit request outside the bundle's timetable window (or on a gap day) is asked for the same weekday
    // and clock time inside it; the answer is shifted back below.
    let mut shift: Option<(i64, i64)> = None;
    if path == PLAN
        && qm.plan_kind() == PlanKind::Transit
        && qm.get("pageCursor").is_none()
        && let Some(t) = qm
            .get("time")
            .and_then(|t| OffsetDateTime::parse(t.trim(), &Rfc3339).ok())
            .map(|d| d.unix_timestamp())
        && let Some(w) = window(st).await
        && let Some((delta, weeks)) = w.shift_into(t)
        && let Some(shifted) = rfc3339(t + delta)
    {
        qm.set("time", &shifted);
        shift = Some((delta, weeks));
    }
    let forwarded = if shift.is_some() || q.get("cnvgFinal").is_some() {
        Some(qm.encode())
    } else {
        uri.query().map(str::to_string)
    };
    let first = match fetch(st, path, &qm, forwarded.as_deref()).await {
        Ok(u) => u,
        Err(Failure::Timeout) => return plain(StatusCode::GATEWAY_TIMEOUT, "motis timed out\n"),
        Err(Failure::Other) => return plain(StatusCode::BAD_GATEWAY, "motis unreachable\n"),
    };
    let (mut up, source) = match path {
        PLAN if first.status == StatusCode::OK => plan_fallback(st, &q, &qm, first).await,
        GEOCODE if first.status == StatusCode::OK && final_search => {
            geocode_fallback(st, &q, first).await
        }
        _ => (first, Source::Motis),
    };
    // A Google answer was asked for the caller's own time; a MOTIS answer is shifted back.
    if let Some((delta, weeks)) = shift
        && source != Source::Google
        && up.status == StatusCode::OK
    {
        up.body = window::unshift(&up.body, delta, q.get("time").unwrap_or(""));
        if let Ok(v) = HeaderValue::from_str(&format!("{:+}d", weeks * 7)) {
            up.headers
                .push((HeaderName::from_static("cnvg-time-shift"), v));
        }
    }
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
        .filter(|(k, _)| !NOT_REPLAYED.contains(&k.as_str()))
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

/// A MOTIS call. Identical requests in flight share one call. It goes through the cache when there is one, the
/// serving file gives a data version and the request is cacheable; entries have no expiry and die with the
/// data version.
async fn fetch(st: &State, path: &str, q: &Query, raw: Option<&str>) -> Result<Upstream, Failure> {
    let key = match (&st.cache, &st.serving) {
        (Some(c), Some(s)) if cacheable(path, q) => s
            .current(c)
            .await
            .map(|v| format!("m|{}|{}", v.version, q.cache_key(path))),
        _ => None,
    };
    let flight = key
        .clone()
        .unwrap_or_else(|| format!("u|{path}?{}", raw.unwrap_or("")));
    single(&st.motis_flights, flight, async {
        let (Some(cache), Some(key)) = (&st.cache, key) else {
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
    })
    .await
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

async fn read_secret(path: &Path) -> Option<String> {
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

/// The headers of a Google answer: JSON, and for downstream caches `no-store` (when configured) or, only when
/// the answer really is stored, a `max-age` that cannot outlive the entry. An answer that is not stored says
/// nothing about freshness.
fn google_headers(cfg: &Config, stored: bool, remaining: u64) -> Vec<(HeaderName, HeaderValue)> {
    let mut h = vec![(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    )];
    if cfg.google_no_store {
        h.push((header::CACHE_CONTROL, HeaderValue::from_static("no-store")));
    } else if stored && let Ok(v) = HeaderValue::from_str(&format!("max-age={remaining}")) {
        h.push((header::CACHE_CONTROL, v));
    }
    h
}

/// Runs one Google call, through the cache and single-flight: identical requests in flight share one call. The
/// answer is keyed by the normalised request and lives for the configured TTL. The outcome class is logged
/// (never a payload).
async fn google_call(
    st: &State,
    path: &str,
    q: &Query,
    call: impl Future<Output = Outcome>,
) -> Option<Upstream> {
    let key = st
        .cache
        .as_ref()
        .filter(|_| cacheable(path, q))
        .map(|_| format!("g|{}", q.cache_key(path)));
    let flight = key
        .clone()
        .unwrap_or_else(|| format!("gu|{}", q.cache_key(path)));
    single(&st.google_flights, flight, async {
        if let (Some(c), Some(k)) = (&st.cache, &key)
            && let Some(e) = c.get(k.clone()).await
        {
            if e.headers.iter().any(|(k, _)| k == NOTHING_MARK) {
                // Google already said it found nothing for this request, within the TTL.
                eprintln!("cnvg: google found nothing (remembered)");
                return None;
            }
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
                let stored = key.is_some();
                if let (Some(c), Some(k)) = (&st.cache, key) {
                    c.put(
                        k,
                        Entry {
                            expiry: now_secs() + ttl,
                            headers: vec![],
                            body: body.clone(),
                        },
                    )
                    .await;
                }
                Some(Upstream {
                    status: StatusCode::OK,
                    headers: google_headers(&st.cfg, stored, ttl),
                    body,
                    cached: stored.then_some(false),
                })
            }
            Outcome::Nothing => {
                eprintln!("cnvg: google found nothing");
                // A genuine empty answer is remembered for the TTL (refusals and failures never are).
                if let (Some(c), Some(k)) = (&st.cache, key) {
                    let entry = Entry {
                        expiry: now_secs() + st.cfg.google_cache_ttl_secs,
                        headers: vec![(NOTHING_MARK.into(), "1".into())],
                        body: vec![],
                    };
                    c.put(k, entry).await;
                }
                None
            }
            Outcome::Unavailable(why) => {
                eprintln!("cnvg: google unavailable: {why}");
                None
            }
        }
    })
    .await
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

/// `q` is the caller's request (Google is asked for its own time); `qm` is what MOTIS was asked (possibly
/// shifted into the timetable window), and the degraded variant is built from it.
async fn plan_fallback(st: &State, q: &Query, qm: &Query, first: Upstream) -> (Upstream, Source) {
    let kind = qm.plan_kind();
    if !plan_missed(&first.body, kind) {
        return (first, Source::Motis);
    }
    if st.cfg.google_routes
        && let Some(keyfile) = &st.cfg.google_key_file
        && let Some(req) = google::plan_request(q, OffsetDateTime::now_utc().unix_timestamp())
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
    let Some((alt, source)) = degraded_plan(qm) else {
        return (first, Source::Motis);
    };
    match fetch(st, PLAN, &alt, Some(&alt.encode())).await {
        Ok(u) if u.status == StatusCode::OK && !plan_missed(&u.body, kind) => (u, source),
        Ok(_) => (first, Source::Motis),
        Err(f) => {
            // The caller gets MOTIS's original answer; the operator can see that the variant itself failed.
            eprintln!(
                "cnvg: {} variant failed: {}",
                source.as_str(),
                if matches!(f, Failure::Timeout) {
                    "timeout"
                } else {
                    "unreachable"
                }
            );
            (first, Source::Motis)
        }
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

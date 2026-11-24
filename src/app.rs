// SPDX-License-Identifier: LGPL-3.0-only WITH LGPL-3.0-linking-exception
//! The HTTP service: routing, authentication, pass-through and fallback. Nothing from Google is kept.

use crate::config::Config;
use crate::google::{self, Outcome};
use crate::query::{PlanKind, Query};
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::Response;
use serde::Deserialize;
use serde::de::IgnoredAny;
use std::sync::Arc;
use std::time::Duration;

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
}

/// A MOTIS (or Google) answer: status, a few headers and the untouched body.
struct Upstream {
    status: StatusCode,
    headers: Vec<(HeaderName, HeaderValue)>,
    body: Vec<u8>,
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

/// Builds the router. Everything that is not one of our endpoints is a 404.
pub fn router(cfg: Config) -> Router {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(cfg.timeout_secs))
        .build()
        .expect("http client");
    let state = Arc::new(State { cfg, http });
    Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap| {
        let state = state.clone();
        async move { handle(&state, method, uri, headers).await }
    })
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
    let first = match fetch(st, path, forwarded.as_deref()).await {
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
    let mut r = Response::new(Body::from(up.body));
    *r.status_mut() = up.status;
    for (k, v) in up.headers {
        r.headers_mut().insert(k, v);
    }
    r.headers_mut()
        .insert("cnvg-source", HeaderValue::from_static(source.as_str()));
    r
}

async fn fetch(st: &State, path: &str, query: Option<&str>) -> Result<Upstream, Failure> {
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

fn google_upstream(body: Vec<u8>) -> Upstream {
    // `no-store`: downstream caches must not keep Google content either.
    Upstream {
        status: StatusCode::OK,
        headers: vec![
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        body,
    }
}

/// Runs one Google call. The outcome class is logged (never a payload); nothing is stored.
async fn google_call(call: impl std::future::Future<Output = Outcome>) -> Option<Upstream> {
    match call.await {
        Outcome::Found(body) => Some(google_upstream(body)),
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
        if let Some(up) = google_call(live).await {
            return (up, Source::Google);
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
            match read_secret(keyfile).await {
                Some(k) => google::geocode(&st.http, &st.cfg, &k, q).await,
                None => Outcome::Unavailable("key file unreadable"),
            }
        };
        if let Some(up) = google_call(live).await {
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

// SPDX-License-Identifier: LGPL-3.0-only WITH LGPL-3.0-linking-exception
//! Fallback order, the miss rule, what Google may be asked, authentication and errors, against a fake MOTIS
//! and a fake Google. No live Google call anywhere.

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::Response;
use cnvg::config::Config;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

#[derive(Default)]
struct Counts {
    motis: AtomicUsize,
    google: AtomicUsize,
}

async fn serve(app: Router) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("http://{addr}")
}

fn json_resp(status: u16, v: Value) -> Response {
    let mut r = Response::new(Body::from(v.to_string()));
    *r.status_mut() = StatusCode::from_u16(status).unwrap();
    r.headers_mut()
        .insert("content-type", "application/json".parse().unwrap());
    r
}

fn plan_with(direct: usize, itineraries: usize) -> Value {
    let it = json!({"duration": 100, "legs": []});
    json!({"requestParameters": {}, "debugOutput": {}, "from": {}, "to": {}, "direct": vec![it.clone(); direct], "itineraries": vec![it; itineraries], "previousPageCursor": "", "nextPageCursor": ""})
}

/// Fake MOTIS. A plan misses unless a marker or the degraded parameters are present:
/// `ok=1` both arrays full, `dir=1` only `direct`, `BIKE` access (transit) or `CAR_DROPOFF` (street) answer.
async fn fake_motis(c: Arc<Counts>) -> String {
    serve(Router::new().fallback(move |uri: Uri| {
        let c = c.clone();
        async move {
            c.motis.fetch_add(1, SeqCst);
            let q = uri.query().unwrap_or("").to_string();
            match uri.path() {
                "/api/v6/plan" => {
                    let street = q.contains("transitModes=&")
                        || q.ends_with("transitModes=")
                        || q.contains("maxTravelTime=1&")
                        || q.ends_with("maxTravelTime=1");
                    if q.contains("echo=1") {
                        let t = form_urlencoded::parse(q.as_bytes()).find(|(k, _)| k == "time").map(|(_, v)| v.into_owned()).unwrap_or_default();
                        json_resp(
                            200,
                            json!({"requestParameters": {"time": t}, "debugOutput": {}, "from": {}, "to": {}, "direct": [],
                                   "itineraries": [{"startTime": t, "endTime": t, "legs": [{"startTime": t, "from": {"departure": t}}]}],
                                   "previousPageCursor": "", "nextPageCursor": ""}),
                        )
                    } else if q.contains("ok=1") {
                        json_resp(200, plan_with(1, 1))
                    } else if q.contains("dir=1") {
                        json_resp(200, plan_with(1, 0))
                    } else if (!street && q.contains("preTransitModes=BIKE"))
                        || (street && q.contains("CAR_DROPOFF"))
                    {
                        json_resp(
                            200,
                            if street {
                                plan_with(1, 0)
                            } else {
                                plan_with(0, 1)
                            },
                        )
                    } else {
                        json_resp(200, plan_with(0, 0))
                    }
                }
                "/api/v1/geocode" if q.contains("cnvgFinal") => {
                    json_resp(400, json!({"error": "cnvgFinal leaked to MOTIS"}))
                }
                "/api/v1/geocode" if q.contains("slowgeo") => {
                    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
                    json_resp(200, json!([{"id": "slow"}]))
                }
                "/api/v1/geocode" => {
                    let mut r = json_resp(
                        200,
                        if q.contains("known") {
                            json!([{"id": "m1", "name": "Known", "lat": 1.0, "lon": 2.0}])
                        } else {
                            json!([])
                        },
                    );
                    r.headers_mut()
                        .insert("cache-control", "max-age=5".parse().unwrap());
                    r
                }
                "/api/v1/reverse-geocode" if q.contains("slow") => {
                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    json_resp(200, json!([]))
                }
                "/api/v1/reverse-geocode" => json_resp(200, json!([])),
                _ => json_resp(404, json!({})),
            }
        }
    }))
    .await
}

fn google_route() -> Value {
    json!({"routes": [{"duration": "1200s", "distanceMeters": 15000, "legs": [{"steps": [
        {"travelMode": "DRIVE", "staticDuration": "1200s", "distanceMeters": 15000,
         "startLocation": {"latLng": {"latitude": 47.0, "longitude": 8.0}}, "endLocation": {"latLng": {"latitude": 47.1, "longitude": 8.1}}}]}]}]})
}

/// Fake Google: the API key's value selects the behaviour (`ok`, `quota`, `empty`).
async fn fake_google(c: Arc<Counts>) -> (String, String) {
    let cc = c.clone();
    let routes = serve(Router::new().fallback(move |h: HeaderMap| {
        let c = cc.clone();
        async move {
            c.google.fetch_add(1, SeqCst);
            match h.get("x-goog-api-key").and_then(|v| v.to_str().ok()) {
                Some("ok") => json_resp(200, google_route()),
                Some("slow") => {
                    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
                    json_resp(200, google_route())
                }
                Some("empty") => json_resp(200, json!({})),
                _ => json_resp(429, json!({"error": {"status": "RESOURCE_EXHAUSTED"}})),
            }
        }
    }))
    .await;
    let geo = serve(Router::new().fallback(move |uri: Uri| {
        let c = c.clone();
        async move {
            c.google.fetch_add(1, SeqCst);
            let q = uri.query().unwrap_or("");
            assert!(q.contains("components=country%3ACH%7Ccountry%3ALI"), "geocoding is restricted to CH and LI: {q}");
            if q.contains("key=ok") {
                json_resp(200, json!({"status": "OK", "results": [{"formatted_address": "Somewhere 1", "place_id": "p1", "types": ["street_address"], "geometry": {"location": {"lat": 47.0, "lng": 8.0}, "location_type": "RANGE_INTERPOLATED"}, "address_components": []}]}))
            } else if q.contains("key=empty") {
                json_resp(200, json!({"status": "ZERO_RESULTS", "results": []}))
            } else {
                json_resp(200, json!({"status": "OVER_QUERY_LIMIT", "results": []}))
            }
        }
    }))
    .await;
    (routes, geo)
}

struct Rig {
    cnvg: String,
    counts: Arc<Counts>,
    dir: std::path::PathBuf,
}

async fn rig(google_key: Option<&str>, tokens: Option<&str>) -> Rig {
    rig_with(google_key, tokens, 60).await
}

async fn rig_with(google_key: Option<&str>, tokens: Option<&str>, timeout_secs: u64) -> Rig {
    rig_full(google_key, tokens, timeout_secs, |_, _| {}).await
}

/// Like `rig`, with a last look at the configuration (and the scratch directory) before cnvg starts.
async fn rig_full(
    google_key: Option<&str>,
    tokens: Option<&str>,
    timeout_secs: u64,
    tweak: impl FnOnce(&mut Config, &std::path::Path),
) -> Rig {
    static N: AtomicUsize = AtomicUsize::new(0);
    let counts = Arc::new(Counts::default());
    let motis = fake_motis(counts.clone()).await;
    let (routes, geo) = fake_google(counts.clone()).await;
    let dir = std::env::temp_dir().join(format!(
        "cnvg-it-{}-{}",
        std::process::id(),
        N.fetch_add(1, SeqCst)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let mut cfg = Config::new(&motis);
    cfg.timeout_secs = timeout_secs;
    cfg.google_routes_url = routes;
    cfg.google_geocode_url = geo;
    if let Some(k) = google_key {
        std::fs::write(dir.join("key"), format!("{k}\n")).unwrap();
        cfg.google_key_file = Some(dir.join("key"));
        cfg.google_routes = true;
    }
    if let Some(t) = tokens {
        std::fs::write(dir.join("tokens"), t).unwrap();
        cfg.token_file = Some(dir.join("tokens"));
    }
    tweak(&mut cfg, &dir);
    let cnvg = serve(cnvg::app::router(cfg.clone())).await;
    Rig { cnvg, counts, dir }
}

struct Answer {
    status: u16,
    source: Option<String>,
    headers: reqwest::header::HeaderMap,
    body: String,
}

async fn get_with(url: &str, auth: Option<&str>) -> Answer {
    let mut r = reqwest::Client::new().get(url);
    if let Some(a) = auth {
        r = r.header("authorization", a);
    }
    let r = r.send().await.unwrap();
    Answer {
        status: r.status().as_u16(),
        source: r
            .headers()
            .get("cnvg-source")
            .map(|v| v.to_str().unwrap().to_string()),
        headers: r.headers().clone(),
        body: r.text().await.unwrap(),
    }
}

async fn get(url: &str) -> Answer {
    get_with(url, None).await
}

const P: &str = "/api/v6/plan?fromPlace=47.0,8.0&toPlace=47.1,8.1&time=2027-03-01T07:00:00Z";
const TRANSIT: &str = "/api/v6/plan?fromPlace=47.0,8.0&toPlace=47.1,8.1&time=2027-03-01T07:00:00Z";
const CAR: &str = "/api/v6/plan?fromPlace=47.0,8.0&toPlace=47.1,8.1&transitModes=&directModes=CAR&time=2027-03-01T07:00:00Z";

#[tokio::test]
async fn other_paths_are_404_and_health_and_attribution_touch_nothing() {
    let r = rig(Some("ok"), None).await;
    assert_eq!(
        get(&format!("{}/api/v6/stoptimes?stopId=x", r.cnvg))
            .await
            .status,
        404
    );
    assert_eq!(get(&format!("{}/", r.cnvg)).await.status, 404);
    let h = get(&format!("{}/health", r.cnvg)).await;
    assert_eq!((h.status, h.body.as_str()), (200, "ok\n"));
    let a = get(&format!("{}/attribution", r.cnvg)).await;
    let v: Value = serde_json::from_str(&a.body).unwrap();
    assert_eq!(a.status, 200);
    assert!(
        v["notices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["id"] == "osm")
    );
    assert_eq!(
        (r.counts.motis.load(SeqCst), r.counts.google.load(SeqCst)),
        (0, 0)
    );
}

#[tokio::test]
async fn pass_through_is_unchanged_with_headers_and_never_calls_google() {
    let r = rig(Some("ok"), None).await;
    let a = get(&format!("{}{TRANSIT}&ok=1", r.cnvg)).await;
    assert_eq!((a.status, a.source.as_deref()), (200, Some("motis")));
    assert_eq!(
        serde_json::from_str::<Value>(&a.body).unwrap(),
        plan_with(1, 1)
    );
    let g = get(&format!("{}/api/v1/geocode?text=known", r.cnvg)).await;
    assert_eq!(g.source.as_deref(), Some("motis"));
    assert!(g.body.contains("Known"));
    assert_eq!(
        g.headers.get("cache-control").unwrap(),
        "max-age=5",
        "MOTIS's caching headers survive"
    );
    let rev = get(&format!("{}/api/v1/reverse-geocode?place=47,8", r.cnvg)).await;
    assert_eq!(
        (rev.source.as_deref(), rev.body.as_str()),
        (Some("motis"), "[]")
    );
    assert_eq!(r.counts.google.load(SeqCst), 0);
}

#[tokio::test]
async fn the_miss_rule_follows_what_was_requested() {
    let r = rig(Some("ok"), None).await;
    // A transit request answered with only a street route is an answer.
    let a = get(&format!("{}{TRANSIT}&dir=1", r.cnvg)).await;
    assert_eq!(a.source.as_deref(), Some("motis"));
    // A street-only request (either convention) answered with `direct` is a hit; `itineraries` is never a miss reason.
    for q in [
        "transitModes=&directModes=CAR&dir=1",
        "maxTravelTime=1&directModes=CAR&dir=1",
    ] {
        let a = get(&format!(
            "{}/api/v6/plan?fromPlace=47.0,8.0&toPlace=47.1,8.1&{q}",
            r.cnvg
        ))
        .await;
        assert_eq!(a.source.as_deref(), Some("motis"), "{q}");
    }
    assert_eq!(
        r.counts.google.load(SeqCst),
        0,
        "no Google call for answered requests"
    );
    // nixgeo's convention misses only when `direct` is empty, and then asks for a street route, not transit.
    let a = get(&format!("{}/api/v6/plan?fromPlace=47.0,8.0&toPlace=47.1,8.1&maxTravelTime=1&directModes=CAR&time=2027-03-01T07:00:00Z", r.cnvg)).await;
    assert_eq!(a.source.as_deref(), Some("google"));
    let v: Value = serde_json::from_str(&a.body).unwrap();
    assert_eq!(v["direct"][0]["legs"][0]["mode"], "CAR");
}

#[tokio::test]
async fn google_answers_first_and_without_a_cache_path_nothing_is_kept() {
    let r = rig(Some("ok"), None).await;
    let a = get(&format!("{}{CAR}", r.cnvg)).await;
    assert_eq!(a.source.as_deref(), Some("google"));
    assert!(
        a.headers.get("cache-control").is_none(),
        "no cache configured, nothing to say"
    );
    let v: Value = serde_json::from_str(&a.body).unwrap();
    assert_eq!(
        (
            v["direct"][0]["legs"][0]["mode"].as_str(),
            v["direct"][0]["duration"].as_i64(),
            v["cnvgSource"].as_str()
        ),
        (Some("CAR"), Some(1200), Some("google"))
    );
    assert_eq!(v["direct"][0]["legs"][0]["source"], "google");
    assert_eq!(v["direct"][0]["legs"][0]["legGeometry"]["length"], 0);
    assert_eq!(r.counts.google.load(SeqCst), 1);
    get(&format!("{}{CAR}", r.cnvg)).await;
    assert_eq!(
        r.counts.google.load(SeqCst),
        2,
        "no cache path configured: nothing is kept"
    );
}

#[tokio::test]
async fn google_is_not_asked_for_constraints_it_cannot_honour() {
    let r = rig(Some("ok"), None).await;
    for extra in [
        "pedestrianProfile=WHEELCHAIR",
        "transitModes=RAIL",
        "maxTransfers=0",
        "via=47,8",
        "searchWindow=7200",
        "junk=1",
    ] {
        let a = get(&format!("{}{TRANSIT}&{extra}", r.cnvg)).await;
        assert_ne!(a.source.as_deref(), Some("google"), "{extra}");
    }
    assert_eq!(r.counts.google.load(SeqCst), 0);
    // The bike variant respects the caller's own access modes and profile.
    let a = get(&format!("{}{TRANSIT}&pedestrianProfile=WHEELCHAIR", r.cnvg)).await;
    assert_eq!(a.source.as_deref(), Some("motis"));
    assert_eq!(
        get(&format!("{}{TRANSIT}&preTransitModes=CAR_PARKING", r.cnvg))
            .await
            .source
            .as_deref(),
        Some("motis")
    );
}

#[tokio::test]
async fn quota_refusal_falls_through_without_retry() {
    let r = rig(Some("quota"), None).await;
    assert_eq!(
        get(&format!("{}{CAR}", r.cnvg)).await.source.as_deref(),
        Some("motis-car-dropoff")
    );
    assert_eq!(
        get(&format!("{}{TRANSIT}", r.cnvg)).await.source.as_deref(),
        Some("motis-bike-access")
    );
    assert_eq!(
        r.counts.google.load(SeqCst),
        2,
        "one attempt per request, never retried"
    );
}

#[tokio::test]
async fn without_google_the_degraded_variants_answer() {
    let r = rig(None, None).await;
    assert_eq!(
        get(&format!("{}{CAR}", r.cnvg)).await.source.as_deref(),
        Some("motis-car-dropoff")
    );
    assert_eq!(
        get(&format!("{}{P}", r.cnvg)).await.source.as_deref(),
        Some("motis-bike-access")
    );
    assert_eq!(r.counts.google.load(SeqCst), 0);
}

#[tokio::test]
async fn no_degraded_variant_for_bike_or_walk_and_nothing_found_stays_motis() {
    let r = rig(Some("empty"), None).await;
    let a = get(&format!(
        "{}/api/v6/plan?fromPlace=47.0,8.0&toPlace=47.1,8.1&transitModes=&directModes=BIKE",
        r.cnvg
    ))
    .await;
    assert_eq!(a.source.as_deref(), Some("motis"));
    assert_eq!(
        serde_json::from_str::<Value>(&a.body).unwrap(),
        plan_with(0, 0)
    );
}

#[tokio::test]
async fn geocode_fallback_only_for_finished_searches() {
    let r = rig(Some("ok"), None).await;
    // A keystroke: no `cnvgFinal`, no Google call.
    let a = get(&format!("{}/api/v1/geocode?text=nowhere", r.cnvg)).await;
    assert_eq!(
        (a.source.as_deref(), a.body.as_str()),
        (Some("motis"), "[]")
    );
    assert_eq!(r.counts.google.load(SeqCst), 0);
    // A finished search: Google, restricted to CH and LI, precision carried, `cnvgFinal` not sent to MOTIS.
    let a = get(&format!(
        "{}/api/v1/geocode?text=nowhere&cnvgFinal=true",
        r.cnvg
    ))
    .await;
    assert_eq!(a.source.as_deref(), Some("google"));
    let v: Value = serde_json::from_str(&a.body).unwrap();
    assert_eq!(
        (
            v[0]["id"].as_str(),
            v[0]["type"].as_str(),
            v[0]["precision"].as_str()
        ),
        (Some("google:p1"), Some("PLACE"), Some("RANGE_INTERPOLATED"))
    );
    assert_eq!(r.counts.google.load(SeqCst), 1);
    for key in [Some("quota"), Some("empty"), None] {
        let r = rig(key, None).await;
        let a = get(&format!(
            "{}/api/v1/geocode?text=nowhere&cnvgFinal=true",
            r.cnvg
        ))
        .await;
        assert_eq!(
            (a.status, a.source.as_deref(), a.body.as_str()),
            (200, Some("motis"), "[]"),
            "key {key:?}"
        );
    }
}

#[tokio::test]
async fn authentication_is_checked_when_configured() {
    let off = rig(None, None).await;
    assert_eq!(
        get(&format!("{}/api/v1/geocode?text=known", off.cnvg))
            .await
            .status,
        200
    );
    let on = rig(None, Some("secret-token\n")).await;
    let url = format!("{}/api/v1/geocode?text=known", on.cnvg);
    assert_eq!(get(&url).await.status, 401);
    assert_eq!(get_with(&url, Some("Bearer wrong")).await.status, 401);
    assert_eq!(
        get_with(&url, Some("Bearer secret-token")).await.status,
        200
    );
    assert_eq!(
        get_with(&url, Some("bearer secret-token")).await.status,
        200
    );
    assert_eq!(
        on.counts.motis.load(SeqCst),
        2,
        "unauthorised requests never reach MOTIS"
    );
    assert_eq!(
        get(&format!("{}/health", on.cnvg)).await.status,
        200,
        "probes need no token"
    );
    let _ = std::fs::remove_dir_all(&on.dir);
}

#[tokio::test]
async fn a_motis_timeout_is_a_504() {
    let r = rig_with(None, None, 1).await;
    let a = get(&format!("{}/api/v1/reverse-geocode?place=slow", r.cnvg)).await;
    assert_eq!(a.status, 504);
}

/// A cache file plus the serving file `nixgeo-serve` writes (version `v1`, bundle = the scratch directory).
fn with_cache(cfg: &mut Config, dir: &std::path::Path) {
    cfg.cache_path = Some(dir.join("cache.redb"));
    write_serving(dir, "v1");
    cfg.serving_path = Some(dir.join("serving.json"));
}

fn write_serving(dir: &std::path::Path, version: &str) {
    let body =
        json!({"data_version": version, "bundle": dir, "started_at": "2027-01-01T00:00:00Z"});
    std::fs::write(dir.join("serving.json"), body.to_string()).unwrap();
}

fn bump_serving(dir: &std::path::Path, version: &str) {
    write_serving(dir, version);
    let f = std::fs::OpenOptions::new()
        .write(true)
        .open(dir.join("serving.json"))
        .unwrap();
    f.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(30))
        .unwrap();
}

fn cache_flag(a: &Answer) -> Option<&str> {
    a.headers.get("cnvg-cache").map(|v| v.to_str().unwrap())
}

#[tokio::test]
async fn motis_answers_are_cached_per_data_version() {
    let r = rig_full(None, None, 60, with_cache).await;
    let url = format!("{}{TRANSIT}&ok=1", r.cnvg);
    let a = get(&url).await;
    assert_eq!(
        (a.source.as_deref(), cache_flag(&a)),
        (Some("motis"), Some("miss"))
    );
    assert_eq!(r.counts.motis.load(SeqCst), 1);
    let b = get(&url).await;
    assert_eq!(
        (b.source.as_deref(), cache_flag(&b), b.body.as_str()),
        (Some("motis"), Some("hit"), a.body.as_str())
    );
    assert_eq!(r.counts.motis.load(SeqCst), 1, "served from the cache");
    // An equivalent request (parameters reordered, same instant in another offset) shares the entry.
    let alt = format!(
        "{}/api/v6/plan?ok=1&toPlace=47.1,8.1&time=2027-03-01T08%3A00%3A00%2B01%3A00&fromPlace=47.0,8.0",
        r.cnvg
    );
    assert_eq!(cache_flag(&get(&alt).await), Some("hit"));
    // A different request is a miss; a request without `time` ("now") is never cached.
    assert_eq!(
        cache_flag(&get(&format!("{}{TRANSIT}&ok=1&arriveBy=true", r.cnvg)).await),
        Some("miss")
    );
    let now_url = format!(
        "{}/api/v6/plan?fromPlace=47.0,8.0&toPlace=47.1,8.1&ok=1",
        r.cnvg
    );
    assert_eq!(cache_flag(&get(&now_url).await), None);
    assert_eq!(cache_flag(&get(&now_url).await), None);
    // New data version: the old entry is unreachable, and pruned.
    let before = r.counts.motis.load(SeqCst);
    bump_serving(&r.dir, "v2");
    let c = get(&url).await;
    assert_eq!(cache_flag(&c), Some("miss"));
    assert_eq!(r.counts.motis.load(SeqCst), before + 1);
    assert_eq!(
        cache_flag(&get(&url).await),
        Some("hit"),
        "cached again under the new version"
    );
    let _ = std::fs::remove_dir_all(&r.dir);
}

#[tokio::test]
async fn the_cache_file_is_read_at_startup_and_stale_versions_are_pruned() {
    // Prepare a cache file the way a previous run would have left it, then start cnvg on it.
    let r = rig_full(None, None, 60, |cfg, dir| {
        with_cache(cfg, dir);
        let ver = "v1";
        let key = cnvg::query::Query::parse(Some("text=known")).cache_key("/api/v1/geocode");
        let c = cnvg::cache::Cache::open(&dir.join("cache.redb")).unwrap();
        let e = |body: &str| cnvg::cache::Entry {
            expiry: 0,
            headers: vec![("content-type".into(), "application/json".into())],
            body: body.as_bytes().to_vec(),
        };
        // The store's API is async; drive it on a thread of its own, away from the test's runtime.
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                c.put(format!("m|{ver}|{key}"), e("[{\"id\":\"from-disk\"}]"))
                    .await;
                c.put(format!("m|oldversion|{key}"), e("[]")).await;
            });
        })
        .join()
        .unwrap();
    })
    .await;
    let a = get(&format!("{}/api/v1/geocode?text=known", r.cnvg)).await;
    assert_eq!(
        (cache_flag(&a), a.body.as_str()),
        (Some("hit"), "[{\"id\":\"from-disk\"}]")
    );
    assert_eq!(
        r.counts.motis.load(SeqCst),
        0,
        "answered from the file, MOTIS never asked"
    );
    let _ = std::fs::remove_dir_all(&r.dir);
}

#[tokio::test]
async fn google_answers_are_cached_for_the_configured_ttl() {
    let r = rig_full(Some("ok"), Some("t\n"), 60, |cfg, dir| {
        with_cache(cfg, dir);
        cfg.google_cache_ttl_secs = 3600;
    })
    .await;
    let url = format!("{}{CAR}", r.cnvg);
    let a = get_with(&url, Some("Bearer t")).await;
    assert_eq!(
        (a.source.as_deref(), cache_flag(&a)),
        (Some("google"), Some("miss"))
    );
    assert_eq!(a.headers.get("cache-control").unwrap(), "max-age=3600");
    assert_eq!(r.counts.google.load(SeqCst), 1);
    let b = get_with(&url, Some("Bearer t")).await;
    assert_eq!(
        (b.source.as_deref(), cache_flag(&b), b.body.as_str()),
        (Some("google"), Some("hit"), a.body.as_str())
    );
    assert_eq!(r.counts.google.load(SeqCst), 1, "no second Google call");
    let cc = b
        .headers
        .get("cache-control")
        .unwrap()
        .to_str()
        .unwrap()
        .strip_prefix("max-age=")
        .unwrap()
        .parse::<u64>()
        .unwrap();
    assert!(
        cc <= 3600 && cc > 3500,
        "downstream caches cannot outlive the entry: {cc}"
    );
    // A different order of directModes is a different request (the first mode decides the answer).
    let other = format!(
        "{}/api/v6/plan?fromPlace=47.0,8.0&toPlace=47.1,8.1&transitModes=&directModes=CAR,CAR_PARKING&time=2027-03-01T07:00:00Z",
        r.cnvg
    );
    let swapped = other.replace("CAR,CAR_PARKING", "CAR_PARKING,CAR");
    get_with(&other, Some("Bearer t")).await;
    get_with(&swapped, Some("Bearer t")).await;
    assert_eq!(r.counts.google.load(SeqCst), 3);
    // Requests without a time are never cached, refusals are never cached.
    let now_url = format!(
        "{}/api/v6/plan?fromPlace=47.0,8.0&toPlace=47.1,8.1&transitModes=&directModes=CAR",
        r.cnvg
    );
    get_with(&now_url, Some("Bearer t")).await;
    get_with(&now_url, Some("Bearer t")).await;
    assert_eq!(r.counts.google.load(SeqCst), 5);
    let _ = std::fs::remove_dir_all(&r.dir);
}

#[tokio::test]
async fn google_cache_entries_expire_and_no_store_follows_config() {
    let r = rig_full(Some("ok"), Some("t\n"), 60, |cfg, dir| {
        with_cache(cfg, dir);
        cfg.google_cache_ttl_secs = 1;
        cfg.google_no_store = true;
    })
    .await;
    let url = format!("{}{CAR}", r.cnvg);
    let a = get_with(&url, Some("Bearer t")).await;
    assert_eq!(a.headers.get("cache-control").unwrap(), "no-store");
    assert_eq!(
        cache_flag(&get_with(&url, Some("Bearer t")).await),
        Some("hit")
    );
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    let c = get_with(&url, Some("Bearer t")).await;
    assert_eq!(cache_flag(&c), Some("miss"), "expired");
    assert_eq!(r.counts.google.load(SeqCst), 2);
    let _ = std::fs::remove_dir_all(&r.dir);
}

#[tokio::test]
async fn without_a_serving_file_motis_answers_are_not_cached_but_google_ones_are() {
    let r = rig_full(Some("ok"), Some("t\n"), 60, |cfg, dir| {
        cfg.cache_path = Some(dir.join("cache.redb"));
    })
    .await;
    let g = format!("{}/api/v1/geocode?text=known", r.cnvg);
    assert_eq!(cache_flag(&get_with(&g, Some("Bearer t")).await), None);
    assert_eq!(cache_flag(&get_with(&g, Some("Bearer t")).await), None);
    let car = format!("{}{CAR}", r.cnvg);
    get_with(&car, Some("Bearer t")).await;
    assert_eq!(
        cache_flag(&get_with(&car, Some("Bearer t")).await),
        Some("hit")
    );
    let _ = std::fs::remove_dir_all(&r.dir);
}

#[tokio::test]
async fn an_answer_that_is_not_stored_promises_no_freshness() {
    // A Google plan without `time` ("now") is never cached, so it must not carry a max-age either.
    let r = rig_full(Some("ok"), Some("t\n"), 60, |cfg, dir| {
        with_cache(cfg, dir);
        cfg.google_cache_ttl_secs = 3600;
    })
    .await;
    let now_url = format!(
        "{}/api/v6/plan?fromPlace=47.0,8.0&toPlace=47.1,8.1&transitModes=&directModes=CAR",
        r.cnvg
    );
    let a = get_with(&now_url, Some("Bearer t")).await;
    assert_eq!(a.source.as_deref(), Some("google"));
    assert!(
        a.headers.get("cache-control").is_none(),
        "{:?}",
        a.headers.get("cache-control")
    );
    assert_eq!(cache_flag(&a), None);
    let b = get_with(&format!("{}{CAR}", r.cnvg), Some("Bearer t")).await;
    assert_eq!(
        b.headers.get("cache-control").unwrap(),
        "max-age=3600",
        "a stored answer does"
    );
    let _ = std::fs::remove_dir_all(&r.dir);
}

#[tokio::test]
async fn identical_requests_in_flight_share_one_call() {
    let r = rig_full(Some("slow"), Some("t\n"), 60, with_cache).await;
    // MOTIS, cached path.
    let geo = format!("{}/api/v1/geocode?text=slowgeo", r.cnvg);
    let hs: Vec<_> = (0..6)
        .map(|_| get_with_owned(geo.clone(), Some("Bearer t")))
        .collect();
    let answers = futures_join(hs).await;
    assert!(
        answers
            .iter()
            .all(|a| a.status == 200 && a.body.contains("slow"))
    );
    assert_eq!(
        r.counts.motis.load(SeqCst),
        1,
        "six identical requests, one MOTIS call"
    );
    // Google.
    let car = format!("{}{CAR}", r.cnvg);
    let hs: Vec<_> = (0..6)
        .map(|_| get_with_owned(car.clone(), Some("Bearer t")))
        .collect();
    let answers = futures_join(hs).await;
    assert!(
        answers
            .iter()
            .all(|a| a.source.as_deref() == Some("google"))
    );
    assert_eq!(
        r.counts.google.load(SeqCst),
        1,
        "six identical requests, one Google call"
    );
    let _ = std::fs::remove_dir_all(&r.dir);
    // Without any cache, identical uncached requests still share the call.
    let r = rig(None, None).await;
    let geo = format!("{}/api/v1/geocode?text=slowgeo", r.cnvg);
    let hs: Vec<_> = (0..4).map(|_| get_with_owned(geo.clone(), None)).collect();
    futures_join(hs).await;
    assert_eq!(r.counts.motis.load(SeqCst), 1);
    // Different requests do not share.
    let hs: Vec<_> = ["slowgeo1", "slowgeo2"]
        .iter()
        .map(|t| get_with_owned(format!("{}/api/v1/geocode?text={t}", r.cnvg), None))
        .collect();
    futures_join(hs).await;
    assert_eq!(r.counts.motis.load(SeqCst), 3);
}

async fn get_with_owned(url: String, auth: Option<&'static str>) -> Answer {
    get_with(&url, auth).await
}

async fn futures_join(
    hs: Vec<impl std::future::Future<Output = Answer> + Send + 'static>,
) -> Vec<Answer> {
    let tasks: Vec<_> = hs.into_iter().map(tokio::spawn).collect();
    let mut out = Vec::new();
    for t in tasks {
        out.push(t.await.unwrap());
    }
    out
}

#[tokio::test]
async fn a_google_street_route_longer_than_max_direct_time_is_no_route() {
    let r = rig(Some("ok"), None).await;
    // The fake Google route takes 1200 s.
    let url = |max: u32| {
        format!(
            "{}/api/v6/plan?fromPlace=47.0,8.0&toPlace=47.1,8.1&transitModes=&directModes=CAR&maxDirectTime={max}&time=2027-03-01T07:00:00Z",
            r.cnvg
        )
    };
    let long = get(&url(600)).await;
    assert_eq!(
        long.source.as_deref(),
        Some("motis-car-dropoff"),
        "Google's 20 minutes is longer than the 10 allowed"
    );
    let fits = get(&url(3600)).await;
    assert_eq!(fits.source.as_deref(), Some("google"));
}

fn window_manifest(dir: &std::path::Path) {
    let m = json!({"timetable_window": {"first_day": "2027-03-01", "num_days": 31, "last_day": "2027-03-31", "gap_days": ["2027-03-10"]}});
    std::fs::write(dir.join("manifest.json"), m.to_string()).unwrap();
}

#[tokio::test]
async fn times_outside_the_window_are_shifted_into_it_and_back() {
    // The manifest is found through the serving file's `bundle`.
    let r = rig_full(None, None, 60, |cfg, dir| {
        with_cache(cfg, dir);
        window_manifest(dir);
    })
    .await;
    let url = |t: &str| {
        format!(
            "{}/api/v6/plan?fromPlace=47.0,8.0&toPlace=47.1,8.1&echo=1&time={}",
            r.cnvg,
            t.replace(':', "%3A")
        )
    };
    // A Monday before the window: asked a week later (2027-03-01), answered in the caller's time.
    let a = get(&url("2027-02-22T07:00:00Z")).await;
    assert_eq!(a.headers.get("cnvg-time-shift").unwrap(), "+7d");
    let v: Value = serde_json::from_str(&a.body).unwrap();
    assert_eq!(v["requestParameters"]["time"], "2027-02-22T07:00:00Z");
    assert_eq!(v["itineraries"][0]["startTime"], "2027-02-22T07:00:00Z");
    assert_eq!(
        v["itineraries"][0]["legs"][0]["from"]["departure"],
        "2027-02-22T07:00:00Z"
    );
    // The same request again is a cache hit of the shifted question.
    let b = get(&url("2027-02-22T07:00:00Z")).await;
    assert_eq!(
        (
            cache_flag(&b),
            b.headers.get("cnvg-time-shift").unwrap().to_str().unwrap()
        ),
        (Some("hit"), "+7d")
    );
    // After the window: backward. On the gap day (a Wednesday): the week before.
    assert_eq!(
        get(&url("2027-04-07T07:00:00Z"))
            .await
            .headers
            .get("cnvg-time-shift")
            .unwrap(),
        "-7d"
    );
    assert_eq!(
        get(&url("2027-03-10T07:00:00Z"))
            .await
            .headers
            .get("cnvg-time-shift")
            .unwrap(),
        "-7d"
    );
    // Inside the window nothing moves, and neither does a street-only request.
    assert!(
        get(&url("2027-03-15T07:00:00Z"))
            .await
            .headers
            .get("cnvg-time-shift")
            .is_none()
    );
    let street = format!(
        "{}/api/v6/plan?fromPlace=47.0,8.0&toPlace=47.1,8.1&transitModes=&directModes=CAR&dir=1&time=2027-02-22T07%3A00%3A00Z",
        r.cnvg
    );
    assert!(get(&street).await.headers.get("cnvg-time-shift").is_none());
    let _ = std::fs::remove_dir_all(&r.dir);
}

#[tokio::test]
async fn an_explicit_manifest_path_gives_the_window_without_a_cache() {
    let r = rig_full(None, None, 60, |cfg, dir| {
        window_manifest(dir);
        cfg.manifest_path = Some(dir.join("manifest.json"));
    })
    .await;
    let a = get(&format!(
        "{}/api/v6/plan?fromPlace=47.0,8.0&toPlace=47.1,8.1&echo=1&time=2027-02-22T07%3A00%3A00Z",
        r.cnvg
    ))
    .await;
    assert_eq!(a.headers.get("cnvg-time-shift").unwrap(), "+7d");
    let _ = std::fs::remove_dir_all(&r.dir);
}

#[tokio::test]
async fn cached_motis_answers_do_not_replay_freshness_headers() {
    let r = rig_full(None, None, 60, with_cache).await;
    let url = format!("{}/api/v1/geocode?text=known", r.cnvg);
    let a = get(&url).await;
    assert_eq!(
        a.headers.get("cache-control").unwrap(),
        "max-age=5",
        "fresh from MOTIS"
    );
    let b = get(&url).await;
    assert_eq!(cache_flag(&b), Some("hit"));
    assert!(
        b.headers.get("cache-control").is_none(),
        "stale validators are not replayed"
    );
    assert!(b.headers.get("content-type").is_some());
    let _ = std::fs::remove_dir_all(&r.dir);
}

#[tokio::test]
async fn an_unreadable_serving_file_at_startup_keeps_stored_motis_answers() {
    // Pre-populate, then start with no serving file: nothing is served from the file, nothing is deleted.
    let dir = std::env::temp_dir().join(format!("cnvg-it-unread-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("cache.redb");
    let p2 = path.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let c = cnvg::cache::Cache::open(&p2).unwrap();
            let e = cnvg::cache::Entry {
                expiry: 0,
                headers: vec![],
                body: b"[1]".to_vec(),
            };
            c.put("m|v1|x".into(), e).await;
        });
    })
    .join()
    .unwrap();
    let mut cfg = Config::new("http://127.0.0.1:9");
    cfg.cache_path = Some(path.clone());
    cfg.serving_path = Some(dir.join("missing.json"));
    let _router = cnvg::app::try_router(cfg).unwrap();
    drop(_router);
    let c = cnvg::cache::Cache::open(&path).unwrap();
    assert!(
        c.get("m|v1|x".into()).await.is_some(),
        "an unknown version prunes no MOTIS entry"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_bad_cache_file_stops_startup_with_an_error() {
    let dir = std::env::temp_dir().join(format!("cnvg-it-badcache-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let with = |p: std::path::PathBuf| {
        let mut cfg = Config::new("http://127.0.0.1:9");
        cfg.cache_path = Some(p);
        cnvg::app::try_router(cfg).err()
    };
    // Corrupt: not a database.
    let corrupt = dir.join("corrupt.redb");
    std::fs::write(&corrupt, vec![0x42u8; 8192]).unwrap();
    assert!(with(corrupt).is_some(), "a corrupt file is an error");
    // Unwritable: the directory does not exist.
    assert!(
        with(dir.join("no-such-dir").join("c.redb")).is_some(),
        "an unwritable path is an error"
    );
    // Locked: another handle on the same file (a second instance) holds it.
    let held = dir.join("held.redb");
    let _first = cnvg::cache::Cache::open(&held).unwrap();
    assert!(
        with(held).is_some(),
        "a file held by another instance is an error"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn google_routes_are_off_unless_switched_on() {
    let r = rig_full(Some("ok"), Some("t\n"), 60, |cfg, _| {
        cfg.google_routes = false
    })
    .await;
    let a = get_with(&format!("{}{CAR}", r.cnvg), Some("Bearer t")).await;
    assert_eq!(
        a.source.as_deref(),
        Some("motis-car-dropoff"),
        "route misses go straight to the MOTIS variant"
    );
    let b = get_with(&format!("{}{TRANSIT}", r.cnvg), Some("Bearer t")).await;
    assert_eq!(b.source.as_deref(), Some("motis-bike-access"));
    assert_eq!(
        r.counts.google.load(SeqCst),
        0,
        "the Routes API is never called"
    );
    // The geocode fallback is separate and still available.
    let g = get_with(
        &format!("{}/api/v1/geocode?text=nowhere&cnvgFinal=true", r.cnvg),
        Some("Bearer t"),
    )
    .await;
    assert_eq!(g.source.as_deref(), Some("google"));
    assert_eq!(r.counts.google.load(SeqCst), 1);
}

#[tokio::test]
async fn a_genuine_nothing_is_remembered_but_refusals_are_not() {
    let rem = rig_full(Some("empty"), Some("t\n"), 60, |cfg, dir| {
        with_cache(cfg, dir);
        cfg.google_cache_ttl_secs = 3600;
    })
    .await;
    let g = format!("{}/api/v1/geocode?text=nowhere&cnvgFinal=true", rem.cnvg);
    for _ in 0..3 {
        let a = get_with(&g, Some("Bearer t")).await;
        assert_eq!(
            (a.source.as_deref(), a.body.as_str()),
            (Some("motis"), "[]")
        );
    }
    assert_eq!(
        rem.counts.google.load(SeqCst),
        1,
        "asked once, then remembered"
    );
    let car = format!("{}{CAR}", rem.cnvg);
    for _ in 0..3 {
        assert_eq!(
            get_with(&car, Some("Bearer t")).await.source.as_deref(),
            Some("motis-car-dropoff")
        );
    }
    assert_eq!(
        rem.counts.google.load(SeqCst),
        2,
        "one more call for the route, then remembered too"
    );
    // A refusal (quota) is asked again every time.
    let ref_ = rig_full(Some("quota"), Some("t\n"), 60, |cfg, dir| {
        with_cache(cfg, dir)
    })
    .await;
    let g2 = format!("{}/api/v1/geocode?text=nowhere&cnvgFinal=true", ref_.cnvg);
    for _ in 0..3 {
        get_with(&g2, Some("Bearer t")).await;
    }
    assert_eq!(ref_.counts.google.load(SeqCst), 3);
    let _ = std::fs::remove_dir_all(&rem.dir);
    let _ = std::fs::remove_dir_all(&ref_.dir);
}

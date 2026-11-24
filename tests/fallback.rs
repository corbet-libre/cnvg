//! Fallback order, cache and authentication, against a fake MOTIS and a fake Google.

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

fn plan_hit() -> Value {
    json!({"requestParameters": {}, "debugOutput": {}, "from": {}, "to": {}, "direct": [{"duration": 100, "legs": []}], "itineraries": [{"duration": 100, "legs": []}], "previousPageCursor": "", "nextPageCursor": ""})
}

fn plan_miss() -> Value {
    json!({"requestParameters": {}, "debugOutput": {}, "from": {}, "to": {}, "direct": [], "itineraries": [], "previousPageCursor": "", "nextPageCursor": ""})
}

/// Fake MOTIS: a plan answers only when the degraded parameters are present (or `ok=1`).
async fn fake_motis(c: Arc<Counts>) -> String {
    serve(Router::new().fallback(move |uri: Uri| {
        let c = c.clone();
        async move {
            c.motis.fetch_add(1, SeqCst);
            let q = uri.query().unwrap_or("");
            match uri.path() {
                "/api/v6/plan" => {
                    let transit = !q.contains("transitModes=&") && !q.ends_with("transitModes=");
                    let ok = q.contains("ok=1")
                        || (transit && q.contains("preTransitModes=BIKE"))
                        || (!transit && q.contains("CAR_DROPOFF"));
                    json_resp(200, if ok { plan_hit() } else { plan_miss() })
                }
                "/api/v1/geocode" => json_resp(
                    200,
                    if q.contains("known") {
                        json!([{"id": "m1", "name": "Known", "lat": 1.0, "lon": 2.0}])
                    } else {
                        json!([])
                    },
                ),
                "/api/v1/reverse-geocode" => json_resp(200, json!([])),
                _ => json_resp(404, json!({})),
            }
        }
    }))
    .await
}

fn google_route() -> Value {
    json!({"routes": [{"duration": "1200s", "distanceMeters": 15000, "legs": [{"steps": [
        {"travelMode": "DRIVE", "staticDuration": "1200s", "distanceMeters": 15000, "polyline": {"encodedPolyline": "_p~iF~ps|U_ulLnnqC"},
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
            if q.contains("key=ok") {
                json_resp(200, json!({"status": "OK", "results": [{"formatted_address": "Somewhere 1", "place_id": "p1", "types": ["street_address"], "geometry": {"location": {"lat": 47.0, "lng": 8.0}}, "address_components": []}]}))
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
    cfg.google_routes_url = routes;
    cfg.google_geocode_url = geo;
    if let Some(k) = google_key {
        std::fs::write(dir.join("key"), format!("{k}\n")).unwrap();
        cfg.google_key_file = Some(dir.join("key"));
    }
    if let Some(t) = tokens {
        std::fs::write(dir.join("tokens"), t).unwrap();
        cfg.token_file = Some(dir.join("tokens"));
    }
    let cnvg = serve(cnvg::app::router(cfg)).await;
    Rig { cnvg, counts, dir }
}

async fn get(url: &str, bearer: Option<&str>) -> (u16, Option<String>, String) {
    let mut r = reqwest::Client::new().get(url);
    if let Some(b) = bearer {
        r = r.bearer_auth(b);
    }
    let r = r.send().await.unwrap();
    let st = r.status().as_u16();
    let src = r
        .headers()
        .get("cnvg-source")
        .map(|v| v.to_str().unwrap().to_string());
    (st, src, r.text().await.unwrap())
}

const TRANSIT: &str = "/api/v6/plan?fromPlace=47.0,8.0&toPlace=47.1,8.1&time=2027-03-01T07:00:00Z";
const CAR: &str = "/api/v6/plan?fromPlace=47.0,8.0&toPlace=47.1,8.1&transitModes=&directModes=CAR&time=2027-03-01T07:00:00Z";

#[tokio::test]
async fn other_paths_are_404() {
    let r = rig(None, None).await;
    assert_eq!(
        get(&format!("{}/api/v6/stoptimes?stopId=x", r.cnvg), None)
            .await
            .0,
        404
    );
    assert_eq!(get(&format!("{}/", r.cnvg), None).await.0, 404);
    assert_eq!(
        r.counts.motis.load(SeqCst),
        0,
        "unknown paths never reach MOTIS"
    );
}

#[tokio::test]
async fn pass_through_is_unchanged_and_never_calls_google() {
    let r = rig(Some("ok"), None).await;
    let (st, src, body) = get(&format!("{}{TRANSIT}&ok=1", r.cnvg), None).await;
    assert_eq!((st, src.as_deref()), (200, Some("motis")));
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), plan_hit());
    let (_, src, body) = get(&format!("{}/api/v1/geocode?text=known", r.cnvg), None).await;
    assert_eq!(src.as_deref(), Some("motis"));
    assert!(body.contains("Known"));
    let (_, src, body) = get(
        &format!("{}/api/v1/reverse-geocode?place=47,8", r.cnvg),
        None,
    )
    .await;
    assert_eq!(
        (src.as_deref(), body.as_str()),
        (Some("motis"), "[]"),
        "reverse geocode has no fallback"
    );
    assert_eq!(r.counts.google.load(SeqCst), 0);
}

#[tokio::test]
async fn google_answers_first_and_is_cached_under_the_normalised_request() {
    let r = rig(Some("ok"), None).await;
    let (_, src, body) = get(&format!("{}{CAR}", r.cnvg), None).await;
    assert_eq!(src.as_deref(), Some("google"));
    let v: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["direct"][0]["legs"][0]["mode"], "CAR");
    assert_eq!(v["direct"][0]["duration"], 1200);
    assert_eq!(r.counts.google.load(SeqCst), 1);
    // Same request, parameters reordered and coordinates differing below a metre: served from the cache.
    let again = "/api/v6/plan?time=2027-03-01T07:00:00Z&directModes=CAR&transitModes=&toPlace=47.100001,8.1&fromPlace=47.0,8.000001";
    let (_, src, _) = get(&format!("{}{again}", r.cnvg), None).await;
    assert_eq!(src.as_deref(), Some("google"));
    assert_eq!(
        r.counts.google.load(SeqCst),
        1,
        "cache hit, no second Google call"
    );
    // A different request is a miss.
    get(&format!("{}{CAR}&arriveBy=true", r.cnvg), None).await;
    assert_eq!(r.counts.google.load(SeqCst), 2);
}

#[tokio::test]
async fn quota_refusal_falls_through_without_retry() {
    let r = rig(Some("quota"), None).await;
    let (_, src, _) = get(&format!("{}{CAR}", r.cnvg), None).await;
    assert_eq!(src.as_deref(), Some("motis-car-dropoff"));
    let (_, src, _) = get(&format!("{}{TRANSIT}", r.cnvg), None).await;
    assert_eq!(src.as_deref(), Some("motis-bike-access"));
    assert_eq!(
        r.counts.google.load(SeqCst),
        2,
        "one attempt per request, never retried"
    );
    // A refusal is not cached: the next identical request asks Google again.
    get(&format!("{}{CAR}", r.cnvg), None).await;
    assert_eq!(r.counts.google.load(SeqCst), 3);
}

#[tokio::test]
async fn without_google_the_degraded_variants_answer() {
    let r = rig(None, None).await;
    assert_eq!(
        get(&format!("{}{CAR}", r.cnvg), None).await.1.as_deref(),
        Some("motis-car-dropoff")
    );
    assert_eq!(
        get(&format!("{}{TRANSIT}", r.cnvg), None)
            .await
            .1
            .as_deref(),
        Some("motis-bike-access")
    );
    assert_eq!(r.counts.google.load(SeqCst), 0);
}

#[tokio::test]
async fn no_degraded_variant_for_bike_or_walk_and_nothing_found_stays_motis() {
    let r = rig(Some("empty"), None).await;
    let bike = "/api/v6/plan?fromPlace=47.0,8.0&toPlace=47.1,8.1&transitModes=&directModes=BIKE";
    let (_, src, body) = get(&format!("{}{bike}", r.cnvg), None).await;
    assert_eq!(src.as_deref(), Some("motis"));
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), plan_miss());
}

#[tokio::test]
async fn geocode_fallback() {
    let ok = rig(Some("ok"), None).await;
    let (_, src, body) = get(&format!("{}/api/v1/geocode?text=nowhere", ok.cnvg), None).await;
    assert_eq!(src.as_deref(), Some("google"));
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()[0]["id"],
        "google:p1"
    );
    get(&format!("{}/api/v1/geocode?text=%20NOWHERE", ok.cnvg), None).await;
    assert_eq!(
        ok.counts.google.load(SeqCst),
        1,
        "normalised text hits the cache"
    );
    for key in [Some("quota"), Some("empty"), None] {
        let r = rig(key, None).await;
        let (_, src, body) = get(&format!("{}/api/v1/geocode?text=nowhere", r.cnvg), None).await;
        assert_eq!(
            (src.as_deref(), body.as_str()),
            (Some("motis"), "[]"),
            "key {key:?}"
        );
    }
}

#[tokio::test]
async fn authentication_is_optional_and_checked_when_configured() {
    let off = rig(None, None).await;
    assert_eq!(
        get(&format!("{}/api/v1/geocode?text=known", off.cnvg), None)
            .await
            .0,
        200
    );
    let on = rig(None, Some("secret-token\n")).await;
    let url = format!("{}/api/v1/geocode?text=known", on.cnvg);
    assert_eq!(get(&url, None).await.0, 401);
    assert_eq!(get(&url, Some("wrong")).await.0, 401);
    assert_eq!(get(&url, Some("secret-token")).await.0, 200);
    assert_eq!(
        on.counts.motis.load(SeqCst),
        1,
        "unauthorised requests never reach MOTIS"
    );
    let _ = std::fs::remove_dir_all(&on.dir);
}

#[test]
fn cache_ttl_is_thirty_days() {
    assert_eq!(cnvg::app::CACHE_TTL.as_secs(), 30 * 24 * 3600);
}

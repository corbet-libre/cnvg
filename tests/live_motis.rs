// SPDX-License-Identifier: LGPL-3.0-only WITH LGPL-3.0-linking-exception
//! Pass-through equality and the degraded fallbacks against a real MOTIS.
//!
//! Skipped unless `CNVG_LIVE_MOTIS` names a MOTIS base URL (see README, "Testing against MOTIS").
//! The sample is in `tests/fixtures/live.json`: pairs and addresses from the Swiss/Liechtenstein bench.
//! No Google is involved: the fake Google below only ever refuses.

use axum::Router;
use serde_json::Value;

type Pair = [[f64; 2]; 2];

async fn serve(app: Router) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("http://{addr}")
}

fn pl(p: &[f64; 2]) -> String {
    format!("{},{}", p[0], p[1])
}

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/live.json")).unwrap()
}

fn pairs(f: &Value, k: &str) -> Vec<Pair> {
    serde_json::from_value(f[k].clone()).unwrap()
}

struct Answer {
    status: u16,
    source: Option<String>,
    cache: Option<String>,
    body: Vec<u8>,
}

async fn get(url: String) -> Answer {
    let r = reqwest::get(url).await.unwrap();
    Answer {
        status: r.status().as_u16(),
        source: r
            .headers()
            .get("cnvg-source")
            .map(|v| v.to_str().unwrap().to_string()),
        cache: r
            .headers()
            .get("cnvg-cache")
            .map(|v| v.to_str().unwrap().to_string()),
        body: r.bytes().await.unwrap().to_vec(),
    }
}

/// Runs the URLs concurrently, in order of the input.
async fn all(urls: Vec<String>) -> Vec<Answer> {
    all_n(urls, usize::MAX).await
}

/// Like `all`, at most `n` at a time. MOTIS needs this for failing queries: they search exhaustively, and
/// 18 of them at once exceeded a 4 GiB cgroup (OOM kill of the MOTIS process).
async fn all_n(urls: Vec<String>, n: usize) -> Vec<Answer> {
    let mut out = Vec::new();
    for chunk in urls.chunks(n.max(1)) {
        let hs: Vec<_> = chunk
            .iter()
            .cloned()
            .map(|u| tokio::spawn(get(u)))
            .collect();
        for h in hs {
            out.push(h.await.unwrap());
        }
    }
    out
}

fn strip_debug(b: &[u8]) -> Value {
    let mut v: Value = serde_json::from_slice(b).unwrap();
    if let Some(o) = v.as_object_mut() {
        o.remove("debugOutput");
    }
    v
}

const T: &str = "time=2026-12-01T07:00:00Z";

fn plan_url(base: &str, p: &Pair, extra: &str) -> String {
    format!(
        "{base}/api/v6/plan?fromPlace={}&toPlace={}&{T}{extra}",
        pl(&p[0]),
        pl(&p[1])
    )
}

#[tokio::test]
async fn live() {
    let Ok(motis) = std::env::var("CNVG_LIVE_MOTIS") else {
        eprintln!("CNVG_LIVE_MOTIS not set: skipping the live MOTIS test");
        return;
    };
    let f = fixture();
    // The fake Google refuses everything (quota): the degraded MOTIS variants must answer.
    let refuse = serve(
        Router::new().fallback(|| async { (axum::http::StatusCode::TOO_MANY_REQUESTS, "quota") }),
    )
    .await;
    let dir = std::env::temp_dir().join(format!("cnvg-live-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("key"), "refused\n").unwrap();
    let mut cfg = cnvg::config::Config::new(&motis);
    cfg.google_key_file = Some(dir.join("key"));
    cfg.google_routes_url = refuse.clone();
    cfg.google_geocode_url = refuse;
    let cnvg = serve(cnvg::app::router(cfg)).await;

    // 1. Pass-through equality: hits come back as MOTIS answers them (the timing debug counters aside).
    let mut cases: Vec<(String, String)> = Vec::new(); // (cnvg url, motis url)
    for p in pairs(&f, "transit_ok") {
        cases.push((plan_url(&cnvg, &p, ""), plan_url(&motis, &p, "")));
    }
    for (k, mode) in [("car_ok", "CAR"), ("bike_ok", "BIKE")] {
        for p in pairs(&f, k) {
            let e = format!("&transitModes=&directModes={mode}&maxDirectTime=172800");
            cases.push((plan_url(&cnvg, &p, &e), plan_url(&motis, &p, &e)));
        }
    }
    let mut geocodes = Vec::new();
    for a in f["addresses"].as_array().unwrap() {
        for k in ["q", "prefix"] {
            let t: String =
                form_urlencoded::byte_serialize(a[k].as_str().unwrap().as_bytes()).collect();
            geocodes.push(format!("/api/v1/geocode?text={t}"));
        }
    }
    let mut equal = 0;
    let mut not_motis = Vec::new();
    let via: Vec<String> = cases.iter().map(|c| c.0.clone()).collect();
    let direct: Vec<String> = cases.iter().map(|c| c.1.clone()).collect();
    let (a, b) = (all(via).await, all(direct).await);
    for (i, (x, y)) in a.iter().zip(&b).enumerate() {
        assert_eq!(x.status, y.status, "plan case {i}");
        assert_eq!(strip_debug(&x.body), strip_debug(&y.body), "plan case {i}");
        if x.source.as_deref() != Some("motis") {
            not_motis.push((i, x.source.clone()));
        }
        equal += 1;
    }
    let (a, b) = (
        all(geocodes.iter().map(|g| format!("{cnvg}{g}")).collect()).await,
        all(geocodes.iter().map(|g| format!("{motis}{g}")).collect()).await,
    );
    let mut gequal = 0;
    for (i, (x, y)) in a.iter().zip(&b).enumerate() {
        assert_eq!(x.body, y.body, "geocode case {i}: bytes differ");
        assert_eq!(x.source.as_deref(), Some("motis"), "geocode case {i}");
        gequal += 1;
    }
    eprintln!(
        "pass-through: {equal} plan answers equal ({} of them reached a fallback instead of source motis), {gequal} geocode answers byte-equal",
        not_motis.len()
    );
    // The sampled pairs route on MOTIS today, so none should have needed a fallback.
    assert!(not_motis.is_empty(), "unexpected fallbacks: {not_motis:?}");

    // 2. CAR_DROPOFF on the known failing car pairs. The control request shows MOTIS alone finds nothing.
    let fail = pairs(&f, "car_fail");
    let ctl = all_n(
        fail.iter()
            .map(|p| {
                plan_url(
                    &motis,
                    p,
                    "&transitModes=&directModes=CAR&maxDirectTime=172800",
                )
            })
            .collect(),
        2,
    )
    .await;
    let got = all_n(
        fail.iter()
            .map(|p| {
                plan_url(
                    &cnvg,
                    p,
                    "&transitModes=&directModes=CAR&maxDirectTime=172800",
                )
            })
            .collect(),
        2,
    )
    .await;
    let mut dropoff = 0;
    for (i, (c, g)) in ctl.iter().zip(&got).enumerate() {
        let cv: Value = serde_json::from_slice(&c.body).unwrap();
        assert!(
            cv["direct"].as_array().unwrap().is_empty(),
            "control {i} routes now; fixture is stale"
        );
        assert_eq!(
            g.source.as_deref(),
            Some("motis-car-dropoff"),
            "car fail {i}"
        );
        let gv: Value = serde_json::from_slice(&g.body).unwrap();
        let modes: Vec<&str> = gv["direct"][0]["legs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| l["mode"].as_str().unwrap())
            .collect();
        assert!(modes.contains(&"CAR"), "car fail {i}: {modes:?}");
        dropoff += 1;
    }
    eprintln!(
        "car fallback: {dropoff} of {} known failing pairs answered with source motis-car-dropoff",
        fail.len()
    );

    // 3. Bike access and egress on the known failing transit pairs.
    let fail = pairs(&f, "transit_fail");
    let ctl = all_n(fail.iter().map(|p| plan_url(&motis, p, "")).collect(), 2).await;
    let got = all_n(fail.iter().map(|p| plan_url(&cnvg, p, "")).collect(), 2).await;
    let mut bike = 0;
    for (i, (c, g)) in ctl.iter().zip(&got).enumerate() {
        let cv: Value = serde_json::from_slice(&c.body).unwrap();
        assert!(
            cv["itineraries"].as_array().unwrap().is_empty(),
            "control {i} routes now; fixture is stale"
        );
        assert_eq!(
            g.source.as_deref(),
            Some("motis-bike-access"),
            "transit fail {i}"
        );
        let gv: Value = serde_json::from_slice(&g.body).unwrap();
        assert!(!gv["itineraries"].as_array().unwrap().is_empty());
        bike += 1;
    }
    eprintln!(
        "transit fallback: {bike} of {} known failing pairs answered with source motis-bike-access",
        fail.len()
    );

    // 4. A geocode with no hit stays MOTIS's empty answer when Google refuses (and there is no degraded variant).
    let g = get(format!(
        "{cnvg}/api/v1/geocode?text=zzzzqqq%20xxyy%20wwvv&cnvgFinal=true"
    ))
    .await;
    assert_eq!(
        (g.status, g.source.as_deref(), g.body.as_slice()),
        (200, Some("motis"), b"[]".as_slice())
    );
    std::fs::remove_dir_all(dir).ok();
}

/// The persistent cache against a real MOTIS: a repeat is served from the file, a new data version (the
/// serving file `nixgeo-serve` writes) invalidates it, and a time outside the bundle's window is shifted in.
#[tokio::test]
async fn live_cache() {
    let Ok(motis) = std::env::var("CNVG_LIVE_MOTIS") else {
        eprintln!("CNVG_LIVE_MOTIS not set: skipping the live cache test");
        return;
    };
    let f = fixture();
    let dir = std::env::temp_dir().join(format!("cnvg-live-cache-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let serving = dir.join("serving.json");
    let write_serving = |version: &str| {
        let body = serde_json::json!({"data_version": version, "bundle": dir, "started_at": "2026-12-01T00:00:00Z"});
        std::fs::write(&serving, body.to_string()).unwrap();
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(&serving)
            .unwrap();
        f.set_modified(
            std::time::SystemTime::now()
                + std::time::Duration::from_secs(60 * u64::from(version.len() as u32)),
        )
        .unwrap();
    };
    write_serving("live-1");
    // The bench bundle's window: 2026-11-30 for 7 days.
    let manifest = serde_json::json!({"timetable_window": {"first_day": "2026-11-30", "num_days": 7, "last_day": "2026-12-06", "gap_days": []}});
    std::fs::write(dir.join("manifest.json"), manifest.to_string()).unwrap();
    let mut cfg = cnvg::config::Config::new(&motis);
    cfg.cache_path = Some(dir.join("cache.redb"));
    cfg.serving_path = Some(serving.clone());
    let cnvg = serve(cnvg::app::router(cfg)).await;
    let timed = |u: String| async move {
        let t = std::time::Instant::now();
        let r = reqwest::get(u).await.unwrap();
        let hdr = (
            r.headers()
                .get("cnvg-cache")
                .map(|v| v.to_str().unwrap().to_string()),
            r.headers()
                .get("cnvg-source")
                .map(|v| v.to_str().unwrap().to_string()),
            r.headers()
                .get("cnvg-time-shift")
                .map(|v| v.to_str().unwrap().to_string()),
        );
        (hdr, r.bytes().await.unwrap().to_vec(), t.elapsed())
    };

    // A failing car pair is the expensive case (an exhaustive search, then CAR_DROPOFF).
    let p = pairs(&f, "car_fail")[0];
    let url = plan_url(
        &cnvg,
        &p,
        "&transitModes=&directModes=CAR&maxDirectTime=172800",
    );
    let (h1, b1, t1) = timed(url.clone()).await;
    let (h2, b2, t2) = timed(url.clone()).await;
    assert_eq!(
        (h1.0.as_deref(), h1.1.as_deref()),
        (Some("miss"), Some("motis-car-dropoff"))
    );
    assert_eq!(
        (h2.0.as_deref(), h2.1.as_deref()),
        (Some("hit"), Some("motis-car-dropoff"))
    );
    assert_eq!(strip_debug(&b1), strip_debug(&b2));
    eprintln!(
        "cache: failing car pair first request {t1:?} (miss), repeat {t2:?} (hit), bodies equal"
    );
    assert!(t2 < t1 / 10);

    // A sample of ordinary pairs: second pass is all hits and byte-equal to the first.
    let sample: Vec<String> = pairs(&f, "transit_ok")
        .iter()
        .map(|p| plan_url(&cnvg, p, ""))
        .collect();
    let first = all(sample.clone()).await;
    let second = all(sample).await;
    let hits = second
        .iter()
        .filter(|a| a.cache.as_deref() == Some("hit"))
        .count();
    for (a, b) in first.iter().zip(&second) {
        assert_eq!(a.body, b.body);
    }
    eprintln!(
        "cache: {hits} of {} transit pairs served from the cache on the second pass, identical to the first",
        second.len()
    );
    assert_eq!(hits, second.len());

    // New data version in the serving file: the same request is a miss again, then a hit.
    write_serving("live-two-version");
    let (h3, b3, t3) = timed(url.clone()).await;
    let (h4, _, t4) = timed(url).await;
    assert_eq!(
        h3.0.as_deref(),
        Some("miss"),
        "a new data version invalidates the entry"
    );
    assert_eq!(h4.0.as_deref(), Some("hit"));
    assert_eq!(strip_debug(&b3), strip_debug(&b1));
    eprintln!(
        "cache: after the data version changed the same request took {t3:?} (miss), then {t4:?} (hit)"
    );

    // A time outside the window (2026-12-15, two weeks after the bundle's Tuesday 2026-12-01) is shifted in.
    let tp = pairs(&f, "transit_ok")[0];
    let at = |base: &str, day: &str| plan_url(base, &tp, "").replace("2026-12-01", day);
    let control = get(at(&motis, "2026-12-15")).await;
    let (h5, b5, _) = timed(at(&cnvg, "2026-12-15")).await;
    let shifted: Value = serde_json::from_slice(&b5).unwrap();
    let inside: Value = serde_json::from_slice(&get(at(&motis, "2026-12-01")).await.body).unwrap();
    assert_eq!(
        control.status, 400,
        "MOTIS alone refuses 2026-12-15: outside its loaded timetable window"
    );
    assert_eq!(h5.2.as_deref(), Some("-14d"));
    assert!(!shifted["itineraries"].as_array().unwrap().is_empty());
    assert_eq!(
        shifted["itineraries"][0]["startTime"]
            .as_str()
            .unwrap()
            .replace("2026-12-15", "2026-12-01"),
        inside["itineraries"][0]["startTime"].as_str().unwrap()
    );
    assert!(
        shifted["itineraries"][0]["startTime"]
            .as_str()
            .unwrap()
            .starts_with("2026-12-15"),
        "answered in the caller's own day"
    );
    eprintln!(
        "window: 2026-12-15 shifted {}, itinerary answered in the caller's day, MOTIS alone answers 400",
        h5.2.unwrap()
    );
    std::fs::remove_dir_all(dir).ok();
}

// SPDX-License-Identifier: LGPL-3.0-only WITH LGPL-3.0-linking-exception
//! The Google fallback: request building, calls, and translation of Google's answers into MOTIS's shapes.
//!
//! Google answers are built for one request and cached by the caller (`app.rs`) under the configured TTL. They
//! carry no geometry, every Google item is marked `"source": "google"`, and Google is only asked for requests it
//! can honour completely.

use crate::config::Config;
use crate::query::{PlanKind, Query, parse_coord};
use serde_json::{Map, Value, json};
use time::format_description::well_known::Rfc3339;
use time::{Date, Month, OffsetDateTime};

/// What a Google call produced.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// A translated MOTIS-shaped JSON body.
    Found(Vec<u8>),
    /// Google answered but found nothing.
    Nothing,
    /// Refused (quota, 403), failed, or unreadable key. The reason is a fixed class, never a payload. Never retried.
    Unavailable(&'static str),
}

/// The Google travel mode chosen for a plan request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GMode {
    /// `TRANSIT`
    Transit,
    /// `DRIVE`, traffic aware
    Drive,
    /// `BICYCLE`
    Bicycle,
    /// `WALK`
    Walk,
}

impl GMode {
    fn name(self) -> &'static str {
        match self {
            GMode::Transit => "TRANSIT",
            GMode::Drive => "DRIVE",
            GMode::Bicycle => "BICYCLE",
            GMode::Walk => "WALK",
        }
    }
    fn motis(self) -> &'static str {
        match self {
            GMode::Transit => "TRANSIT",
            GMode::Drive => "CAR",
            GMode::Bicycle => "BIKE",
            GMode::Walk => "WALK",
        }
    }
}

/// A plan request reduced to what Google can answer.
#[derive(Clone, Debug)]
pub struct PlanReq {
    /// Origin latitude and longitude.
    pub from: (f64, f64),
    /// Destination latitude and longitude.
    pub to: (f64, f64),
    /// Requested departure (or arrival) time, unix seconds.
    pub time: i64,
    /// Whether `time` is an arrival time.
    pub arrive_by: bool,
    /// The Google mode.
    pub mode: GMode,
    /// `maxDirectTime` in seconds: a street answer longer than this is no answer.
    pub max_direct: Option<i64>,
    /// Google `languageCode`, from the first `language` entry.
    pub language: Option<String>,
    /// The original parameters, echoed as `requestParameters`.
    pub params: Vec<(String, String)>,
}

const WEEK: i64 = 7 * 24 * 3600;

fn fmt_time(t: i64) -> String {
    OffsetDateTime::from_unix_timestamp(t)
        .ok()
        .and_then(|d| {
            d.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_default()
}

fn parse_time(s: &str) -> Option<i64> {
    OffsetDateTime::parse(s, &Rfc3339)
        .ok()
        .map(|d| d.unix_timestamp())
}

fn last_sunday_01_utc(year: i32, month: Month) -> i64 {
    let d = Date::from_calendar_date(year, month, 31).expect("March and October have 31 days");
    let back = i64::from(d.weekday().number_days_from_sunday());
    d.midnight().assume_utc().unix_timestamp() - back * 86_400 + 3600
}

/// Offset of Switzerland and Liechtenstein from UTC at `t`, in seconds (EU summer time rule).
pub fn zurich_offset(t: i64) -> i64 {
    let year = OffsetDateTime::from_unix_timestamp(t)
        .map(|d| d.year())
        .unwrap_or(2026);
    if t >= last_sunday_01_utc(year, Month::March) && t < last_sunday_01_utc(year, Month::October) {
        7200
    } else {
        3600
    }
}

/// Whether a plan parameter is one Google can honour completely. Anything else (wheelchair profile, transit
/// mode subsets, transfers, via, paging, travel-time limits, access modes other than walking ...) means the
/// request is not sent to Google at all: its answer would silently drop a constraint.
fn google_can_honour(key: &str, value: &str) -> bool {
    match key {
        "fromPlace" | "toPlace" | "time" | "arriveBy" | "directModes" | "language"
        | "numItineraries" | "maxItineraries" | "maxDirectTime" | "detailedLegs"
        | "detailedTransfers" | "joinInterlinedLegs" => true,
        "transitModes" => value.is_empty() || value == "TRANSIT",
        "maxTravelTime" => value.parse::<f64>().is_ok_and(|m| m <= 1.0),
        "preTransitModes" | "postTransitModes" => value == "WALK",
        "pedestrianProfile" => value == "FOOT",
        _ => false,
    }
}

/// Reduces a plan query to a Google request, or `None` when Google cannot serve it completely.
pub fn plan_request(q: &Query, now: i64) -> Option<PlanReq> {
    if !q
        .pairs()
        .iter()
        .all(|(k, v)| google_can_honour(k, v.trim()))
    {
        return None;
    }
    let from = parse_coord(q.get("fromPlace")?).map(|c| (c.0, c.1))?;
    let to = parse_coord(q.get("toPlace")?).map(|c| (c.0, c.1))?;
    let modes = q.list("directModes");
    let mode = match q.plan_kind() {
        PlanKind::Transit => {
            // Transit requests carry no street mode of their own besides the default walk.
            if modes.is_some_and(|m| m.iter().any(|x| x != "WALK")) {
                return None;
            }
            GMode::Transit
        }
        PlanKind::Direct => {
            let mut found: Vec<GMode> = Vec::new();
            for m in modes.unwrap_or_else(|| vec!["WALK".into()]) {
                let g = match m.as_str() {
                    "CAR" | "CAR_DROPOFF" | "CAR_PARKING" => GMode::Drive,
                    "BIKE" => GMode::Bicycle,
                    "WALK" => GMode::Walk,
                    _ => return None,
                };
                if !found.contains(&g) {
                    found.push(g);
                }
            }
            // Google answers one mode per call; a request for several would lose all but one.
            if found.len() != 1 {
                return None;
            }
            found[0]
        }
    };
    let time = match q.get("time") {
        Some(t) => parse_time(t)?,
        None => now,
    };
    Some(PlanReq {
        from,
        to,
        time,
        arrive_by: q.get("arriveBy").is_some_and(|v| v == "true"),
        mode,
        max_direct: q.get("maxDirectTime").and_then(|v| v.trim().parse().ok()),
        language: q.list("language").and_then(|l| l.into_iter().next()),
        params: q.pairs().to_vec(),
    })
}

/// The `computeRoutes` body and the shift (seconds) applied to the request time so that Google sees a future
/// time on the same weekday and the same Swiss local clock time. Reported times are shifted back by it.
pub fn routes_body(req: &PlanReq, now: i64) -> (Value, i64) {
    let min = now + 60;
    let mut delta = 0;
    if req.time < min {
        let mut weeks = (min - req.time + WEEK - 1) / WEEK;
        loop {
            let t0 = req.time + weeks * WEEK;
            let t1 = t0 - (zurich_offset(t0) - zurich_offset(req.time));
            if t1 >= min {
                delta = t1 - req.time;
                break;
            }
            weeks += 1;
        }
    }
    let t = fmt_time(req.time + delta);
    let wp = |c: (f64, f64)| json!({"location": {"latLng": {"latitude": c.0, "longitude": c.1}}});
    let mut body = json!({
        "origin": wp(req.from),
        "destination": wp(req.to),
        "travelMode": req.mode.name(),
        "computeAlternativeRoutes": false,
    });
    if req.mode == GMode::Drive {
        body["routingPreference"] = json!("TRAFFIC_AWARE");
    }
    if let Some(l) = &req.language {
        body["languageCode"] = json!(l);
    }
    // Only transit supports an arrival time; other modes use the time as departure (typical traffic).
    if req.arrive_by && req.mode == GMode::Transit {
        body["arrivalTime"] = json!(t);
    } else {
        body["departureTime"] = json!(t);
    }
    (body, delta)
}

// No polylines are requested: Google answers carry no geometry.
const FIELD_MASK: &str = "routes.duration,routes.distanceMeters,routes.legs.steps.travelMode,routes.legs.steps.staticDuration,routes.legs.steps.distanceMeters,routes.legs.steps.startLocation,routes.legs.steps.endLocation,routes.legs.steps.transitDetails";

fn secs(v: &Value) -> Option<f64> {
    v.as_str()?.trim_end_matches('s').parse().ok()
}

fn latlng(v: &Value) -> Option<(f64, f64)> {
    let l = v.get("latLng").unwrap_or(v);
    Some((l.get("latitude")?.as_f64()?, l.get("longitude")?.as_f64()?))
}

struct Seg {
    mode: String,
    dist: f64,
    dur: i64,
    from: (f64, f64),
    to: (f64, f64),
    from_name: String,
    to_name: String,
    transit: Option<Value>,
    anchor: Option<(i64, i64)>,
}

fn vehicle_mode(t: &str) -> &'static str {
    match t {
        "BUS" | "TROLLEYBUS" | "SHARE_TAXI" => "BUS",
        "INTERCITY_BUS" => "COACH",
        "RAIL" | "HEAVY_RAIL" | "COMMUTER_TRAIN" => "RAIL",
        "HIGH_SPEED_TRAIN" => "HIGHSPEED_RAIL",
        "LONG_DISTANCE_TRAIN" => "LONG_DISTANCE",
        "SUBWAY" | "METRO_RAIL" => "SUBWAY",
        "TRAM" | "MONORAIL" => "TRAM",
        "FERRY" => "FERRY",
        "CABLE_CAR" => "CABLE_CAR",
        // MOTIS 2.11.4 spells it AREAL_LIFT.
        "GONDOLA_LIFT" => "AREAL_LIFT",
        "FUNICULAR" => "FUNICULAR",
        _ => "OTHER",
    }
}

fn segments(route: &Value) -> Vec<Seg> {
    let mut segs: Vec<Seg> = Vec::new();
    let steps = route
        .get("legs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|l| {
            l.get("steps")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        });
    for s in steps {
        let tm = s.get("travelMode").and_then(Value::as_str).unwrap_or("");
        let dist = s
            .get("distanceMeters")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let dur = s
            .get("staticDuration")
            .and_then(secs)
            .unwrap_or(0.0)
            .round() as i64;
        let from = s
            .get("startLocation")
            .and_then(latlng)
            .unwrap_or((0.0, 0.0));
        let to = s.get("endLocation").and_then(latlng).unwrap_or(from);
        if tm == "TRANSIT" {
            let td = s.get("transitDetails").cloned().unwrap_or(Value::Null);
            let vt = td
                .pointer("/transitLine/vehicle/type")
                .and_then(Value::as_str)
                .unwrap_or("");
            let stop = |k: &str| {
                (
                    td.pointer(&format!("/stopDetails/{k}/name"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    td.pointer(&format!("/stopDetails/{k}/location"))
                        .and_then(latlng),
                )
            };
            let (dn, dl) = stop("departureStop");
            let (an, al) = stop("arrivalStop");
            let t = |k: &str| {
                td.pointer(&format!("/stopDetails/{k}"))
                    .and_then(Value::as_str)
                    .and_then(parse_time)
            };
            let anchor = t("departureTime").zip(t("arrivalTime"));
            segs.push(Seg {
                mode: vehicle_mode(vt).into(),
                dist,
                dur,
                from: dl.unwrap_or(from),
                to: al.unwrap_or(to),
                from_name: dn,
                to_name: an,
                transit: Some(td),
                anchor,
            });
            continue;
        }
        let mode = match tm {
            "DRIVE" | "TWO_WHEELER" => "CAR",
            "BICYCLE" => "BIKE",
            _ => "WALK",
        };
        match segs.last_mut() {
            Some(p) if p.transit.is_none() && p.mode == mode => {
                p.dist += dist;
                p.dur += dur;
                p.to = to;
            }
            _ => segs.push(Seg {
                mode: mode.into(),
                dist,
                dur,
                from,
                to,
                from_name: String::new(),
                to_name: String::new(),
                transit: None,
                anchor: None,
            }),
        }
    }
    segs
}

fn place(name: &str, c: (f64, f64), transit: bool, when: Option<(&str, i64)>) -> Value {
    let mut p = json!({"name": name, "lat": c.0, "lon": c.1, "level": 0, "vertexType": if transit { "TRANSIT" } else { "NORMAL" }});
    if let Some((k, t)) = when {
        let (a, b) = if k == "arrival" {
            ("arrival", "scheduledArrival")
        } else {
            ("departure", "scheduledDeparture")
        };
        p[a] = json!(fmt_time(t));
        p[b] = json!(fmt_time(t));
    }
    p
}

/// Translates one Google route into a MOTIS `plan` response (`/api/v6/plan`). `delta` is the time shift
/// returned by [`routes_body`]. Legs carry no geometry (empty polyline) and `"source": "google"`.
pub fn translate_plan(route: &Value, req: &PlanReq, delta: i64) -> Value {
    let mut segs = segments(route);
    let route_dur = route
        .get("duration")
        .and_then(secs)
        .map(|d| d.round() as i64);
    let route_dist = route
        .get("distanceMeters")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if segs.is_empty() {
        let m = if req.mode == GMode::Transit {
            "WALK"
        } else {
            req.mode.motis()
        };
        segs.push(Seg {
            mode: m.into(),
            dist: route_dist,
            dur: route_dur.unwrap_or(0),
            from: req.from,
            to: req.to,
            from_name: String::new(),
            to_name: String::new(),
            transit: None,
            anchor: None,
        });
    }
    let n = segs.len();
    let first_anchor = segs.iter().position(|s| s.anchor.is_some());
    // Without any transit step the route duration (traffic aware for DRIVE) is authoritative.
    if first_anchor.is_none()
        && let Some(rd) = route_dur
    {
        let total: i64 = segs.iter().map(|s| s.dur).sum();
        if total > 0 {
            let mut acc = 0;
            for s in segs.iter_mut().take(n - 1) {
                s.dur = (s.dur as f64 * rd as f64 / total as f64).round() as i64;
                acc += s.dur;
            }
            segs[n - 1].dur = (rd - acc).max(0);
        } else {
            segs[n - 1].dur = rd;
        }
    }
    let mut times = vec![(0i64, 0i64); n];
    match first_anchor {
        Some(k) => {
            for (i, s) in segs.iter().enumerate() {
                if let Some((d, a)) = s.anchor {
                    times[i] = (d - delta, a - delta);
                }
            }
            for i in (0..k).rev() {
                let end = times[i + 1].0;
                times[i] = (end - segs[i].dur, end);
            }
            for i in k + 1..n {
                if segs[i].anchor.is_none() {
                    let start = times[i - 1].1;
                    times[i] = (start, start + segs[i].dur);
                }
            }
        }
        None => {
            let total: i64 = segs.iter().map(|s| s.dur).sum();
            let mut t = if req.arrive_by {
                req.time - total
            } else {
                req.time
            };
            for (i, s) in segs.iter().enumerate() {
                times[i] = (t, t + s.dur);
                t += s.dur;
            }
        }
    }
    let mut legs = Vec::with_capacity(n);
    for i in 0..n {
        let s = &segs[i];
        let is_transit = s.transit.is_some();
        let from_name = if i == 0 && !is_transit {
            "START".to_string()
        } else if s.from_name.is_empty() && i > 0 {
            segs[i - 1].to_name.clone()
        } else {
            s.from_name.clone()
        };
        let to_name = if i == n - 1 && !is_transit {
            "END".to_string()
        } else if s.to_name.is_empty() && i + 1 < n {
            segs[i + 1].from_name.clone()
        } else {
            s.to_name.clone()
        };
        let from = if i == 0 && !is_transit {
            req.from
        } else {
            s.from
        };
        let to = if i == n - 1 && !is_transit {
            req.to
        } else {
            s.to
        };
        let (st, en) = times[i];
        let mut leg = Map::new();
        leg.insert("mode".into(), json!(s.mode));
        leg.insert(
            "from".into(),
            place(&from_name, from, is_transit, Some(("departure", st))),
        );
        leg.insert(
            "to".into(),
            place(&to_name, to, is_transit, Some(("arrival", en))),
        );
        leg.insert("duration".into(), json!(en - st));
        for k in ["startTime", "scheduledStartTime"] {
            leg.insert(k.into(), json!(fmt_time(st)));
        }
        for k in ["endTime", "scheduledEndTime"] {
            leg.insert(k.into(), json!(fmt_time(en)));
        }
        leg.insert("realTime".into(), json!(false));
        leg.insert("scheduled".into(), json!(true));
        leg.insert("distance".into(), json!(s.dist.round()));
        leg.insert(
            "legGeometry".into(),
            json!({"points": "", "precision": 6, "length": 0}),
        );
        leg.insert("source".into(), json!("google"));
        if let Some(td) = &s.transit {
            let line = |k: &str| {
                td.pointer(&format!("/transitLine/{k}"))
                    .and_then(Value::as_str)
            };
            let mut put = |k: &str, v: Option<&str>| {
                if let Some(v) = v {
                    leg.insert(k.into(), json!(v));
                }
            };
            put("routeShortName", line("nameShort"));
            put("routeLongName", line("name"));
            put("displayName", line("nameShort").or(line("name")));
            put(
                "routeColor",
                line("color").map(|v| v.trim_start_matches('#')),
            );
            put(
                "routeTextColor",
                line("textColor").map(|v| v.trim_start_matches('#')),
            );
            put(
                "agencyName",
                td.pointer("/transitLine/agencies/0/name")
                    .and_then(Value::as_str),
            );
            put(
                "agencyUrl",
                td.pointer("/transitLine/agencies/0/uri")
                    .and_then(Value::as_str),
            );
            put("headsign", td.get("headsign").and_then(Value::as_str));
        }
        legs.push(Value::Object(leg));
    }
    let start = times[0].0;
    let end = times[n - 1].1;
    let transfers = segs
        .iter()
        .filter(|s| s.transit.is_some())
        .count()
        .saturating_sub(1);
    let has_transit = segs.iter().any(|s| s.transit.is_some());
    let it = json!({
        "duration": end - start,
        "startTime": fmt_time(start),
        "endTime": fmt_time(end),
        "transfers": transfers,
        "id": format!("google-{start}-{}", end - start),
        "source": "google",
        "legs": legs,
    });
    let params: Map<String, Value> = req
        .params
        .iter()
        .map(|(k, v)| (k.clone(), json!(v)))
        .collect();
    // A transit request that Google answers without any vehicle is a street answer: it goes to `direct`.
    let (direct, itineraries) = if req.mode == GMode::Transit && has_transit {
        (vec![], vec![it])
    } else {
        (vec![it], vec![])
    };
    json!({
        "requestParameters": params,
        "debugOutput": {},
        "from": place("START", req.from, false, None),
        "to": place("END", req.to, false, None),
        "direct": direct,
        "itineraries": itineraries,
        "previousPageCursor": "",
        "nextPageCursor": "",
        "cnvgSource": "google",
    })
}

/// Translates a Google Geocoding answer into a MOTIS `geocode` array. `None` means no results.
///
/// Precision is carried, never inflated: only a `ROOFTOP` result that is not a partial match is an
/// `ADDRESS` with a `houseNumber` (a building point). Everything coarser becomes a `PLACE` without house
/// number, with `precision` (Google's `location_type`) and `partialMatch` so callers can refuse it.
pub fn translate_geocode(resp: &Value, limit: usize) -> Option<Value> {
    let results = resp.get("results")?.as_array()?;
    if results.is_empty() {
        return None;
    }
    let total = results.len().min(limit.max(1));
    let matches: Vec<Value> = results
        .iter()
        .take(total)
        .enumerate()
        .map(|(i, r)| {
            let comp = |t: &str, short: bool| {
                r.get("address_components")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .find(|c| {
                        c.get("types")
                            .and_then(Value::as_array)
                            .is_some_and(|ts| ts.iter().any(|x| x == t))
                    })
                    .and_then(|c| c.get(if short { "short_name" } else { "long_name" }))
                    .and_then(Value::as_str)
            };
            let has = |t: &str| {
                r.get("types")
                    .and_then(Value::as_array)
                    .is_some_and(|ts| ts.iter().any(|x| x == t))
            };
            let precision = r
                .pointer("/geometry/location_type")
                .and_then(Value::as_str)
                .unwrap_or("APPROXIMATE");
            let partial = r
                .get("partial_match")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let building = precision == "ROOFTOP"
                && !partial
                && (has("street_address") || has("premise") || has("subpremise"));
            let kind = if building {
                "ADDRESS"
            } else if has("transit_station") || has("bus_station") || has("train_station") {
                "STOP"
            } else {
                "PLACE"
            };
            let loc = r.pointer("/geometry/location");
            let mut m = Map::new();
            m.insert("type".into(), json!(kind));
            m.insert("tokens".into(), json!([]));
            m.insert(
                "name".into(),
                json!(
                    r.get("formatted_address")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                ),
            );
            m.insert(
                "id".into(),
                json!(format!(
                    "google:{}",
                    r.get("place_id").and_then(Value::as_str).unwrap_or("")
                )),
            );
            m.insert(
                "lat".into(),
                json!(
                    loc.and_then(|l| l.get("lat"))
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0)
                ),
            );
            m.insert(
                "lon".into(),
                json!(
                    loc.and_then(|l| l.get("lng"))
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0)
                ),
            );
            if let Some(v) = comp("route", false) {
                m.insert("street".into(), json!(v));
            }
            if building && let Some(v) = comp("street_number", false) {
                m.insert("houseNumber".into(), json!(v));
            }
            if let Some(v) = comp("postal_code", false) {
                m.insert("zip".into(), json!(v));
            }
            if let Some(v) = comp("country", true) {
                m.insert("country".into(), json!(v));
            }
            let areas: Vec<Value> = comp("locality", false)
                .map(|n| json!({"name": n, "adminLevel": 8, "matched": false, "default": true}))
                .into_iter()
                .collect();
            m.insert("areas".into(), json!(areas));
            // Google's order is its ranking; the score only has to preserve it.
            m.insert("score".into(), json!((total - i) as f64));
            m.insert("source".into(), json!("google"));
            m.insert("precision".into(), json!(precision));
            m.insert("partialMatch".into(), json!(partial));
            Value::Object(m)
        })
        .collect();
    Some(Value::Array(matches))
}

fn now_secs() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

fn failed(e: &reqwest::Error) -> Outcome {
    // `without_url`/fixed text: the Geocoding API carries the key in the URL, and errors must never show it.
    Outcome::Unavailable(if e.is_timeout() {
        "timeout"
    } else {
        "request failed"
    })
}

/// Calls Google Routes for a plan request and translates the answer.
pub async fn plan(http: &reqwest::Client, cfg: &Config, key: &str, req: &PlanReq) -> Outcome {
    let (body, delta) = routes_body(req, now_secs());
    let resp = http
        .post(&cfg.google_routes_url)
        .header("X-Goog-Api-Key", key)
        .header("X-Goog-FieldMask", FIELD_MASK)
        .json(&body)
        .send()
        .await;
    let resp = match resp {
        Ok(r) => r,
        Err(e) => return failed(&e),
    };
    if !resp.status().is_success() {
        return Outcome::Unavailable(if resp.status().as_u16() == 429 {
            "refused (quota)"
        } else {
            "refused"
        });
    }
    let Ok(v) = resp.json::<Value>().await else {
        return Outcome::Unavailable("unreadable answer");
    };
    match v
        .get("routes")
        .and_then(Value::as_array)
        .and_then(|r| r.first())
    {
        Some(route) => {
            let plan = translate_plan(route, req, delta);
            // `maxDirectTime` is a limit Google does not take: a street route longer than it is no route.
            let too_long = req.mode != GMode::Transit
                && req
                    .max_direct
                    .zip(plan.pointer("/direct/0/duration").and_then(Value::as_i64))
                    .is_some_and(|(max, d)| d > max);
            if too_long {
                Outcome::Nothing
            } else {
                Outcome::Found(plan.to_string().into_bytes())
            }
        }
        None => Outcome::Nothing,
    }
}

/// Calls the Google Geocoding API (restricted to CH and LI) for a geocode query and translates the answer.
pub async fn geocode(http: &reqwest::Client, cfg: &Config, key: &str, q: &Query) -> Outcome {
    let Some(text) = q.get("text") else {
        return Outcome::Unavailable("no text");
    };
    let mut params = vec![
        ("address", text.to_string()),
        ("components", "country:CH|country:LI".to_string()),
        ("key", key.to_string()),
    ];
    if let Some(l) = q.list("language").and_then(|l| l.into_iter().next()) {
        params.push(("language", l));
    }
    let resp = http
        .get(&cfg.google_geocode_url)
        .query(&params)
        .send()
        .await;
    let resp = match resp {
        Ok(r) => r,
        Err(e) => return failed(&e),
    };
    if !resp.status().is_success() {
        return Outcome::Unavailable("refused");
    }
    let Ok(v) = resp.json::<Value>().await else {
        return Outcome::Unavailable("unreadable answer");
    };
    match v.get("status").and_then(Value::as_str) {
        Some("OK") => {
            let limit = q
                .get("numResults")
                .and_then(|n| n.parse().ok())
                .unwrap_or(usize::MAX);
            match translate_geocode(&v, limit) {
                Some(m) => Outcome::Found(m.to_string().into_bytes()),
                None => Outcome::Nothing,
            }
        }
        Some("ZERO_RESULTS") => Outcome::Nothing,
        Some("OVER_QUERY_LIMIT") | Some("OVER_DAILY_LIMIT") => {
            Outcome::Unavailable("refused (quota)")
        }
        _ => Outcome::Unavailable("refused"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(s: &str) -> Query {
        Query::parse(Some(s))
    }

    const NOW: i64 = 1_800_000_000; // 2027-01-15

    #[test]
    fn request_modes() {
        let r = plan_request(
            &q("fromPlace=47.1,8.2&toPlace=46.5,7.5&time=2026-12-01T07:00:00Z"),
            NOW,
        )
        .unwrap();
        assert_eq!(r.mode, GMode::Transit);
        let r = plan_request(
            &q("fromPlace=47.1,8.2&toPlace=46.5,7.5&transitModes=&directModes=CAR"),
            NOW,
        )
        .unwrap();
        assert_eq!((r.mode, r.time), (GMode::Drive, NOW));
        let r = plan_request(
            &q("fromPlace=47.1,8.2&toPlace=46.5,7.5&maxTravelTime=1&directModes=BIKE"),
            NOW,
        )
        .unwrap();
        assert_eq!(r.mode, GMode::Bicycle);
        assert!(plan_request(&q("fromPlace=stop-1&toPlace=46.5,7.5"), NOW).is_none());
        assert!(
            plan_request(
                &q("fromPlace=47,8&toPlace=46,7&transitModes=&directModes=HGV"),
                NOW
            )
            .is_none()
        );
    }

    #[test]
    fn google_is_not_asked_for_what_it_cannot_honour() {
        let base = "fromPlace=47.1,8.2&toPlace=46.5,7.5";
        for extra in [
            "pedestrianProfile=WHEELCHAIR",
            "transitModes=RAIL",
            "maxTransfers=0",
            "requireBikeTransport=true",
            "via=47,8",
            "maxTravelTime=30",
            "searchWindow=7200",
            "pageCursor=abc",
            "preTransitModes=BIKE",
            "junk=1",
            "directModes=CAR",
            "transitModes=&directModes=CAR,BIKE",
            "transitModes=&directModes=CAR,CAR_DROPOFF,BIKE",
        ] {
            assert!(
                plan_request(&q(&format!("{base}&{extra}")), NOW).is_none(),
                "{extra}"
            );
        }
        for extra in [
            "pedestrianProfile=FOOT",
            "preTransitModes=WALK",
            "language=de,fr",
            "transitModes=TRANSIT",
            "transitModes=&directModes=CAR,CAR_DROPOFF",
        ] {
            assert!(
                plan_request(&q(&format!("{base}&{extra}")), NOW).is_some(),
                "{extra}"
            );
        }
    }

    #[test]
    fn routes_body_shapes() {
        let r = plan_request(&q("fromPlace=47.1,8.2&toPlace=46.5,7.5&transitModes=&directModes=CAR&language=fr,de&time=2026-12-01T07:00:00Z"), NOW).unwrap();
        let (b, delta) = routes_body(&r, NOW);
        assert_eq!(
            (
                b["travelMode"].as_str(),
                b["routingPreference"].as_str(),
                b["languageCode"].as_str()
            ),
            (Some("DRIVE"), Some("TRAFFIC_AWARE"), Some("fr"))
        );
        let t = parse_time(b["departureTime"].as_str().unwrap()).unwrap();
        assert!((NOW + 60..NOW + 60 + WEEK + 3600).contains(&t));
        assert_eq!(t - r.time, delta);
        let r = plan_request(
            &q("fromPlace=47.1,8.2&toPlace=46.5,7.5&arriveBy=true&time=2030-01-01T08:00:00Z"),
            NOW,
        )
        .unwrap();
        let (b, delta) = routes_body(&r, NOW);
        assert_eq!(delta, 0);
        assert!(
            b.get("arrivalTime").is_some()
                && b.get("departureTime").is_none()
                && b.get("routingPreference").is_none()
        );
    }

    #[test]
    fn the_week_shift_keeps_swiss_clock_time_across_dst() {
        // 2026-10-20 07:00 Zurich (CEST, 05:00Z), shifted into winter time (CET): the UTC time must move by one hour.
        let t = parse_time("2026-10-20T05:00:00Z").unwrap();
        let r = PlanReq {
            from: (47.0, 8.0),
            to: (47.1, 8.1),
            time: t,
            arrive_by: false,
            mode: GMode::Drive,
            max_direct: None,
            language: None,
            params: vec![],
        };
        let now = parse_time("2026-12-02T10:00:00Z").unwrap();
        let (b, delta) = routes_body(&r, now);
        let shifted = parse_time(b["departureTime"].as_str().unwrap()).unwrap();
        assert!(
            shifted > t && (shifted + zurich_offset(shifted) - t - zurich_offset(t)) % WEEK == 0,
            "same weekday and local clock time"
        );
        assert_eq!(delta, shifted - t);
        assert_eq!(
            zurich_offset(parse_time("2026-07-01T00:00:00Z").unwrap()),
            7200
        );
        assert_eq!(
            zurich_offset(parse_time("2026-12-01T00:00:00Z").unwrap()),
            3600
        );
        assert_eq!(
            zurich_offset(parse_time("2026-03-29T00:59:59Z").unwrap()),
            3600
        );
        assert_eq!(
            zurich_offset(parse_time("2026-03-29T01:00:00Z").unwrap()),
            7200
        );
    }

    pub(crate) fn drive_route() -> Value {
        json!({"duration": "1500s", "distanceMeters": 21000, "legs": [{"steps": [
            {"travelMode": "DRIVE", "staticDuration": "600s", "distanceMeters": 8000,
             "startLocation": {"latLng": {"latitude": 47.0, "longitude": 8.0}}, "endLocation": {"latLng": {"latitude": 47.01, "longitude": 8.01}}},
            {"travelMode": "DRIVE", "staticDuration": "600s", "distanceMeters": 13000,
             "startLocation": {"latLng": {"latitude": 47.01, "longitude": 8.01}}, "endLocation": {"latLng": {"latitude": 47.02, "longitude": 8.03}}}
        ]}]})
    }

    #[test]
    fn drive_translation_merges_steps_keeps_google_duration_and_has_no_geometry() {
        let r = plan_request(&q("fromPlace=47.0,8.0&toPlace=47.02,8.03&transitModes=&directModes=CAR&time=2027-03-01T07:00:00Z"), NOW).unwrap();
        let v = translate_plan(&drive_route(), &r, 0);
        assert!(v["itineraries"].as_array().unwrap().is_empty());
        assert_eq!(v["cnvgSource"], "google");
        let it = &v["direct"][0];
        assert_eq!(
            (
                it["duration"].as_i64(),
                it["startTime"].as_str(),
                it["endTime"].as_str()
            ),
            (
                Some(1500),
                Some("2027-03-01T07:00:00Z"),
                Some("2027-03-01T07:25:00Z")
            )
        );
        let legs = it["legs"].as_array().unwrap();
        assert_eq!(legs.len(), 1);
        assert_eq!(
            (
                legs[0]["mode"].as_str(),
                legs[0]["distance"].as_f64(),
                legs[0]["source"].as_str()
            ),
            (Some("CAR"), Some(21000.0), Some("google"))
        );
        assert_eq!(legs[0]["legGeometry"]["length"], 0, "no Google geometry");
        assert_eq!(legs[0]["from"]["name"], "START");
        assert_eq!(v["requestParameters"]["directModes"], "CAR");
    }

    #[test]
    fn arrive_by_direct_ends_at_the_requested_time() {
        let r = plan_request(&q("fromPlace=47.0,8.0&toPlace=47.02,8.03&transitModes=&directModes=CAR&arriveBy=true&time=2027-03-01T08:00:00Z"), NOW).unwrap();
        let v = translate_plan(&drive_route(), &r, 0);
        assert_eq!(
            (
                v["direct"][0]["endTime"].as_str(),
                v["direct"][0]["startTime"].as_str()
            ),
            (Some("2027-03-01T08:00:00Z"), Some("2027-03-01T07:35:00Z"))
        );
    }

    pub(crate) fn transit_route() -> Value {
        let ll = |a: f64, b: f64| json!({"latLng": {"latitude": a, "longitude": b}});
        json!({"duration": "4000s", "distanceMeters": 60000, "legs": [{"steps": [
            {"travelMode": "WALK", "staticDuration": "300s", "distanceMeters": 400, "startLocation": ll(47.0, 8.0), "endLocation": ll(47.001, 8.001)},
            {"travelMode": "TRANSIT", "staticDuration": "3000s", "distanceMeters": 55000, "startLocation": ll(47.001, 8.001), "endLocation": ll(47.5, 8.5),
             "transitDetails": {"headsign": "Zuerich HB",
               "stopDetails": {"departureStop": {"name": "A", "location": ll(47.001, 8.001)}, "arrivalStop": {"name": "B", "location": ll(47.5, 8.5)},
                               "departureTime": "2027-03-01T07:10:00Z", "arrivalTime": "2027-03-01T08:00:00Z"},
               "transitLine": {"name": "InterRegio", "nameShort": "IR 35", "color": "#ff0000", "agencies": [{"name": "SBB", "uri": "https://www.sbb.ch"}], "vehicle": {"type": "HEAVY_RAIL"}}}},
            {"travelMode": "WALK", "staticDuration": "600s", "distanceMeters": 700, "startLocation": ll(47.5, 8.5), "endLocation": ll(47.501, 8.501)}
        ]}]})
    }

    #[test]
    fn transit_translation_anchors_walks_on_the_vehicle_times() {
        let r = plan_request(
            &q("fromPlace=47.0,8.0&toPlace=47.501,8.501&time=2027-03-01T07:00:00Z"),
            NOW,
        )
        .unwrap();
        let v = translate_plan(&transit_route(), &r, 0);
        assert!(v["direct"].as_array().unwrap().is_empty());
        let it = &v["itineraries"][0];
        let legs = it["legs"].as_array().unwrap();
        let modes: Vec<_> = legs.iter().map(|l| l["mode"].as_str().unwrap()).collect();
        assert_eq!(modes, ["WALK", "RAIL", "WALK"]);
        assert_eq!(
            (
                it["startTime"].as_str(),
                it["endTime"].as_str(),
                it["duration"].as_i64(),
                it["transfers"].as_i64()
            ),
            (
                Some("2027-03-01T07:05:00Z"),
                Some("2027-03-01T08:10:00Z"),
                Some(3900),
                Some(0)
            )
        );
        assert_eq!(
            (
                legs[1]["routeShortName"].as_str(),
                legs[1]["agencyName"].as_str(),
                legs[1]["agencyUrl"].as_str(),
                legs[1]["routeColor"].as_str()
            ),
            (
                Some("IR 35"),
                Some("SBB"),
                Some("https://www.sbb.ch"),
                Some("ff0000")
            )
        );
        assert_eq!(
            (
                legs[0]["to"]["name"].as_str(),
                legs[2]["from"]["name"].as_str(),
                legs[2]["to"]["name"].as_str()
            ),
            (Some("A"), Some("B"), Some("END"))
        );
        assert_eq!(legs[1]["from"]["level"], 0);
    }

    #[test]
    fn a_walk_only_transit_answer_goes_to_direct() {
        let r = plan_request(
            &q("fromPlace=47.0,8.0&toPlace=47.001,8.001&time=2027-03-01T07:00:00Z"),
            NOW,
        )
        .unwrap();
        let route = json!({"duration": "300s", "distanceMeters": 400, "legs": [{"steps": [{"travelMode": "WALK", "staticDuration": "300s", "distanceMeters": 400}]}]});
        let v = translate_plan(&route, &r, 0);
        assert!(v["itineraries"].as_array().unwrap().is_empty());
        assert_eq!(v["direct"][0]["legs"][0]["mode"], "WALK");
    }

    #[test]
    fn gondolas_use_motis_spelling() {
        assert_eq!(vehicle_mode("GONDOLA_LIFT"), "AREAL_LIFT");
    }

    #[test]
    fn shifted_requests_are_shifted_back() {
        let r = plan_request(
            &q("fromPlace=47.0,8.0&toPlace=47.501,8.501&time=2027-03-01T07:00:00Z"),
            NOW,
        )
        .unwrap();
        let shifted = transit_route()
            .to_string()
            .replace("2027-03-01", "2027-03-08");
        let v = translate_plan(&serde_json::from_str(&shifted).unwrap(), &r, WEEK);
        assert_eq!(v["itineraries"][0]["startTime"], "2027-03-01T07:05:00Z");
    }

    #[test]
    fn route_without_steps_still_yields_a_leg() {
        let r = plan_request(&q("fromPlace=47.0,8.0&toPlace=47.02,8.03&transitModes=&directModes=BIKE&time=2027-03-01T07:00:00Z"), NOW).unwrap();
        let v = translate_plan(&json!({"duration": "900s", "distanceMeters": 5000}), &r, 0);
        assert_eq!(
            (
                v["direct"][0]["legs"][0]["mode"].as_str(),
                v["direct"][0]["duration"].as_i64()
            ),
            (Some("BIKE"), Some(900))
        );
    }

    fn geo(location_type: &str, partial: bool, types: &[&str]) -> Value {
        json!({"status": "OK", "results": [{
            "formatted_address": "Albisriederstrasse 52, 8003 Zuerich, Switzerland", "place_id": "abc", "types": types, "partial_match": partial,
            "geometry": {"location": {"lat": 47.37, "lng": 8.51}, "location_type": location_type},
            "address_components": [
                {"long_name": "52", "short_name": "52", "types": ["street_number"]},
                {"long_name": "Albisriederstrasse", "short_name": "Albisriederstr.", "types": ["route"]},
                {"long_name": "Zuerich", "short_name": "Zuerich", "types": ["locality"]},
                {"long_name": "8003", "short_name": "8003", "types": ["postal_code"]},
                {"long_name": "Switzerland", "short_name": "CH", "types": ["country"]}]}]})
    }

    #[test]
    fn only_a_rooftop_exact_match_is_a_building() {
        let m = translate_geocode(&geo("ROOFTOP", false, &["street_address"]), 10).unwrap();
        let m = &m[0];
        assert_eq!(
            (
                m["type"].as_str(),
                m["houseNumber"].as_str(),
                m["precision"].as_str(),
                m["source"].as_str()
            ),
            (Some("ADDRESS"), Some("52"), Some("ROOFTOP"), Some("google"))
        );
        assert_eq!(
            (
                m["street"].as_str(),
                m["zip"].as_str(),
                m["country"].as_str(),
                m["id"].as_str(),
                m["lat"].as_f64()
            ),
            (
                Some("Albisriederstrasse"),
                Some("8003"),
                Some("CH"),
                Some("google:abc"),
                Some(47.37)
            )
        );
        for (lt, partial) in [
            ("RANGE_INTERPOLATED", false),
            ("GEOMETRIC_CENTER", false),
            ("APPROXIMATE", false),
            ("ROOFTOP", true),
        ] {
            let m = translate_geocode(&geo(lt, partial, &["street_address"]), 10).unwrap();
            let m = &m[0];
            assert_eq!(m["type"], "PLACE", "{lt} {partial}");
            assert!(m.get("houseNumber").is_none(), "{lt} {partial}");
            assert_eq!(
                (m["precision"].as_str(), m["partialMatch"].as_bool()),
                (Some(lt), Some(partial))
            );
        }
        assert!(translate_geocode(&json!({"status": "ZERO_RESULTS", "results": []}), 5).is_none());
    }
}

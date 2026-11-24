//! The Google fallback: request building, calls, and translation of Google's answers into MOTIS's shapes.
//!
//! Google payloads are only held in memory: nothing here logs or writes them.

use crate::config::Config;
use crate::polyline;
use crate::query::{PlanKind, Query, parse_coord};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// What a Google call produced.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// A translated MOTIS-shaped JSON body.
    Found(Vec<u8>),
    /// Google answered but found nothing.
    Nothing,
    /// Not configured for this request, refused (quota, 403, ...) or failed. Never retried.
    Unavailable,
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
    /// The original parameters, echoed as `requestParameters`.
    pub params: Vec<(String, String)>,
}

const WEEK: i64 = 7 * 24 * 3600;

fn fmt_time(t: i64) -> String {
    OffsetDateTime::from_unix_timestamp(t)
        .ok()
        .and_then(|d| d.format(&Rfc3339).ok())
        .unwrap_or_default()
}

fn parse_time(s: &str) -> Option<i64> {
    OffsetDateTime::parse(s, &Rfc3339)
        .ok()
        .map(|d| d.unix_timestamp())
}

/// Reduces a plan query to a Google request, or `None` when Google cannot serve it (stop ids, exotic modes).
pub fn plan_request(q: &Query, now: i64) -> Option<PlanReq> {
    let from = parse_coord(q.get("fromPlace")?).map(|c| (c.0, c.1))?;
    let to = parse_coord(q.get("toPlace")?).map(|c| (c.0, c.1))?;
    let mode = match q.plan_kind() {
        PlanKind::Transit => GMode::Transit,
        PlanKind::Direct => {
            let modes = q.list("directModes").unwrap_or_else(|| vec!["WALK".into()]);
            let m = modes.first()?;
            match m.as_str() {
                "CAR" | "CAR_DROPOFF" | "CAR_PARKING" => GMode::Drive,
                "BIKE" => GMode::Bicycle,
                "WALK" => GMode::Walk,
                _ => return None,
            }
        }
    };
    let time = match q.get("time") {
        Some(t) => parse_time(t)?,
        None => now,
    };
    let arrive_by = q.get("arriveBy").is_some_and(|v| v == "true");
    Some(PlanReq {
        from,
        to,
        time,
        arrive_by,
        mode,
        params: q.pairs().to_vec(),
    })
}

/// The `computeRoutes` body and the shift (in seconds) applied to the request time so Google sees a future
/// time on the same weekday and clock time. Reported times are shifted back by the same amount.
pub fn routes_body(req: &PlanReq, now: i64) -> (Value, i64) {
    let min = now + 60;
    let delta = if req.time < min {
        ((min - req.time) + WEEK - 1) / WEEK * WEEK
    } else {
        0
    };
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
    // Only transit supports an arrival time; other modes use the time as departure (typical traffic).
    if req.arrive_by && req.mode == GMode::Transit {
        body["arrivalTime"] = json!(t);
    } else {
        body["departureTime"] = json!(t);
    }
    (body, delta)
}

const FIELD_MASK: &str = "routes.duration,routes.distanceMeters,routes.polyline.encodedPolyline,routes.legs.steps.travelMode,routes.legs.steps.staticDuration,routes.legs.steps.distanceMeters,routes.legs.steps.polyline.encodedPolyline,routes.legs.steps.startLocation,routes.legs.steps.endLocation,routes.legs.steps.transitDetails";

fn secs(v: &Value) -> Option<f64> {
    v.as_str()?.trim_end_matches('s').parse().ok()
}

fn latlng(v: &Value) -> Option<(f64, f64)> {
    let l = v.get("latLng").unwrap_or(v);
    Some((l.get("latitude")?.as_f64()?, l.get("longitude")?.as_f64()?))
}

struct Seg {
    mode: String,
    pts: Vec<(f64, f64)>,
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
        "GONDOLA_LIFT" => "AERIAL_LIFT",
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
        let pts = s
            .pointer("/polyline/encodedPolyline")
            .and_then(Value::as_str)
            .map(polyline::decode)
            .unwrap_or_default();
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
            .or_else(|| pts.first().copied())
            .unwrap_or((0.0, 0.0));
        let to = s
            .get("endLocation")
            .and_then(latlng)
            .or_else(|| pts.last().copied())
            .unwrap_or(from);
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
            let anchor = match (
                td.pointer("/stopDetails/departureTime")
                    .and_then(Value::as_str)
                    .and_then(parse_time),
                td.pointer("/stopDetails/arrivalTime")
                    .and_then(Value::as_str)
                    .and_then(parse_time),
            ) {
                (Some(d), Some(a)) => Some((d, a)),
                _ => None,
            };
            segs.push(Seg {
                mode: vehicle_mode(vt).into(),
                pts,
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
                // Consecutive steps share their joint point.
                let skip = usize::from(p.pts.last().is_some() && p.pts.last() == pts.first());
                p.pts.extend(pts.into_iter().skip(skip));
                p.dist += dist;
                p.dur += dur;
                p.to = to;
            }
            _ => segs.push(Seg {
                mode: mode.into(),
                pts,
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
    let mut p = json!({"name": name, "lat": c.0, "lon": c.1, "vertexType": if transit { "TRANSIT" } else { "NORMAL" }});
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
/// returned by [`routes_body`].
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
    let route_pts = route
        .pointer("/polyline/encodedPolyline")
        .and_then(Value::as_str)
        .map(polyline::decode)
        .unwrap_or_default();
    if segs.is_empty() {
        let m = if req.mode == GMode::Transit {
            "WALK"
        } else {
            req.mode.motis()
        };
        segs.push(Seg {
            mode: m.into(),
            pts: route_pts,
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
            json!({"points": polyline::encode(&s.pts), "precision": 5, "length": s.pts.len()}),
        );
        if let Some(td) = &s.transit {
            let line = |k: &str| {
                td.pointer(&format!("/transitLine/{k}"))
                    .and_then(Value::as_str)
            };
            if let Some(v) = line("nameShort") {
                leg.insert("routeShortName".into(), json!(v));
            }
            if let Some(v) = line("name") {
                leg.insert("routeLongName".into(), json!(v));
            }
            if let Some(v) = line("nameShort").or(line("name")) {
                leg.insert("displayName".into(), json!(v));
            }
            if let Some(v) = line("color") {
                leg.insert("routeColor".into(), json!(v.trim_start_matches('#')));
            }
            if let Some(v) = line("textColor") {
                leg.insert("routeTextColor".into(), json!(v.trim_start_matches('#')));
            }
            if let Some(v) = td
                .pointer("/transitLine/agencies/0/name")
                .and_then(Value::as_str)
            {
                leg.insert("agencyName".into(), json!(v));
            }
            if let Some(v) = td.get("headsign").and_then(Value::as_str) {
                leg.insert("headsign".into(), json!(v));
            }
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
    let it = json!({
        "duration": end - start,
        "startTime": fmt_time(start),
        "endTime": fmt_time(end),
        "transfers": transfers,
        "id": format!("google-{start}-{}", end - start),
        "legs": legs,
    });
    let params: Map<String, Value> = req
        .params
        .iter()
        .map(|(k, v)| (k.clone(), json!(v)))
        .collect();
    let (direct, itineraries) = if req.mode == GMode::Transit {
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
    })
}

/// Translates a Google Geocoding answer into a MOTIS `geocode` array. `None` means no results.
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
            let kind =
                if has("street_address") || has("premise") || has("subpremise") || has("route") {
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
            if let Some(v) = comp("street_number", false) {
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
            Value::Object(m)
        })
        .collect();
    Some(Value::Array(matches))
}

fn now_secs() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

/// Calls Google Routes for a plan request and translates the answer.
pub async fn plan(http: &reqwest::Client, cfg: &Config, key: &str, req: &PlanReq) -> Outcome {
    let now = now_secs();
    let (body, delta) = routes_body(req, now);
    let resp = http
        .post(&cfg.google_routes_url)
        .header("X-Goog-Api-Key", key)
        .header("X-Goog-FieldMask", FIELD_MASK)
        .json(&body)
        .send()
        .await;
    let Ok(resp) = resp else {
        return Outcome::Unavailable;
    };
    if !resp.status().is_success() {
        return Outcome::Unavailable;
    }
    let Ok(v) = resp.json::<Value>().await else {
        return Outcome::Unavailable;
    };
    match v
        .get("routes")
        .and_then(Value::as_array)
        .and_then(|r| r.first())
    {
        Some(route) => Outcome::Found(translate_plan(route, req, delta).to_string().into_bytes()),
        None => Outcome::Nothing,
    }
}

/// Calls the Google Geocoding API for a geocode query and translates the answer.
pub async fn geocode(http: &reqwest::Client, cfg: &Config, key: &str, q: &Query) -> Outcome {
    let Some(text) = q.get("text") else {
        return Outcome::Unavailable;
    };
    let mut params = vec![("address", text.to_string()), ("key", key.to_string())];
    if let Some(l) = q.list("language").and_then(|l| l.into_iter().next()) {
        params.push(("language", l));
    }
    let resp = http
        .get(&cfg.google_geocode_url)
        .query(&params)
        .send()
        .await;
    let Ok(resp) = resp else {
        return Outcome::Unavailable;
    };
    if !resp.status().is_success() {
        return Outcome::Unavailable;
    }
    let Ok(v) = resp.json::<Value>().await else {
        return Outcome::Unavailable;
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
        _ => Outcome::Unavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(s: &str) -> Query {
        Query::parse(Some(s))
    }

    #[test]
    fn request_modes() {
        let now = 1_800_000_000;
        let r = plan_request(
            &q("fromPlace=47.1,8.2&toPlace=46.5,7.5&time=2026-12-01T07:00:00Z"),
            now,
        )
        .unwrap();
        assert_eq!(r.mode, GMode::Transit);
        let r = plan_request(
            &q("fromPlace=47.1,8.2&toPlace=46.5,7.5&transitModes=&directModes=CAR"),
            now,
        )
        .unwrap();
        assert_eq!(r.mode, GMode::Drive);
        assert_eq!(r.time, now);
        let r = plan_request(
            &q("fromPlace=47.1,8.2&toPlace=46.5,7.5&transitModes=&directModes=BIKE"),
            now,
        )
        .unwrap();
        assert_eq!(r.mode, GMode::Bicycle);
        assert!(plan_request(&q("fromPlace=stop-1&toPlace=46.5,7.5"), now).is_none());
        assert!(
            plan_request(
                &q("fromPlace=47,8&toPlace=46,7&transitModes=&directModes=HGV"),
                now
            )
            .is_none()
        );
    }

    #[test]
    fn routes_body_shapes() {
        let now = 1_800_000_000; // 2027-01-15
        let r = plan_request(&q("fromPlace=47.1,8.2&toPlace=46.5,7.5&transitModes=&directModes=CAR&time=2026-12-01T07:00:00Z"), now).unwrap();
        let (b, delta) = routes_body(&r, now);
        assert_eq!(b["travelMode"], "DRIVE");
        assert_eq!(b["routingPreference"], "TRAFFIC_AWARE");
        assert!(delta > 0 && delta % WEEK == 0);
        let t = parse_time(b["departureTime"].as_str().unwrap()).unwrap();
        assert!(t >= now + 60 && t < now + 60 + WEEK);
        assert_eq!(t % WEEK, r.time % WEEK, "same weekday and clock time");
        let r = plan_request(
            &q("fromPlace=47.1,8.2&toPlace=46.5,7.5&arriveBy=true&time=2030-01-01T08:00:00Z"),
            now,
        )
        .unwrap();
        let (b, delta) = routes_body(&r, now);
        assert_eq!(delta, 0);
        assert_eq!(b["travelMode"], "TRANSIT");
        assert!(
            b.get("arrivalTime").is_some()
                && b.get("departureTime").is_none()
                && b.get("routingPreference").is_none()
        );
    }

    pub(crate) fn drive_route() -> Value {
        let a = polyline::encode(&[(47.0, 8.0), (47.01, 8.01)]);
        let b = polyline::encode(&[(47.01, 8.01), (47.02, 8.03)]);
        json!({"duration": "1500s", "distanceMeters": 21000, "legs": [{"steps": [
            {"travelMode": "DRIVE", "staticDuration": "600s", "distanceMeters": 8000, "polyline": {"encodedPolyline": a},
             "startLocation": {"latLng": {"latitude": 47.0, "longitude": 8.0}}, "endLocation": {"latLng": {"latitude": 47.01, "longitude": 8.01}}},
            {"travelMode": "DRIVE", "staticDuration": "600s", "distanceMeters": 13000, "polyline": {"encodedPolyline": b},
             "startLocation": {"latLng": {"latitude": 47.01, "longitude": 8.01}}, "endLocation": {"latLng": {"latitude": 47.02, "longitude": 8.03}}}
        ]}]})
    }

    #[test]
    fn drive_translation_merges_steps_and_keeps_google_duration() {
        let now = 1_800_000_000;
        let r = plan_request(&q("fromPlace=47.0,8.0&toPlace=47.02,8.03&transitModes=&directModes=CAR&time=2027-03-01T07:00:00Z"), now).unwrap();
        let v = translate_plan(&drive_route(), &r, 0);
        assert!(v["itineraries"].as_array().unwrap().is_empty());
        let it = &v["direct"][0];
        assert_eq!(it["duration"], 1500);
        assert_eq!(it["startTime"], "2027-03-01T07:00:00Z");
        assert_eq!(it["endTime"], "2027-03-01T07:25:00Z");
        let legs = it["legs"].as_array().unwrap();
        assert_eq!(legs.len(), 1);
        assert_eq!(legs[0]["mode"], "CAR");
        assert_eq!(legs[0]["distance"], 21000.0);
        assert_eq!(legs[0]["legGeometry"]["length"], 3);
        assert_eq!(legs[0]["from"]["name"], "START");
        assert_eq!(v["requestParameters"]["directModes"], "CAR");
    }

    #[test]
    fn arrive_by_direct_ends_at_the_requested_time() {
        let now = 1_800_000_000;
        let r = plan_request(&q("fromPlace=47.0,8.0&toPlace=47.02,8.03&transitModes=&directModes=CAR&arriveBy=true&time=2027-03-01T08:00:00Z"), now).unwrap();
        let v = translate_plan(&drive_route(), &r, 0);
        assert_eq!(v["direct"][0]["endTime"], "2027-03-01T08:00:00Z");
        assert_eq!(v["direct"][0]["startTime"], "2027-03-01T07:35:00Z");
    }

    pub(crate) fn transit_route() -> Value {
        let w1 = polyline::encode(&[(47.0, 8.0), (47.001, 8.001)]);
        let w2 = polyline::encode(&[(47.5, 8.5), (47.501, 8.501)]);
        let tr = polyline::encode(&[(47.001, 8.001), (47.5, 8.5)]);
        let ll = |a: f64, b: f64| json!({"latLng": {"latitude": a, "longitude": b}});
        json!({"duration": "4000s", "distanceMeters": 60000, "legs": [{"steps": [
            {"travelMode": "WALK", "staticDuration": "300s", "distanceMeters": 400, "polyline": {"encodedPolyline": w1}, "startLocation": ll(47.0, 8.0), "endLocation": ll(47.001, 8.001)},
            {"travelMode": "TRANSIT", "staticDuration": "3000s", "distanceMeters": 55000, "polyline": {"encodedPolyline": tr}, "startLocation": ll(47.001, 8.001), "endLocation": ll(47.5, 8.5),
             "transitDetails": {"headsign": "Zuerich HB",
               "stopDetails": {"departureStop": {"name": "A", "location": ll(47.001, 8.001)}, "arrivalStop": {"name": "B", "location": ll(47.5, 8.5)},
                               "departureTime": "2027-03-01T07:10:00Z", "arrivalTime": "2027-03-01T08:00:00Z"},
               "transitLine": {"name": "InterRegio", "nameShort": "IR 35", "color": "#ff0000", "agencies": [{"name": "SBB"}], "vehicle": {"type": "HEAVY_RAIL"}}}},
            {"travelMode": "WALK", "staticDuration": "600s", "distanceMeters": 700, "polyline": {"encodedPolyline": w2}, "startLocation": ll(47.5, 8.5), "endLocation": ll(47.501, 8.501)}
        ]}]})
    }

    #[test]
    fn transit_translation_anchors_walks_on_the_vehicle_times() {
        let now = 1_800_000_000;
        let r = plan_request(
            &q("fromPlace=47.0,8.0&toPlace=47.501,8.501&time=2027-03-01T07:00:00Z"),
            now,
        )
        .unwrap();
        let v = translate_plan(&transit_route(), &r, 0);
        assert!(v["direct"].as_array().unwrap().is_empty());
        let it = &v["itineraries"][0];
        let legs = it["legs"].as_array().unwrap();
        let modes: Vec<_> = legs.iter().map(|l| l["mode"].as_str().unwrap()).collect();
        assert_eq!(modes, ["WALK", "RAIL", "WALK"]);
        assert_eq!(it["startTime"], "2027-03-01T07:05:00Z");
        assert_eq!(it["endTime"], "2027-03-01T08:10:00Z");
        assert_eq!(it["duration"], 3900);
        assert_eq!(it["transfers"], 0);
        assert_eq!(legs[1]["routeShortName"], "IR 35");
        assert_eq!(legs[1]["agencyName"], "SBB");
        assert_eq!(legs[1]["routeColor"], "ff0000");
        assert_eq!(legs[0]["to"]["name"], "A");
        assert_eq!(legs[2]["from"]["name"], "B");
        assert_eq!(legs[2]["to"]["name"], "END");
        assert_eq!(legs[1]["distance"], 55000.0);
    }

    #[test]
    fn shifted_requests_are_shifted_back() {
        let now = 1_800_000_000;
        let r = plan_request(
            &q("fromPlace=47.0,8.0&toPlace=47.501,8.501&time=2027-03-01T07:00:00Z"),
            now,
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
        let now = 1_800_000_000;
        let r = plan_request(&q("fromPlace=47.0,8.0&toPlace=47.02,8.03&transitModes=&directModes=BIKE&time=2027-03-01T07:00:00Z"), now).unwrap();
        let v = translate_plan(&json!({"duration": "900s", "distanceMeters": 5000}), &r, 0);
        assert_eq!(v["direct"][0]["legs"][0]["mode"], "BIKE");
        assert_eq!(v["direct"][0]["duration"], 900);
    }

    #[test]
    fn geocode_translation() {
        let g = json!({"status": "OK", "results": [{
            "formatted_address": "Albisriederstrasse 52, 8003 Zuerich, Switzerland", "place_id": "abc", "types": ["street_address"],
            "geometry": {"location": {"lat": 47.37, "lng": 8.51}},
            "address_components": [
                {"long_name": "52", "short_name": "52", "types": ["street_number"]},
                {"long_name": "Albisriederstrasse", "short_name": "Albisriederstr.", "types": ["route"]},
                {"long_name": "Zuerich", "short_name": "Zuerich", "types": ["locality"]},
                {"long_name": "8003", "short_name": "8003", "types": ["postal_code"]},
                {"long_name": "Switzerland", "short_name": "CH", "types": ["country"]}]}]});
        let m = translate_geocode(&g, 10).unwrap();
        let m = &m[0];
        assert_eq!(m["type"], "ADDRESS");
        assert_eq!(m["houseNumber"], "52");
        assert_eq!(m["street"], "Albisriederstrasse");
        assert_eq!(m["zip"], "8003");
        assert_eq!(m["country"], "CH");
        assert_eq!(m["id"], "google:abc");
        assert_eq!(m["lat"], 47.37);
        assert!(translate_geocode(&json!({"status": "ZERO_RESULTS", "results": []}), 5).is_none());
    }
}

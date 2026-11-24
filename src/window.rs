// SPDX-License-Identifier: LGPL-3.0-only WITH LGPL-3.0-linking-exception
//! The bundle's timetable window, and shifting a plan request into it.
//!
//! A bundle only has timetable data for `first_day..=last_day` (Swiss local dates) minus its gap days. A transit
//! request outside that is moved by whole weeks into the window, same weekday and Swiss clock time ("typical
//! times are enough"), and the answer's times are moved back.

use crate::google::zurich_offset;
use serde_json::Value;
use time::format_description::well_known::Rfc3339;
use time::{Date, Month, OffsetDateTime};

const WEEK: i64 = 7 * 24 * 3600;
/// How many weeks the search for a day inside the window may go either way.
const MAX_WEEKS: i64 = 60;

/// The days a bundle can answer transit requests for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Window {
    first: Date,
    last: Date,
    gaps: Vec<Date>,
}

fn parse_day(s: &str) -> Option<Date> {
    let mut it = s.trim().split('-');
    let (y, m, d) = (
        it.next()?.parse().ok()?,
        it.next()?.parse::<u8>().ok()?,
        it.next()?.parse().ok()?,
    );
    Date::from_calendar_date(y, Month::try_from(m).ok()?, d).ok()
}

fn local_date(t: i64) -> Option<Date> {
    OffsetDateTime::from_unix_timestamp(t + zurich_offset(t))
        .ok()
        .map(|d| d.date())
}

impl Window {
    /// Reads `timetable_window` (`first_day`, `last_day`, `gap_days`) from a bundle manifest.
    pub fn from_manifest(manifest: &[u8]) -> Option<Window> {
        let v: Value = serde_json::from_slice(manifest).ok()?;
        let w = v.get("timetable_window")?;
        let gaps = w
            .get("gap_days")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|d| d.as_str().and_then(parse_day))
                    .collect()
            })
            .unwrap_or_default();
        Some(Window {
            first: parse_day(w.get("first_day")?.as_str()?)?,
            last: parse_day(w.get("last_day")?.as_str()?)?,
            gaps,
        })
    }

    fn serves(&self, d: Date) -> bool {
        self.first <= d && d <= self.last && !self.gaps.contains(&d)
    }

    /// For a request time `t` (unix seconds): `None` when it is already inside the window (or no day within
    /// 60 weeks is), else `(shift in seconds, shift in weeks)` to add to it. Before the window the shift is
    /// forward, after it backward, on a gap day the nearest week either way (earlier first).
    pub fn shift_into(&self, t: i64) -> Option<(i64, i64)> {
        let day = local_date(t)?;
        if self.serves(day) {
            return None;
        }
        let order: Vec<i64> = if day < self.first {
            (1..=MAX_WEEKS).collect()
        } else if day > self.last {
            (1..=MAX_WEEKS).map(|k| -k).collect()
        } else {
            (1..=MAX_WEEKS).flat_map(|k| [-k, k]).collect()
        };
        order.into_iter().find_map(|k| {
            let t0 = t + k * WEEK;
            // Keep the Swiss local clock time across a change of summer time.
            let t1 = t0 - (zurich_offset(t0) - zurich_offset(t));
            local_date(t1)
                .filter(|d| self.serves(*d))
                .map(|_| (t1 - t, k))
        })
    }
}

const TIME_KEYS: [&str; 8] = [
    "startTime",
    "endTime",
    "scheduledStartTime",
    "scheduledEndTime",
    "arrival",
    "departure",
    "scheduledArrival",
    "scheduledDeparture",
];

fn unshift_value(v: &mut Value, delta: i64) {
    match v {
        Value::Object(m) => {
            for (k, x) in m.iter_mut() {
                match x {
                    Value::String(s) if TIME_KEYS.contains(&k.as_str()) => {
                        if let Ok(d) = OffsetDateTime::parse(s, &Rfc3339)
                            && let Ok(back) =
                                OffsetDateTime::from_unix_timestamp(d.unix_timestamp() - delta)
                            && let Ok(f) = back.to_offset(d.offset()).format(&Rfc3339)
                        {
                            *s = f;
                        }
                    }
                    _ => unshift_value(x, delta),
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|x| unshift_value(x, delta)),
        _ => {}
    }
}

/// Moves every time in a plan answer back by `delta` seconds and restores the caller's `time` in
/// `requestParameters`. Anything that is not a JSON object is returned unchanged.
pub fn unshift(body: &[u8], delta: i64, original_time: &str) -> Vec<u8> {
    let Ok(mut v) = serde_json::from_slice::<Value>(body) else {
        return body.to_vec();
    };
    unshift_value(&mut v, delta);
    if let Some(p) = v
        .get_mut("requestParameters")
        .and_then(Value::as_object_mut)
    {
        p.insert("time".into(), Value::String(original_time.to_string()));
    }
    v.to_string().into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> i64 {
        OffsetDateTime::parse(s, &Rfc3339).unwrap().unix_timestamp()
    }

    fn window() -> Window {
        let m = br#"{"timetable_window":{"first_day":"2026-11-23","num_days":29,"last_day":"2026-12-21","gap_days":["2026-12-12"]}}"#;
        Window::from_manifest(m).unwrap()
    }

    #[test]
    fn manifest_parsing() {
        let w = window();
        assert_eq!(
            (w.first, w.last, w.gaps.len()),
            (
                Date::from_calendar_date(2026, Month::November, 23).unwrap(),
                Date::from_calendar_date(2026, Month::December, 21).unwrap(),
                1
            )
        );
        assert!(Window::from_manifest(b"{}").is_none());
        assert!(Window::from_manifest(b"nope").is_none());
    }

    #[test]
    fn inside_the_window_nothing_moves() {
        assert_eq!(window().shift_into(ts("2026-12-01T07:00:00Z")), None);
        assert_eq!(
            window().shift_into(ts("2026-11-23T00:30:00+01:00")),
            None,
            "first day, Swiss local date"
        );
        assert_eq!(
            window().shift_into(ts("2026-12-21T23:30:00+01:00")),
            None,
            "last day"
        );
    }

    #[test]
    fn before_and_after_move_by_whole_weeks_into_the_window() {
        let w = window();
        let t = ts("2026-10-21T07:30:00+02:00"); // a Wednesday, summer time
        let (delta, weeks) = w.shift_into(t).unwrap();
        assert!(weeks > 0 && delta > 0);
        let t2 = t + delta;
        assert_eq!(
            local_date(t2).map(|d| d.weekday()),
            local_date(t).map(|d| d.weekday())
        );
        assert!(w.serves(local_date(t2).unwrap()));
        assert_eq!(
            (t2 + zurich_offset(t2)) % 86_400,
            (t + zurich_offset(t)) % 86_400,
            "same Swiss clock time across DST"
        );
        let late = ts("2027-02-03T18:00:00+01:00");
        let (d2, w2) = w.shift_into(late).unwrap();
        assert!(w2 < 0 && d2 < 0 && w.serves(local_date(late + d2).unwrap()));
        // The smallest shift: 2026-11-18 (Wed) is one week short, so exactly +1 week.
        assert_eq!(w.shift_into(ts("2026-11-18T08:00:00+01:00")).unwrap().1, 1);
    }

    #[test]
    fn a_gap_day_moves_to_the_nearest_week_earlier_first() {
        let w = window();
        let t = ts("2026-12-12T08:00:00+01:00"); // the gap day
        let (_, weeks) = w.shift_into(t).unwrap();
        assert_eq!(weeks, -1);
        assert_eq!(
            w.shift_into(ts("2026-12-12T08:00:00+01:00")).map(|x| x.1),
            Some(-1)
        );
    }

    #[test]
    fn a_one_day_window_is_reached_by_whole_weeks_only() {
        let w = Window::from_manifest(br#"{"timetable_window":{"first_day":"2026-11-23","last_day":"2026-11-23","gap_days":[]}}"#).unwrap();
        assert_eq!(
            w.shift_into(ts("2026-11-30T08:00:00+01:00")).map(|x| x.1),
            Some(-1)
        );
        assert_eq!(
            w.shift_into(ts("2026-11-16T08:00:00+01:00")).map(|x| x.1),
            Some(1)
        );
        // A Tuesday never lands on the Monday: no shift is offered.
        assert_eq!(w.shift_into(ts("2026-11-24T08:00:00+01:00")), None);
    }

    #[test]
    fn answers_are_shifted_back() {
        let body = br#"{"requestParameters":{"time":"2026-12-02T07:00:00Z"},"direct":[],"itineraries":[{"startTime":"2026-12-02T07:05:00Z","endTime":"2026-12-02T08:00:00Z","legs":[{"startTime":"2026-12-02T07:05:00Z","from":{"departure":"2026-12-02T07:05:00Z","name":"x"}}]}]}"#;
        let out: Value =
            serde_json::from_slice(&unshift(body, 7 * 86_400, "2026-11-25T07:00:00Z")).unwrap();
        assert_eq!(out["requestParameters"]["time"], "2026-11-25T07:00:00Z");
        assert_eq!(out["itineraries"][0]["startTime"], "2026-11-25T07:05:00Z");
        assert_eq!(
            out["itineraries"][0]["legs"][0]["from"]["departure"],
            "2026-11-25T07:05:00Z"
        );
        assert_eq!(out["itineraries"][0]["legs"][0]["from"]["name"], "x");
        assert_eq!(unshift(b"[1]", 5, "t"), b"[1]");
    }
}

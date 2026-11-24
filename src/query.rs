// SPDX-License-Identifier: LGPL-3.0-only WITH LGPL-3.0-linking-exception
//! Query parsing and the plan request classification.

/// A parsed query string.
#[derive(Clone, Debug, Default)]
pub struct Query {
    pairs: Vec<(String, String)>,
}

/// What kind of plan request this is, which decides what counts as "nothing found".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanKind {
    /// Transit is wanted. A miss is an answer with neither `itineraries` nor `direct`.
    Transit,
    /// Street only: `transitModes` explicitly empty, or `maxTravelTime` of at most one minute (which rules
    /// transit out). A miss is an empty `direct`; `itineraries` is never looked at.
    Direct,
}

impl Query {
    /// Parses a raw (percent-encoded) query string.
    pub fn parse(raw: Option<&str>) -> Self {
        let pairs = form_urlencoded::parse(raw.unwrap_or("").as_bytes())
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        Query { pairs }
    }

    /// The last value of a parameter, if present.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.pairs
            .iter()
            .rev()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    /// A comma separated list parameter, in request order. `None` if absent, `Some(vec![])` if present but empty.
    pub fn list(&self, key: &str) -> Option<Vec<String>> {
        self.get(key).map(|v| {
            v.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
    }

    /// Sets a parameter, replacing all earlier occurrences.
    pub fn set(&mut self, key: &str, value: &str) {
        self.without(key);
        self.pairs.push((key.to_string(), value.to_string()));
    }

    /// Removes a parameter.
    pub fn without(&mut self, key: &str) {
        self.pairs.retain(|(k, _)| k != key);
    }

    /// All pairs, in request order (used to echo `requestParameters`).
    pub fn pairs(&self) -> &[(String, String)] {
        &self.pairs
    }

    /// Re-encodes the query (order preserved).
    pub fn encode(&self) -> String {
        let mut s = form_urlencoded::Serializer::new(String::new());
        for (k, v) in &self.pairs {
            s.append_pair(k, v);
        }
        s.finish()
    }

    /// The normalised cache key for a path. Equivalent requests share it; different ones never do:
    ///
    /// - parameters are sorted by name (a repeated name keeps its value order);
    /// - lists keep their order (the first item decides a mode or a language, and one-to-many answers follow
    ///   `many`), except the three mode sets, which are sorted and deduplicated;
    /// - `time` is its unix instant, so offsets of the same instant agree; free text has its whitespace collapsed;
    /// - coordinates are kept exact, because answers echo them;
    /// - `cnvgFinal` is ours and not part of the question.
    pub fn cache_key(&self, path: &str) -> String {
        let mut norm: Vec<(String, String)> = self
            .pairs
            .iter()
            .filter(|(k, _)| k != "cnvgFinal")
            .map(|(k, v)| (k.clone(), normalise_value(k, v.trim())))
            .collect();
        norm.sort_by(|a, b| a.0.cmp(&b.0));
        let mut s = form_urlencoded::Serializer::new(String::new());
        for (k, v) in &norm {
            s.append_pair(k, v);
        }
        format!("{path}?{}", s.finish())
    }

    /// Classifies a plan request. See [`PlanKind`].
    pub fn plan_kind(&self) -> PlanKind {
        let no_transit = self.list("transitModes").is_some_and(|m| m.is_empty());
        let street_only = self
            .get("maxTravelTime")
            .and_then(|v| v.parse::<f64>().ok())
            .is_some_and(|m| m <= 1.0);
        if no_transit || street_only {
            PlanKind::Direct
        } else {
            PlanKind::Transit
        }
    }
}

const SET_PARAMS: [&str; 3] = ["transitModes", "preTransitModes", "postTransitModes"];

fn normalise_value(key: &str, v: &str) -> String {
    if SET_PARAMS.contains(&key) {
        let mut items: Vec<&str> = v
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        items.sort_unstable();
        items.dedup();
        return items.join(",");
    }
    match key {
        "time" => time::OffsetDateTime::parse(v, &time::format_description::well_known::Rfc3339)
            .map(|d| format!("@{}", d.unix_timestamp()))
            .unwrap_or_else(|_| v.to_string()),
        "text" => v.split_whitespace().collect::<Vec<_>>().join(" "),
        _ => v.to_string(),
    }
}

/// Parses `lat,lon[,level]`.
pub fn parse_coord(v: &str) -> Option<(f64, f64, Option<String>)> {
    let mut it = v.split(',');
    let lat: f64 = it.next()?.trim().parse().ok()?;
    let lon: f64 = it.next()?.trim().parse().ok()?;
    let level = it.next().map(|l| l.trim().to_string());
    if it.next().is_some() || !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
        return None;
    }
    Some((lat, lon, level))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_kind() {
        let k = |q: &str| Query::parse(Some(q)).plan_kind();
        assert_eq!(k("fromPlace=1,1"), PlanKind::Transit);
        assert_eq!(k("transitModes=TRANSIT"), PlanKind::Transit);
        assert_eq!(k("transitModes=&directModes=CAR"), PlanKind::Direct);
        assert_eq!(
            k("maxTravelTime=1&directModes=CAR"),
            PlanKind::Direct,
            "nixgeo's street-only convention"
        );
        assert_eq!(k("maxTravelTime=90"), PlanKind::Transit);
    }

    fn key(p: &str, q: &str) -> String {
        Query::parse(Some(q)).cache_key(p)
    }

    #[test]
    fn equivalent_requests_share_a_key() {
        let a = key(
            "/api/v6/plan",
            "fromPlace=47.1,8.5&toPlace=46,7&time=2026-12-01T07:00:00Z&transitModes=RAIL,BUS&cnvgFinal=true",
        );
        let b = key(
            "/api/v6/plan",
            "time=2026-12-01T08%3A00%3A00%2B01%3A00&transitModes=BUS,RAIL&toPlace=46,7&fromPlace=47.1,8.5",
        );
        assert_eq!(a, b);
        assert_eq!(
            key("/api/v1/geocode", "text=%20Bahnhofstrasse%20%201,+Zug"),
            key("/api/v1/geocode", "text=Bahnhofstrasse+1,+Zug")
        );
    }

    #[test]
    fn order_sensitive_lists_keep_their_order() {
        // BRGEO M1: the first mode / language decides the answer.
        assert_ne!(
            key("/p", "directModes=CAR,WALK"),
            key("/p", "directModes=WALK,CAR")
        );
        assert_ne!(key("/p", "language=de,fr"), key("/p", "language=fr,de"));
        assert_ne!(
            key("/api/v1/one-to-many", "many=1,2&many=3,4"),
            key("/api/v1/one-to-many", "many=3,4&many=1,2")
        );
    }

    #[test]
    fn different_requests_differ() {
        assert_ne!(
            key("/p", "fromPlace=47.1,8.5"),
            key("/p", "fromPlace=47.1,8.6")
        );
        assert_ne!(key("/p", "a=1"), key("/q", "a=1"));
        assert_ne!(
            key("/p", "time=2026-12-01T07:00:00Z"),
            key("/p", "time=2026-12-01T07:00:01Z")
        );
        assert_ne!(key("/p", "text=a"), key("/p", "text=A"));
    }

    #[test]
    fn coordinates() {
        assert_eq!(
            parse_coord("47.5,8.5,0"),
            Some((47.5, 8.5, Some("0".into())))
        );
        assert_eq!(parse_coord("91,8"), None);
        assert_eq!(parse_coord("stop-id"), None);
    }

    #[test]
    fn set_without_and_encode() {
        let mut q = Query::parse(Some("a=1&directModes=CAR,WALK&a=2"));
        assert_eq!(q.get("a"), Some("2"));
        assert_eq!(
            q.list("directModes").unwrap(),
            vec!["CAR", "WALK"],
            "order is kept"
        );
        q.set("directModes", "CAR_DROPOFF");
        q.without("a");
        assert_eq!(q.encode(), "directModes=CAR_DROPOFF");
    }
}

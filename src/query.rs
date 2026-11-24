//! Query parsing, the normalised cache key, and the plan request classification.

/// A parsed query string.
#[derive(Clone, Debug, Default)]
pub struct Query {
    pairs: Vec<(String, String)>,
}

/// What kind of plan answer counts as "nothing found" for a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlanKind {
    /// Transit was requested (`transitModes` absent or non-empty): empty `itineraries` is a miss.
    Transit,
    /// Only direct modes were requested (`transitModes` explicitly empty): empty `direct` is a miss.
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

    /// A comma separated list parameter. `None` if absent, `Some(vec![])` if present but empty.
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
        self.pairs.retain(|(k, _)| k != key);
        self.pairs.push((key.to_string(), value.to_string()));
    }

    /// All pairs, in request order (used to echo `requestParameters`).
    pub fn pairs(&self) -> &[(String, String)] {
        &self.pairs
    }

    /// Re-encodes the query as given (order preserved).
    pub fn encode(&self) -> String {
        let mut s = form_urlencoded::Serializer::new(String::new());
        for (k, v) in &self.pairs {
            s.append_pair(k, v);
        }
        s.finish()
    }

    /// The normalised cache key for a path: sorted parameters, sorted list items, coordinates rounded to
    /// five decimals (about one metre), free text lower-cased with collapsed whitespace.
    pub fn cache_key(&self, path: &str) -> String {
        let mut norm: Vec<(String, String)> = self
            .pairs
            .iter()
            .map(|(k, v)| (k.clone(), normalise_value(k, v)))
            .collect();
        norm.sort();
        norm.dedup();
        let mut s = form_urlencoded::Serializer::new(String::new());
        for (k, v) in &norm {
            s.append_pair(k, v);
        }
        format!("{path}?{}", s.finish())
    }

    /// Classifies a plan request. See [`PlanKind`].
    pub fn plan_kind(&self) -> PlanKind {
        match self.list("transitModes") {
            Some(modes) if modes.is_empty() => PlanKind::Direct,
            _ => PlanKind::Transit,
        }
    }
}

const LIST_PARAMS: &[&str] = &[
    "transitModes",
    "directModes",
    "preTransitModes",
    "postTransitModes",
    "language",
    "type",
    "mode",
    "many",
];
const PLACE_PARAMS: &[&str] = &["fromPlace", "toPlace", "place", "one"];

fn normalise_value(key: &str, value: &str) -> String {
    let v = value.trim();
    if LIST_PARAMS.contains(&key) {
        let mut items: Vec<String> = v
            .split(',')
            .map(|s| normalise_place_or_text(key, s.trim()))
            .filter(|s| !s.is_empty())
            .collect();
        items.sort();
        items.dedup();
        return items.join(",");
    }
    normalise_place_or_text(key, v)
}

fn normalise_place_or_text(key: &str, v: &str) -> String {
    if PLACE_PARAMS.contains(&key) || key == "many" {
        if let Some((lat, lon, level)) = parse_coord(v) {
            return match level {
                Some(l) => format!("{lat:.5},{lon:.5},{l}"),
                None => format!("{lat:.5},{lon:.5}"),
            };
        }
        return v.to_string();
    }
    if key == "text" {
        return v
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
    }
    v.to_string()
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

    fn key(q: &str) -> String {
        Query::parse(Some(q)).cache_key("/api/v6/plan")
    }

    #[test]
    fn order_case_and_precision_do_not_change_the_key() {
        let a = key(
            "fromPlace=47.123451,8.5&toPlace=46.0,7.0&directModes=CAR,BIKE&time=2026-12-01T07:00:00Z",
        );
        let b = key(
            "time=2026-12-01T07%3A00%3A00Z&directModes=BIKE,CAR&toPlace=46.000001,7.000001&fromPlace=47.12345,8.500001",
        );
        assert_eq!(a, b);
    }

    #[test]
    fn different_requests_differ() {
        assert_ne!(
            key("fromPlace=47.1,8.5&toPlace=46,7"),
            key("fromPlace=47.1,8.5&toPlace=46,7&arriveBy=true")
        );
        assert_ne!(
            key("fromPlace=47.1,8.5&toPlace=46,7"),
            key("fromPlace=47.1,8.6&toPlace=46,7")
        );
    }

    #[test]
    fn geocode_text_is_normalised() {
        let k = |t: &str| Query::parse(Some(t)).cache_key("/api/v1/geocode");
        assert_eq!(
            k("text=%20Bahnhofstrasse%20%201,%20Zug"),
            k("text=bahnhofstrasse+1,+zug")
        );
        assert_ne!(k("text=a"), k("text=b"));
    }

    #[test]
    fn plan_kind() {
        assert_eq!(
            Query::parse(Some("fromPlace=1,1")).plan_kind(),
            PlanKind::Transit
        );
        assert_eq!(
            Query::parse(Some("transitModes=TRANSIT")).plan_kind(),
            PlanKind::Transit
        );
        assert_eq!(
            Query::parse(Some("transitModes=&directModes=CAR")).plan_kind(),
            PlanKind::Direct
        );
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
    fn set_replaces_and_encode_round_trips() {
        let mut q = Query::parse(Some("a=1&directModes=CAR&a=2"));
        assert_eq!(q.get("a"), Some("2"));
        q.set("directModes", "CAR_DROPOFF");
        assert_eq!(q.list("directModes").unwrap(), vec!["CAR_DROPOFF"]);
        assert!(q.encode().contains("directModes=CAR_DROPOFF"));
    }
}

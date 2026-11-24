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

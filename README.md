# cnvg

A small HTTP service in front of [MOTIS](https://github.com/motis-project/motis) 2 (address search and routing).
It passes MOTIS's own API through, falls back when MOTIS finds nothing, and keeps nothing from Google.
Rust, LGPL-3.0-only WITH LGPL-3.0-linking-exception. Lean by design: no format of its own, no cache, no database.

## Endpoints

The request and response shapes are MOTIS v2.11.4's (OpenAPI `v6` plan). Only `GET`; everything else is a 404.

| Path | Fallback |
|---|---|
| `/api/v6/plan` | yes |
| `/api/v1/geocode` | yes, for finished searches only (below) |
| `/api/v1/reverse-geocode` | no, pass-through |
| `/api/v1/one-to-many` | no, pass-through |
| `/health` | none: answers `ok` without calling MOTIS or Google (probes) |
| `/attribution` | none: static JSON listing the notices apps must show (below) |

Requests go to the configured MOTIS with their raw query string; status, body and the headers `Content-Type`,
`Cache-Control`, `ETag`, `Last-Modified`, `Expires`, `Vary`, `Content-Language` and `Access-Control-Allow-Origin` come
back unchanged. Every proxied answer carries `cnvg-source: motis | google | motis-car-dropoff | motis-bike-access`.
A MOTIS timeout answers 504, an unreachable MOTIS 502.

## The miss rule

What counts as "MOTIS found nothing" follows what was requested:

- **Street-only request** (`transitModes` explicitly empty, or `maxTravelTime` of at most 1, which rules transit
  out): a miss is an empty `direct`. `itineraries` is never looked at.
- **Any other plan request:** a miss is an answer with neither `itineraries` nor `direct`. A street answer to a
  transit request (a short trip) is an answer.
- **Geocode:** an empty array, and only when the caller marks the search as finished with `cnvgFinal=true`
  (set it when the user submits, never on a keystroke; `/api/v1/geocode` is also the autocomplete path and each
  prefix would otherwise be a paid Geocoding call). `cnvgFinal` is removed before the request goes to MOTIS.

## Fallback

On a miss, in this order:

1. **Google**, if a key file is configured, the request is one Google can honour completely, and (always) the
   token check is on. Plan uses the Routes API `computeRoutes` (`TRANSIT`; `DRIVE` with `TRAFFIC_AWARE`;
   `BICYCLE`; `WALK`) at the request's time. Geocode uses the Geocoding API restricted to `country:CH|country:LI`.
   Google is asked only when every parameter is one it can honour: `fromPlace`/`toPlace` as coordinates, `time`,
   `arriveBy`, `language`, `directModes` naming exactly one of car, bike, walk (street-only) or walk (transit),
   `transitModes` empty or `TRANSIT`, `maxTravelTime<=1`, access modes `WALK`, `pedestrianProfile=FOOT`, and a few
   harmless output switches. A wheelchair profile, a transit-mode subset, transfers, `via`, paging, search window,
   travel-time limits and any unknown parameter keep Google out, so Google never silently drops a constraint and a
   caller cannot invent parameters to cause Google calls.
2. **MOTIS's degraded variant**, when Google is skipped, refuses (quota, 403), fails, or finds nothing:
   `CAR` becomes `CAR_DROPOFF` (`motis-car-dropoff`); a transit request gets `preTransitModes=BIKE`,
   `postTransitModes=BIKE` and `maxPreTransitTime`/`maxPostTransitTime` of 3600 unless the request sets them
   (`motis-bike-access`; the bench pairs that fail on the default access time only route with the longer time, MOTIS
   caps it server-side). A request that sets its own access modes or a `pedestrianProfile` gets no variant. Bike and
   walk, geocode and requests the variant does not fix keep MOTIS's original answer (`motis`).

A Google refusal is never retried. The class of Google outcome (quota, refused, timeout, nothing) is logged, never a
payload. cnvg has no cap, rate limit or throttle of its own; Google's spending caps are set in Google Cloud. The
residual way to cause Google calls is a request MOTIS misses (a time outside the timetable window, say), so the
token is mandatory whenever Google is configured.

### What a Google answer looks like

Translated into MOTIS's shape (itinerary with duration, start and end time, legs with mode and distance; geocode
matches), with these differences, all driven by Google's terms below:

- **No geometry:** `legGeometry` is empty (`length: 0`).
- **Marked per item:** the plan has `cnvgSource: "google"`, the itinerary and every leg `source: "google"`, every
  geocode match `source: "google"` and an id `google:<place_id>`. The response has `Cache-Control: no-store`.
- Transit legs carry `agencyName` and `agencyUrl`; they must be shown with the result.
- A transit request Google answers without any vehicle lands in `direct`, not `itineraries`.
- **Geocode precision is carried, never inflated:** only a `ROOFTOP` result that is not a partial match is an
  `ADDRESS` with `houseNumber` (a building point). Anything coarser is a `PLACE` without house number, with
  `precision` (Google's `location_type`: `RANGE_INTERPOLATED`, `GEOMETRIC_CENTER`, `APPROXIMATE`) and
  `partialMatch`. Callers must not treat those as a building.
- A past `time` is moved forward by whole weeks keeping weekday and Swiss local clock time (the EU summer-time rule
  is built in), because Google only routes in the future; reported times are shifted back. It can land in a
  holiday week. `arriveBy` is exact for transit; for car, bike and walk the time is used as departure and the end
  time is set to the requested arrival. `TRAFFIC_AWARE` bills a higher Routes SKU; typical times at the given
  departure need it.

## Google terms

Read on 2026-11-24 from the Google Maps Platform Terms of Service (last modified August 26, 2026, section 3.2.3),
the Service Specific Terms (last modified November 24, 2026; this is the non-EEA version, and which version binds
us depends on the billing account address) and the Routes and Geocoding policy pages (last updated 2026-11-09).
Quotes are verbatim.

**Caching.**

> 3.2.3 (b) No Caching. Customer will not cache Google Maps Content except as expressly permitted under the Maps Service Specific Terms.
>
> 20.3 Caching. Customer may temporarily cache latitude (lat) and longitude (lng) values from the Routes API for up to 30 consecutive calendar days, after which Customer must delete the cached latitude and longitude values.
>
> 6.3.1 Customer may temporarily cache latitude (lat) and longitude (lng) values from the Geocoding API for up to 30 consecutive calendar days, after which Customer must delete the cached latitude and longitude values.
>
> 3. Google ID Caching: Customer may cache the Google ID values from the Services that return such field and allow caching [...] For example, Customer may cache (a) place_id from Places API, Directions API, Geolocation API and Routes API.

Routes: only coordinates (30 days) and place IDs may be kept; durations, polylines and transit lines may not.
Geocoding: 6.3.2 allows keeping address values indefinitely only "solely to support the direct, End User facing
functionality of the Customer Application that initiated the request [...] only where the cache is not used as a
replacement for making an additional call to the Services. Cached data must be logically isolated to the specific
End User it is associated with and must not be used across multiple End Users." A shared service cannot meet that.
A coordinates-only entry cannot answer a repeat request either. **cnvg therefore has no cache for Google content**
(this replaces the earlier 30-day cache; the 30-day figure covers only coordinates). Repeats cost a Google call,
which Google's spending caps bound. Callers must not store Google content either (the charter's "never fed into
our data"): 3.2.3(a) "Customer will not [...] pre-fetch, index, store, reshare, or rehost Google Maps Content outside the services".
`Cache-Control: no-store` keeps downstream caches from doing it silently.

**Use with a non-Google map.**

> 20.2 No use with a non-Google map. Customer must not use Google Maps Content from the Routes API in conjunction with a non-Google map.
>
> 6.2 No use with a non-Google map. Customer must not use Google Maps Content from the Geocoding API in conjunction with a non-Google map.
>
> 3.2.3 (e) [...] Customer will not use the Google Maps Core Services with or near a non-Google Map in a Customer Application.

20.1 and 6.1 allow use "without a corresponding Google Map". So Google content may be shown as text (a duration, an
address) but not on or beside an OSM map; this is why cnvg returns no geometry. **An application that shows a map
next to a Google answer is outside the terms.** That is a product decision for the owner, not something cnvg can
enforce. Related: 3.2.3(c)(vii) forbids using Google content "to improve machine learning and artificial
intelligence models, including to train, test, validate or fine-tune the models", and 3.2.3(c) forbids creating
content based on it, so Google answers must not become training data or part of our datasets.

**Attribution and display.**

> 3.2.2 (b) Attribution. Customer will display all attribution that (i) Google provides through the Services (including branding, logos, and copyright and trademark notices); or (ii) is specified in the Maps Service Specific Terms. Customer will not modify, obscure, or delete such attribution.
>
> Routes policy: Routes API results displayed on a map must be shown on a Google Map, and attribution, including the Google logo, is required if not displayed on a Google Map.
>
> Geocoding policy: When data is displayed with or without a map a Google logo is needed, it cannot be altered. Clear attribution is also required, including third-party data providers.

(The last two are the pages' own summaries; their detailed sections give the logo sizes and placement.) cnvg
carries the facts, the app shows them: the `cnvg-source: google` header and the per-item `source` mark say when
Google content is present, `/attribution` names the notice, and transit legs keep `agencyName` and `agencyUrl`.
The Google Maps logo itself is the application's to display.

## Attribution (`/attribution`)

Static JSON, no authentication, the notices applications must show wherever cnvg results appear:
`© OpenStreetMap contributors` (ODbL 1.0, link to the copyright page), `© swisstopo`, `opentransportdata.swiss`, and
`Google` when the answer's `cnvg-source` is `google`. cnvg only carries them; showing them is the application's duty.

## Authentication

With `CNVG_TOKEN_FILE`, requests need `Authorization: Bearer <token>` (scheme case-insensitive) matching a line of
that file (`#` comments allowed; re-read per request, so rotation needs no restart; an unreadable file denies
everyone). `/health` and `/attribution` are open. cnvg never creates tokens.

## Configuration

Environment variables, optionally backed by a `KEY=VALUE` file named by `CNVG_CONFIG` (environment wins). It fails
closed: a variable that is set but empty is an error, and authentication must be chosen explicitly.

| Variable | Meaning |
|---|---|
| `CNVG_MOTIS_URL` | MOTIS base URL, required |
| `CNVG_LISTEN` | listen address, default `127.0.0.1:8081` |
| `CNVG_TOKEN_FILE` | file of bearer tokens |
| `CNVG_AUTH` | only `off`: the explicit opt-out when there is no token file (not allowed with a Google key) |
| `CNVG_GOOGLE_KEY_FILE` | file holding the Google API key; unset disables Google; needs `CNVG_TOKEN_FILE` |
| `CNVG_TIMEOUT_SECS` | timeout for every call to MOTIS and Google, default **60 (PROVISIONAL, awaiting Yves's approval)**; MOTIS's own routing timeout is 90 s |

Secrets are read from files and never logged. The log has one line per request (path, status, source), without the
query. SIGTERM finishes in-flight requests before exiting.

## Build and test

```
cargo build --release
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
nix build   # packages.default
```

Unit tests cover the miss rule, the degraded variants, the Google request allow-list, the translation (including
precision and DST), and the config. `tests/fallback.rs` runs the whole service against a fake MOTIS and a fake
Google (no live Google call anywhere).

### Testing against MOTIS

`tests/live_motis.rs` needs a MOTIS 2.11.x serving Swiss data and is skipped unless `CNVG_LIVE_MOTIS` is set:

```
systemd-run --user --scope -p MemoryMax=4G -p MemorySwapMax=0 motis server -d <data>   # MOTIS on :8080
CNVG_LIVE_MOTIS=http://127.0.0.1:8080 cargo test --test live_motis -- --nocapture
```

It proves pass-through equality on a sample of pairs and addresses and that the `CAR_DROPOFF` and bike-access
fallbacks fire on known failing pairs (`tests/fixtures/live.json`). Failing queries search exhaustively; many at once
can exceed a 4 GiB limit, which is why the test runs them two at a time.

## Contributing

See [CLA.md](CLA.md) and [SECURITY.md](SECURITY.md).

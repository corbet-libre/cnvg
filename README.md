# cnvg

A small HTTP service in front of [MOTIS](https://github.com/motis-project/motis) 2 (address search and routing).
It passes MOTIS's own API through, falls back when MOTIS finds nothing, and keeps one persistent cache of its answers.
Rust, LGPL-3.0-only WITH LGPL-3.0-linking-exception. Lean by design: no format of its own, one embedded cache file.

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
back unchanged. Every proxied answer carries `cnvg-source: motis | google | motis-car-dropoff | motis-bike-access`, and, when the
cache was consulted, `cnvg-cache: hit | miss`, and, when the request time was moved into the bundle's timetable window,
`cnvg-time-shift: +14d` (the shift applied to the request).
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

1. **Google**, if a key file is configured (for routes also `CNVG_GOOGLE_ROUTES=true`, off by default), the request is one Google can honour completely, and (always) the
   token check is on. Plan uses the Routes API `computeRoutes` (`TRANSIT`; `DRIVE` with `TRAFFIC_AWARE`;
   `BICYCLE`; `WALK`) at the request's time. Geocode uses the Geocoding API restricted to `country:CH|country:LI`.
   Google is asked only when every parameter is one it can honour: `fromPlace`/`toPlace` as coordinates, `time`,
   `arriveBy`, `language`, `directModes` naming exactly one of car, bike, walk (street-only) or walk (transit),
   `transitModes` empty or `TRANSIT`, `maxTravelTime<=1`, access modes `WALK`, `pedestrianProfile=FOOT`, and a few
   harmless output switches. A wheelchair profile, a transit-mode subset, transfers, `via`, paging, search window,
   travel-time limits and any unknown parameter keep Google out (`maxDirectTime` is honoured after the fact: a street
   route longer than it counts as no route; fewer itineraries than `numItineraries` are accepted), so Google never silently drops a constraint and a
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
matches), with these differences:

- **No geometry:** `legGeometry` is empty (`length: 0`); Google polylines are not requested.
- **Marked per item:** the plan has `cnvgSource: "google"`, the itinerary and every leg `source: "google"`, every
  geocode match `source: "google"` and an id `google:<place_id>`. This is an internal signal for operators and
  callers.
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

## Timetable window

A bundle only has timetable data for a window of days, with possible gap days. From the bundle manifest
(`timetable_window.first_day`, `last_day`, `gap_days`; found at `<bundle>/manifest.json` of the serving file, or
`CNVG_MANIFEST_PATH`) cnvg knows which days MOTIS can answer. A **transit** plan whose Swiss local date is outside
the window or on a gap day is asked for the same weekday and Swiss clock time inside it (whole weeks, nearest first;
before the window forward, after it backward, on a gap day the earlier week first), and every time in the answer is
moved back. The response says so with `cnvg-time-shift: <±N>d`. Street-only requests, requests with a `pageCursor`
and a missing or unreadable window are never shifted. The cache key is the question actually asked of MOTIS, so
shifted requests share entries.

## Cache

One persistent cache serves all answers: an embedded pure-Rust store (redb) in a single file at `CNVG_CACHE_PATH`.
Without that path nothing is cached. Only `200` answers are stored, and a plan request without `time` (it means
"now") is never cached. There is no size cap.

- **MOTIS answers** are keyed by the normalised request plus the **data version that MOTIS really serves**: the
  `data_version` in the file `nixgeo-serve` writes once MOTIS answers (`CNVG_SERVING_PATH`:
  `{"data_version", "bundle", "started_at"}`), re-read when the file changes. They have no expiry: when the version
  changes the old entries become unreachable and are pruned (at startup and in the background when a change is
  noticed). Without a serving file, or while it is unreadable, MOTIS answers are not cached (the version is unknown)
  and none is deleted. The degraded variants are MOTIS calls and are
  cached like any other, so an expensive failing search is paid once per data version.
- **Google answers** are keyed by the normalised request and live for `CNVG_GOOGLE_CACHE_TTL` (default 30 days).
  Operators set the TTL and comply with their provider's terms. Refusals and failures are not cached; a genuine "found nothing" is, with the same TTL, so an impossible request costs one Google call per TTL.
- **Normalised request:** parameters sorted by name; `time` reduced to its instant; free text with collapsed
  whitespace; the three mode sets (`transitModes`, `preTransitModes`, `postTransitModes`) sorted; every other list
  keeps its order (the first mode or language decides the answer, and `one-to-many` answers follow `many`);
  coordinates are exact because answers echo them; `cnvgFinal` is not part of the question.
- **Headers:** a cached MOTIS answer replays the headers it was stored with, except `Cache-Control`, `ETag`,
  `Last-Modified` and `Expires`, which described the moment of storage. A Google answer that
  is stored carries `Cache-Control: max-age=<remaining TTL>`, so a downstream cache cannot keep it longer than the
  entry lives; one that is not stored (no cache path, or a plan without `time`) says nothing about freshness; with
  `CNVG_GOOGLE_NO_STORE=true` every Google answer says `no-store`.
- **Single-flight:** identical requests in flight (same normalised request, MOTIS or Google, cached or not) share
  one upstream call and the followers get the leader's answer. This is deduplication, not a limit, and nothing is
  kept after the call ends.
- **Startup:** a cache file that cannot be opened (corrupt, unwritable path, or held open by another instance, as
  during a rolling restart where the old instance is still up) stops cnvg at startup with an error and exit status
  2; remove or repair the file, or stop the other instance. A cache path without a serving file caches Google
  answers only.
- **Compression:** cached bodies are stored zstd-compressed (level 3) and decompressed byte-for-byte on a hit. Entries of the
  earlier uncompressed format are dropped when the store is opened (its table is deleted).
- redb's in-memory page cache has no limit of cnvg's: unset, the store's own default applies. A deployment may set
  `CNVG_CACHE_MEM_BYTES`.

## Attribution (`/attribution`)

Static JSON, no authentication, the notices applications must show wherever cnvg results appear:
`© OpenStreetMap contributors` (ODbL 1.0, link to the copyright page), `© swisstopo`, `opentransportdata.swiss`, and
`Google` when the answer's `cnvg-source` is `google` (transit legs keep `agencyName` and `agencyUrl` for the same
purpose). cnvg only carries them; showing them is the application's duty.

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
| `CNVG_CACHE_PATH` | file of the persistent cache; unset disables caching |
| `CNVG_SERVING_PATH` | the file `nixgeo-serve` writes once MOTIS answers; its `data_version` keys cached MOTIS answers; needs `CNVG_CACHE_PATH`; unset means MOTIS answers are not cached |
| `CNVG_MANIFEST_PATH` | the bundle manifest to read the timetable window from; default `<bundle>/manifest.json` of the serving file; without a window nothing is shifted |
| `CNVG_GOOGLE_CACHE_TTL` | lifetime of a cached Google answer: seconds or `30d`, `12h`, `90m`, `3600s`; default 30 days |
| `CNVG_GOOGLE_NO_STORE` | `true` adds `Cache-Control: no-store` to Google answers; default `false` |
| `CNVG_GOOGLE_ROUTES` | `true` lets route misses call the Google Routes API; default `false`: route misses go straight to the MOTIS variants (the geocode fallback is separate); needs `CNVG_GOOGLE_KEY_FILE` |
| `CNVG_CACHE_MEM_BYTES` | optional limit on the store's in-memory page cache: bytes, or `64M`, `1G`; unset = the store's own default (no limit of ours) |
| `CNVG_TIMEOUT_SECS` | timeout for every call to MOTIS and Google, default 60; MOTIS's own routing timeout is 90 s |

Secrets are read from files and never logged. The log has one line per request (path, status, source), without the
query. SIGTERM finishes in-flight requests before exiting.

## Build and test

```
cargo build --release
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
nix build   # packages.default
```

Unit tests cover the miss rule, the degraded variants, the Google request allow-list, the translation (including
precision and DST), the cache keys and store, and the config. `tests/fallback.rs` runs the whole service against a fake MOTIS and a fake
Google (no live Google call anywhere).

### Testing against MOTIS

`tests/live_motis.rs` needs a MOTIS 2.11.x serving Swiss data and is skipped unless `CNVG_LIVE_MOTIS` is set:

```
systemd-run --user --scope -p MemoryMax=4G -p MemorySwapMax=0 motis server -d <data>   # MOTIS on :8080
CNVG_LIVE_MOTIS=http://127.0.0.1:8080 cargo test --test live_motis -- --nocapture
```

It proves pass-through equality on a sample of pairs and addresses and that the `CAR_DROPOFF` and bike-access
fallbacks fire on known failing pairs (`tests/fixtures/live.json`), and, in `live_cache`, that a repeat is served
from the cache and a changed data version invalidates it, and that a time outside the window is shifted in. Failing queries search exhaustively; many at once
can exceed a 4 GiB limit, which is why the test runs them two at a time.

## Contributing

See [CLA.md](CLA.md) and [SECURITY.md](SECURITY.md).

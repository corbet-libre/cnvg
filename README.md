# cnvg

A small HTTP service in front of [MOTIS](https://github.com/motis-project/motis) 2 (address search and routing).
It passes MOTIS's own API through, falls back when MOTIS finds nothing, and caches only the Google fallback answers.
Rust, LGPL-3.0-only WITH LGPL-3.0-linking-exception. Lean by design: three jobs on top of pass-through, no format of
its own.

## Endpoints

The request and response shapes are MOTIS v2.11.4's (OpenAPI `v6` plan). Only these paths are served, anything
else is a 404, and only `GET`:

| Path | Fallback |
|---|---|
| `/api/v6/plan` | yes |
| `/api/v1/geocode` | yes |
| `/api/v1/reverse-geocode` | no, pass-through |
| `/api/v1/one-to-many` | no, pass-through |

Requests go to the configured MOTIS unchanged and MOTIS's answers (status, content type, body) come back unchanged.
Every answer carries `cnvg-source: motis | google | motis-car-dropoff | motis-bike-access`.

## Fallback

A MOTIS answer is a *miss* when:

- plan, transit request (`transitModes` absent or non-empty): `itineraries` is empty;
- plan, direct-only request (`transitModes` explicitly empty): `direct` is empty;
- geocode: the array is empty.

On a miss, in this order:

1. **Google**, if a key file is configured. Plan uses the Routes API `computeRoutes` (`TRANSIT`; `DRIVE` with
   `TRAFFIC_AWARE`; `BICYCLE`; `WALK`) at the request's time (`arrivalTime` for `arriveBy` transit; the other modes
   only take a departure, so `arriveBy` there uses the time as departure and reports the end at the requested time).
   A time in the past is moved forward by whole weeks (same weekday and clock time), because Google only routes in
   the future; the reported times are shifted back. Geocode uses the Geocoding API. The answer is translated into
   MOTIS's shape (itinerary with duration, start and end time, legs with mode, distance, geometry; geocode
   matches). Requests Google cannot serve (stop ids, modes other than car, bike, walk and transit) skip this step.
2. **MOTIS's degraded variant**, when Google is not configured, refuses (quota, 403), fails, or finds nothing:
   `CAR` becomes `CAR_DROPOFF` (`motis-car-dropoff`); a transit request gets `preTransitModes=BIKE` and
   `postTransitModes=BIKE`, and `maxPreTransitTime` / `maxPostTransitTime` of 3600 unless the request sets them
   (`motis-bike-access`; the bench pairs that fail on the default access time only route with the longer
   time, MOTIS caps it server-side). Bike and walk, geocode and requests the variant does not
   fix keep MOTIS's original answer (`motis`).

A Google refusal is never retried. cnvg has no cap, rate limit or throttle of its own; Google's spending caps are set
in Google Cloud.

## Cache

Only Google fallback answers, in memory, keyed by the normalised request (sorted parameters and list items,
coordinates rounded to five decimals, geocode text lower-cased with collapsed whitespace). An entry expires 30 days
after it was fetched (Google's terms allow at most 30 days); that is the only expiry and there is no size cap.
MOTIS answers are not cached. Google data goes nowhere else: no payload logs, no files. The log has one line per
request (path, status, source), without the query.

## Authentication

Optional. With `CNVG_TOKEN_FILE` set, requests need `Authorization: Bearer <token>` matching a line of that file
(`#` comments allowed; the file is re-read per request, so rotation needs no restart; an unreadable file denies
everyone). Without it, authentication is off. cnvg never creates tokens.

## Configuration

Environment variables, optionally backed by a `KEY=VALUE` file named by `CNVG_CONFIG` (environment wins):

| Variable | Meaning |
|---|---|
| `CNVG_MOTIS_URL` | MOTIS base URL, required |
| `CNVG_LISTEN` | listen address, default `127.0.0.1:8081` |
| `CNVG_GOOGLE_KEY_FILE` | file holding the Google API key; unset disables Google |
| `CNVG_TOKEN_FILE` | file of bearer tokens; unset disables authentication |

Secrets are read from files and never logged.

## Build and test

```
cargo build --release
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
nix build   # packages.default
```

Unit tests cover normalisation, the Google to MOTIS translation and the config. `tests/fallback.rs` runs the whole
service against a fake MOTIS and a fake Google (no live Google call anywhere).

### Testing against MOTIS

`tests/live_motis.rs` needs a MOTIS 2.11.x serving Swiss data and is skipped unless `CNVG_LIVE_MOTIS` is set:

```
systemd-run --user --scope -p MemoryMax=4G -p MemorySwapMax=0 motis server -d <data>   # MOTIS on :8080
CNVG_LIVE_MOTIS=http://127.0.0.1:8080 cargo test --test live_motis -- --nocapture
```

It proves pass-through equality on a sample of pairs and addresses and that the `CAR_DROPOFF` and bike-access
fallbacks fire on known failing pairs (`tests/fixtures/live.json`). Failing queries search exhaustively; run many
at once and MOTIS can exceed a 4 GiB limit, which is why the test runs them two at a time.

## Contributing

See [CLA.md](CLA.md) and [SECURITY.md](SECURITY.md).

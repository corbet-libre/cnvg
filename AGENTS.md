# Agent notes: cnvg

- cnvg is the lean Rust wrapper of the self-hosted geo service. MOTIS 2 is the engine; cnvg must stay small
  ("we can't afford maintaining a big thing"). Do not add endpoints, formats, caps, rate limits or throttles.
- The front is MOTIS's own API (v2.11.4): `/api/v6/plan`, `/api/v1/geocode`, `/api/v1/reverse-geocode`,
  `/api/v1/one-to-many`. Everything else is 404. No format of our own, no OJP.
- Google is a fallback only, translated into MOTIS's shape, cached in memory for 30 days (Google's terms), never
  logged, never written to disk, never fed into our data. Google's spending caps live in Google Cloud.
- Never create, mint or store a token or key. Secrets are read from files named in the configuration.
- No live Google calls in tests: the fake Google in `tests/fallback.rs` is the only one.
- Tests: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`. The live MOTIS test is
  opt-in (`CNVG_LIVE_MOTIS`, see README).
- Licence: LGPL-3.0-only WITH LGPL-3.0-linking-exception. Commit straight to `main`, no AI attribution.

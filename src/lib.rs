// SPDX-License-Identifier: LGPL-3.0-only WITH LGPL-3.0-linking-exception
//! cnvg: a lean wrapper in front of MOTIS.
//!
//! Pass-through of the MOTIS endpoints we use, a fallback (Google, then MOTIS's degraded variants) when
//! MOTIS finds nothing, an in-memory cache of the Google answers only, and optional bearer authentication.

pub mod app;
pub mod cache;
pub mod config;
pub mod google;
pub mod query;
pub mod window;

// SPDX-License-Identifier: LGPL-3.0-only WITH LGPL-3.0-linking-exception
//! The cnvg binary: reads the configuration and serves.

use cnvg::{app, config::Config};

#[tokio::main]
async fn main() {
    let cfg = match Config::load() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("cnvg: {e}");
            std::process::exit(2);
        }
    };
    let listener = match tokio::net::TcpListener::bind(&cfg.listen).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cnvg: cannot listen on {}: {e}", cfg.listen);
            std::process::exit(2);
        }
    };
    eprintln!(
        "cnvg: listening on {}, motis {}, google {}, auth {}, timeout {} s",
        cfg.listen,
        cfg.motis_url,
        if cfg.google_key_file.is_some() {
            "on"
        } else {
            "off"
        },
        if cfg.token_file.is_some() {
            "on"
        } else {
            "off"
        },
        cfg.timeout_secs
    );
    let router = match app::try_router(cfg) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("cnvg: {e}");
            std::process::exit(2);
        }
    };
    let served = axum::serve(listener, router).with_graceful_shutdown(shutdown());
    if let Err(e) = served.await {
        eprintln!("cnvg: {e}");
        std::process::exit(1);
    }
}

/// Resolves on SIGTERM or Ctrl-C so in-flight requests finish before the process exits.
async fn shutdown() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}

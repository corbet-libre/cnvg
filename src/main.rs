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
        "cnvg: listening on {}, motis {}, google {}, auth {}",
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
        }
    );
    if let Err(e) = axum::serve(listener, app::router(cfg)).await {
        eprintln!("cnvg: {e}");
        std::process::exit(1);
    }
}

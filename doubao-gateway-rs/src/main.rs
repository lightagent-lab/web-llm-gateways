use std::sync::Arc;
use std::time::Duration;

use doubao_gateway_rs::browser::BrowserHttp;
use doubao_gateway_rs::config::Config;
use doubao_gateway_rs::server::{build_router, AppState};
use doubao_gateway_rs::worker::Pool;
use tracing::info;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .with_target(false)
        .init();

    let cfg = Arc::new(Config::from_env());
    let browser = Arc::new(match BrowserHttp::new(&cfg.cdp_url) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("Failed to init CDP HTTP client: {}", e);
            std::process::exit(1);
        }
    });
    let pool = Pool::start(cfg.clone(), browser.clone());

    let state = AppState { pool: pool.clone(), cfg: cfg.clone(), browser };
    let app = build_router(state);

    let addr = format!("{}:{}", cfg.host, cfg.port);
    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("Failed to bind {}: {}", addr, e);
            std::process::exit(1);
        }
    };

    info!("Doubao Rust gateway listening on http://{}", addr);
    info!("CDP endpoint: {}, model: {}", cfg.cdp_url, cfg.model_id);
    info!(
        "max_concurrency={}, queue_capacity={}, busy_mode={}, fresh_conversation={}, auth={}",
        cfg.max_concurrency,
        cfg.queue_capacity,
        cfg.busy_mode,
        cfg.fresh_conversation,
        if cfg.gateway_key.is_some() { "bearer" } else { "disabled" }
    );

    let serve_result = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await;

    let _ = tokio::time::timeout(Duration::from_secs(5), pool.shutdown()).await;
    if let Err(e) = serve_result {
        eprintln!("HTTP server error: {}", e);
        std::process::exit(1);
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    #[cfg(windows)]
    let ctrl_break = async {
        match tokio::signal::windows::ctrl_break() {
            Ok(mut b) => {
                b.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(windows))]
    let ctrl_break = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
        _ = ctrl_break => {}
    }
}

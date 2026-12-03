mod app;
mod audit;
mod config;
mod error;
mod middleware;
mod routes;
mod scheduler;
mod sync;
use app::{AppState, RateLimiter};
use sqlx::postgres::PgPoolOptions;
use std::sync::Arc;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = config::Config::from_env()?;
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();
    let db = PgPoolOptions::new()
        .max_connections(5)
        .connect(&config.database_url)
        .await?;
    sqlx::migrate!("../../migrations").run(&db).await?;
    let addr = config.bind_addr;
    let state = AppState {
        db,
        config: Arc::new(config),
        graph: graph::client::GraphClient::new()?,
        rate_limiter: Arc::new(RateLimiter::from_env()?),
    };
    tracing::info!(%addr, "starting galcard api");
    let listener = tokio::net::TcpListener::bind(addr).await?;

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let scheduler = match state.config.sync_interval {
        Some(interval) if state.config.microsoft_credentials_configured() => {
            Some(scheduler::spawn(state.clone(), interval, shutdown_rx))
        }
        Some(_) => {
            tracing::warn!("SYNC_INTERVAL_MINUTES is set but Microsoft Graph credentials are missing; scheduled sync disabled");
            None
        }
        None => None,
    };

    let served = axum::serve(
        listener,
        // Peer addresses are needed for per-client rate limiting.
        app::router(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            let _ = shutdown_tx.send(true);
        })
        .await;
    if let Some(handle) = scheduler {
        // The sender is gone (or has sent `true`) at this point, so the
        // scheduler is already stopping.
        if tokio::time::timeout(std::time::Duration::from_secs(10), handle)
            .await
            .is_err()
        {
            tracing::warn!("scheduled sync did not stop in time");
        }
    }
    served?;
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            tracing::warn!(error = %e, "failed to install shutdown signal handler");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(e) => {
                tracing::warn!(error = %e, "failed to install SIGTERM handler");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
    tracing::info!("shutdown signal received");
}

//! Background scheduler: periodically syncs every tenant whose
//! `microsoft_tenant_id` equals `MICROSOFT_TENANT_ID`, one after the other.
//!
//! It reuses [`crate::sync::run_tenant_sync`], so it shares the per-tenant
//! lock with the admin endpoint (a tenant that is already being synced is
//! skipped) and records failures in `sync_state` the same way.

use crate::{
    app::AppState,
    sync::{run_tenant_sync, SyncError},
};
use std::time::Duration;
use tokio::{
    sync::watch,
    task::JoinHandle,
    time::{Instant, MissedTickBehavior},
};
use uuid::Uuid;

/// Delay before the first run after startup, so that a restart loop does not
/// hammer Microsoft and the server is fully up before the first sync.
const STARTUP_DELAY: Duration = Duration::from_secs(30);

/// Starts the scheduler. It stops when `shutdown` becomes `true` (or its
/// sender is dropped); a sync in progress is then aborted. Aborting is safe:
/// the write transaction is rolled back and the tenant lock is released
/// because its database session is closed.
pub fn spawn(
    state: AppState,
    interval: Duration,
    shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        tracing::info!(
            interval_minutes = interval.as_secs() / 60,
            "scheduled graph sync enabled"
        );
        let mut ticker = tokio::time::interval_at(Instant::now() + STARTUP_DELAY, interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = ticker.tick() => {}
                () = stopped(shutdown.clone()) => break,
            }
            if !run_all(&state, &shutdown).await {
                break;
            }
        }
        tracing::info!("scheduled graph sync stopped");
    })
}

/// Resolves once shutdown was requested or the sender is gone.
async fn stopped(mut shutdown: watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|stopped| *stopped).await;
}

/// Runs one round over all opted-in tenants. Returns `false` if it was
/// interrupted by shutdown.
async fn run_all(state: &AppState, shutdown: &watch::Receiver<bool>) -> bool {
    // Credentials are global (MICROSOFT_*), so only tenants linked to exactly
    // that Microsoft directory may be synced; anything else would copy one
    // organization's directory into another tenant.
    let configured = state
        .config
        .microsoft_tenant_id
        .as_deref()
        .unwrap_or_default();
    let tenants: Vec<(Uuid,)> = match sqlx::query_as(
        "SELECT id FROM tenants WHERE lower(btrim(microsoft_tenant_id)) = lower(btrim($1)) AND btrim($1) <> '' ORDER BY created_at",
    )
    .bind(configured)
    .fetch_all(&state.db)
    .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(error_code = "database_error", error = %e, "scheduled sync: listing tenants failed");
            return true;
        }
    };
    let (mut ok, mut failed, mut skipped) = (0u32, 0u32, 0u32);
    for (tenant_id,) in tenants {
        let task_state = state.clone();
        // A separate task, so that a panic inside one sync cannot stop the
        // scheduler.
        let mut task = tokio::spawn(async move { run_tenant_sync(&task_state, tenant_id).await });
        let joined = tokio::select! {
            joined = &mut task => joined,
            () = stopped(shutdown.clone()) => {
                task.abort();
                let _ = task.await;
                tracing::info!(tenant_id=%tenant_id, "scheduled sync interrupted by shutdown");
                return false;
            }
        };
        match joined {
            Ok(Ok(_)) => ok += 1,
            Ok(Err(SyncError::AlreadyRunning)) => {
                skipped += 1;
                tracing::info!(tenant_id=%tenant_id, error_code = "sync_already_running", "scheduled sync skipped: sync already running");
            }
            // Details were already logged and stored in sync_state by run_tenant_sync.
            Ok(Err(e)) => {
                failed += 1;
                tracing::debug!(tenant_id=%tenant_id, error_code = e.log_code(), "scheduled sync failed");
            }
            Err(e) => {
                failed += 1;
                tracing::error!(tenant_id=%tenant_id, error_code = "sync_task_panicked", panicked = e.is_panic(), "scheduled sync task failed");
            }
        }
    }
    tracing::info!(
        count_tenants_ok = ok,
        count_tenants_failed = failed,
        count_tenants_skipped = skipped,
        "scheduled graph sync round finished"
    );
    true
}

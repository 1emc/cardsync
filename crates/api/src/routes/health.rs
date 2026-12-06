use crate::app::AppState;
use axum::{extract::State, http::StatusCode, Json};
use serde_json::{json, Value};
use std::time::Duration;

/// Maximum time the readiness check waits for the database (including
/// waiting for a free pool connection).
const READY_DB_TIMEOUT: Duration = Duration::from_secs(2);

/// Liveness: the process is up. Does not touch the database.
pub async fn health() -> Json<Value> {
    Json(json!({"status":"ok"}))
}

/// `true` if the database answers within [`READY_DB_TIMEOUT`]. Failures are
/// logged with a code only; no details leave the server.
pub async fn database_ready(state: &AppState) -> bool {
    let check =
        tokio::time::timeout(READY_DB_TIMEOUT, sqlx::query("SELECT 1").execute(&state.db)).await;
    match check {
        Ok(Ok(_)) => true,
        Ok(Err(e)) => {
            tracing::warn!(error_code = "readiness_db_error", error = %e, "readiness check failed");
            false
        }
        Err(_) => {
            tracing::warn!(
                error_code = "readiness_db_timeout",
                "readiness check timed out"
            );
            false
        }
    }
}

/// Readiness: the API can serve requests, i.e. the database answers in time.
/// Returns `503` otherwise. No error details are exposed.
pub async fn ready(State(state): State<AppState>) -> (StatusCode, Json<Value>) {
    if database_ready(&state).await {
        (
            StatusCode::OK,
            Json(json!({"status":"ready","database":"ok"})),
        )
    } else {
        not_ready()
    }
}

fn not_ready() -> (StatusCode, Json<Value>) {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"status":"unavailable","database":"unavailable"})),
    )
}

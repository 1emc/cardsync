//! Microsoft Graph user sync for one tenant, shared by the admin endpoint and
//! the background scheduler.
//!
//! Design:
//! - Concurrent syncs of the same tenant/source are prevented with a
//!   session-level `pg_try_advisory_lock` on one pooled connection that is
//!   held for the whole run. No transaction is open while Microsoft is called.
//! - All data is fetched from Microsoft first; the database is then written
//!   in a single short transaction on that same connection.
//! - Failures are recorded in `sync_state` with a fixed, safe text only
//!   (never upstream response bodies, never personal data).

use crate::app::AppState;
use chrono::{DateTime, Utc};
use graph::{error::GraphError, models::GraphUser, sync::SOURCE_GRAPH_USERS};
use serde::Serialize;
use sqlx::{pool::PoolConnection, Connection, PgConnection, Postgres};
use uuid::Uuid;

/// Stored in `sync_state.last_error_message` for failures that are not caused
/// by Microsoft (database errors, malformed responses …).
pub const INTERNAL_ERROR_MESSAGE: &str =
    "Sync failed because of an internal error. Details are in the server log.";

#[derive(Debug, Serialize)]
pub struct SyncOutcome {
    pub synced: usize,
    pub suppressed: usize,
    pub source: &'static str,
}

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error("tenant not found")]
    TenantNotFound,
    #[error("microsoft graph credentials are not configured")]
    NotConfigured,
    #[error("sync already running for this tenant")]
    AlreadyRunning,
    /// The tenant is linked to a different Microsoft directory than the one
    /// the configured (global) credentials sign in to. Syncing would copy
    /// another organization's directory into this tenant.
    #[error("tenant is linked to a different microsoft tenant than the configured credentials")]
    DirectoryMismatch,
    #[error(transparent)]
    Graph(#[from] GraphError),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

impl SyncError {
    /// Stable identifier for logs (no personal data).
    pub fn log_code(&self) -> &'static str {
        match self {
            Self::TenantNotFound => "tenant_not_found",
            Self::NotConfigured => "graph_not_configured",
            Self::AlreadyRunning => "sync_already_running",
            Self::DirectoryMismatch => "microsoft_tenant_mismatch",
            Self::Graph(e) => e.log_code(),
            Self::Db(_) => "database_error",
            Self::Internal(_) => "internal_error",
        }
    }

    /// Text stored in `sync_state.last_error_message`, or `None` if this error
    /// is not a failed sync run (nothing was attempted).
    fn recorded_message(&self) -> Option<String> {
        match self {
            Self::TenantNotFound
            | Self::NotConfigured
            | Self::AlreadyRunning
            | Self::DirectoryMismatch => None,
            Self::Graph(e) if e.is_upstream() => Some(e.user_message()),
            Self::Graph(_) | Self::Db(_) | Self::Internal(_) => {
                Some(INTERNAL_ERROR_MESSAGE.to_string())
            }
        }
    }
}

/// Holds the session-level advisory lock for one tenant/source.
///
/// `release` unlocks explicitly and returns the connection to the pool. If the
/// guard is dropped without `release` (error path, cancelled request, server
/// shutdown, panic), the connection is closed instead of being pooled: ending
/// the database session always releases its advisory locks.
struct SyncLock {
    conn: Option<PoolConnection<Postgres>>,
    tenant_key: String,
}

impl SyncLock {
    async fn try_acquire(state: &AppState, tenant_id: Uuid) -> Result<Option<Self>, SyncError> {
        // Wrap the connection first: if the lock query fails half-way (e.g.
        // the response is lost), dropping the guard closes the session, so a
        // lock that might have been granted can never leak into the pool.
        let mut guard = Self {
            conn: Some(state.db.acquire().await?),
            tenant_key: tenant_id.to_string(),
        };
        let (locked,): (bool,) =
            sqlx::query_as("SELECT pg_try_advisory_lock(hashtext($1), hashtext($2))")
                .bind(guard.tenant_key.clone())
                .bind(SOURCE_GRAPH_USERS)
                .fetch_one(guard.conn()?)
                .await?;
        if locked {
            Ok(Some(guard))
        } else {
            // Not locked by us: hand the healthy connection back to the pool.
            drop(guard.conn.take());
            Ok(None)
        }
    }

    fn conn(&mut self) -> Result<&mut PgConnection, SyncError> {
        self.conn
            .as_deref_mut()
            .ok_or_else(|| anyhow::anyhow!("sync lock connection already released").into())
    }

    async fn release(mut self) {
        let Some(mut conn) = self.conn.take() else {
            return;
        };
        let unlocked =
            sqlx::query_as::<_, (bool,)>("SELECT pg_advisory_unlock(hashtext($1), hashtext($2))")
                .bind(&self.tenant_key)
                .bind(SOURCE_GRAPH_USERS)
                .fetch_one(&mut *conn)
                .await;
        if !matches!(unlocked, Ok((true,))) {
            // Unknown lock state: never put this session back into the pool.
            conn.close_on_drop();
        }
    }
}

impl Drop for SyncLock {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.as_mut() {
            conn.close_on_drop();
        }
    }
}

/// Syncs all Microsoft Graph users of one tenant.
///
/// Returns `SyncError::AlreadyRunning` immediately if another sync of this
/// tenant holds the lock (in this or another server process).
pub async fn run_tenant_sync(state: &AppState, tenant_id: Uuid) -> Result<SyncOutcome, SyncError> {
    let row: Option<(Option<String>,)> =
        sqlx::query_as("SELECT microsoft_tenant_id FROM tenants WHERE id=$1")
            .bind(tenant_id)
            .fetch_optional(&state.db)
            .await?;
    let Some((linked_directory,)) = row else {
        return Err(SyncError::TenantNotFound);
    };
    let cfg = &state.config;
    let (Some(ms_tenant), Some(client_id), Some(secret)) = (
        &cfg.microsoft_tenant_id,
        &cfg.microsoft_client_id,
        &cfg.microsoft_client_secret,
    ) else {
        return Err(SyncError::NotConfigured);
    };
    if !directory_matches(linked_directory.as_deref(), ms_tenant) {
        return Err(SyncError::DirectoryMismatch);
    }
    let creds = graph::auth::ClientCredentials {
        tenant_id: ms_tenant.as_str(),
        client_id: client_id.as_str(),
        client_secret: secret.expose_secret(),
    };

    let Some(mut lock) = SyncLock::try_acquire(state, tenant_id).await? else {
        return Err(SyncError::AlreadyRunning);
    };

    let result = fetch_and_store(state, &mut lock, tenant_id, creds).await;
    if let Err(err) = &result {
        log_failure(tenant_id, err);
        if let Some(message) = err.recorded_message() {
            if let Err(e) = record_failure(&state.db, tenant_id, &message).await {
                tracing::error!(tenant_id=%tenant_id, error_code="sync_state_update_failed", error=%e, "failed to record sync failure");
            }
        }
    }
    lock.release().await;
    result
}

/// The Microsoft credentials are global, so a tenant that is explicitly
/// linked to a Microsoft directory may only be synced with credentials for
/// that same directory. Tenants without a link keep the previous behavior.
fn directory_matches(linked: Option<&str>, configured: &str) -> bool {
    match linked.map(str::trim).filter(|s| !s.is_empty()) {
        None => true,
        Some(linked) => linked.eq_ignore_ascii_case(configured.trim()),
    }
}

async fn fetch_and_store(
    state: &AppState,
    lock: &mut SyncLock,
    tenant_id: Uuid,
    creds: graph::auth::ClientCredentials<'_>,
) -> Result<SyncOutcome, SyncError> {
    // 1. Microsoft first: no transaction is open during these calls.
    let token = graph::auth::acquire_token(state.graph.http(), creds).await?;
    let users = state.graph.users_full_sync(&token).await?;
    drop(token);

    // 2. One short write transaction on the lock connection.
    let mut tx = lock.conn()?.begin().await?;
    let outcome = store_users(
        &mut tx,
        state.config.suppression_secret.expose_secret(),
        tenant_id,
        users,
    )
    .await?;
    tx.commit().await?;
    tracing::info!(
        tenant_id=%tenant_id,
        count_contacts_synced = outcome.synced,
        count_contacts_suppressed = outcome.suppressed,
        "graph sync finished"
    );
    Ok(outcome)
}

async fn store_users(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    suppression_secret: &str,
    tenant_id: Uuid,
    users: Vec<GraphUser>,
) -> Result<SyncOutcome, SyncError> {
    // now() is the transaction start time; every row touched below gets
    // last_seen_at = now(), so anything older was not seen in this run.
    let (sync_started_at,): (DateTime<Utc>,) =
        sqlx::query_as("SELECT now()").fetch_one(&mut **tx).await?;

    let mut synced = 0usize;
    let mut suppressed = 0usize;
    for u in users {
        let email = u.mail.as_deref().or(u.user_principal_name.as_deref());
        let is_sup = if let Some(e) = email {
            is_suppressed_in_tx(tx, suppression_secret, tenant_id, e).await?
        } else {
            false
        };
        if is_sup {
            suppressed += 1;
        }
        let id = Uuid::new_v4();
        let business_phone = u.business_phones.first().cloned();
        sqlx::query("INSERT INTO contacts (id, tenant_id, source, source_object_id, display_name, given_name, surname, email, user_principal_name, business_phone, mobile_phone, job_title, department, company_name, office_location, is_suppressed, is_deleted, last_seen_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,false,now()) ON CONFLICT (tenant_id, source, source_object_id) DO UPDATE SET display_name=EXCLUDED.display_name, given_name=EXCLUDED.given_name, surname=EXCLUDED.surname, email=EXCLUDED.email, user_principal_name=EXCLUDED.user_principal_name, business_phone=EXCLUDED.business_phone, mobile_phone=EXCLUDED.mobile_phone, job_title=EXCLUDED.job_title, department=EXCLUDED.department, company_name=EXCLUDED.company_name, office_location=EXCLUDED.office_location, is_suppressed=EXCLUDED.is_suppressed, is_deleted=false, updated_at=now(), last_seen_at=now()")
            .bind(id).bind(tenant_id).bind(SOURCE_GRAPH_USERS).bind(u.id).bind(u.display_name).bind(u.given_name).bind(u.surname).bind(u.mail).bind(u.user_principal_name).bind(business_phone).bind(u.mobile_phone).bind(u.job_title).bind(u.department).bind(u.company_name).bind(u.office_location).bind(is_sup).execute(&mut **tx).await?;
        synced += 1;
    }
    sqlx::query("UPDATE contacts SET is_deleted=true, updated_at=now() WHERE tenant_id=$1 AND source=$2 AND is_deleted=false AND (last_seen_at IS NULL OR last_seen_at < $3)")
        .bind(tenant_id)
        .bind(SOURCE_GRAPH_USERS)
        .bind(sync_started_at)
        .execute(&mut **tx)
        .await?;
    sqlx::query("INSERT INTO sync_state (tenant_id, source, last_success_at) VALUES ($1,$2,now()) ON CONFLICT (tenant_id, source) DO UPDATE SET last_success_at=now(), last_error_at=NULL, last_error_message=NULL")
        .bind(tenant_id)
        .bind(SOURCE_GRAPH_USERS)
        .execute(&mut **tx)
        .await?;
    Ok(SyncOutcome {
        synced,
        suppressed,
        source: SOURCE_GRAPH_USERS,
    })
}

async fn is_suppressed_in_tx(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    suppression_secret: &str,
    tenant_id: Uuid,
    email: &str,
) -> Result<bool, SyncError> {
    let candidate = privacy::SuppressionCandidate::from_email(suppression_secret, email)
        .map_err(anyhow::Error::from)?;
    let rows: Vec<(String,)> = sqlx::query_as("SELECT suppression_hash FROM privacy_suppressions WHERE suppression_hash=$1 AND (scope_type='global' OR (scope_type='tenant' AND scope_value=$2)) AND (expires_at IS NULL OR expires_at > now())")
        .bind(&candidate.suppression_hash)
        .bind(tenant_id.to_string())
        .fetch_all(&mut **tx)
        .await?;
    Ok(rows
        .iter()
        .any(|r| privacy::constant_time_eq(&r.0, &candidate.suppression_hash)))
}

fn log_failure(tenant_id: Uuid, err: &SyncError) {
    match err {
        SyncError::Graph(e) if e.is_upstream() => tracing::warn!(
            tenant_id=%tenant_id,
            error_code = e.log_code(),
            aadsts = ?e.aadsts_code(),
            "graph sync failed"
        ),
        // Internal errors: the error chain contains no personal data (only
        // SQL/driver or parsing context), but log the code first for alerting.
        _ => tracing::error!(
            tenant_id=%tenant_id,
            error_code = err.log_code(),
            error = %err,
            "graph sync failed"
        ),
    }
}

async fn record_failure(db: &sqlx::PgPool, tenant_id: Uuid, message: &str) -> sqlx::Result<()> {
    sqlx::query("INSERT INTO sync_state (tenant_id, source, last_error_at, last_error_message) VALUES ($1,$2,now(),$3) ON CONFLICT (tenant_id, source) DO UPDATE SET last_error_at=now(), last_error_message=EXCLUDED.last_error_message")
        .bind(tenant_id)
        .bind(SOURCE_GRAPH_USERS)
        .bind(message)
        .execute(db)
        .await?;
    Ok(())
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct SourceStatus {
    pub source: String,
    pub running: bool,
    pub last_success_at: Option<DateTime<Utc>>,
    pub last_error_at: Option<DateTime<Utc>>,
    pub last_error_message: Option<String>,
}

/// Sync state per source of one tenant. The Graph source is always listed,
/// even before its first run. `running` is read from `pg_locks`, i.e. it also
/// sees syncs started by other server processes on the same database.
pub async fn tenant_status(
    db: &sqlx::PgPool,
    tenant_id: Uuid,
) -> Result<Vec<SourceStatus>, sqlx::Error> {
    sqlx::query_as::<_, SourceStatus>(
        "WITH sources AS (
             SELECT source FROM sync_state WHERE tenant_id = $1
             UNION SELECT $2::text
         )
         SELECT s.source,
                EXISTS (
                    SELECT 1 FROM pg_locks l
                    WHERE l.locktype = 'advisory'
                      AND l.granted
                      AND l.database = (SELECT oid FROM pg_database WHERE datname = current_database())
                      AND l.classid = hashtext($1::text)::oid
                      AND l.objid = hashtext(s.source)::oid
                      AND l.objsubid = 2
                ) AS running,
                st.last_success_at, st.last_error_at, st.last_error_message
         FROM sources s
         LEFT JOIN sync_state st ON st.tenant_id = $1 AND st.source = s.source
         ORDER BY s.source",
    )
    .bind(tenant_id)
    .bind(SOURCE_GRAPH_USERS)
    .fetch_all(db)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_link_must_match_configured_credentials() {
        let cfg = "11111111-2222-3333-4444-555555555555";
        assert!(directory_matches(None, cfg));
        assert!(directory_matches(Some("  "), cfg));
        assert!(directory_matches(
            Some("11111111-2222-3333-4444-555555555555"),
            cfg
        ));
        assert!(directory_matches(
            Some(" 11111111-2222-3333-4444-555555555555 "),
            &cfg.to_uppercase()
        ));
        assert!(!directory_matches(
            Some("99999999-2222-3333-4444-555555555555"),
            cfg
        ));
        assert!(!directory_matches(Some("contoso.onmicrosoft.com"), cfg));
    }

    #[test]
    fn upstream_failures_record_the_fixed_user_message() {
        let err = SyncError::Graph(GraphError::AccessDenied);
        assert_eq!(
            err.recorded_message().as_deref(),
            Some(GraphError::AccessDenied.user_message().as_str())
        );
    }

    #[test]
    fn internal_failures_record_a_generic_message() {
        let secret_detail = "column \"jane.doe@example.com\" does not exist";
        for err in [
            SyncError::Graph(GraphError::Other(anyhow::anyhow!(secret_detail))),
            SyncError::Internal(anyhow::anyhow!(secret_detail)),
            SyncError::Db(sqlx::Error::Protocol(secret_detail.into())),
        ] {
            assert_eq!(
                err.recorded_message().as_deref(),
                Some(INTERNAL_ERROR_MESSAGE)
            );
        }
    }

    #[test]
    fn runs_that_never_started_are_not_recorded() {
        for err in [
            SyncError::TenantNotFound,
            SyncError::NotConfigured,
            SyncError::AlreadyRunning,
            SyncError::DirectoryMismatch,
        ] {
            assert!(err.recorded_message().is_none());
        }
    }
}

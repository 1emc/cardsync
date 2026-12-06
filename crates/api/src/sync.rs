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
use graph::{
    error::GraphError,
    models::GraphUser,
    sync::{SOURCE_GRAPH_ORG_CONTACTS, SOURCE_GRAPH_USERS},
};
use serde::Serialize;
use sqlx::{pool::PoolConnection, Connection, PgConnection, Postgres};
use uuid::Uuid;

/// Stored in `sync_state.last_error_message` for failures that are not caused
/// by Microsoft (database errors, malformed responses …).
pub const INTERNAL_ERROR_MESSAGE: &str =
    "Sync failed because of an internal error. Details are in the server log.";

#[derive(Debug, Serialize)]
pub struct SyncOutcome {
    /// Users received from Microsoft and stored.
    pub synced: usize,
    pub suppressed: usize,
    pub source: &'static str,
    /// Contacts that did not exist before.
    pub created: usize,
    /// Existing contacts with at least one changed field (new `ETag`).
    pub changed: usize,
    /// Contacts marked as deleted because Microsoft no longer returned them.
    pub deleted: u64,
    /// Organizational contacts (Exchange mail contacts). `None` if they were
    /// skipped in this run; the reason is in `org_contacts_error`.
    pub org_contacts: Option<SourceCounts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub org_contacts_error: Option<String>,
}

/// Counters of one source in one sync run.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct SourceCounts {
    pub synced: usize,
    pub suppressed: usize,
    pub created: usize,
    pub changed: usize,
    pub deleted: u64,
}

/// Stored for the contacts source when the app registration lacks
/// `OrgContact.Read.All`. Users are synced regardless.
pub const ORG_CONTACTS_ACCESS_DENIED_MESSAGE: &str = "Organizational contacts (Exchange mail contacts) were skipped: Microsoft Graph denied access. Grant the application permission OrgContact.Read.All and admin consent in the app registration to include them.";

/// Upserts one contact. `updated_at` (and thereby the contact's `ETag` and
/// the address book's ctag) only changes when a delivered field,
/// `is_suppressed` or `is_deleted` actually changed, so `CardDAV` clients do not re-download an
/// unchanged address book after every sync. `last_seen_at` is always bumped:
/// it drives the deletion of contacts that disappeared at Microsoft.
///
/// Returns `(inserted, changed)`; in `DO UPDATE SET` the `contacts.*`
/// columns refer to the row *before* the update.
pub(crate) const UPSERT_CONTACT_SQL: &str = "\
INSERT INTO contacts (id, tenant_id, source, source_object_id, display_name, given_name, surname, email, user_principal_name, business_phone, mobile_phone, job_title, department, company_name, office_location, is_suppressed, is_deleted, last_seen_at) \
VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,false,now()) \
ON CONFLICT (tenant_id, source, source_object_id) DO UPDATE SET \
display_name=EXCLUDED.display_name, given_name=EXCLUDED.given_name, surname=EXCLUDED.surname, email=EXCLUDED.email, user_principal_name=EXCLUDED.user_principal_name, business_phone=EXCLUDED.business_phone, mobile_phone=EXCLUDED.mobile_phone, job_title=EXCLUDED.job_title, department=EXCLUDED.department, company_name=EXCLUDED.company_name, office_location=EXCLUDED.office_location, is_suppressed=EXCLUDED.is_suppressed, is_deleted=false, \
updated_at = CASE WHEN \
(contacts.display_name, contacts.given_name, contacts.surname, contacts.email, contacts.user_principal_name, contacts.business_phone, contacts.mobile_phone, contacts.job_title, contacts.department, contacts.company_name, contacts.office_location, contacts.is_suppressed, contacts.is_deleted) \
IS DISTINCT FROM \
(EXCLUDED.display_name, EXCLUDED.given_name, EXCLUDED.surname, EXCLUDED.email, EXCLUDED.user_principal_name, EXCLUDED.business_phone, EXCLUDED.mobile_phone, EXCLUDED.job_title, EXCLUDED.department, EXCLUDED.company_name, EXCLUDED.office_location, EXCLUDED.is_suppressed, false) \
THEN now() ELSE contacts.updated_at END, \
last_seen_at=now() \
RETURNING (xmax = 0) AS inserted, (updated_at = now()) AS changed";

/// Marks contacts not seen in this run as deleted. Already deleted rows are
/// left alone, so their `updated_at` stays stable as well.
pub(crate) const MARK_DELETED_SQL: &str = "UPDATE contacts SET is_deleted=true, updated_at=now() WHERE tenant_id=$1 AND source=$2 AND is_deleted=false AND (last_seen_at IS NULL OR last_seen_at < $3)";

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

/// Syncs all Microsoft Graph users and organizational contacts of one tenant.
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

    let started = std::time::Instant::now();
    let result = fetch_and_store(state, &mut lock, tenant_id, creds).await;
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match &result {
        Ok(o) => tracing::info!(
            tenant_id=%tenant_id,
            source = o.source,
            result = "success",
            duration_ms,
            count_contacts_synced = o.synced,
            count_contacts_suppressed = o.suppressed,
            count_contacts_created = o.created,
            count_contacts_changed = o.changed,
            count_contacts_deleted = o.deleted,
            count_org_contacts_synced = o.org_contacts.map(|c| c.synced),
            count_org_contacts_deleted = o.org_contacts.map(|c| c.deleted),
            org_contacts_skipped = o.org_contacts.is_none(),
            "graph sync finished"
        ),
        Err(err) => tracing::warn!(
            tenant_id=%tenant_id,
            source = SOURCE_GRAPH_USERS,
            result = "failure",
            duration_ms,
            error_code = err.log_code(),
            "graph sync finished"
        ),
    }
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
    // Contacts are optional: a missing OrgContact.Read.All permission (or any
    // other failure here) must not stop the user sync. Their stored contacts
    // are left untouched in that case, never marked deleted.
    let org_contacts = state.graph.org_contacts_full_sync(&token).await;
    drop(token);

    // 2. One short write transaction on the lock connection.
    let secret = state.config.suppression_secret.expose_secret();
    let mut tx = lock.conn()?.begin().await?;
    let user_counts = store_source(&mut tx, secret, tenant_id, SOURCE_GRAPH_USERS, users).await?;
    let (org_counts, org_error) = match org_contacts {
        Ok(contacts) => {
            let entries = contacts
                .into_iter()
                .map(graph::models::GraphOrgContact::into_directory_entry)
                .collect();
            let counts = store_source(
                &mut tx,
                secret,
                tenant_id,
                SOURCE_GRAPH_ORG_CONTACTS,
                entries,
            )
            .await?;
            (Some(counts), None)
        }
        Err(e) => {
            tracing::warn!(
                tenant_id=%tenant_id,
                source = SOURCE_GRAPH_ORG_CONTACTS,
                error_code = e.log_code(),
                "organizational contacts skipped"
            );
            let message = org_contacts_error_message(&e);
            sqlx::query(RECORD_FAILURE_SQL)
                .bind(tenant_id)
                .bind(SOURCE_GRAPH_ORG_CONTACTS)
                .bind(&message)
                .execute(&mut *tx)
                .await?;
            (None, Some(message))
        }
    };
    tx.commit().await?;
    Ok(SyncOutcome {
        synced: user_counts.synced,
        suppressed: user_counts.suppressed,
        source: SOURCE_GRAPH_USERS,
        created: user_counts.created,
        changed: user_counts.changed,
        deleted: user_counts.deleted,
        org_contacts: org_counts,
        org_contacts_error: org_error,
    })
}

/// Safe, fixed text for a failed contacts fetch (never upstream content).
fn org_contacts_error_message(e: &GraphError) -> String {
    match e {
        GraphError::AccessDenied => ORG_CONTACTS_ACCESS_DENIED_MESSAGE.to_string(),
        e if e.is_upstream() => {
            format!("Organizational contacts were skipped: {}", e.user_message())
        }
        _ => format!("Organizational contacts were skipped: {INTERNAL_ERROR_MESSAGE}"),
    }
}

/// Upserts all entries of one source, marks that source's entries that were
/// not delivered as deleted and records the success in `sync_state`.
async fn store_source(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    suppression_secret: &str,
    tenant_id: Uuid,
    source: &'static str,
    users: Vec<GraphUser>,
) -> Result<SourceCounts, SyncError> {
    // now() is the transaction start time; every row touched below gets
    // last_seen_at = now(), so anything older was not seen in this run.
    let (sync_started_at,): (DateTime<Utc>,) =
        sqlx::query_as("SELECT now()").fetch_one(&mut **tx).await?;

    let mut synced = 0usize;
    let mut suppressed = 0usize;
    let mut created = 0usize;
    let mut changed = 0usize;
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
        let (inserted, row_changed): (bool, bool) = sqlx::query_as(UPSERT_CONTACT_SQL)
            .bind(id)
            .bind(tenant_id)
            .bind(source)
            .bind(u.id)
            .bind(u.display_name)
            .bind(u.given_name)
            .bind(u.surname)
            .bind(u.mail)
            .bind(u.user_principal_name)
            .bind(business_phone)
            .bind(u.mobile_phone)
            .bind(u.job_title)
            .bind(u.department)
            .bind(u.company_name)
            .bind(u.office_location)
            .bind(is_sup)
            .fetch_one(&mut **tx)
            .await?;
        synced += 1;
        if inserted {
            created += 1;
        } else if row_changed {
            changed += 1;
        }
    }
    let deleted = sqlx::query(MARK_DELETED_SQL)
        .bind(tenant_id)
        .bind(source)
        .bind(sync_started_at)
        .execute(&mut **tx)
        .await?
        .rows_affected();
    sqlx::query("INSERT INTO sync_state (tenant_id, source, last_success_at) VALUES ($1,$2,now()) ON CONFLICT (tenant_id, source) DO UPDATE SET last_success_at=now(), last_error_at=NULL, last_error_message=NULL")
        .bind(tenant_id)
        .bind(source)
        .execute(&mut **tx)
        .await?;
    Ok(SourceCounts {
        synced,
        suppressed,
        created,
        changed,
        deleted,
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

const RECORD_FAILURE_SQL: &str = "INSERT INTO sync_state (tenant_id, source, last_error_at, last_error_message) VALUES ($1,$2,now(),$3) ON CONFLICT (tenant_id, source) DO UPDATE SET last_error_at=now(), last_error_message=EXCLUDED.last_error_message";

async fn record_failure(db: &sqlx::PgPool, tenant_id: Uuid, message: &str) -> sqlx::Result<()> {
    sqlx::query(RECORD_FAILURE_SQL)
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
             UNION SELECT $3::text
         )
         SELECT s.source,
                EXISTS (
                    SELECT 1 FROM pg_locks l
                    WHERE l.locktype = 'advisory'
                      AND l.granted
                      AND l.database = (SELECT oid FROM pg_database WHERE datname = current_database())
                      AND l.classid = hashtext($1::text)::oid
                      -- One lock (keyed on the users source) covers the
                      -- whole run, i.e. all sources of the tenant.
                      AND l.objid = hashtext($2::text)::oid
                      AND l.objsubid = 2
                ) AS running,
                st.last_success_at, st.last_error_at, st.last_error_message
         FROM sources s
         LEFT JOIN sync_state st ON st.tenant_id = $1 AND st.source = s.source
         ORDER BY s.source",
    )
    .bind(tenant_id)
    .bind(SOURCE_GRAPH_USERS)
    .bind(SOURCE_GRAPH_ORG_CONTACTS)
    .fetch_all(db)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_org_contact_permission_gets_actionable_message() {
        let msg = org_contacts_error_message(&GraphError::AccessDenied);
        assert!(msg.contains("OrgContact.Read.All"));
        assert!(msg.contains("skipped"));
    }

    #[test]
    fn org_contact_internal_errors_do_not_leak_details() {
        let secret_detail = "max.mustermann@example.org";
        let msg = org_contacts_error_message(&GraphError::Other(anyhow::anyhow!(secret_detail)));
        assert!(!msg.contains(secret_detail));
        assert!(msg.contains(INTERNAL_ERROR_MESSAGE));
        let msg = org_contacts_error_message(&GraphError::Throttled);
        assert!(msg.starts_with("Organizational contacts were skipped: "));
    }

    /// Runs the real upsert/delete SQL against a real database to check that
    /// an unchanged sync keeps `updated_at` (the `ETag`) stable. Needs a throwaway
    /// database: `GALCARD_TEST_DATABASE_URL=postgres://… cargo test -p api`.
    /// Skipped when the variable is not set.
    #[tokio::test]
    #[allow(clippy::too_many_lines, clippy::items_after_statements)]
    async fn unchanged_contacts_keep_updated_at_across_runs() {
        let Ok(url) = std::env::var("GALCARD_TEST_DATABASE_URL") else {
            eprintln!("GALCARD_TEST_DATABASE_URL not set; skipping database test");
            return;
        };
        let db = sqlx::PgPool::connect(&url)
            .await
            .unwrap_or_else(|e| panic!("connect: {e}"));
        sqlx::migrate!("../../migrations")
            .run(&db)
            .await
            .unwrap_or_else(|e| panic!("migrate: {e}"));
        let tenant_id = Uuid::new_v4();
        sqlx::query("INSERT INTO tenants (id, slug, display_name) VALUES ($1, $2, 'Etag Test')")
            .bind(tenant_id)
            .bind(format!("etag-{}", tenant_id.simple()))
            .execute(&db)
            .await
            .unwrap_or_else(|e| panic!("tenant: {e}"));

        // One "sync run" = one transaction: upsert the given users, then mark
        // the rest deleted. Users are (object id, job title, suppressed).
        async fn run(
            db: &sqlx::PgPool,
            tenant_id: Uuid,
            users: &[(&str, &str, bool)],
        ) -> (Vec<(bool, bool)>, u64) {
            let mut tx = db.begin().await.unwrap_or_else(|e| panic!("{e}"));
            let (started,): (DateTime<Utc>,) = sqlx::query_as("SELECT now()")
                .fetch_one(&mut *tx)
                .await
                .unwrap_or_else(|e| panic!("{e}"));
            let mut results = Vec::new();
            for (oid, job, sup) in users {
                let r: (bool, bool) = sqlx::query_as(UPSERT_CONTACT_SQL)
                    .bind(Uuid::new_v4())
                    .bind(tenant_id)
                    .bind(SOURCE_GRAPH_USERS)
                    .bind(*oid)
                    .bind(Some("Test User"))
                    .bind(None::<String>)
                    .bind(None::<String>)
                    .bind(Some("user@example.test"))
                    .bind(None::<String>)
                    .bind(None::<String>)
                    .bind(None::<String>)
                    .bind(Some(*job))
                    .bind(None::<String>)
                    .bind(None::<String>)
                    .bind(None::<String>)
                    .bind(*sup)
                    .fetch_one(&mut *tx)
                    .await
                    .unwrap_or_else(|e| panic!("upsert: {e}"));
                results.push(r);
            }
            let deleted = sqlx::query(MARK_DELETED_SQL)
                .bind(tenant_id)
                .bind(SOURCE_GRAPH_USERS)
                .bind(started)
                .execute(&mut *tx)
                .await
                .unwrap_or_else(|e| panic!("{e}"))
                .rows_affected();
            tx.commit().await.unwrap_or_else(|e| panic!("{e}"));
            (results, deleted)
        }
        async fn state(
            db: &sqlx::PgPool,
            tenant_id: Uuid,
            oid: &str,
        ) -> (DateTime<Utc>, DateTime<Utc>, bool) {
            sqlx::query_as("SELECT updated_at, last_seen_at, is_deleted FROM contacts WHERE tenant_id=$1 AND source_object_id=$2")
                .bind(tenant_id)
                .bind(oid)
                .fetch_one(db)
                .await
                .unwrap_or_else(|e| panic!("{e}"))
        }

        // Run 1: both new.
        let (r, deleted) = run(&db, tenant_id, &[("a", "Dev", false), ("b", "Ops", false)]).await;
        assert_eq!(r, vec![(true, true), (true, true)]);
        assert_eq!(deleted, 0);
        let (a1, a1_seen, _) = state(&db, tenant_id, "a").await;
        let (b1, ..) = state(&db, tenant_id, "b").await;

        // Run 2: identical data -> updated_at unchanged, last_seen_at bumped.
        let (r, deleted) = run(&db, tenant_id, &[("a", "Dev", false), ("b", "Ops", false)]).await;
        assert_eq!(r, vec![(false, false), (false, false)]);
        assert_eq!(deleted, 0);
        let (a2, a2_seen, _) = state(&db, tenant_id, "a").await;
        assert_eq!(a2, a1, "unchanged contact must keep updated_at");
        assert!(a2_seen > a1_seen, "last_seen_at must always move");
        assert_eq!(state(&db, tenant_id, "b").await.0, b1);

        // Run 3: a changes a field, b becomes suppressed -> both change.
        let (r, _) = run(&db, tenant_id, &[("a", "Lead", false), ("b", "Ops", true)]).await;
        assert_eq!(r, vec![(false, true), (false, true)]);
        let (a3, ..) = state(&db, tenant_id, "a").await;
        let (b3, ..) = state(&db, tenant_id, "b").await;
        assert!(a3 > a2 && b3 > b1);

        // Run 4: b disappears -> deleted once, a unchanged.
        let (r, deleted) = run(&db, tenant_id, &[("a", "Lead", false)]).await;
        assert_eq!(r, vec![(false, false)]);
        assert_eq!(deleted, 1);
        let (b4, _, b4_deleted) = state(&db, tenant_id, "b").await;
        assert!(b4_deleted && b4 > b3);
        assert_eq!(state(&db, tenant_id, "a").await.0, a3);

        // Run 5: b still missing -> already deleted rows are not touched again.
        let (_, deleted) = run(&db, tenant_id, &[("a", "Lead", false)]).await;
        assert_eq!(deleted, 0);
        assert_eq!(state(&db, tenant_id, "b").await.0, b4);

        // Run 6: b comes back unchanged -> undeleted, which is a change.
        let (r, _) = run(&db, tenant_id, &[("a", "Lead", false), ("b", "Ops", true)]).await;
        assert_eq!(r, vec![(false, false), (false, true)]);
        let (b6, _, b6_deleted) = state(&db, tenant_id, "b").await;
        assert!(!b6_deleted && b6 > b4);

        sqlx::query("DELETE FROM tenants WHERE id=$1")
            .bind(tenant_id)
            .execute(&db)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
    }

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

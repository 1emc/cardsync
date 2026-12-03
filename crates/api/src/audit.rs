//! Audit log for admin mutations (`audit_log` table).
//!
//! Privacy rule: `metadata` holds only IDs, slugs, flags, counts, error codes
//! and suppression hashes. Never names, e-mail addresses, phone numbers,
//! usernames, free-text reasons, passwords or tokens.

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

/// Who performed an action.
#[derive(Debug, Clone, Copy)]
pub enum Actor {
    /// A request authenticated with the static `ADMIN_API_TOKEN`.
    AdminToken,
}

impl Actor {
    fn type_and_id(self) -> (&'static str, &'static str) {
        match self {
            Self::AdminToken => ("api_key", "admin-token"),
        }
    }
}

pub mod action {
    pub const TENANT_CREATE: &str = "tenant.create";
    pub const TENANT_UPDATE: &str = "tenant.update";
    pub const CARDDAV_USER_CREATE: &str = "carddav_user.create";
    pub const CARDDAV_USER_ROTATE_PASSWORD: &str = "carddav_user.rotate_password";
    pub const CARDDAV_USER_ACTIVATE: &str = "carddav_user.activate";
    pub const CARDDAV_USER_DEACTIVATE: &str = "carddav_user.deactivate";
    pub const TEST_CONTACT_CREATE: &str = "test_contact.create";
    pub const SUPPRESSION_CREATE: &str = "suppression.create";
    pub const SUPPRESSION_DELETE: &str = "suppression.delete";
    pub const SYNC_START: &str = "sync.start";
    pub const SYNC_SUCCESS: &str = "sync.success";
    pub const SYNC_FAILURE: &str = "sync.failure";
}

/// One audit entry to write.
pub struct Entry<'a> {
    pub tenant_id: Option<Uuid>,
    pub action: &'a str,
    pub target_type: &'a str,
    pub target_id: Option<String>,
    pub metadata: Value,
}

/// Writes an audit entry. Pass the transaction of the mutation so that the
/// change and its audit entry are committed together.
pub async fn record<'e, E>(executor: E, actor: Actor, entry: Entry<'_>) -> sqlx::Result<()>
where
    E: sqlx::PgExecutor<'e>,
{
    let (actor_type, actor_id) = actor.type_and_id();
    sqlx::query(
        "INSERT INTO audit_log (id, tenant_id, actor_type, actor_id, action, target_type, target_id, metadata) VALUES ($1,(SELECT id FROM tenants WHERE id=$2),$3,$4,$5,$6,$7,$8)",
    )
    .bind(Uuid::new_v4())
    .bind(entry.tenant_id)
    .bind(actor_type)
    .bind(actor_id)
    .bind(entry.action)
    .bind(entry.target_type)
    .bind(entry.target_id)
    .bind(entry.metadata)
    .execute(executor)
    .await?;
    Ok(())
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct AuditRecord {
    pub id: Uuid,
    pub tenant_id: Option<Uuid>,
    pub actor_type: String,
    pub actor_id: Option<String>,
    pub action: String,
    pub target_type: Option<String>,
    pub target_id: Option<String>,
    pub metadata: Value,
    pub created_at: DateTime<Utc>,
}

pub const DEFAULT_LIST_LIMIT: i64 = 50;
pub const MAX_LIST_LIMIT: i64 = 500;

/// Newest entries of one tenant first.
pub async fn list_for_tenant(
    db: &sqlx::PgPool,
    tenant_id: Uuid,
    limit: i64,
) -> sqlx::Result<Vec<AuditRecord>> {
    sqlx::query_as::<_, AuditRecord>(
        "SELECT id, tenant_id, actor_type, actor_id, action, target_type, target_id, metadata, created_at FROM audit_log WHERE tenant_id=$1 ORDER BY created_at DESC, id DESC LIMIT $2",
    )
    .bind(tenant_id)
    .bind(limit)
    .fetch_all(db)
    .await
}

/// Validates the `limit` query parameter.
pub fn list_limit(requested: Option<i64>) -> Result<i64, String> {
    match requested {
        None => Ok(DEFAULT_LIST_LIMIT),
        Some(n) if (1..=MAX_LIST_LIMIT).contains(&n) => Ok(n),
        Some(_) => Err(format!("limit must be between 1 and {MAX_LIST_LIMIT}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_limit_defaults_and_bounds() {
        assert_eq!(list_limit(None), Ok(DEFAULT_LIST_LIMIT));
        assert_eq!(list_limit(Some(1)), Ok(1));
        assert_eq!(list_limit(Some(500)), Ok(500));
        assert!(list_limit(Some(0)).is_err());
        assert!(list_limit(Some(501)).is_err());
        assert!(list_limit(Some(-1)).is_err());
    }
}

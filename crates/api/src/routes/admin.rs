use crate::{
    app::AppState,
    audit::{self, action, Actor},
    error::{map_insert_error, ApiError, ApiResult},
    sync::{self, SyncOutcome},
};
use axum::{
    extract::{Path, Query, State},
    http::HeaderMap,
    Json,
};
use chrono::{DateTime, Utc};
use domain::{Contact, PrivacySuppression, Tenant};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::Sha256;
use sqlx::FromRow;
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;
const ADMIN_TOKEN_COMPARE_KEY: &[u8] = b"galcard-admin-token-comparison-v1";

fn require_admin(headers: &HeaderMap, state: &AppState) -> ApiResult<()> {
    let provided = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or_default();

    let provided_mac = token_mac(provided)?;
    let expected_mac = token_mac(state.config.admin_api_token.expose_secret())?;
    if privacy::constant_time_eq(&provided_mac, &expected_mac) {
        Ok(())
    } else {
        Err(ApiError::Unauthorized)
    }
}

fn token_mac(token: &str) -> ApiResult<String> {
    let mut mac = HmacSha256::new_from_slice(ADMIN_TOKEN_COMPARE_KEY)
        .map_err(|_| anyhow::anyhow!("invalid admin token comparison key"))?;
    mac.update(token.as_bytes());
    Ok(hex::encode(mac.finalize().into_bytes()))
}

fn validate_slug(slug: &str, field: &str) -> ApiResult<()> {
    if slug.is_empty() || slug.len() > 63 {
        return Err(ApiError::BadRequest(format!(
            "{field} must be 1-63 characters"
        )));
    }
    if !slug
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(ApiError::BadRequest(format!(
            "{field} may only contain lowercase letters, digits, and hyphens"
        )));
    }
    Ok(())
}

const MAX_DISPLAY_NAME_LEN: usize = 200;
const MAX_MICROSOFT_TENANT_ID_LEN: usize = 253;

fn validate_display_name(name: &str) -> ApiResult<String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_DISPLAY_NAME_LEN {
        return Err(ApiError::BadRequest(format!(
            "display_name must be 1-{MAX_DISPLAY_NAME_LEN} characters"
        )));
    }
    if name.chars().any(char::is_control) {
        return Err(ApiError::BadRequest(
            "display_name must not contain control characters".into(),
        ));
    }
    Ok(name.to_string())
}

/// Accepts a Microsoft Entra tenant ID as GUID or as a verified domain
/// (e.g. `contoso.onmicrosoft.com`). Empty means "not set". Returns the
/// normalized (trimmed, lowercase) value.
fn validate_microsoft_tenant_id(value: &str) -> ApiResult<Option<String>> {
    let value = value.trim().to_ascii_lowercase();
    if value.is_empty() {
        return Ok(None);
    }
    if is_guid(&value) || is_domain_name(&value) {
        Ok(Some(value))
    } else {
        Err(ApiError::BadRequest(
            "microsoft_tenant_id must be a GUID (e.g. 00000000-0000-0000-0000-000000000000) or a domain (e.g. contoso.onmicrosoft.com)".into(),
        ))
    }
}

fn is_guid(value: &str) -> bool {
    let groups: Vec<&str> = value.split('-').collect();
    groups.len() == 5
        && groups
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(g, len)| g.len() == len && g.chars().all(|c| c.is_ascii_hexdigit()))
}

fn is_domain_name(value: &str) -> bool {
    let labels: Vec<&str> = value.split('.').collect();
    value.len() <= MAX_MICROSOFT_TENANT_ID_LEN
        && labels.len() >= 2
        && labels.iter().all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        })
        // The top-level domain is never purely numeric (rules out IP addresses).
        && labels.last().is_some_and(|tld| !tld.chars().all(|c| c.is_ascii_digit()))
}

fn validate_username(username: &str) -> ApiResult<()> {
    if username.is_empty() || username.len() > 128 {
        return Err(ApiError::BadRequest(
            "username must be 1-128 characters".into(),
        ));
    }
    // A ':' would break HTTP Basic auth parsing (user:password); whitespace and
    // control characters would make the username impossible to type into a client.
    if !username.chars().all(|c| c.is_ascii_graphic() && c != ':') {
        return Err(ApiError::BadRequest(
            "username may only contain printable ASCII characters without spaces or ':'".into(),
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct CreateTenant {
    slug: String,
    display_name: String,
    microsoft_tenant_id: Option<String>,
}
/// Partial update. For `microsoft_tenant_id`, an absent field keeps the value,
/// `null` or `""` clears it (the tenant is then skipped by scheduled syncs).
// `Option<Option<_>>` is the serde idiom for "absent vs. null vs. value".
#[allow(clippy::option_option)]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateTenant {
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default, deserialize_with = "present_or_null")]
    microsoft_tenant_id: Option<Option<String>>,
}

/// Distinguishes `"field": null` (`Some(None)`) from an absent field (`None`,
/// via `#[serde(default)]`).
#[allow(clippy::option_option)]
fn present_or_null<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}
#[derive(Deserialize)]
pub struct CreateCarddavUser {
    username: String,
    addressbook_slug: Option<String>,
}
#[derive(Serialize)]
pub struct PasswordResponse {
    id: Uuid,
    username: String,
    password: String,
}
#[derive(Deserialize)]
pub struct CreateSuppression {
    email: String,
    scope_type: String,
    scope_value: Option<String>,
    reason: Option<String>,
    expires_at: Option<DateTime<Utc>>,
}
#[derive(Deserialize)]
pub struct CreateTestContact {
    display_name: Option<String>,
    given_name: Option<String>,
    surname: Option<String>,
    email: Option<String>,
    user_principal_name: Option<String>,
    business_phone: Option<String>,
    mobile_phone: Option<String>,
    job_title: Option<String>,
    department: Option<String>,
    company_name: Option<String>,
    office_location: Option<String>,
}
#[derive(Serialize)]
pub struct ContactList {
    active: Vec<Contact>,
    suppressed_count: i64,
}

pub async fn create_tenant(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateTenant>,
) -> ApiResult<Json<Tenant>> {
    require_admin(&headers, &state)?;
    validate_slug(&req.slug, "slug")?;
    let microsoft_tenant_id = match req.microsoft_tenant_id.as_deref() {
        Some(v) => validate_microsoft_tenant_id(v)?,
        None => None,
    };
    let id = Uuid::new_v4();
    let mut tx = state.db.begin().await?;
    let row = sqlx::query_as::<_, TenantRow>("INSERT INTO tenants (id, slug, display_name, microsoft_tenant_id) VALUES ($1,$2,$3,$4) RETURNING *")
        .bind(id).bind(req.slug).bind(req.display_name).bind(microsoft_tenant_id).fetch_one(&mut *tx).await
        .map_err(|e| map_insert_error(e, "tenant slug already exists"))?;
    audit::record(
        &mut *tx,
        Actor::AdminToken,
        audit::Entry {
            tenant_id: Some(id),
            action: action::TENANT_CREATE,
            target_type: "tenant",
            target_id: Some(id.to_string()),
            metadata: json!({
                "slug": row.slug,
                "microsoft_tenant_id": row.microsoft_tenant_id,
            }),
        },
    )
    .await?;
    tx.commit().await?;
    Ok(Json(row.into()))
}

pub async fn list_tenants(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<Vec<Tenant>>> {
    require_admin(&headers, &state)?;
    let rows = sqlx::query_as::<_, TenantRow>("SELECT * FROM tenants ORDER BY created_at DESC")
        .fetch_all(&state.db)
        .await?;
    Ok(Json(rows.into_iter().map(Into::into).collect()))
}

pub async fn update_tenant(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(tenant_id): Path<Uuid>,
    Json(req): Json<UpdateTenant>,
) -> ApiResult<Json<Tenant>> {
    require_admin(&headers, &state)?;
    if req.display_name.is_none() && req.microsoft_tenant_id.is_none() {
        return Err(ApiError::BadRequest(
            "nothing to update: set display_name and/or microsoft_tenant_id".into(),
        ));
    }
    let display_name = req
        .display_name
        .as_deref()
        .map(validate_display_name)
        .transpose()?;
    let (set_microsoft_tenant_id, microsoft_tenant_id) = match req.microsoft_tenant_id {
        None => (false, None),
        Some(None) => (true, None),
        Some(Some(v)) => (true, validate_microsoft_tenant_id(&v)?),
    };
    // Display names are organization names, but stay out of the audit log
    // anyway: only which fields changed, plus the directory ID.
    let changed_fields: Vec<&str> = [
        display_name.as_ref().map(|_| "display_name"),
        set_microsoft_tenant_id.then_some("microsoft_tenant_id"),
    ]
    .into_iter()
    .flatten()
    .collect();
    let mut metadata = json!({ "changed_fields": changed_fields });
    if set_microsoft_tenant_id {
        metadata["microsoft_tenant_id"] = json!(microsoft_tenant_id);
    }
    let mut tx = state.db.begin().await?;
    let row = sqlx::query_as::<_, TenantRow>(
        "UPDATE tenants SET display_name = COALESCE($2, display_name), \
         microsoft_tenant_id = CASE WHEN $3 THEN $4 ELSE microsoft_tenant_id END, \
         updated_at = now() WHERE id = $1 RETURNING *",
    )
    .bind(tenant_id)
    .bind(display_name)
    .bind(set_microsoft_tenant_id)
    .bind(microsoft_tenant_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(ApiError::NotFound)?;
    audit::record(
        &mut *tx,
        Actor::AdminToken,
        audit::Entry {
            tenant_id: Some(tenant_id),
            action: action::TENANT_UPDATE,
            target_type: "tenant",
            target_id: Some(tenant_id.to_string()),
            metadata,
        },
    )
    .await?;
    tx.commit().await?;
    Ok(Json(row.into()))
}

pub async fn create_carddav_user(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(tenant_id): Path<Uuid>,
    Json(req): Json<CreateCarddavUser>,
) -> ApiResult<Json<PasswordResponse>> {
    require_admin(&headers, &state)?;
    validate_username(&req.username)?;
    let password = carddav::auth::generate_app_password();
    let hash =
        carddav::auth::hash_password(&password).map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let id = Uuid::new_v4();
    let addressbook = req.addressbook_slug.unwrap_or_else(|| "default".into());
    validate_slug(&addressbook, "addressbook_slug")?;
    let mut tx = state.db.begin().await?;
    sqlx::query("INSERT INTO carddav_users (id, tenant_id, username, password_hash, addressbook_slug) VALUES ($1,$2,$3,$4,$5)")
        .bind(id).bind(tenant_id).bind(&req.username).bind(hash).bind(&addressbook).execute(&mut *tx).await
        .map_err(|e| map_insert_error(e, "username already exists for this tenant"))?;
    // The username may be a person's name: only the user ID is recorded.
    audit::record(
        &mut *tx,
        Actor::AdminToken,
        audit::Entry {
            tenant_id: Some(tenant_id),
            action: action::CARDDAV_USER_CREATE,
            target_type: "carddav_user",
            target_id: Some(id.to_string()),
            metadata: json!({ "addressbook_slug": addressbook }),
        },
    )
    .await?;
    tx.commit().await?;
    Ok(Json(PasswordResponse {
        id,
        username: req.username,
        password,
    }))
}

pub async fn rotate_carddav_password(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((tenant_id, user_id)): Path<(Uuid, Uuid)>,
) -> ApiResult<Json<PasswordResponse>> {
    require_admin(&headers, &state)?;
    let password = carddav::auth::generate_app_password();
    let hash =
        carddav::auth::hash_password(&password).map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let mut tx = state.db.begin().await?;
    let rec: (String,) = sqlx::query_as("UPDATE carddav_users SET password_hash=$1, updated_at=now() WHERE tenant_id=$2 AND id=$3 RETURNING username")
        .bind(hash).bind(tenant_id).bind(user_id).fetch_optional(&mut *tx).await?.ok_or(ApiError::NotFound)?;
    audit::record(
        &mut *tx,
        Actor::AdminToken,
        audit::Entry {
            tenant_id: Some(tenant_id),
            action: action::CARDDAV_USER_ROTATE_PASSWORD,
            target_type: "carddav_user",
            target_id: Some(user_id.to_string()),
            metadata: json!({}),
        },
    )
    .await?;
    tx.commit().await?;
    Ok(Json(PasswordResponse {
        id: user_id,
        username: rec.0,
        password,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateCarddavUser {
    is_active: bool,
}

#[derive(Serialize)]
pub struct CarddavUserState {
    id: Uuid,
    is_active: bool,
}

/// Deactivates (`{"is_active": false}`) or reactivates a `CardDAV` user. A
/// deactivated user can no longer log in; the password is kept.
pub async fn update_carddav_user(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((tenant_id, user_id)): Path<(Uuid, Uuid)>,
    Json(req): Json<UpdateCarddavUser>,
) -> ApiResult<Json<CarddavUserState>> {
    require_admin(&headers, &state)?;
    let mut tx = state.db.begin().await?;
    let (is_active,): (bool,) = sqlx::query_as(
        "UPDATE carddav_users SET is_active=$1, updated_at=now() WHERE tenant_id=$2 AND id=$3 RETURNING is_active",
    )
    .bind(req.is_active)
    .bind(tenant_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(ApiError::NotFound)?;
    audit::record(
        &mut *tx,
        Actor::AdminToken,
        audit::Entry {
            tenant_id: Some(tenant_id),
            action: if is_active {
                action::CARDDAV_USER_ACTIVATE
            } else {
                action::CARDDAV_USER_DEACTIVATE
            },
            target_type: "carddav_user",
            target_id: Some(user_id.to_string()),
            metadata: json!({}),
        },
    )
    .await?;
    tx.commit().await?;
    Ok(Json(CarddavUserState {
        id: user_id,
        is_active,
    }))
}

pub async fn create_test_contact(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(tenant_id): Path<Uuid>,
    Json(req): Json<CreateTestContact>,
) -> ApiResult<Json<Contact>> {
    require_admin(&headers, &state)?;
    let email_for_hash = req.email.as_deref().or(req.user_principal_name.as_deref());
    let suppressed = if let Some(email) = email_for_hash {
        is_suppressed(&state, tenant_id, email).await?
    } else {
        false
    };
    let id = Uuid::new_v4();
    let mut tx = state.db.begin().await?;
    let row = sqlx::query_as::<_, ContactRow>("INSERT INTO contacts (id, tenant_id, source, source_object_id, display_name, given_name, surname, email, user_principal_name, business_phone, mobile_phone, job_title, department, company_name, office_location, is_suppressed, last_seen_at) VALUES ($1,$2,'test',$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,now()) RETURNING *")
        .bind(id).bind(tenant_id).bind(id.to_string()).bind(req.display_name).bind(req.given_name).bind(req.surname).bind(req.email).bind(req.user_principal_name).bind(req.business_phone).bind(req.mobile_phone).bind(req.job_title).bind(req.department).bind(req.company_name).bind(req.office_location).bind(suppressed).fetch_one(&mut *tx).await
        .map_err(|e| map_insert_error(e, "contact already exists"))?;
    // Contact data is personal data: only the contact ID goes into the log.
    audit::record(
        &mut *tx,
        Actor::AdminToken,
        audit::Entry {
            tenant_id: Some(tenant_id),
            action: action::TEST_CONTACT_CREATE,
            target_type: "contact",
            target_id: Some(id.to_string()),
            metadata: json!({ "is_suppressed": suppressed }),
        },
    )
    .await?;
    tx.commit().await?;
    Ok(Json(row.into()))
}

pub async fn list_contacts(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(tenant_id): Path<Uuid>,
) -> ApiResult<Json<ContactList>> {
    require_admin(&headers, &state)?;
    let rows = sqlx::query_as::<_, ContactRow>("SELECT * FROM contacts WHERE tenant_id=$1 AND is_deleted=false AND is_suppressed=false ORDER BY display_name NULLS LAST").bind(tenant_id).fetch_all(&state.db).await?;
    let suppressed: (i64,) =
        sqlx::query_as("SELECT count(*) FROM contacts WHERE tenant_id=$1 AND is_suppressed=true")
            .bind(tenant_id)
            .fetch_one(&state.db)
            .await?;
    Ok(Json(ContactList {
        active: rows.into_iter().map(Into::into).collect(),
        suppressed_count: suppressed.0,
    }))
}

pub async fn create_suppression(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<CreateSuppression>,
) -> ApiResult<Json<PrivacySuppression>> {
    require_admin(&headers, &state)?;
    // Security: Do not log the raw email address. Only the HMAC suppression hash is stored.
    if !matches!(req.scope_type.as_str(), "global" | "tenant") {
        return Err(ApiError::BadRequest(
            "scope_type must be global or tenant".into(),
        ));
    }
    let hash = privacy::SuppressionCandidate::from_email(
        state.config.suppression_secret.expose_secret(),
        &req.email,
    )
    .map_err(anyhow::Error::from)?
    .suppression_hash;
    let id = Uuid::new_v4();
    let mut tx = state.db.begin().await?;
    let row = sqlx::query_as::<_, SuppressionRow>("INSERT INTO privacy_suppressions (id, scope_type, scope_value, suppression_hash, reason, expires_at) VALUES ($1,$2,$3,$4,$5,$6) RETURNING *")
        .bind(id).bind(req.scope_type).bind(req.scope_value).bind(hash).bind(req.reason).bind(req.expires_at).fetch_one(&mut *tx).await
        .map_err(|e| map_insert_error(e, "suppression already exists"))?;
    audit::record(
        &mut *tx,
        Actor::AdminToken,
        suppression_audit_entry(action::SUPPRESSION_CREATE, &row),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(row.into()))
}

pub async fn list_suppressions(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<Vec<PrivacySuppression>>> {
    require_admin(&headers, &state)?;
    let rows = sqlx::query_as::<_, SuppressionRow>(
        "SELECT * FROM privacy_suppressions ORDER BY created_at DESC",
    )
    .fetch_all(&state.db)
    .await?;
    Ok(Json(rows.into_iter().map(Into::into).collect()))
}

pub async fn delete_suppression(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<serde_json::Value>> {
    require_admin(&headers, &state)?;
    let mut tx = state.db.begin().await?;
    let row = sqlx::query_as::<_, SuppressionRow>(
        "DELETE FROM privacy_suppressions WHERE id=$1 RETURNING *",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(ApiError::NotFound)?;
    audit::record(
        &mut *tx,
        Actor::AdminToken,
        suppression_audit_entry(action::SUPPRESSION_DELETE, &row),
    )
    .await?;
    tx.commit().await?;
    Ok(Json(serde_json::json!({"deleted": true})))
}

pub async fn sync_tenant(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(tenant_id): Path<Uuid>,
) -> ApiResult<Json<SyncOutcome>> {
    require_admin(&headers, &state)?;
    ensure_tenant_exists(&state, tenant_id).await?;
    let audit_entry = |action, metadata| audit::Entry {
        tenant_id: Some(tenant_id),
        action,
        target_type: "sync",
        target_id: Some(graph::sync::SOURCE_GRAPH_USERS.to_string()),
        metadata,
    };
    audit::record(
        &state.db,
        Actor::AdminToken,
        audit_entry(action::SYNC_START, json!({})),
    )
    .await?;
    let started = std::time::Instant::now();
    let result = sync::run_tenant_sync(&state, tenant_id).await;
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let entry = match &result {
        Ok(o) => audit_entry(
            action::SYNC_SUCCESS,
            json!({
                "duration_ms": duration_ms,
                "synced": o.synced,
                "suppressed": o.suppressed,
                "created": o.created,
                "changed": o.changed,
                "deleted": o.deleted,
                "org_contacts": o.org_contacts,
                "org_contacts_skipped": o.org_contacts.is_none(),
            }),
        ),
        Err(e) => audit_entry(
            action::SYNC_FAILURE,
            json!({ "duration_ms": duration_ms, "error_code": e.log_code() }),
        ),
    };
    // The sync itself is done; a failing audit write must not hide its result.
    if let Err(e) = audit::record(&state.db, Actor::AdminToken, entry).await {
        tracing::error!(tenant_id=%tenant_id, error_code = "audit_write_failed", error = %e, "failed to write sync audit entry");
    }
    Ok(Json(result?))
}

#[derive(Deserialize)]
pub struct AuditQuery {
    limit: Option<i64>,
}

pub async fn list_audit(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(tenant_id): Path<Uuid>,
    Query(q): Query<AuditQuery>,
) -> ApiResult<Json<Vec<audit::AuditRecord>>> {
    require_admin(&headers, &state)?;
    let limit = audit::list_limit(q.limit).map_err(ApiError::BadRequest)?;
    ensure_tenant_exists(&state, tenant_id).await?;
    Ok(Json(
        audit::list_for_tenant(&state.db, tenant_id, limit).await?,
    ))
}

async fn ensure_tenant_exists(state: &AppState, tenant_id: Uuid) -> ApiResult<()> {
    let exists: Option<(Uuid,)> = sqlx::query_as("SELECT id FROM tenants WHERE id=$1")
        .bind(tenant_id)
        .fetch_optional(&state.db)
        .await?;
    exists.map(|_| ()).ok_or(ApiError::NotFound)
}

/// Audit entry for a suppression: the HMAC hash, never the e-mail address,
/// and never the free-text `reason` (it may name a person).
fn suppression_audit_entry<'a>(action: &'a str, row: &SuppressionRow) -> audit::Entry<'a> {
    let tenant_id = (row.scope_type == "tenant")
        .then(|| {
            row.scope_value
                .as_deref()
                .and_then(|v| Uuid::parse_str(v).ok())
        })
        .flatten();
    audit::Entry {
        tenant_id,
        action,
        target_type: "suppression",
        target_id: Some(row.id.to_string()),
        metadata: json!({
            "scope_type": row.scope_type,
            "scope_value": row.scope_value,
            "suppression_hash": row.suppression_hash,
            "has_reason": row.reason.is_some(),
            "expires_at": row.expires_at,
        }),
    }
}

#[derive(Serialize)]
pub struct SyncStatus {
    tenant_id: Uuid,
    sources: Vec<sync::SourceStatus>,
}

pub async fn sync_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(tenant_id): Path<Uuid>,
) -> ApiResult<Json<SyncStatus>> {
    require_admin(&headers, &state)?;
    ensure_tenant_exists(&state, tenant_id).await?;
    Ok(Json(SyncStatus {
        tenant_id,
        sources: sync::tenant_status(&state.db, tenant_id).await?,
    }))
}

async fn is_suppressed(state: &AppState, tenant_id: Uuid, email: &str) -> ApiResult<bool> {
    let candidate = privacy::SuppressionCandidate::from_email(
        state.config.suppression_secret.expose_secret(),
        email,
    )
    .map_err(anyhow::Error::from)?;
    let rows: Vec<(String,)> = sqlx::query_as("SELECT suppression_hash FROM privacy_suppressions WHERE suppression_hash=$1 AND (scope_type='global' OR (scope_type='tenant' AND scope_value=$2)) AND (expires_at IS NULL OR expires_at > now())")
        .bind(&candidate.suppression_hash).bind(tenant_id.to_string()).fetch_all(&state.db).await?;
    Ok(rows
        .iter()
        .any(|r| privacy::constant_time_eq(&r.0, &candidate.suppression_hash)))
}

#[derive(FromRow)]
struct TenantRow {
    id: Uuid,
    slug: String,
    display_name: String,
    microsoft_tenant_id: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}
impl From<TenantRow> for Tenant {
    fn from(r: TenantRow) -> Self {
        Self {
            id: r.id,
            slug: r.slug,
            display_name: r.display_name,
            microsoft_tenant_id: r.microsoft_tenant_id,
            created_at: r.created_at,
            updated_at: r.updated_at,
        }
    }
}
#[derive(FromRow)]
pub(crate) struct ContactRow {
    pub id: Uuid,
    pub tenant_id: Uuid,
    pub source: String,
    pub source_object_id: String,
    pub display_name: Option<String>,
    pub given_name: Option<String>,
    pub surname: Option<String>,
    pub email: Option<String>,
    pub user_principal_name: Option<String>,
    pub business_phone: Option<String>,
    pub mobile_phone: Option<String>,
    pub job_title: Option<String>,
    pub department: Option<String>,
    pub company_name: Option<String>,
    pub office_location: Option<String>,
    pub etag: Option<String>,
    pub is_deleted: bool,
    pub is_suppressed: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub last_seen_at: Option<DateTime<Utc>>,
}
impl From<ContactRow> for Contact {
    fn from(r: ContactRow) -> Self {
        Self {
            id: r.id,
            tenant_id: r.tenant_id,
            source: r.source,
            source_object_id: r.source_object_id,
            display_name: r.display_name,
            given_name: r.given_name,
            surname: r.surname,
            email: r.email,
            user_principal_name: r.user_principal_name,
            business_phone: r.business_phone,
            mobile_phone: r.mobile_phone,
            job_title: r.job_title,
            department: r.department,
            company_name: r.company_name,
            office_location: r.office_location,
            etag: r.etag,
            is_deleted: r.is_deleted,
            is_suppressed: r.is_suppressed,
            created_at: r.created_at,
            updated_at: r.updated_at,
            last_seen_at: r.last_seen_at,
        }
    }
}
#[derive(FromRow)]
struct SuppressionRow {
    id: Uuid,
    scope_type: String,
    scope_value: Option<String>,
    suppression_hash: String,
    reason: Option<String>,
    created_at: DateTime<Utc>,
    expires_at: Option<DateTime<Utc>>,
}
impl From<SuppressionRow> for PrivacySuppression {
    fn from(r: SuppressionRow) -> Self {
        Self {
            id: r.id,
            scope_type: r.scope_type,
            scope_value: r.scope_value,
            suppression_hash: r.suppression_hash,
            reason: r.reason,
            created_at: r.created_at,
            expires_at: r.expires_at,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn microsoft_tenant_id_accepts_guid_and_domain() {
        assert_eq!(
            validate_microsoft_tenant_id(" 72F988BF-86F1-41AF-91AB-2D7CD011DB47 ")
                .ok()
                .flatten()
                .as_deref(),
            Some("72f988bf-86f1-41af-91ab-2d7cd011db47")
        );
        assert_eq!(
            validate_microsoft_tenant_id("Contoso.onmicrosoft.com")
                .ok()
                .flatten()
                .as_deref(),
            Some("contoso.onmicrosoft.com")
        );
        assert!(matches!(validate_microsoft_tenant_id("  "), Ok(None)));
    }

    #[test]
    fn microsoft_tenant_id_rejects_garbage() {
        let too_long = format!("{}.com", "a".repeat(250));
        for bad in [
            "contoso",
            "72f988bf-86f1-41af-91ab-2d7cd011db4",
            "72f988bf-86f1-41af-91ab-2d7cd011db4g",
            "contoso.onmicrosoft.com/oauth2",
            "../common",
            "-bad.example.com",
            "bad-.example.com",
            "a..b",
            "10.0.0.1",
            "con toso.com",
            too_long.as_str(),
        ] {
            assert!(
                validate_microsoft_tenant_id(bad).is_err(),
                "{bad} should be rejected"
            );
        }
    }

    #[test]
    fn display_name_is_trimmed_and_bounded() {
        assert_eq!(
            validate_display_name("  Acme ").ok().as_deref(),
            Some("Acme")
        );
        assert!(validate_display_name("   ").is_err());
        assert!(validate_display_name(&"x".repeat(MAX_DISPLAY_NAME_LEN + 1)).is_err());
        assert!(validate_display_name("a\nb").is_err());
    }

    #[test]
    fn update_tenant_distinguishes_null_from_absent() {
        let absent: UpdateTenant =
            serde_json::from_str(r#"{"display_name":"A"}"#).unwrap_or_else(|e| panic!("{e}"));
        assert!(absent.microsoft_tenant_id.is_none());
        let null: UpdateTenant = serde_json::from_str(r#"{"microsoft_tenant_id":null}"#)
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(null.microsoft_tenant_id, Some(None));
        let set: UpdateTenant = serde_json::from_str(r#"{"microsoft_tenant_id":"contoso.com"}"#)
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(set.microsoft_tenant_id, Some(Some("contoso.com".into())));
        assert!(serde_json::from_str::<UpdateTenant>(r#"{"slug":"x"}"#).is_err());
    }
}

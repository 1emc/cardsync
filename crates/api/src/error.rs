use axum::{
    http::{header::WWW_AUTHENTICATE, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("unauthorized")]
    Unauthorized,
    #[error("unauthorized")]
    UnauthorizedBasic,
    #[error("not found")]
    NotFound,
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("conflict: {0}")]
    Conflict(String),
    /// Failure at Microsoft or in the tenant's Microsoft configuration.
    /// The message is a fixed text from `graph::error`, never upstream content.
    #[error("upstream: {0}")]
    Upstream(String),
    #[error(transparent)]
    Sqlx(#[from] sqlx::Error),
    #[error(transparent)]
    Anyhow(#[from] anyhow::Error),
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        // The WWW-Authenticate challenge is required so that CardDAV clients
        // (e.g. iOS Contacts) actually prompt for credentials on a 401.
        let (status, message, challenge) = match self {
            Self::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                "unauthorized".to_string(),
                Some(HeaderValue::from_static("Bearer")),
            ),
            Self::UnauthorizedBasic => (
                StatusCode::UNAUTHORIZED,
                "unauthorized".to_string(),
                Some(HeaderValue::from_static("Basic realm=\"galcard CardDAV\"")),
            ),
            Self::NotFound => (StatusCode::NOT_FOUND, "not found".to_string(), None),
            // Validation messages are safe to surface and help admins debug bad requests.
            Self::BadRequest(msg) => (StatusCode::BAD_REQUEST, msg, None),
            Self::Conflict(msg) => (StatusCode::CONFLICT, msg, None),
            Self::Upstream(msg) => (StatusCode::BAD_GATEWAY, msg, None),
            // Internal errors stay generic so we never leak SQL or upstream details.
            Self::Sqlx(_) | Self::Anyhow(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal server error".to_string(),
                None,
            ),
        };
        let mut response = (status, Json(json!({ "error": message }))).into_response();
        if let Some(challenge) = challenge {
            response.headers_mut().insert(WWW_AUTHENTICATE, challenge);
        }
        response
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

impl From<graph::error::GraphError> for ApiError {
    fn from(err: graph::error::GraphError) -> Self {
        match err {
            graph::error::GraphError::Other(inner) => Self::Anyhow(inner),
            upstream => Self::Upstream(upstream.user_message()),
        }
    }
}

impl From<crate::sync::SyncError> for ApiError {
    fn from(err: crate::sync::SyncError) -> Self {
        use crate::sync::SyncError;
        match err {
            SyncError::TenantNotFound => Self::NotFound,
            SyncError::NotConfigured => {
                Self::BadRequest("Microsoft Graph credentials are not configured".into())
            }
            SyncError::AlreadyRunning => {
                Self::Conflict("sync already running for this tenant".into())
            }
            SyncError::DirectoryMismatch => Self::Conflict(
                "this tenant is linked to a different Microsoft tenant than MICROSOFT_TENANT_ID; sync refused so no other organization's directory is copied"
                    .into(),
            ),
            SyncError::Graph(e) => e.into(),
            SyncError::Db(e) => Self::Sqlx(e),
            SyncError::Internal(e) => Self::Anyhow(e),
        }
    }
}

/// Translates constraint violations from an INSERT into client errors with a
/// fixed, caller-supplied message: unique violations become `409 Conflict`,
/// foreign-key violations (e.g. an unknown tenant ID) become `404 Not Found`.
/// Everything else stays a generic `500`, so no SQL details are leaked.
pub fn map_insert_error(err: sqlx::Error, conflict_message: &str) -> ApiError {
    match err.as_database_error() {
        Some(db) if db.is_unique_violation() => ApiError::Conflict(conflict_message.to_string()),
        Some(db) if db.is_foreign_key_violation() => ApiError::NotFound,
        _ => ApiError::Sqlx(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_maps_to_409_with_message() {
        let response = ApiError::Conflict("username already exists".into()).into_response();
        assert_eq!(response.status(), StatusCode::CONFLICT);
    }

    #[test]
    fn graph_config_errors_map_to_502_with_actionable_message() {
        let err: ApiError = graph::error::classify_token_error(
            StatusCode::UNAUTHORIZED,
            br#"{"error":"invalid_client","error_codes":[7000215]}"#,
        )
        .into();
        let ApiError::Upstream(msg) = &err else {
            panic!("expected upstream error, got {err:?}");
        };
        assert!(msg.contains("client secret is invalid"));
        assert_eq!(err.into_response().status(), StatusCode::BAD_GATEWAY);
    }

    #[test]
    fn graph_internal_errors_stay_500() {
        let err: ApiError = graph::error::GraphError::Other(anyhow::anyhow!("bad nextLink")).into();
        assert_eq!(
            err.into_response().status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn concurrent_sync_maps_to_409() {
        let err: ApiError = crate::sync::SyncError::AlreadyRunning.into();
        let ApiError::Conflict(msg) = &err else {
            panic!("expected conflict, got {err:?}");
        };
        assert_eq!(msg, "sync already running for this tenant");
        assert_eq!(err.into_response().status(), StatusCode::CONFLICT);
    }

    #[test]
    fn non_database_errors_stay_internal() {
        let err = map_insert_error(sqlx::Error::RowNotFound, "irrelevant");
        assert!(matches!(err, ApiError::Sqlx(_)));
    }
}

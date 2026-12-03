//! Classification of Microsoft identity platform and Graph failures.
//!
//! Admins need to know *why* a sync failed (wrong secret, missing consent,
//! throttling …). This module turns upstream responses into a small set of
//! categories with fixed, safe messages. Response bodies from Microsoft are
//! never passed through: only the numeric AADSTS error code is extracted.

use reqwest::StatusCode;
use serde::Deserialize;

/// Why Microsoft refused to issue an access token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignInFailure {
    InvalidClientSecret,
    ClientSecretExpired,
    ApplicationNotFound,
    InvalidApplicationId,
    ServicePrincipalMissing,
    TenantNotFound,
    ConditionalAccessBlocked,
    Other,
}

#[derive(Debug, thiserror::Error)]
pub enum GraphError {
    /// The token endpoint rejected the client credentials.
    #[error("microsoft sign-in rejected ({reason:?}, AADSTS{code:?})")]
    SignInRejected {
        reason: SignInFailure,
        code: Option<u32>,
    },
    /// Graph returned 403: the app lacks the required application permission.
    #[error("microsoft graph denied access")]
    AccessDenied,
    /// Graph returned 401 for an issued token.
    #[error("microsoft graph rejected the access token")]
    TokenRejected,
    /// Still throttled (429) after all retries.
    #[error("microsoft graph throttled the requests")]
    Throttled,
    /// Network failure, timeout or 5xx after all retries.
    #[error("microsoft service unavailable")]
    Unavailable,
    /// Anything unexpected (malformed response, invalid nextLink …): internal.
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

#[derive(Deserialize)]
struct TokenErrorBody {
    #[serde(default)]
    error_codes: Vec<u32>,
}

/// Maps a known AADSTS error code to a failure reason.
#[must_use]
pub fn sign_in_failure_for_code(code: u32) -> SignInFailure {
    match code {
        7_000_215 => SignInFailure::InvalidClientSecret,
        7_000_222 => SignInFailure::ClientSecretExpired,
        700_016 => SignInFailure::ApplicationNotFound,
        700_038 => SignInFailure::InvalidApplicationId,
        7_000_229 => SignInFailure::ServicePrincipalMissing,
        90_002 | 900_023 => SignInFailure::TenantNotFound,
        53_003 => SignInFailure::ConditionalAccessBlocked,
        _ => SignInFailure::Other,
    }
}

/// Classifies a non-success response from the token endpoint.
#[must_use]
pub fn classify_token_error(status: StatusCode, body: &[u8]) -> GraphError {
    if status == StatusCode::TOO_MANY_REQUESTS {
        return GraphError::Throttled;
    }
    if status.is_server_error() {
        return GraphError::Unavailable;
    }
    let code = serde_json::from_slice::<TokenErrorBody>(body)
        .ok()
        .and_then(|b| b.error_codes.first().copied());
    GraphError::SignInRejected {
        reason: code.map_or(SignInFailure::Other, sign_in_failure_for_code),
        code,
    }
}

/// Classifies a non-success, non-retryable response from Graph.
#[must_use]
pub fn classify_graph_status(status: StatusCode) -> GraphError {
    match status {
        StatusCode::FORBIDDEN => GraphError::AccessDenied,
        StatusCode::UNAUTHORIZED => GraphError::TokenRejected,
        StatusCode::TOO_MANY_REQUESTS => GraphError::Throttled,
        s if s.is_server_error() => GraphError::Unavailable,
        s => GraphError::Other(anyhow::anyhow!("graph users returned {s}")),
    }
}

impl GraphError {
    /// `true` for errors whose cause lies at Microsoft or in the tenant's
    /// configuration (reported to the admin), `false` for internal errors.
    #[must_use]
    pub fn is_upstream(&self) -> bool {
        !matches!(self, Self::Other(_))
    }

    /// Stable identifier for logs and metrics (no personal data).
    #[must_use]
    pub fn log_code(&self) -> &'static str {
        match self {
            Self::SignInRejected { reason, .. } => match reason {
                SignInFailure::InvalidClientSecret => "signin_invalid_client_secret",
                SignInFailure::ClientSecretExpired => "signin_client_secret_expired",
                SignInFailure::ApplicationNotFound => "signin_application_not_found",
                SignInFailure::InvalidApplicationId => "signin_invalid_application_id",
                SignInFailure::ServicePrincipalMissing => "signin_service_principal_missing",
                SignInFailure::TenantNotFound => "signin_tenant_not_found",
                SignInFailure::ConditionalAccessBlocked => "signin_conditional_access_blocked",
                SignInFailure::Other => "signin_rejected",
            },
            Self::AccessDenied => "graph_access_denied",
            Self::TokenRejected => "graph_token_rejected",
            Self::Throttled => "graph_throttled",
            Self::Unavailable => "graph_unavailable",
            Self::Other(_) => "graph_internal_error",
        }
    }

    /// AADSTS error code, if Microsoft provided one.
    #[must_use]
    pub fn aadsts_code(&self) -> Option<u32> {
        match self {
            Self::SignInRejected { code, .. } => *code,
            _ => None,
        }
    }

    /// Fixed, actionable message that is safe to return to API clients.
    #[must_use]
    pub fn user_message(&self) -> String {
        let text = match self {
            Self::SignInRejected { reason, .. } => match reason {
                SignInFailure::InvalidClientSecret => "Microsoft sign-in failed: the client secret is invalid. Use the secret value (not the secret ID) in MICROSOFT_CLIENT_SECRET.",
                SignInFailure::ClientSecretExpired => "Microsoft sign-in failed: the client secret has expired. Create a new secret in the app registration and update MICROSOFT_CLIENT_SECRET.",
                SignInFailure::ApplicationNotFound => "Microsoft sign-in failed: the application was not found in this tenant. Check MICROSOFT_CLIENT_ID and MICROSOFT_TENANT_ID.",
                SignInFailure::InvalidApplicationId => "Microsoft sign-in failed: MICROSOFT_CLIENT_ID is not a valid application ID.",
                SignInFailure::ServicePrincipalMissing => "Microsoft sign-in failed: the application is not set up in this tenant. Grant admin consent for the app registration.",
                SignInFailure::TenantNotFound => "Microsoft sign-in failed: the tenant was not found. Check MICROSOFT_TENANT_ID.",
                SignInFailure::ConditionalAccessBlocked => "Microsoft sign-in failed: blocked by a Conditional Access policy in the tenant.",
                SignInFailure::Other => "Microsoft sign-in failed. Check MICROSOFT_TENANT_ID, MICROSOFT_CLIENT_ID and MICROSOFT_CLIENT_SECRET.",
            },
            Self::AccessDenied => "Microsoft Graph denied access. Grant the application permission User.Read.All and admin consent in the app registration.",
            Self::TokenRejected => "Microsoft Graph rejected the access token. Check the app registration and admin consent.",
            Self::Throttled => "Microsoft Graph is throttling requests. Try again later.",
            Self::Unavailable => "Microsoft is currently unreachable or unavailable. Try again later.",
            Self::Other(_) => "internal server error",
        };
        match self.aadsts_code() {
            Some(code) => format!("{text} (AADSTS{code})"),
            None => text.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Bodies shaped like real responses from login.microsoftonline.com.
    const INVALID_SECRET: &[u8] = br#"{"error":"invalid_client","error_description":"AADSTS7000215: Invalid client secret provided. Trace ID: x","error_codes":[7000215],"trace_id":"x"}"#;
    const TENANT_NOT_FOUND: &[u8] = br#"{"error":"invalid_request","error_description":"AADSTS90002: Tenant 'contoso-test' not found.","error_codes":[90002]}"#;

    #[test]
    fn invalid_secret_is_recognised() {
        let err = classify_token_error(StatusCode::UNAUTHORIZED, INVALID_SECRET);
        assert!(matches!(
            err,
            GraphError::SignInRejected {
                reason: SignInFailure::InvalidClientSecret,
                code: Some(7_000_215)
            }
        ));
        assert!(err.user_message().ends_with("(AADSTS7000215)"));
        assert_eq!(err.log_code(), "signin_invalid_client_secret");
    }

    #[test]
    fn message_never_echoes_microsoft_description() {
        let err = classify_token_error(StatusCode::BAD_REQUEST, TENANT_NOT_FOUND);
        assert_eq!(err.log_code(), "signin_tenant_not_found");
        assert!(!err.user_message().contains("contoso-test"));
    }

    #[test]
    fn known_codes_map_to_reasons() {
        for (code, reason) in [
            (7_000_222, SignInFailure::ClientSecretExpired),
            (700_016, SignInFailure::ApplicationNotFound),
            (700_038, SignInFailure::InvalidApplicationId),
            (7_000_229, SignInFailure::ServicePrincipalMissing),
            (900_023, SignInFailure::TenantNotFound),
            (53_003, SignInFailure::ConditionalAccessBlocked),
            (12_345, SignInFailure::Other),
        ] {
            assert_eq!(sign_in_failure_for_code(code), reason, "code {code}");
        }
    }

    #[test]
    fn unparseable_token_error_is_generic_sign_in_failure() {
        let err = classify_token_error(StatusCode::BAD_REQUEST, b"<html>oops</html>");
        assert!(matches!(
            err,
            GraphError::SignInRejected {
                reason: SignInFailure::Other,
                code: None
            }
        ));
        assert!(!err.user_message().contains("AADSTS"));
    }

    #[test]
    fn token_endpoint_outages_are_not_sign_in_failures() {
        assert!(matches!(
            classify_token_error(StatusCode::SERVICE_UNAVAILABLE, b""),
            GraphError::Unavailable
        ));
        assert!(matches!(
            classify_token_error(StatusCode::TOO_MANY_REQUESTS, b""),
            GraphError::Throttled
        ));
    }

    #[test]
    fn graph_statuses_are_classified() {
        assert!(matches!(
            classify_graph_status(StatusCode::FORBIDDEN),
            GraphError::AccessDenied
        ));
        assert!(matches!(
            classify_graph_status(StatusCode::UNAUTHORIZED),
            GraphError::TokenRejected
        ));
        assert!(matches!(
            classify_graph_status(StatusCode::BAD_GATEWAY),
            GraphError::Unavailable
        ));
        let other = classify_graph_status(StatusCode::BAD_REQUEST);
        assert!(!other.is_upstream());
        assert_eq!(other.user_message(), "internal server error");
    }
}

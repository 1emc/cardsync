use crate::error::{classify_token_error, GraphError};
use anyhow::Context;
use reqwest::Client;
use serde::Deserialize;

#[derive(Debug, Clone, Copy)]
pub struct ClientCredentials<'a> {
    pub tenant_id: &'a str,
    pub client_id: &'a str,
    pub client_secret: &'a str,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
}

pub async fn acquire_token(
    client: &Client,
    creds: ClientCredentials<'_>,
) -> Result<String, GraphError> {
    let url = format!(
        "https://login.microsoftonline.com/{}/oauth2/v2.0/token",
        creds.tenant_id
    );
    let params = [
        ("client_id", creds.client_id),
        ("client_secret", creds.client_secret),
        ("scope", "https://graph.microsoft.com/.default"),
        ("grant_type", "client_credentials"),
    ];
    let res = client
        .post(url)
        .form(&params)
        .send()
        .await
        .map_err(|_| GraphError::Unavailable)?;
    let status = res.status();
    if !status.is_success() {
        // Only the AADSTS code is read from the body; the description is never
        // logged or returned because it may echo tenant or app identifiers.
        let body = res.bytes().await.unwrap_or_default();
        return Err(classify_token_error(status, &body));
    }
    Ok(res
        .json::<TokenResponse>()
        .await
        .context("invalid token response")?
        .access_token)
}

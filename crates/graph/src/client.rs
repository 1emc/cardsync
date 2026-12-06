use crate::error::{classify_graph_status, GraphError};
use crate::models::{GraphOrgContactsResponse, GraphUsersResponse};
use anyhow::{bail, Context};
use reqwest::{Client, StatusCode};
use serde::de::DeserializeOwned;
use std::time::Duration;
use url::Url;

const ORG_CONTACTS_SELECT: &str =
    "id,displayName,givenName,surname,mail,companyName,department,jobTitle,phones,addresses";

const SELECT: &str = "id,displayName,givenName,surname,mail,userPrincipalName,businessPhones,mobilePhone,jobTitle,department,companyName,officeLocation,accountEnabled,userType";

#[derive(Clone)]
pub struct GraphClient {
    http: Client,
}
impl GraphClient {
    pub fn new() -> anyhow::Result<Self> {
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .build()
            .context("failed to build graph HTTP client")?;
        Ok(Self { http })
    }

    pub fn http(&self) -> &Client {
        &self.http
    }
    pub async fn users_full_sync(
        &self,
        access_token: &str,
    ) -> Result<Vec<crate::models::GraphUser>, GraphError> {
        // Privacy: Photos are intentionally not synced in the MVP.
        let mut users = Vec::new();
        self.fetch_all_pages(
            access_token,
            "https://graph.microsoft.com/v1.0/users",
            SELECT,
            |page: GraphUsersResponse| {
                users.extend(page.value.into_iter().filter(|u| u.is_syncable()));
                page.next_link
            },
        )
        .await?;
        Ok(users)
    }

    /// Organizational contacts (`GET /contacts`), e.g. Exchange Online mail
    /// contacts. Needs the application permission `OrgContact.Read.All`.
    ///
    /// # Errors
    /// [`GraphError::AccessDenied`] if that permission is missing; otherwise the
    /// same errors as [`Self::users_full_sync`].
    pub async fn org_contacts_full_sync(
        &self,
        access_token: &str,
    ) -> Result<Vec<crate::models::GraphOrgContact>, GraphError> {
        let mut contacts = Vec::new();
        self.fetch_all_pages(
            access_token,
            "https://graph.microsoft.com/v1.0/contacts",
            ORG_CONTACTS_SELECT,
            |page: GraphOrgContactsResponse| {
                contacts.extend(
                    page.value
                        .into_iter()
                        .filter(crate::models::GraphOrgContact::is_syncable),
                );
                page.next_link
            },
        )
        .await?;
        Ok(contacts)
    }

    /// Pages through a Graph collection. `on_page` consumes one page and
    /// returns its `@odata.nextLink`. Throttling and server errors are retried
    /// with backoff; the next link must point to graph.microsoft.com.
    async fn fetch_all_pages<P, F>(
        &self,
        access_token: &str,
        first_url: &str,
        select: &str,
        mut on_page: F,
    ) -> Result<(), GraphError>
    where
        P: DeserializeOwned,
        F: FnMut(P) -> Option<String>,
    {
        let mut url = first_url.to_string();
        let mut attempts = 0u8;
        loop {
            let req = if url.contains('?') {
                self.http.get(&url)
            } else {
                self.http.get(&url).query(&[("$select", select)])
            };
            let res = req
                .bearer_auth(access_token)
                .send()
                .await
                .map_err(|_| GraphError::Unavailable)?;
            if res.status() == StatusCode::TOO_MANY_REQUESTS || res.status().is_server_error() {
                if attempts >= 3 {
                    return Err(classify_graph_status(res.status()));
                }
                let wait = res
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(2u64.pow(attempts as u32));
                tokio::time::sleep(Duration::from_secs(wait.min(30))).await;
                attempts += 1;
                continue;
            }
            if !res.status().is_success() {
                return Err(classify_graph_status(res.status()));
            }
            attempts = 0;
            let page: P = res.json().await.context("invalid graph response")?;
            if let Some(next) = on_page(page) {
                validate_graph_next_link(&next)?;
                url = next;
            } else {
                break;
            }
        }
        Ok(())
    }
}

fn validate_graph_next_link(next_link: &str) -> anyhow::Result<()> {
    let parsed = Url::parse(next_link).context("invalid Graph nextLink URL")?;
    if parsed.scheme() != "https" {
        bail!("Graph nextLink must use HTTPS");
    }
    let Some(host) = parsed.host_str() else {
        bail!("Graph nextLink must include a host");
    };
    if host != "graph.microsoft.com" {
        bail!("Graph nextLink host is not allowed: {host}");
    }
    Ok(())
}

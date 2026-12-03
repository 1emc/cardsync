use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GraphUsersResponse {
    pub value: Vec<GraphUser>,
    #[serde(rename = "@odata.nextLink")]
    pub next_link: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GraphUser {
    pub id: String,
    #[serde(rename = "displayName")]
    pub display_name: Option<String>,
    #[serde(rename = "givenName")]
    pub given_name: Option<String>,
    pub surname: Option<String>,
    pub mail: Option<String>,
    #[serde(rename = "userPrincipalName")]
    pub user_principal_name: Option<String>,
    #[serde(rename = "businessPhones", default)]
    pub business_phones: Vec<String>,
    #[serde(rename = "mobilePhone")]
    pub mobile_phone: Option<String>,
    #[serde(rename = "jobTitle")]
    pub job_title: Option<String>,
    pub department: Option<String>,
    #[serde(rename = "companyName")]
    pub company_name: Option<String>,
    #[serde(rename = "officeLocation")]
    pub office_location: Option<String>,
    #[serde(rename = "accountEnabled")]
    pub account_enabled: Option<bool>,
    /// `Member` or `Guest` (B2B). Missing for some service accounts.
    #[serde(rename = "userType", default)]
    pub user_type: Option<String>,
}

impl GraphUser {
    /// Guest (B2B) accounts are never synced into the address book.
    /// Users without a `userType` are treated as members.
    #[must_use]
    pub fn is_guest(&self) -> bool {
        self.user_type
            .as_deref()
            .is_some_and(|t| t.trim().eq_ignore_ascii_case("guest"))
    }

    pub fn is_syncable(&self) -> bool {
        self.account_enabled.unwrap_or(false)
            && !self.is_guest()
            && (self.mail.as_deref().is_some_and(|v| !v.is_empty())
                || self
                    .user_principal_name
                    .as_deref()
                    .is_some_and(|v| !v.is_empty()))
            && (self.display_name.as_deref().is_some_and(|v| !v.is_empty())
                || self.mail.as_deref().is_some_and(|v| !v.is_empty()))
    }
}

#[cfg(test)]
mod tests {
    use super::GraphUser;

    fn user(json: &str) -> GraphUser {
        match serde_json::from_str(json) {
            Ok(u) => u,
            Err(e) => panic!("invalid test fixture: {e}"),
        }
    }

    const BASE: &str =
        r#""id":"1","displayName":"Erika Muster","mail":"erika@example.org","accountEnabled":true"#;

    #[test]
    fn member_is_syncable() {
        assert!(user(&format!(r#"{{{BASE},"userType":"Member"}}"#)).is_syncable());
    }

    #[test]
    fn missing_user_type_is_syncable() {
        let u = user(&format!("{{{BASE}}}"));
        assert!(u.user_type.is_none());
        assert!(u.is_syncable());
    }

    #[test]
    fn null_user_type_is_syncable() {
        assert!(user(&format!(r#"{{{BASE},"userType":null}}"#)).is_syncable());
    }

    #[test]
    fn guest_is_not_syncable() {
        let u = user(&format!(r#"{{{BASE},"userType":"Guest"}}"#));
        assert!(u.is_guest());
        assert!(!u.is_syncable());
    }

    #[test]
    fn guest_check_is_case_insensitive() {
        for t in ["guest", "GUEST", "gUeSt"] {
            let u = user(&format!(r#"{{{BASE},"userType":"{t}"}}"#));
            assert!(!u.is_syncable(), "userType {t} must not be synced");
        }
    }

    #[test]
    fn disabled_member_is_not_syncable() {
        let u = user(
            r#"{"id":"1","displayName":"Erika Muster","mail":"erika@example.org","accountEnabled":false,"userType":"Member"}"#,
        );
        assert!(!u.is_syncable());
    }
}

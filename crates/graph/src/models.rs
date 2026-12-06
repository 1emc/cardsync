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

/// One page of `GET /contacts` (organizational contacts).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GraphOrgContactsResponse {
    pub value: Vec<GraphOrgContact>,
    #[serde(rename = "@odata.nextLink")]
    pub next_link: Option<String>,
}

/// An organizational contact (`orgContact`), e.g. a mail contact created in
/// Exchange Online. Only the fields galcard delivers are requested.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GraphOrgContact {
    pub id: String,
    #[serde(rename = "displayName")]
    pub display_name: Option<String>,
    #[serde(rename = "givenName")]
    pub given_name: Option<String>,
    pub surname: Option<String>,
    pub mail: Option<String>,
    #[serde(rename = "companyName")]
    pub company_name: Option<String>,
    pub department: Option<String>,
    #[serde(rename = "jobTitle")]
    pub job_title: Option<String>,
    #[serde(default)]
    pub phones: Vec<GraphPhone>,
    #[serde(default)]
    pub addresses: Vec<GraphPhysicalOfficeAddress>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GraphPhone {
    pub number: Option<String>,
    /// `business`, `mobile`, `home`, `businessFax`, …
    #[serde(rename = "type")]
    pub kind: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GraphPhysicalOfficeAddress {
    #[serde(rename = "officeLocation")]
    pub office_location: Option<String>,
}

fn non_empty(v: Option<&str>) -> bool {
    v.is_some_and(|v| !v.trim().is_empty())
}

impl GraphOrgContact {
    /// A contact needs at least a name or an e-mail address to be useful.
    #[must_use]
    pub fn is_syncable(&self) -> bool {
        non_empty(self.display_name.as_deref())
            || non_empty(self.given_name.as_deref())
            || non_empty(self.surname.as_deref())
            || non_empty(self.mail.as_deref())
    }

    fn phone(&self, kind: &str) -> Option<String> {
        self.phones
            .iter()
            .filter(|p| {
                p.kind
                    .as_deref()
                    .is_some_and(|k| k.eq_ignore_ascii_case(kind))
            })
            .find_map(|p| p.number.clone().filter(|n| !n.trim().is_empty()))
    }

    /// Maps the contact onto the fields galcard stores for every directory
    /// entry. Contacts have no sign-in name, so `user_principal_name` is empty.
    #[must_use]
    pub fn into_directory_entry(self) -> GraphUser {
        let business = self.phone("business");
        let mobile = self.phone("mobile");
        let office = self
            .addresses
            .iter()
            .find_map(|a| a.office_location.clone().filter(|v| !v.trim().is_empty()));
        GraphUser {
            id: self.id,
            display_name: self.display_name,
            given_name: self.given_name,
            surname: self.surname,
            mail: self.mail,
            user_principal_name: None,
            business_phones: business.into_iter().collect(),
            mobile_phone: mobile,
            job_title: self.job_title,
            department: self.department,
            company_name: self.company_name,
            office_location: office,
            account_enabled: Some(true),
            user_type: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{GraphOrgContact, GraphUser};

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

    fn org_contact(json: &str) -> GraphOrgContact {
        match serde_json::from_str(json) {
            Ok(c) => c,
            Err(e) => panic!("invalid test fixture: {e}"),
        }
    }

    #[test]
    fn org_contact_maps_phones_and_office() {
        let c = org_contact(
            r#"{"id":"c1","displayName":"Max Extern","mail":"max@partner.example","companyName":"Partner AG",
                "phones":[{"number":"+49 30 1","type":"businessFax"},{"number":"+49 30 2","type":"business"},{"number":"+49 170 3","type":"mobile"},{"number":null,"type":"home"}],
                "addresses":[{"officeLocation":null},{"officeLocation":"Haus 2"}]}"#,
        );
        assert!(c.is_syncable());
        let u = c.into_directory_entry();
        assert_eq!(u.business_phones, vec!["+49 30 2".to_string()]);
        assert_eq!(u.mobile_phone.as_deref(), Some("+49 170 3"));
        assert_eq!(u.office_location.as_deref(), Some("Haus 2"));
        assert_eq!(u.company_name.as_deref(), Some("Partner AG"));
        assert!(u.user_principal_name.is_none());
    }

    #[test]
    fn org_contact_without_phones_or_addresses_parses() {
        let c = org_contact(r#"{"id":"c2","displayName":"Nur Name"}"#);
        assert!(c.is_syncable());
        let u = c.into_directory_entry();
        assert!(u.business_phones.is_empty());
        assert!(u.mobile_phone.is_none());
    }

    #[test]
    fn org_contact_without_name_and_mail_is_skipped() {
        let c = org_contact(r#"{"id":"c3","displayName":"  ","mail":""}"#);
        assert!(!c.is_syncable());
    }
}

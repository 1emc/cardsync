use chrono::Utc;
use domain::Contact;
use uuid::Uuid;

fn contact() -> Contact {
    Contact {
        id: Uuid::new_v4(),
        tenant_id: Uuid::new_v4(),
        source: "test".into(),
        source_object_id: "1".into(),
        display_name: Some("Max; Mustermann".into()),
        given_name: Some("Max".into()),
        surname: Some("Mustermann".into()),
        email: Some("max@example.com".into()),
        user_principal_name: None,
        business_phone: Some("+49 123".into()),
        mobile_phone: Some("+49 private".into()),
        job_title: Some("IT, Admin".into()),
        department: None,
        company_name: Some("Example GmbH".into()),
        office_location: None,
        etag: None,
        is_deleted: false,
        is_suppressed: false,
        created_at: Utc::now(),
        updated_at: Utc::now(),
        last_seen_at: None,
    }
}

#[test]
fn vcard_contains_work_fields_and_escapes_values() {
    let v = vcard::build_vcard(&contact(), &vcard::VcardOptions::default());
    assert!(v.starts_with("BEGIN:VCARD\r\nVERSION:3.0\r\n"));
    assert!(v.ends_with("END:VCARD\r\n"));
    assert!(v.contains("FN:Max\\; Mustermann\r\n"));
    assert!(v.contains("N:Mustermann;Max;;;\r\n"));
    assert!(v.contains("EMAIL;TYPE=INTERNET,WORK:max@example.com"));
    assert!(v.contains("TEL;TYPE=WORK,VOICE:+49 123"));
    assert!(v.contains("TITLE:IT\\, Admin"));
    assert!(v.contains("ORG:Example GmbH\r\n"));
    assert!(!v.contains("+49 private"));
    assert!(!v.contains("VERSION:4.0"));
}

#[test]
fn mobile_phone_only_when_enabled() {
    let v = vcard::build_vcard(
        &contact(),
        &vcard::VcardOptions {
            include_mobile_phone: true,
        },
    );
    assert!(v.contains("TEL;TYPE=CELL,VOICE:+49 private"));
}

#[test]
fn fn_and_n_are_always_present() {
    let mut c = contact();
    c.display_name = None;
    c.given_name = None;
    c.surname = None;
    c.email = None;
    let v = vcard::build_vcard(&c, &vcard::VcardOptions::default());
    assert!(v.contains("\r\nFN:\r\n"));
    assert!(v.contains("\r\nN:;;;;\r\n"));
}

#[test]
fn text_escaping_follows_rfc_2426() {
    assert_eq!(
        vcard::escape_text("a\\b;c,d\r\ne\nf"),
        "a\\\\b\\;c\\,d\\ne\\nf"
    );
}

#[test]
fn structured_values_escape_each_component() {
    assert_eq!(
        vcard::structured(&["a;b", "c,d", "e\\f", "g\nh", ""]),
        "a\\;b;c\\,d;e\\\\f;g\\nh;"
    );
}

#[test]
fn adr_org_and_n_components_are_escaped_individually() {
    let mut c = contact();
    c.office_location = Some("Haus 4; Raum 2,12\\Nord\nEG".into());
    c.company_name = Some("Example; GmbH".into());
    c.department = Some("IT, Ops".into());
    c.surname = Some("Muster;mann".into());
    let v = vcard::build_vcard(&c, &vcard::VcardOptions::default());
    // Seven ADR components; the office location is the street component.
    assert!(v.contains("ADR;TYPE=WORK:;;Haus 4\\; Raum 2\\,12\\\\Nord\\nEG;;;;\r\n"));
    assert!(v.contains("ORG:Example\\; GmbH;IT\\, Ops\r\n"));
    assert!(v.contains("N:Muster\\;mann;Max;;;\r\n"));
}

#[test]
fn long_lines_are_folded() {
    let mut c = contact();
    c.job_title = Some("x".repeat(200));
    let v = vcard::build_vcard(&c, &vcard::VcardOptions::default());
    assert!(v.split("\r\n").all(|line| line.len() <= 75));
    assert!(v.contains("\r\n x"));
}

#[test]
fn etag_changes_with_update_and_options() {
    let c = contact();
    let base = vcard::contact_etag(&c, &vcard::VcardOptions::default());
    assert_eq!(
        base,
        vcard::etag_for(
            c.id,
            c.updated_at.timestamp_micros(),
            &vcard::VcardOptions::default()
        )
    );
    let mut later = c.clone();
    later.updated_at += chrono::Duration::seconds(1);
    assert_ne!(
        base,
        vcard::contact_etag(&later, &vcard::VcardOptions::default())
    );
    assert_ne!(
        base,
        vcard::contact_etag(
            &c,
            &vcard::VcardOptions {
                include_mobile_phone: true
            }
        )
    );
}

#[test]
fn display_name_fills_n_when_first_and_last_name_are_missing() {
    // Entra service or shared accounts often have only a display name; iOS
    // shows the name from N, so it must not be empty.
    let mut c = contact();
    c.display_name = Some("Service, Konto".into());
    c.given_name = None;
    c.surname = Some("  ".into());
    let v = vcard::build_vcard(&c, &vcard::VcardOptions::default());
    assert!(v.contains("\r\nFN:Service\\, Konto\r\n"));
    assert!(v.contains("\r\nN:Service\\, Konto;;;;\r\n"));
}

#[test]
fn n_keeps_real_names_when_present() {
    let mut c = contact();
    c.given_name = None;
    let v = vcard::build_vcard(&c, &vcard::VcardOptions::default());
    assert!(v.contains("\r\nN:Mustermann;;;;\r\n"));
}

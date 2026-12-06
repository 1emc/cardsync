//! End-to-end test of `CardDAV` discovery and sync against a real `PostgreSQL`.
//!
//! Replays the request sequence the iOS Contacts app sends when an account is
//! added with only host, username and password, then checks change detection,
//! multi-tenant username handling and the read-only guarantees.
//!
//! Skipped unless `GALCARD_TEST_DATABASE_URL` points to a disposable database:
//!
//! ```text
//! GALCARD_TEST_DATABASE_URL=postgres://galcard:galcard@127.0.0.1:55432/galcard \
//!   cargo test -p api ios_discovery_and_sync_flow -- --nocapture
//! ```

use crate::app::{router, AppState, RateLimiter};
use crate::config::{Config, SecretString};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use uuid::Uuid;

struct HttpResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl HttpResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn base64(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Minimal blocking HTTP/1.1 client (`Connection: close`), enough for this test.
fn http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    auth: Option<(&str, &str)>,
    headers: &[(&str, &str)],
    body: &str,
) -> HttpResponse {
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nUser-Agent: iOS/18.0 (22A3354) dataaccessd/1.0\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some((user, pass)) = auth {
        let token = base64(format!("{user}:{pass}").as_bytes());
        req.push_str(&format!("Authorization: Basic {token}\r\n"));
    }
    if !body.is_empty() {
        req.push_str("Content-Type: text/xml; charset=utf-8\r\n");
    }
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream.write_all(req.as_bytes()).expect("write");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read");
    let raw = String::from_utf8(raw).expect("utf8 response");
    let (head, body) = raw.split_once("\r\n\r\n").expect("header end");
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .and_then(|s| s.parse().ok())
        .expect("status line");
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect::<Vec<_>>();
    let chunked = headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("transfer-encoding") && v.eq_ignore_ascii_case("chunked")
    });
    let body = if chunked {
        dechunk(body)
    } else {
        body.to_string()
    };
    HttpResponse {
        status,
        headers,
        body,
    }
}

fn dechunk(mut s: &str) -> String {
    let mut out = String::new();
    while let Some((size, rest)) = s.split_once("\r\n") {
        let n = usize::from_str_radix(size.trim(), 16).expect("chunk size");
        if n == 0 {
            break;
        }
        out.push_str(&rest[..n]);
        s = &rest[n + 2..];
    }
    out
}

/// All texts between `open` and `close`.
fn all_between<'a>(s: &'a str, open: &str, close: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(start) = rest.find(open) {
        let after = &rest[start + open.len()..];
        let Some(end) = after.find(close) else { break };
        out.push(&after[..end]);
        rest = &after[end + close.len()..];
    }
    out
}

/// The single `<D:response>` block whose href equals `href`.
fn response_for<'a>(body: &'a str, href: &str) -> &'a str {
    all_between(body, "<D:response>", "</D:response>")
        .into_iter()
        .find(|r| r.contains(&format!("<D:href>{href}</D:href>")))
        .unwrap_or_else(|| panic!("no response for {href} in {body}"))
}

const PROPFIND_PRINCIPAL: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<A:propfind xmlns:A="DAV:">
  <A:prop>
    <A:current-user-principal/>
    <A:principal-URL/>
    <A:resourcetype/>
  </A:prop>
</A:propfind>"#;

const PROPFIND_HOME_SET: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<A:propfind xmlns:A="DAV:" xmlns:B="urn:ietf:params:xml:ns:carddav" xmlns:C="http://calendarserver.org/ns/">
  <A:prop>
    <B:addressbook-home-set/>
    <B:directory-gateway/>
    <A:displayname/>
    <C:email-address-set/>
    <A:principal-collection-set/>
    <A:principal-URL/>
    <A:resource-id/>
    <A:supported-report-set/>
  </A:prop>
</A:propfind>"#;

const PROPFIND_HOME_LIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<A:propfind xmlns:A="DAV:" xmlns:B="urn:ietf:params:xml:ns:carddav" xmlns:C="http://calendarserver.org/ns/" xmlns:D="http://me.com/_namespace/">
  <A:prop>
    <A:current-user-privilege-set/>
    <A:displayname/>
    <B:max-image-size/>
    <B:max-resource-size/>
    <B:supported-address-data/>
    <D:bulk-requests/>
    <C:getctag/>
    <A:owner/>
    <A:quota-available-bytes/>
    <A:quota-used-bytes/>
    <A:resource-id/>
    <A:resourcetype/>
    <A:supported-report-set/>
    <A:sync-token/>
  </A:prop>
</A:propfind>"#;

const PROPFIND_CTAG: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<A:propfind xmlns:A="DAV:" xmlns:C="http://calendarserver.org/ns/">
  <A:prop><C:getctag/><A:sync-token/></A:prop>
</A:propfind>"#;

const PROPFIND_ETAGS: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<A:propfind xmlns:A="DAV:">
  <A:prop><A:getcontenttype/><A:getetag/><A:resourcetype/></A:prop>
</A:propfind>"#;

fn multiget_body(hrefs: &[String]) -> String {
    let mut body = String::from(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<B:addressbook-multiget xmlns:A="DAV:" xmlns:B="urn:ietf:params:xml:ns:carddav">
  <A:prop><A:getetag/><B:address-data/></A:prop>
"#,
    );
    for h in hrefs {
        body.push_str(&format!("  <A:href>{h}</A:href>\n"));
    }
    body.push_str("</B:addressbook-multiget>");
    body
}

async fn insert_contact(
    db: &sqlx::PgPool,
    tenant_id: Uuid,
    name: &str,
    suppressed: bool,
    deleted: bool,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO contacts (id, tenant_id, source, source_object_id, display_name, email, business_phone, is_suppressed, is_deleted) VALUES ($1,$2,'test',$3,$4,$5,'+49 30 1234',$6,$7)")
        .bind(id)
        .bind(tenant_id)
        .bind(id.to_string())
        .bind(name)
        .bind(format!("{}@example.invalid", name.to_lowercase().replace(' ', ".")))
        .bind(suppressed)
        .bind(deleted)
        .execute(db)
        .await
        .expect("insert contact");
    id
}

async fn insert_user(db: &sqlx::PgPool, tenant_id: Uuid, username: &str, password: &str) -> Uuid {
    let id = Uuid::new_v4();
    let hash = carddav::auth::hash_password(password).expect("hash");
    sqlx::query("INSERT INTO carddav_users (id, tenant_id, username, password_hash, addressbook_slug) VALUES ($1,$2,$3,$4,'default')")
        .bind(id)
        .bind(tenant_id)
        .bind(username)
        .bind(hash)
        .execute(db)
        .await
        .expect("insert user");
    id
}

async fn insert_tenant(db: &sqlx::PgPool, slug: &str, name: &str) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO tenants (id, slug, display_name) VALUES ($1,$2,$3)")
        .bind(id)
        .bind(slug)
        .bind(name)
        .execute(db)
        .await
        .expect("insert tenant");
    id
}

#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)]
async fn ios_discovery_and_sync_flow() {
    let Ok(database_url) = std::env::var("GALCARD_TEST_DATABASE_URL") else {
        eprintln!("skipping: GALCARD_TEST_DATABASE_URL is not set");
        return;
    };
    let db = sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&database_url)
        .await
        .expect("connect db");
    sqlx::migrate!("../../migrations")
        .run(&db)
        .await
        .expect("migrate");

    // Unique names so the test can run repeatedly against the same database.
    let run = &Uuid::new_v4().simple().to_string()[..8];
    let slug_a = format!("e2e-{run}-a");
    let slug_b = format!("e2e-{run}-b");
    let tenant_a = insert_tenant(&db, &slug_a, "Demo GmbH").await;
    let tenant_b = insert_tenant(&db, &slug_b, "Other AG").await;
    let user = format!("iphone-{run}");
    let shared = format!("shared-{run}");
    let pw = "correct-horse-battery-staple";
    let user_id = insert_user(&db, tenant_a, &user, pw).await;
    insert_user(&db, tenant_a, &shared, pw).await;
    insert_user(&db, tenant_b, &shared, pw).await;

    let max = insert_contact(&db, tenant_a, "Max Mustermann", false, false).await;
    let erika = insert_contact(&db, tenant_a, "Erika Musterfrau", false, false).await;
    let hidden = insert_contact(&db, tenant_a, "Hidden Person", true, false).await;
    let gone = insert_contact(&db, tenant_a, "Gone Person", false, true).await;
    let foreign = insert_contact(&db, tenant_b, "Foreign Person", false, false).await;

    let config = Config {
        bind_addr: "127.0.0.1:0".parse().expect("addr"),
        public_base_url: "http://localhost".into(),
        database_url,
        admin_api_token: SecretString::new("x".repeat(32)),
        suppression_secret: SecretString::new("y".repeat(32)),
        microsoft_tenant_id: None,
        microsoft_client_id: None,
        microsoft_client_secret: None,
        sync_interval: None,
    };
    let state = AppState {
        db: db.clone(),
        config: Arc::new(config),
        graph: graph::client::GraphClient::new().expect("graph client"),
        rate_limiter: Arc::new(RateLimiter::new()),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move { axum::serve(listener, router(state)).await });

    let (user_c, shared_c) = (user.clone(), shared.clone());
    let (home_slug, foreign_slug) = (slug_a.clone(), slug_b.clone());
    let addressbook = format!("/carddav/{slug_a}/default/");
    let ab = addressbook.clone();

    let ctag_before = tokio::task::spawn_blocking(move || {
        let auth = Some((user_c.as_str(), pw));
        let d0 = [("Depth", "0")];
        let d1 = [("Depth", "1")];

        // 1. Well-known discovery without credentials -> redirect to the CardDAV root.
        let r = http(addr, "PROPFIND", "/.well-known/carddav", None, &d0, PROPFIND_PRINCIPAL);
        assert_eq!(r.status, 301);
        assert_eq!(r.header("Location"), Some("/carddav/"));
        let r = http(addr, "PROPFIND", "/", None, &d0, PROPFIND_PRINCIPAL);
        assert_eq!(r.status, 301);

        // 2. Root without credentials -> Basic challenge.
        let r = http(addr, "PROPFIND", "/carddav/", None, &d0, PROPFIND_PRINCIPAL);
        assert_eq!(r.status, 401);
        assert_eq!(
            r.header("WWW-Authenticate"),
            Some("Basic realm=\"galcard CardDAV\"")
        );

        // 3. OPTIONS on the root.
        let r = http(addr, "OPTIONS", "/carddav/", None, &[], "");
        assert_eq!(r.status, 204);
        assert!(r.header("DAV").unwrap_or_default().contains("addressbook"));

        // 4. Root with credentials -> current-user-principal.
        let r = http(addr, "PROPFIND", "/carddav/", auth, &d0, PROPFIND_PRINCIPAL);
        assert_eq!(r.status, 207, "{}", r.body);
        assert!(r.header("Content-Type").unwrap_or_default().contains("xml"));
        let principal = format!("/carddav/_principals/{user_id}/");
        assert!(r.body.contains(&format!(
            "<D:current-user-principal><D:href>{principal}</D:href></D:current-user-principal>"
        )));
        assert!(r.body.contains("<D:resourcetype><D:collection/></D:resourcetype>"));
        // principal-URL is a principal property; on the root it is reported as 404.
        assert!(r.body.contains("<D:principal-URL/></D:prop><D:status>HTTP/1.1 404 Not Found"));

        // 5. Principal -> addressbook-home-set, unknown props as 404.
        let r = http(addr, "PROPFIND", &principal, auth, &d0, PROPFIND_HOME_SET);
        assert_eq!(r.status, 207, "{}", r.body);
        let home = format!("/carddav/{home_slug}/");
        assert!(r.body.contains(&format!(
            "<C:addressbook-home-set><D:href>{home}</D:href></C:addressbook-home-set>"
        )));
        assert!(r.body.contains(&format!(
            "<D:principal-URL><D:href>{principal}</D:href></D:principal-URL>"
        )));
        assert!(r.body.contains("HTTP/1.1 200 OK"));
        assert!(r.body.contains("<CS:email-address-set/>"));
        assert!(r.body.contains("HTTP/1.1 404 Not Found"));

        // 6. Home, Depth 1 -> lists the address book with its type and ctag.
        let r = http(addr, "PROPFIND", &home, auth, &d1, PROPFIND_HOME_LIST);
        assert_eq!(r.status, 207, "{}", r.body);
        let ab_resp = response_for(&r.body, &ab);
        assert!(ab_resp.contains("<D:resourcetype><D:collection/><C:addressbook/></D:resourcetype>"));
        assert!(ab_resp.contains("<D:displayname>Demo GmbH</D:displayname>"));
        assert!(ab_resp.contains("<C:addressbook-multiget/>"));
        assert!(ab_resp.contains("<C:addressbook-query/>"));
        assert!(ab_resp.contains(r#"<C:address-data-type content-type="text/vcard" version="3.0"/>"#));
        assert!(!ab_resp.contains("sync-collection"));
        assert!(ab_resp.contains("<D:privilege><D:read/></D:privilege>"));
        assert!(!ab_resp.contains("<D:write"));
        assert!(ab_resp.contains("<D:sync-token/>")); // in the 404 propstat
        let home_ctag = all_between(ab_resp, "<CS:getctag>", "</CS:getctag>")[0].to_string();

        // 7. Address book, Depth 0 -> getctag.
        let r = http(addr, "PROPFIND", &ab, auth, &d0, PROPFIND_CTAG);
        assert_eq!(r.status, 207, "{}", r.body);
        let ctag = all_between(&r.body, "<CS:getctag>", "</CS:getctag>")[0].to_string();
        assert_eq!(ctag, home_ctag);
        assert_eq!(all_between(&r.body, "<D:response>", "</D:response>").len(), 1);

        // 8. Address book, Depth 1 -> etags of all delivered contacts only.
        let r = http(addr, "PROPFIND", &ab, auth, &d1, PROPFIND_ETAGS);
        assert_eq!(r.status, 207, "{}", r.body);
        let hrefs = all_between(&r.body, "<D:href>", "</D:href>");
        assert_eq!(hrefs.len(), 3, "{}", r.body);
        let max_href = format!("{ab}{max}.vcf");
        let erika_href = format!("{ab}{erika}.vcf");
        assert!(hrefs.contains(&max_href.as_str()));
        assert!(hrefs.contains(&erika_href.as_str()));
        assert!(!r.body.contains(&hidden.to_string()));
        assert!(!r.body.contains(&gone.to_string()));
        let max_resp = response_for(&r.body, &max_href);
        assert!(max_resp.contains("<D:getetag>&quot;"));
        assert!(max_resp.contains("<D:getcontenttype>text/vcard; charset=utf-8</D:getcontenttype>"));
        assert!(max_resp.contains("<D:resourcetype/>"));

        // 9. REPORT addressbook-multiget -> only the requested vCards; others 404.
        let unknown = format!("{ab}{}.vcf", Uuid::new_v4());
        let foreign_href = format!("/carddav/{foreign_slug}/default/{foreign}.vcf");
        let hidden_href = format!("{ab}{hidden}.vcf");
        let body = multiget_body(&[
            max_href.clone(),
            format!("http://{addr}{erika_href}"),
            unknown.clone(),
            foreign_href.clone(),
            hidden_href.clone(),
        ]);
        let r = http(addr, "REPORT", &ab, auth, &d1, &body);
        assert_eq!(r.status, 207, "{}", r.body);
        let max_resp = response_for(&r.body, &max_href);
        assert!(max_resp.contains("<C:address-data>BEGIN:VCARD"));
        assert!(max_resp.contains("FN:Max Mustermann"));
        assert!(max_resp.contains("VERSION:3.0"));
        // Only a display name: it goes into N so iOS shows a name (#55).
        assert!(max_resp.contains("N:Max Mustermann;;;;"));
        assert!(max_resp.contains("<D:getetag>"));
        assert!(response_for(&r.body, &format!("http://{addr}{erika_href}"))
            .contains("FN:Erika Musterfrau"));
        for h in [&unknown, &foreign_href, &hidden_href] {
            assert!(response_for(&r.body, h).contains("<D:status>HTTP/1.1 404 Not Found</D:status>"));
        }
        assert!(!r.body.contains("Foreign Person"));
        assert!(!r.body.contains("Hidden Person"));
        assert_eq!(r.body.matches("BEGIN:VCARD").count(), 2);

        // 10. REPORT addressbook-query -> all delivered contacts.
        let query = r#"<?xml version="1.0" encoding="UTF-8"?>
<B:addressbook-query xmlns:A="DAV:" xmlns:B="urn:ietf:params:xml:ns:carddav">
  <A:prop><A:getetag/><B:address-data/></A:prop>
</B:addressbook-query>"#;
        let r = http(addr, "REPORT", &ab, auth, &d1, query);
        assert_eq!(r.status, 207, "{}", r.body);
        assert_eq!(r.body.matches("BEGIN:VCARD").count(), 2);

        // A REPORT without body (README quick check) behaves like addressbook-query.
        let r = http(addr, "REPORT", &ab, auth, &[], "");
        assert_eq!(r.status, 207, "{}", r.body);
        assert_eq!(r.body.matches("BEGIN:VCARD").count(), 2);

        // 11. Unsupported REPORT and Depth: infinity.
        let sync = r#"<A:sync-collection xmlns:A="DAV:"><A:sync-token/><A:sync-level>1</A:sync-level><A:prop><A:getetag/></A:prop></A:sync-collection>"#;
        let r = http(addr, "REPORT", &ab, auth, &d1, sync);
        assert_eq!(r.status, 403);
        assert!(r.body.contains("<D:supported-report/>"));
        let r = http(addr, "PROPFIND", &ab, auth, &[("Depth", "infinity")], PROPFIND_CTAG);
        assert_eq!(r.status, 403);
        assert!(r.body.contains("propfind-finite-depth"));

        // 12. GET a vCard.
        let r = http(addr, "GET", &max_href, auth, &[], "");
        assert_eq!(r.status, 200);
        assert!(r.body.starts_with("BEGIN:VCARD"));
        assert!(r.header("ETag").is_some());

        // 13. Read-only: every write method is refused.
        for m in ["PUT", "DELETE", "PROPPATCH", "MKCOL", "MOVE", "COPY", "LOCK", "UNLOCK"] {
            assert_eq!(http(addr, m, &max_href, auth, &[], "").status, 403, "{m}");
            assert_eq!(http(addr, m, &ab, auth, &[], "").status, 403, "{m}");
        }

        // 14. Safety: XXE body, wrong password, other tenant, other principal.
        let xxe = r#"<?xml version="1.0"?><!DOCTYPE a [<!ENTITY x SYSTEM "file:///etc/passwd">]><A:propfind xmlns:A="DAV:"><A:prop>&x;</A:prop></A:propfind>"#;
        assert_eq!(http(addr, "PROPFIND", &ab, auth, &d0, xxe).status, 400);
        let wrong = Some((user_c.as_str(), "wrong-password"));
        assert_eq!(http(addr, "PROPFIND", "/carddav/", wrong, &d0, PROPFIND_PRINCIPAL).status, 401);
        let other_ab = format!("/carddav/{foreign_slug}/default/");
        assert_eq!(http(addr, "PROPFIND", &other_ab, auth, &d0, PROPFIND_CTAG).status, 401);
        let shared_auth = Some((shared_c.as_str(), pw));
        assert_eq!(http(addr, "PROPFIND", &principal, shared_auth, &d0, PROPFIND_HOME_SET).status, 401);

        // 15. Username active in two tenants: root discovery is refused with the
        //     ordinary 401, the full address book URL still works.
        let r = http(addr, "PROPFIND", "/carddav/", shared_auth, &d0, PROPFIND_PRINCIPAL);
        assert_eq!(r.status, 401);
        assert!(!r.body.contains(&home_slug) && !r.body.contains(&foreign_slug));
        let r = http(addr, "PROPFIND", &ab, shared_auth, &d0, PROPFIND_PRINCIPAL);
        assert_eq!(r.status, 207, "{}", r.body);
        let shared_principal = all_between(&r.body, "<D:href>/carddav/_principals/", "</D:href>")[0].to_string();
        let r = http(addr, "PROPFIND", &format!("/carddav/_principals/{shared_principal}"), shared_auth, &d0, PROPFIND_HOME_SET);
        assert_eq!(r.status, 207, "{}", r.body);
        assert!(r.body.contains(&format!("<D:href>/carddav/{home_slug}/</D:href>")));

        ctag
    })
    .await
    .expect("client steps");

    // 16. ctag changes when a contact changes, is suppressed, or is added.
    let ctag_of = |addr: SocketAddr, user: String, ab: String| {
        tokio::task::spawn_blocking(move || {
            let r = http(
                addr,
                "PROPFIND",
                &ab,
                Some((user.as_str(), pw)),
                &[("Depth", "0")],
                PROPFIND_CTAG,
            );
            assert_eq!(r.status, 207);
            all_between(&r.body, "<CS:getctag>", "</CS:getctag>")[0].to_string()
        })
    };
    let same = ctag_of(addr, user.clone(), addressbook.clone())
        .await
        .expect("ctag");
    assert_eq!(same, ctag_before, "ctag must be stable without changes");

    sqlx::query("UPDATE contacts SET updated_at = updated_at + interval '1 second' WHERE id=$1")
        .bind(max)
        .execute(&db)
        .await
        .expect("update");
    let after_update = ctag_of(addr, user.clone(), addressbook.clone())
        .await
        .expect("ctag");
    assert_ne!(after_update, ctag_before);

    sqlx::query("UPDATE contacts SET is_suppressed=true WHERE id=$1")
        .bind(erika)
        .execute(&db)
        .await
        .expect("suppress");
    let after_suppress = ctag_of(addr, user.clone(), addressbook.clone())
        .await
        .expect("ctag");
    assert_ne!(after_suppress, after_update);

    insert_contact(&db, tenant_a, "New Person", false, false).await;
    let after_insert = ctag_of(addr, user.clone(), addressbook.clone())
        .await
        .expect("ctag");
    assert_ne!(after_insert, after_suppress);

    // 17. Password rotation and deactivation apply immediately, although the
    //     previous successful logins are in the verification cache.
    let status_of = |addr: SocketAddr, user: String, password: String, ab: String| {
        tokio::task::spawn_blocking(move || {
            http(
                addr,
                "PROPFIND",
                &ab,
                Some((user.as_str(), password.as_str())),
                &[("Depth", "0")],
                PROPFIND_CTAG,
            )
            .status
        })
    };
    let ok = status_of(addr, user.clone(), pw.into(), addressbook.clone());
    assert_eq!(ok.await.expect("status"), 207);
    let new_pw = "new-password-after-rotation";
    sqlx::query("UPDATE carddav_users SET password_hash=$1 WHERE id=$2")
        .bind(carddav::auth::hash_password(new_pw).expect("hash"))
        .bind(user_id)
        .execute(&db)
        .await
        .expect("rotate");
    let old = status_of(addr, user.clone(), pw.into(), addressbook.clone());
    assert_eq!(
        old.await.expect("status"),
        401,
        "old password after rotation"
    );
    let new = status_of(addr, user.clone(), new_pw.into(), addressbook.clone());
    assert_eq!(new.await.expect("status"), 207);
    sqlx::query("UPDATE carddav_users SET is_active=false WHERE id=$1")
        .bind(user_id)
        .execute(&db)
        .await
        .expect("deactivate");
    let inactive = status_of(addr, user.clone(), new_pw.into(), addressbook.clone());
    assert_eq!(inactive.await.expect("status"), 401, "deactivated user");

    // 18. No listing cap: a tenant with more contacts than one page (and more
    //     than the former 5000 limit) is listed completely, in streamed chunks.
    let slug_big = format!("e2e-{run}-big");
    let tenant_big = insert_tenant(&db, &slug_big, "Big Corp").await;
    let big_user = format!("big-{run}");
    insert_user(&db, tenant_big, &big_user, pw).await;
    let total: usize = 5_321;
    sqlx::query("INSERT INTO contacts (id, tenant_id, source, source_object_id, display_name) SELECT gen_random_uuid(), $1, 'test', 'big-' || g, 'Person ' || g FROM generate_series(1, $2) AS g")
        .bind(tenant_big)
        .bind(i32::try_from(total).expect("count"))
        .execute(&db)
        .await
        .expect("bulk insert");
    insert_contact(&db, tenant_big, "Suppressed Big", true, false).await;
    let big_ab = format!("/carddav/{slug_big}/default/");
    let (bu, bab) = (big_user.clone(), big_ab.clone());
    tokio::task::spawn_blocking(move || {
        let auth = Some((bu.as_str(), pw));
        let r = http(
            addr,
            "PROPFIND",
            &bab,
            auth,
            &[("Depth", "1")],
            PROPFIND_ETAGS,
        );
        assert_eq!(r.status, 207);
        assert!(r.header("Content-Length").is_none(), "listing is streamed");
        assert!(r.body.ends_with("</D:multistatus>"));
        let hrefs = all_between(&r.body, "<D:href>", "</D:href>");
        assert_eq!(hrefs.len(), total + 1);
        let unique: std::collections::HashSet<_> = hrefs.iter().collect();
        assert_eq!(unique.len(), total + 1);
        assert_eq!(r.body.matches("<D:getetag>").count(), total);

        // Multiget of every contact (more hrefs than one page) plus one unknown.
        let mut wanted: Vec<String> = hrefs[1..].iter().map(|h| (*h).to_string()).collect();
        let unknown = format!("{bab}{}.vcf", Uuid::new_v4());
        wanted.insert(250, unknown.clone());
        let r = http(
            addr,
            "REPORT",
            &bab,
            auth,
            &[("Depth", "1")],
            &multiget_body(&wanted),
        );
        assert_eq!(r.status, 207);
        assert_eq!(r.body.matches("BEGIN:VCARD").count(), total);
        let order = all_between(&r.body, "<D:href>", "</D:href>");
        assert_eq!(order, wanted.iter().map(String::as_str).collect::<Vec<_>>());
        assert!(response_for(&r.body, &unknown).contains("404 Not Found"));

        let r = http(addr, "REPORT", &bab, auth, &[("Depth", "1")], "");
        assert_eq!(r.status, 207);
        assert_eq!(r.body.matches("BEGIN:VCARD").count(), total);
        assert!(!r.body.contains("Suppressed Big"));
    })
    .await
    .expect("big listing");

    // Cleanup (cascades to users and contacts).
    sqlx::query("DELETE FROM tenants WHERE id = ANY($1)")
        .bind(vec![tenant_a, tenant_b, tenant_big])
        .execute(&db)
        .await
        .expect("cleanup");
}

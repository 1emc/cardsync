//! HTTP-level tests of the router.
//!
//! The rate-limit test needs no database. The admin API test runs only when
//! `GALCARD_TEST_DATABASE_URL` points to a disposable `PostgreSQL` database:
//!
//! ```text
//! GALCARD_TEST_DATABASE_URL=postgres://galcard:galcard@127.0.0.1:5432/galcard \
//!   cargo test -p api admin_api_basics -- --nocapture
//! ```

use super::rate_limit::RateLimitSettings;
use super::{router, AppState, RateLimiter};
use crate::config::{Config, SecretString};
use sqlx::PgPool;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const ADMIN_TOKEN: &str = "test-admin-token-0123456789abcdef";

struct HttpResponse {
    status: u16,
    head: String,
    body: String,
}

impl HttpResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.head.split("\r\n").skip(1).find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
        })
    }
}

fn state(db: PgPool, database_url: String, limiter: RateLimiter) -> AppState {
    AppState {
        db,
        config: Arc::new(Config {
            bind_addr: "127.0.0.1:0".parse().unwrap_or_else(|e| panic!("{e}")),
            public_base_url: "http://localhost".into(),
            database_url,
            admin_api_token: SecretString::new(ADMIN_TOKEN.into()),
            suppression_secret: SecretString::new("s".repeat(32)),
            microsoft_tenant_id: None,
            microsoft_client_id: None,
            microsoft_client_secret: None,
            sync_interval: None,
        }),
        graph: graph::client::GraphClient::new().unwrap_or_else(|e| panic!("{e}")),
        rate_limiter: Arc::new(limiter),
    }
}

/// Serves the router like `main` does (with peer addresses) on a random port.
async fn serve(state: AppState) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap_or_else(|e| panic!("bind: {e}"));
    let addr = listener
        .local_addr()
        .unwrap_or_else(|e| panic!("addr: {e}"));
    let app = router(state).into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(async move { axum::serve(listener, app).await });
    addr
}

/// Minimal blocking HTTP/1.1 client; JSON body, `Connection: close`.
fn http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: &str,
) -> HttpResponse {
    use std::fmt::Write as _;
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some(token) = token {
        let _ = write!(req, "Authorization: Bearer {token}\r\n");
    }
    req.push_str("\r\n");
    req.push_str(body);
    let mut stream = TcpStream::connect(addr).unwrap_or_else(|e| panic!("connect: {e}"));
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap_or_else(|e| panic!("timeout: {e}"));
    stream
        .write_all(req.as_bytes())
        .unwrap_or_else(|e| panic!("write: {e}"));
    let mut raw = String::new();
    stream
        .read_to_string(&mut raw)
        .unwrap_or_else(|e| panic!("read: {e}"));
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((raw.as_str(), ""));
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("bad status line: {head}"));
    HttpResponse {
        status,
        head: head.to_string(),
        body: body.to_string(),
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f)
        .await
        .unwrap_or_else(|e| panic!("client task: {e}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_logins_are_locked_out_with_retry_after() {
    // Never connected: every request below is rejected before a query runs.
    let url = "postgres://unused:unused@127.0.0.1:1/unused".to_string();
    let db = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy(&url)
        .unwrap_or_else(|e| panic!("{e}"));
    let limiter = RateLimiter::with_settings(RateLimitSettings {
        auth_failure_limit: 3,
        ..RateLimitSettings::default()
    });
    let addr = serve(state(db, url, limiter)).await;

    blocking(move || {
        // Requests without credentials (the normal CardDAV challenge) do not count.
        for _ in 0..5 {
            assert_eq!(http(addr, "GET", "/admin/tenants", None, "").status, 401);
        }
        for _ in 0..3 {
            let r = http(addr, "GET", "/admin/tenants", Some("wrong"), "");
            assert_eq!(r.status, 401);
        }
        // Locked out now, even with the correct token.
        let r = http(addr, "GET", "/admin/tenants", Some(ADMIN_TOKEN), "");
        assert_eq!(r.status, 429, "{}", r.body);
        let retry: u64 = r
            .header("Retry-After")
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| panic!("Retry-After missing: {}", r.head));
        assert!((1..=900).contains(&retry), "Retry-After {retry}");
        // The health check stays reachable.
        assert_eq!(http(addr, "GET", "/health", None, "").status, 200);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn status_page_for_browsers_does_not_affect_carddav() {
    // Unreachable database: the page must say so and answer 503.
    let url = "postgres://unused:unused@127.0.0.1:1/unused".to_string();
    let db = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy(&url)
        .unwrap_or_else(|e| panic!("{e}"));
    let addr = serve(state(db, url, RateLimiter::new())).await;

    blocking(move || {
        let r = http(addr, "GET", "/", None, "");
        assert_eq!(r.status, 503, "{}", r.body);
        assert!(r
            .header("Content-Type")
            .is_some_and(|v| v.starts_with("text/html")));
        assert!(r
            .header("Content-Security-Policy")
            .is_some_and(|v| v.contains("default-src 'none'")));
        assert_eq!(r.header("Cache-Control"), Some("no-store"));
        assert!(r.body.contains("Database not reachable"), "{}", r.body);
        assert!(r.body.contains("<code>localhost</code>"));

        let r = http(addr, "HEAD", "/", None, "");
        assert_eq!(r.status, 503);

        // CardDAV discovery at the host root is unchanged.
        let r = http(addr, "PROPFIND", "/", None, "");
        assert_eq!(r.status, 301);
        assert_eq!(r.header("Location"), Some("/carddav/"));
        assert_eq!(http(addr, "POST", "/", None, "").status, 404);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn admin_api_basics() {
    let Ok(database_url) = std::env::var("GALCARD_TEST_DATABASE_URL") else {
        eprintln!("skipping: GALCARD_TEST_DATABASE_URL is not set");
        return;
    };
    let db = sqlx::postgres::PgPoolOptions::new()
        .max_connections(5)
        .connect(&database_url)
        .await
        .unwrap_or_else(|e| panic!("connect db: {e}"));
    sqlx::migrate!("../../migrations")
        .run(&db)
        .await
        .unwrap_or_else(|e| panic!("migrate: {e}"));
    let addr = serve(state(db, database_url, RateLimiter::new())).await;

    // Unique slug so the test can run repeatedly against the same database.
    let slug = format!("admin-{}", &Uuid::new_v4().simple().to_string()[..8]);
    blocking(move || {
        let tenant = format!(r#"{{"slug":"{slug}","display_name":"Test GmbH"}}"#);
        let token = Some(ADMIN_TOKEN);

        // Unauthenticated and wrong token.
        assert_eq!(http(addr, "GET", "/admin/tenants", None, "").status, 401);
        assert_eq!(
            http(addr, "POST", "/admin/tenants", None, &tenant).status,
            401
        );
        assert_eq!(
            http(addr, "GET", "/admin/tenants", Some("not-the-token"), "").status,
            401
        );

        // Create (the handler currently answers 200 OK; accept 201 too).
        let r = http(addr, "POST", "/admin/tenants", token, &tenant);
        assert!(matches!(r.status, 200 | 201), "{} {}", r.status, r.body);
        assert!(r.body.contains(&slug), "{}", r.body);

        // Duplicate slug.
        let r = http(addr, "POST", "/admin/tenants", token, &tenant);
        assert_eq!(r.status, 409, "{}", r.body);

        // Invalid slug.
        let r = http(
            addr,
            "POST",
            "/admin/tenants",
            token,
            r#"{"slug":"Not Valid","display_name":"x"}"#,
        );
        assert_eq!(r.status, 400, "{}", r.body);

        // Listed.
        let r = http(addr, "GET", "/admin/tenants", token, "");
        assert_eq!(r.status, 200);
        assert!(r.body.contains(&slug));

        // Unknown tenant id.
        let unknown = Uuid::new_v4();
        let r = http(
            addr,
            "POST",
            &format!("/admin/tenants/{unknown}/carddav-users"),
            token,
            r#"{"username":"nobody"}"#,
        );
        assert_eq!(r.status, 404, "{}", r.body);
        let r = http(
            addr,
            "POST",
            &format!(
                "/admin/tenants/{unknown}/carddav-users/{}/rotate-password",
                Uuid::new_v4()
            ),
            token,
            "",
        );
        assert_eq!(r.status, 404, "{}", r.body);
    })
    .await;
}

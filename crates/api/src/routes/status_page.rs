//! Status page for browsers on `GET /` (issue #57).
//!
//! Opening the server address in a browser shows whether the installation
//! basically works, without curl. `CardDAV` clients are not affected: they use
//! `OPTIONS`, `PROPFIND` and `REPORT`, which `/` handles as before.
//!
//! The page is public, so it only shows non-sensitive facts: the service is
//! running, the database answers, whether `PUBLIC_BASE_URL` uses HTTPS, and
//! how to add the account on an iPhone. It never shows tenants, users,
//! contact counts, Microsoft IDs or error details; those stay behind the
//! admin API (and later the admin UI, #28).

use crate::app::AppState;
use axum::{
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    De,
    En,
}

impl Lang {
    /// German if the browser's first preferred language is German, else English.
    #[must_use]
    pub fn from_headers(headers: &HeaderMap) -> Self {
        let first = headers
            .get(header::ACCEPT_LANGUAGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
            .map(|v| {
                v.split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase()
            })
            .unwrap_or_default();
        if first == "de" || first.starts_with("de-") {
            Self::De
        } else {
            Self::En
        }
    }
}

/// What the page reports. Built from server-side facts only.
#[derive(Debug, Clone)]
pub struct Status {
    pub database_ok: bool,
    pub https_configured: bool,
    /// Host name from `PUBLIC_BASE_URL`, shown as the server to enter on the iPhone.
    pub host: String,
}

/// Host part of `PUBLIC_BASE_URL` (without scheme, port is kept, path dropped).
#[must_use]
pub fn host_of(public_base_url: &str) -> String {
    let rest = public_base_url
        .split_once("://")
        .map_or(public_base_url, |(_, rest)| rest);
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    // Drop credentials if someone put them into the URL.
    host.rsplit_once('@').map_or(host, |(_, h)| h).to_string()
}

pub async fn handler(state: &AppState, method: &Method, headers: &HeaderMap) -> Response {
    let status = Status {
        database_ok: crate::routes::health::database_ready(state).await,
        https_configured: state
            .config
            .public_base_url
            .to_ascii_lowercase()
            .starts_with("https://"),
        host: host_of(&state.config.public_base_url),
    };
    let code = if status.database_ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let body = if method == Method::HEAD {
        String::new()
    } else {
        render(&status, Lang::from_headers(headers))
    };
    let mut res = (code, body).into_response();
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        ),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::VARY, HeaderValue::from_static("Accept-Language"));
    res
}

fn escape(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for c in v.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

struct Texts {
    lang: &'static str,
    title: &'static str,
    running: &'static str,
    db_ok: &'static str,
    db_fail: &'static str,
    https_ok: &'static str,
    https_fail: &'static str,
    summary_ok: &'static str,
    summary_fail: &'static str,
    iphone_title: &'static str,
    iphone_path: &'static str,
    server: &'static str,
    credentials: &'static str,
    not_shown: &'static str,
}

const DE: Texts = Texts {
    lang: "de",
    title: "galcard – Status",
    running: "Dienst läuft",
    db_ok: "Datenbank erreichbar",
    db_fail: "Datenbank nicht erreichbar – Logs prüfen: <code>docker compose logs api postgres</code>",
    https_ok: "Öffentliche Adresse (<code>PUBLIC_BASE_URL</code>) nutzt HTTPS",
    https_fail: "<code>PUBLIC_BASE_URL</code> nutzt kein HTTPS – iPhones verbinden sich nur über HTTPS",
    summary_ok: "Die Grundkonfiguration ist in Ordnung.",
    summary_fail: "Die Installation ist noch nicht vollständig betriebsbereit.",
    iphone_title: "Auf dem iPhone einrichten",
    iphone_path: "Einstellungen → Apps → Kontakte → Accounts → Account hinzufügen → Andere → CardDAV-Account hinzufügen",
    server: "Server",
    credentials: "Benutzername und Passwort erhältst du von deinem Administrator.",
    not_shown: "Diese Seite zeigt bewusst keine Mandanten, Benutzer oder Kontakte. Ob Microsoft 365 verbunden ist und wann zuletzt synchronisiert wurde, zeigt die Admin-API (<code>GET /admin/tenants/{id}/sync</code>). Lädt diese Seite über <code>https://</code> ohne Zertifikatswarnung, sind Zertifikat und Reverse Proxy korrekt eingerichtet.",
};

const EN: Texts = Texts {
    lang: "en",
    title: "galcard – Status",
    running: "Service is running",
    db_ok: "Database reachable",
    db_fail: "Database not reachable – check the logs: <code>docker compose logs api postgres</code>",
    https_ok: "Public address (<code>PUBLIC_BASE_URL</code>) uses HTTPS",
    https_fail: "<code>PUBLIC_BASE_URL</code> does not use HTTPS – iPhones only connect via HTTPS",
    summary_ok: "The basic configuration is fine.",
    summary_fail: "The installation is not fully operational yet.",
    iphone_title: "Set up on iPhone",
    iphone_path: "Settings → Apps → Contacts → Accounts → Add Account → Other → Add CardDAV Account",
    server: "Server",
    credentials: "Your administrator provides the user name and password.",
    not_shown: "This page intentionally shows no tenants, users or contacts. Whether Microsoft 365 is connected and when the last sync ran is available via the admin API (<code>GET /admin/tenants/{id}/sync</code>). If this page loads via <code>https://</code> without a certificate warning, the certificate and reverse proxy are set up correctly.",
};

/// Renders the page. All dynamic values are HTML-escaped.
#[must_use]
pub fn render(status: &Status, lang: Lang) -> String {
    let t = match lang {
        Lang::De => &DE,
        Lang::En => &EN,
    };
    let item = |ok: bool, ok_text: &str, fail_text: &str| {
        let (class, mark, text) = if ok {
            ("ok", "✓", ok_text)
        } else {
            ("fail", "✗", fail_text)
        };
        format!("<li class=\"{class}\"><span aria-hidden=\"true\">{mark}</span> {text}</li>")
    };
    let all_ok = status.database_ok && status.https_configured;
    let summary = if all_ok { t.summary_ok } else { t.summary_fail };
    let summary_class = if all_ok { "ok" } else { "fail" };
    format!(
        "<!doctype html>
<html lang=\"{lang}\">
<head>
<meta charset=\"utf-8\">
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">
<meta name=\"robots\" content=\"noindex\">
<title>{title}</title>
<style>
:root {{ color-scheme: light dark; --ok: #1a7f37; --fail: #cf222e; }}
body {{ font: 16px/1.5 system-ui, -apple-system, sans-serif; max-width: 40rem; margin: 2rem auto; padding: 0 1rem; }}
h1 {{ font-size: 1.5rem; margin-bottom: .25rem; }}
.summary {{ font-weight: 600; }}
.ok {{ color: var(--ok); }} .fail {{ color: var(--fail); }}
ul {{ list-style: none; padding: 0; }} li {{ margin: .4rem 0; }}
li span {{ display: inline-block; width: 1.2rem; font-weight: 700; }}
code {{ font-size: .9em; }}
.hint {{ font-size: .9rem; opacity: .8; }}
</style>
</head>
<body>
<h1>galcard</h1>
<p class=\"summary {summary_class}\">{summary}</p>
<ul>
{running}
{db}
{https}
</ul>
<h2>{iphone_title}</h2>
<p>{iphone_path}</p>
<p>{server}: <code>{host}</code><br>{credentials}</p>
<p class=\"hint\">{not_shown}</p>
<p class=\"hint\">galcard {version}</p>
</body>
</html>
",
        lang = t.lang,
        title = t.title,
        running = item(true, t.running, t.running),
        db = item(status.database_ok, t.db_ok, t.db_fail),
        https = item(status.https_configured, t.https_ok, t.https_fail),
        iphone_title = t.iphone_title,
        iphone_path = t.iphone_path,
        server = t.server,
        host = escape(&status.host),
        credentials = t.credentials,
        not_shown = t.not_shown,
        version = env!("CARGO_PKG_VERSION"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(db: bool, https: bool) -> Status {
        Status {
            database_ok: db,
            https_configured: https,
            host: "cardsync.example.de".into(),
        }
    }

    #[test]
    fn language_follows_first_preference() {
        let mut h = HeaderMap::new();
        assert_eq!(Lang::from_headers(&h), Lang::En);
        h.insert(
            header::ACCEPT_LANGUAGE,
            HeaderValue::from_static("de-DE,de;q=0.9,en;q=0.8"),
        );
        assert_eq!(Lang::from_headers(&h), Lang::De);
        h.insert(
            header::ACCEPT_LANGUAGE,
            HeaderValue::from_static("en-US,de;q=0.5"),
        );
        assert_eq!(Lang::from_headers(&h), Lang::En);
        h.insert(header::ACCEPT_LANGUAGE, HeaderValue::from_static("dex"));
        assert_eq!(Lang::from_headers(&h), Lang::En);
    }

    #[test]
    fn host_is_taken_from_public_base_url() {
        assert_eq!(
            host_of("https://cardsync.example.de"),
            "cardsync.example.de"
        );
        assert_eq!(
            host_of("https://cardsync.example.de:8443/x?y"),
            "cardsync.example.de:8443"
        );
        assert_eq!(
            host_of("https://user:pw@cardsync.example.de/"),
            "cardsync.example.de"
        );
        assert_eq!(host_of("localhost:3000"), "localhost:3000");
    }

    #[test]
    fn healthy_page_reports_ok() {
        let html = render(&status(true, true), Lang::De);
        assert!(html.contains("Die Grundkonfiguration ist in Ordnung."));
        assert!(html.contains("Datenbank erreichbar"));
        assert!(html.contains("<code>cardsync.example.de</code>"));
        assert!(!html.contains("class=\"fail\""));
    }

    #[test]
    fn problems_are_reported() {
        let html = render(&status(false, false), Lang::En);
        assert!(html.contains("not fully operational"));
        assert!(html.contains("Database not reachable"));
        assert!(html.contains("does not use HTTPS"));
    }

    #[test]
    fn host_is_escaped() {
        let mut s = status(true, true);
        s.host = "<script>x</script>".into();
        let html = render(&s, Lang::En);
        assert!(!html.contains("<script>"));
        assert!(html.contains("&lt;script&gt;x&lt;/script&gt;"));
    }
}

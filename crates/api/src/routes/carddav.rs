//! Read-only `CardDAV` endpoint.
//!
//! Resource layout (all collection URLs end with `/`):
//!
//! | URL                                         | Resource                                   |
//! |---------------------------------------------|--------------------------------------------|
//! | `/.well-known/carddav`                      | 301 redirect to `/carddav/` (RFC 6764)     |
//! | `/carddav/`                                 | discovery root (`current-user-principal`)  |
//! | `/carddav/_principals/{carddav_user_id}/`   | principal of the authenticated user        |
//! | `/carddav/{tenant_slug}/`                   | address book home (`addressbook-home-set`) |
//! | `/carddav/{tenant_slug}/{addressbook_slug}/`| the address book collection                |
//! | `/carddav/{tenant_slug}/{addressbook_slug}/{uuid}.vcf` | one vCard                       |
//!
//! `_principals` can never collide with a tenant slug because slugs may not
//! contain `_`. The principal URL uses the internal `CardDAV` user ID so that no
//! username (which may be an e-mail address) ends up in URLs or access logs.
//!
//! Basic-auth usernames are only unique per tenant. On tenant-scoped URLs the
//! tenant comes from the path. On the discovery root the username is looked up
//! across all tenants; if it is active in more than one tenant the request is
//! answered with the same 401 as a wrong password (no tenant is revealed), and
//! the client has to be configured with the full address book URL instead.
//!
//! Supported REPORTs: `addressbook-multiget` and `addressbook-query`. Query
//! filters, `limit` and the `Depth` header of REPORT are ignored: a query always
//! returns all delivered contacts of the address book. `sync-collection` is not
//! implemented and therefore not advertised; clients use `CS:getctag` and entity tags.
//!
//! Listings (`PROPFIND Depth: 1` on the address book and `addressbook-query`)
//! have no size cap: contacts are read in keyset pages of [`PAGE_SIZE`]
//! and the multistatus body is streamed page by page, so memory use per
//! request stays bounded regardless of the address book size.
//!
//! vCards are served as vCard 3.0 (RFC 2426), the version RFC 6352 requires
//! and iOS uses natively; requested `address-data` versions are not negotiated.

use crate::{
    app::AppState,
    error::{ApiError, ApiResult},
    routes::admin::ContactRow,
};
use axum::{
    body::{Body, Bytes},
    extract::{Path, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
};
use carddav::xml::{
    DavResponse, Node, PropName, PropRequest, PropValue, ReportRequest, NS_CARDDAV,
};
use chrono::{DateTime, Utc};
use domain::Contact;
use sqlx::{FromRow, PgPool};
use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::Instant;
use uuid::Uuid;
use vcard::VcardOptions;

mod auth_cache;

/// Contacts read from the database and serialized per streamed chunk.
const PAGE_SIZE: usize = 500;
const DELIVERED: &str = "tenant_id=$1 AND is_deleted=false AND is_suppressed=false";
const PRINCIPALS_SEGMENT: &str = "_principals";
const CARDDAV_ROOT: &str = "/carddav/";
const VCARD_CONTENT_TYPE: &str = "text/vcard; charset=utf-8";

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// `/.well-known/carddav` (RFC 6764): redirect every method to the `CardDAV` root.
pub async fn well_known(method: Method) -> Response {
    if method == Method::OPTIONS {
        return options_response();
    }
    redirect_to_root()
}

/// `/` – some clients start discovery at the host root, so `PROPFIND` is
/// redirected. Browsers (`GET`/`HEAD`) get the status page; everything else
/// stays 404 so the root does not look like a DAV server.
pub async fn host_root(
    State(state): State<AppState>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    match method.as_str() {
        "PROPFIND" => redirect_to_root(),
        // Browsers: status page (#57). CardDAV clients never GET `/`.
        "GET" | "HEAD" => crate::routes::status_page::handler(&state, &method, &headers).await,
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

/// `/carddav` without trailing slash.
pub async fn root_no_slash(method: Method) -> Response {
    if method == Method::OPTIONS {
        return options_response();
    }
    redirect_to_root()
}

/// `/carddav/`: discovery entry point.
pub async fn root(
    State(state): State<AppState>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    if let Some(res) = precheck(&method) {
        return Ok(res);
    }
    let user = authenticate(&state, &headers, UserScope::Global).await?;
    handle_collection_like(&state, &user, Target::Root, &method, &headers, &body).await
}

/// `/carddav/_principals/{user_id}/` or `/carddav/{tenant_slug}/{addressbook_slug}/`.
///
/// Both URL shapes have two path segments; they are told apart here because
/// `_principals` is never a valid tenant slug.
pub async fn collection(
    State(state): State<AppState>,
    Path((first, second)): Path<(String, String)>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    if let Some(res) = precheck(&method) {
        return Ok(res);
    }
    if first == PRINCIPALS_SEGMENT {
        // An unparseable ID simply never matches a user, so it yields the same 401.
        let user_id = Uuid::parse_str(&second).unwrap_or_else(|_| Uuid::nil());
        let user = authenticate(&state, &headers, UserScope::Principal(user_id)).await?;
        return handle_collection_like(&state, &user, Target::Principal, &method, &headers, &body)
            .await;
    }
    validate_slug(&first, "tenant_slug")?;
    validate_slug(&second, "addressbook_slug")?;
    let user = authenticate(&state, &headers, UserScope::AddressBook(&first, &second)).await?;
    handle_collection_like(&state, &user, Target::AddressBook, &method, &headers, &body).await
}

/// `/carddav/{tenant_slug}/`: the address book home.
pub async fn home(
    State(state): State<AppState>,
    Path(tenant_slug): Path<String>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    if let Some(res) = precheck(&method) {
        return Ok(res);
    }
    validate_slug(&tenant_slug, "tenant_slug")?;
    let user = authenticate(&state, &headers, UserScope::Tenant(&tenant_slug)).await?;
    handle_collection_like(&state, &user, Target::Home, &method, &headers, &body).await
}

/// `/carddav/{tenant_slug}/{addressbook_slug}/{uuid}.vcf`.
pub async fn contact(
    State(state): State<AppState>,
    Path((tenant_slug, addressbook_slug, contact)): Path<(String, String, String)>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<Response> {
    if let Some(res) = precheck(&method) {
        return Ok(res);
    }
    validate_slug(&tenant_slug, "tenant_slug")?;
    validate_slug(&addressbook_slug, "addressbook_slug")?;
    let user = authenticate(
        &state,
        &headers,
        UserScope::AddressBook(&tenant_slug, &addressbook_slug),
    )
    .await?;
    let uid = contact.strip_suffix(".vcf").unwrap_or(&contact);
    let contact_id = Uuid::parse_str(uid).map_err(|_| ApiError::NotFound)?;
    let c = fetch_contact(&state, user.tenant_id, contact_id).await?;
    match method.as_str() {
        "GET" | "HEAD" => {
            let etag = vcard::contact_etag(&c, &VcardOptions::default());
            if headers
                .get(header::IF_NONE_MATCH)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|if_none_match| if_none_match == etag.as_str())
            {
                return Ok(StatusCode::NOT_MODIFIED.into_response());
            }
            let body = vcard::build_vcard(&c, &VcardOptions::default());
            Ok((
                [
                    (header::CONTENT_TYPE, VCARD_CONTENT_TYPE),
                    (header::ETAG, etag.as_str()),
                    (header::CACHE_CONTROL, "private, must-revalidate"),
                ],
                body,
            )
                .into_response())
        }
        "PROPFIND" => {
            let request = parse_propfind(&body)?;
            let response =
                select_props(user.contact_href(c.id), contact_props(&c, false), &request);
            multistatus_response(&[response])
        }
        "REPORT" => match parse_report(&body)? {
            ReportRequest::AddressbookQuery { props } => {
                multistatus_response(&[contact_report_response(&user, &c, &props)])
            }
            ReportRequest::AddressbookMultiget { props, hrefs } => {
                multiget(&state, &user, props, hrefs)
            }
            ReportRequest::Unsupported(_) => unsupported_report(),
        },
        _ => Ok(StatusCode::METHOD_NOT_ALLOWED.into_response()),
    }
}

// ---------------------------------------------------------------------------
// Authentication
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, FromRow)]
struct DavUser {
    id: Uuid,
    tenant_id: Uuid,
    tenant_slug: String,
    tenant_name: String,
    username: String,
    addressbook_slug: String,
    password_hash: String,
}

impl DavUser {
    fn principal_href(&self) -> String {
        format!("{CARDDAV_ROOT}{PRINCIPALS_SEGMENT}/{}/", self.id)
    }
    fn home_href(&self) -> String {
        format!("{CARDDAV_ROOT}{}/", self.tenant_slug)
    }
    fn addressbook_href(&self) -> String {
        format!(
            "{CARDDAV_ROOT}{}/{}/",
            self.tenant_slug, self.addressbook_slug
        )
    }
    fn contact_href(&self, id: Uuid) -> String {
        format!("{}{id}.vcf", self.addressbook_href())
    }
}

#[derive(Debug, Clone, Copy)]
enum UserScope<'a> {
    /// Discovery root: username must be unique among active users of all tenants.
    Global,
    Tenant(&'a str),
    AddressBook(&'a str, &'a str),
    Principal(Uuid),
}

const USER_SELECT: &str = "SELECT c.id, c.tenant_id, t.slug AS tenant_slug, t.display_name AS tenant_name, c.username, c.addressbook_slug, c.password_hash FROM carddav_users c JOIN tenants t ON t.id=c.tenant_id WHERE c.is_active AND c.username=$1";

/// Hash used to spend the same Argon2 work when no (unique) user matched,
/// so response times do not reveal whether a username exists.
fn dummy_hash() -> Option<&'static str> {
    static HASH: OnceLock<Option<String>> = OnceLock::new();
    HASH.get_or_init(|| carddav::auth::hash_password(&carddav::auth::generate_app_password()).ok())
        .as_deref()
}

async fn authenticate(
    state: &AppState,
    headers: &HeaderMap,
    scope: UserScope<'_>,
) -> ApiResult<DavUser> {
    // Security: never log the Authorization header, the username or the password.
    let Some(creds) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(carddav::auth::parse_basic_auth)
    else {
        return Err(ApiError::UnauthorizedBasic);
    };
    let rows: Vec<DavUser> = match scope {
        UserScope::Global => {
            sqlx::query_as(&format!("{USER_SELECT} LIMIT 2"))
                .bind(&creds.username)
                .fetch_all(&state.db)
                .await?
        }
        UserScope::Tenant(tenant_slug) => {
            sqlx::query_as(&format!("{USER_SELECT} AND t.slug=$2 LIMIT 2"))
                .bind(&creds.username)
                .bind(tenant_slug)
                .fetch_all(&state.db)
                .await?
        }
        UserScope::AddressBook(tenant_slug, addressbook_slug) => {
            sqlx::query_as(&format!(
                "{USER_SELECT} AND t.slug=$2 AND c.addressbook_slug=$3 LIMIT 2"
            ))
            .bind(&creds.username)
            .bind(tenant_slug)
            .bind(addressbook_slug)
            .fetch_all(&state.db)
            .await?
        }
        UserScope::Principal(user_id) => {
            sqlx::query_as(&format!("{USER_SELECT} AND c.id=$2 LIMIT 2"))
                .bind(&creds.username)
                .bind(user_id)
                .fetch_all(&state.db)
                .await?
        }
    };
    // Zero rows: unknown user. Two rows: the username is active in more than one
    // tenant (only possible for `Global`); answer exactly like a wrong password.
    let mut rows = rows.into_iter();
    let (Some(user), None) = (rows.next(), rows.next()) else {
        if let Some(hash) = dummy_hash() {
            let _ = carddav::auth::verify_password(&creds.password, hash);
        }
        return Err(ApiError::UnauthorizedBasic);
    };
    // The user row (incl. is_active and the current hash) was just read from the
    // database, so the cache only skips Argon2; rotation and deactivation apply
    // immediately. See `auth_cache` for details.
    let cache = auth_cache::global();
    let fingerprint = cache.fingerprint(user.id, &user.password_hash, &creds.password);
    if fingerprint.is_some_and(|fp| cache.contains(&fp, Instant::now())) {
        return Ok(user);
    }
    if !carddav::auth::verify_password(&creds.password, &user.password_hash) {
        return Err(ApiError::UnauthorizedBasic);
    }
    if let Some(fp) = fingerprint {
        cache.insert(fp, Instant::now());
    }
    Ok(user)
}

// ---------------------------------------------------------------------------
// Collection-like resources
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Root,
    Principal,
    Home,
    AddressBook,
}

async fn handle_collection_like(
    state: &AppState,
    user: &DavUser,
    target: Target,
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
) -> ApiResult<Response> {
    match method.as_str() {
        "PROPFIND" => {
            let depth = match depth(headers) {
                Ok(depth) => depth,
                Err(res) => return Ok(*res),
            };
            let request = parse_propfind(body)?;
            propfind(state, user, target, depth, &request).await
        }
        "REPORT" if target == Target::AddressBook => match parse_report(body)? {
            ReportRequest::AddressbookMultiget { props, hrefs } => {
                multiget(state, user, props, hrefs)
            }
            ReportRequest::AddressbookQuery { props } => listing_response(
                state,
                user,
                "",
                props,
                ListingKind::Report,
                Source::All { after: None },
            ),
            ReportRequest::Unsupported(_) => unsupported_report(),
        },
        "REPORT" => {
            // Still reject malformed bodies with 400 before answering 403.
            parse_report(body)?;
            unsupported_report()
        }
        "GET" | "HEAD" => Ok(StatusCode::OK.into_response()),
        _ => Ok(StatusCode::METHOD_NOT_ALLOWED.into_response()),
    }
}

async fn propfind(
    state: &AppState,
    user: &DavUser,
    target: Target,
    depth: u8,
    request: &PropRequest,
) -> ApiResult<Response> {
    let mut responses = Vec::new();
    match target {
        Target::Root => responses.push(select_props(
            CARDDAV_ROOT.to_string(),
            root_props(user),
            request,
        )),
        Target::Principal => responses.push(select_props(
            user.principal_href(),
            principal_props(user),
            request,
        )),
        Target::Home => {
            responses.push(select_props(user.home_href(), home_props(user), request));
            if depth > 0 {
                let ctag = collection_ctag(state, user.tenant_id).await?;
                responses.push(select_props(
                    user.addressbook_href(),
                    addressbook_props(user, &ctag),
                    request,
                ));
            }
        }
        Target::AddressBook => {
            let ctag = collection_ctag(state, user.tenant_id).await?;
            let collection = select_props(
                user.addressbook_href(),
                addressbook_props(user, &ctag),
                request,
            );
            if depth > 0 {
                let first =
                    carddav::xml::responses_fragment(&[collection]).map_err(anyhow::Error::from)?;
                return listing_response(
                    state,
                    user,
                    &first,
                    request.clone(),
                    ListingKind::Propfind,
                    Source::All { after: None },
                );
            }
            responses.push(collection);
        }
    }
    multistatus_response(&responses)
}

fn multiget(
    state: &AppState,
    user: &DavUser,
    props: PropRequest,
    hrefs: Vec<String>,
) -> ApiResult<Response> {
    // No separate cap: the request body limit (1 MiB) and the XML element limit
    // bound the number of hrefs, and the answer is streamed in pages.
    listing_response(
        state,
        user,
        "",
        props,
        ListingKind::Report,
        Source::Hrefs(hrefs.into_iter()),
    )
}

// ---------------------------------------------------------------------------
// Properties
// ---------------------------------------------------------------------------

fn dav(local: &str) -> PropName {
    PropName::dav(local)
}

fn nodes(names: &[PropName]) -> PropValue {
    PropValue::Nodes(names.iter().cloned().map(Node::empty).collect())
}

fn common_props(user: &DavUser) -> Vec<(PropName, PropValue)> {
    vec![
        (
            dav("current-user-principal"),
            PropValue::Hrefs(vec![user.principal_href()]),
        ),
        (
            dav("current-user-privilege-set"),
            PropValue::Nodes(vec![
                Node::with_children(dav("privilege"), vec![Node::empty(dav("read"))]),
                Node::with_children(
                    dav("privilege"),
                    vec![Node::empty(dav("read-current-user-privilege-set"))],
                ),
            ]),
        ),
    ]
}

fn root_props(user: &DavUser) -> Vec<(PropName, PropValue)> {
    let mut props = vec![
        (dav("resourcetype"), nodes(&[dav("collection")])),
        (dav("displayname"), PropValue::Text("galcard".into())),
    ];
    props.extend(common_props(user));
    props
}

fn principal_props(user: &DavUser) -> Vec<(PropName, PropValue)> {
    let mut props = vec![
        (
            dav("resourcetype"),
            nodes(&[dav("collection"), dav("principal")]),
        ),
        // The account's own username, shown only to that authenticated account.
        (dav("displayname"), PropValue::Text(user.username.clone())),
        (
            dav("principal-URL"),
            PropValue::Hrefs(vec![user.principal_href()]),
        ),
        (
            PropName::carddav("addressbook-home-set"),
            PropValue::Hrefs(vec![user.home_href()]),
        ),
    ];
    props.extend(common_props(user));
    props
}

fn home_props(user: &DavUser) -> Vec<(PropName, PropValue)> {
    let mut props = vec![
        (dav("resourcetype"), nodes(&[dav("collection")])),
        (dav("displayname"), PropValue::Text("galcard".into())),
        (dav("owner"), PropValue::Hrefs(vec![user.principal_href()])),
    ];
    props.extend(common_props(user));
    props
}

fn addressbook_props(user: &DavUser, ctag: &str) -> Vec<(PropName, PropValue)> {
    let supported_report = |report: &str| {
        Node::with_children(
            dav("supported-report"),
            vec![Node::with_children(
                dav("report"),
                vec![Node::empty(PropName::carddav(report))],
            )],
        )
    };
    let mut props = vec![
        (
            dav("resourcetype"),
            nodes(&[dav("collection"), PropName::carddav("addressbook")]),
        ),
        (
            dav("displayname"),
            PropValue::Text(user.tenant_name.clone()),
        ),
        (dav("owner"), PropValue::Hrefs(vec![user.principal_href()])),
        (
            PropName::calendarserver("getctag"),
            PropValue::Text(ctag.to_string()),
        ),
        (
            dav("supported-report-set"),
            PropValue::Nodes(vec![
                supported_report("addressbook-multiget"),
                supported_report("addressbook-query"),
            ]),
        ),
        (
            PropName::carddav("supported-address-data"),
            PropValue::Nodes(vec![Node {
                name: PropName::carddav("address-data-type"),
                attrs: vec![
                    ("content-type", "text/vcard".to_string()),
                    ("version", vcard::VCARD_VERSION.to_string()),
                ],
                children: Vec::new(),
            }]),
        ),
    ];
    props.extend(common_props(user));
    props
}

fn contact_props(c: &Contact, with_data: bool) -> Vec<(PropName, PropValue)> {
    let options = VcardOptions::default();
    let mut props = vec![
        (dav("resourcetype"), PropValue::Nodes(Vec::new())),
        (
            dav("getetag"),
            PropValue::Text(vcard::contact_etag(c, &options)),
        ),
        (
            dav("getcontenttype"),
            PropValue::Text(VCARD_CONTENT_TYPE.into()),
        ),
    ];
    if with_data {
        props.push((
            PropName::carddav("address-data"),
            PropValue::Text(vcard::build_vcard(c, &options)),
        ));
    }
    props
}

fn contact_report_response(user: &DavUser, c: &Contact, props: &PropRequest) -> DavResponse {
    // `address-data` is only produced when it can be part of the answer.
    let with_data = match props {
        PropRequest::Prop(names) => names.iter().any(|n| n.is(NS_CARDDAV, "address-data")),
        PropRequest::AllProp | PropRequest::PropName => true,
    };
    select_props(user.contact_href(c.id), contact_props(c, with_data), props)
}

/// Builds one `<D:response>` from the available properties of a resource.
fn select_props(
    href: String,
    available: Vec<(PropName, PropValue)>,
    request: &PropRequest,
) -> DavResponse {
    match request {
        PropRequest::AllProp => DavResponse::Props {
            href,
            found: available,
            not_found: Vec::new(),
        },
        PropRequest::PropName => DavResponse::Props {
            href,
            found: available
                .into_iter()
                .map(|(name, _)| (name, PropValue::Empty))
                .collect(),
            not_found: Vec::new(),
        },
        PropRequest::Prop(names) => {
            let mut found = Vec::new();
            let mut not_found = Vec::new();
            for name in names {
                match available.iter().find(|(n, _)| n == name) {
                    Some(prop) => found.push(prop.clone()),
                    None => not_found.push(name.clone()),
                }
            }
            DavResponse::Props {
                href,
                found,
                not_found,
            }
        }
    }
}

/// `CS:getctag` of the tenant's address book, from a light (id, `updated_at`) scan.
async fn collection_ctag(state: &AppState, tenant_id: Uuid) -> ApiResult<String> {
    let rows: Vec<(Uuid, DateTime<Utc>)> = sqlx::query_as(&format!(
        "SELECT id, updated_at FROM contacts WHERE {DELIVERED}"
    ))
    .bind(tenant_id)
    .fetch_all(&state.db)
    .await?;
    let options = VcardOptions::default();
    let etags: Vec<String> = rows
        .iter()
        .map(|(id, updated_at)| vcard::etag_for(*id, updated_at.timestamp_micros(), &options))
        .collect();
    Ok(carddav::ctag::collection_ctag(
        etags.iter().map(String::as_str),
    ))
}

// ---------------------------------------------------------------------------
// Streamed listings
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListingKind {
    /// `PROPFIND Depth: 1`: contact properties without vCard data.
    Propfind,
    /// `addressbook-query` / `addressbook-multiget`: `address-data` when requested.
    Report,
}

/// Where the contacts of a streamed listing come from.
enum Source {
    /// All delivered contacts, read in keyset pages; `after` is the last ID emitted.
    All { after: Option<Uuid> },
    /// The hrefs of an `addressbook-multiget`, resolved page by page.
    Hrefs(std::vec::IntoIter<String>),
}

/// State of a streamed multistatus body.
struct Listing {
    db: PgPool,
    user: DavUser,
    request: PropRequest,
    kind: ListingKind,
    source: Source,
    /// Text emitted before the first page (XML declaration, opening tag and,
    /// for PROPFIND, the response for the collection itself).
    prefix: Option<String>,
    done: bool,
}

impl Listing {
    async fn next_chunk(mut self) -> Option<(Result<Bytes, std::io::Error>, Self)> {
        if self.done {
            return None;
        }
        let mut chunk = self.prefix.take().unwrap_or_default();
        let (after, batch) = match &mut self.source {
            Source::All { after } => (Some(*after), None),
            Source::Hrefs(hrefs) => (None, Some(hrefs.take(PAGE_SIZE).collect::<Vec<_>>())),
        };
        let page = match (after, batch) {
            (_, Some(batch)) => self.href_page(batch).await,
            (after, None) => self.all_page(after.flatten()).await,
        };
        let Ok((responses, last_id, finished)) = page else {
            return Some(self.abort());
        };
        if let Source::All { after } = &mut self.source {
            *after = last_id.or(*after);
        }
        let Ok(fragment) = carddav::xml::responses_fragment(&responses) else {
            return Some(self.abort());
        };
        chunk.push_str(&fragment);
        if finished {
            chunk.push_str(carddav::xml::MULTISTATUS_CLOSE);
            self.done = true;
        }
        Some((Ok(Bytes::from(chunk)), self))
    }

    fn contact_response(&self, c: &Contact) -> DavResponse {
        match self.kind {
            ListingKind::Propfind => select_props(
                self.user.contact_href(c.id),
                contact_props(c, false),
                &self.request,
            ),
            ListingKind::Report => contact_report_response(&self.user, c, &self.request),
        }
    }

    /// Next keyset page of all delivered contacts.
    async fn all_page(
        &self,
        after: Option<Uuid>,
    ) -> Result<(Vec<DavResponse>, Option<Uuid>, bool), sqlx::Error> {
        let rows = sqlx::query_as::<_, ContactRow>(&format!(
            "SELECT * FROM contacts WHERE {DELIVERED} AND ($2::uuid IS NULL OR id > $2) ORDER BY id LIMIT $3"
        ))
        .bind(self.user.tenant_id)
        .bind(after)
        .bind(i64::try_from(PAGE_SIZE).unwrap_or(i64::MAX))
        .fetch_all(&self.db)
        .await?;
        let contacts: Vec<Contact> = rows.into_iter().map(Into::into).collect();
        let finished = contacts.len() < PAGE_SIZE;
        let last = contacts.last().map(|c| c.id);
        let responses = contacts.iter().map(|c| self.contact_response(c)).collect();
        Ok((responses, last, finished))
    }

    /// Resolves one batch of multiget hrefs; unknown ones get a 404 response.
    async fn href_page(
        &self,
        hrefs: Vec<String>,
    ) -> Result<(Vec<DavResponse>, Option<Uuid>, bool), sqlx::Error> {
        let finished = hrefs.len() < PAGE_SIZE;
        let collection = self.user.addressbook_href();
        let ids: Vec<Option<Uuid>> = hrefs
            .iter()
            .map(|h| carddav::href::contact_id_from_href(h, &collection))
            .collect();
        let wanted: Vec<Uuid> = ids.iter().flatten().copied().collect();
        let found: HashMap<Uuid, Contact> = if wanted.is_empty() {
            HashMap::new()
        } else {
            sqlx::query_as::<_, ContactRow>(&format!(
                "SELECT * FROM contacts WHERE {DELIVERED} AND id = ANY($2)"
            ))
            .bind(self.user.tenant_id)
            .bind(&wanted)
            .fetch_all(&self.db)
            .await?
            .into_iter()
            .map(|row| {
                let c: Contact = row.into();
                (c.id, c)
            })
            .collect()
        };
        let responses = hrefs
            .into_iter()
            .zip(ids)
            .map(|(href, id)| match id.and_then(|id| found.get(&id)) {
                Some(c) => {
                    let mut response = self.contact_response(c);
                    // Echo the href exactly as the client sent it so it can match responses.
                    if let DavResponse::Props { href: h, .. } = &mut response {
                        *h = href;
                    }
                    response
                }
                None => DavResponse::Status { href, status: 404 },
            })
            .collect();
        Ok((responses, None, finished))
    }

    /// The status line is already sent; end the body with an error so the
    /// client sees a failed transfer instead of a silently truncated listing.
    fn abort(mut self) -> (Result<Bytes, std::io::Error>, Self) {
        // Security: no query details or contact data are logged.
        tracing::error!("failed to stream a CardDAV listing");
        self.done = true;
        (Err(std::io::Error::other("listing aborted")), self)
    }
}

/// Streams a 207 multistatus with one response per contact from `source`.
/// `first` is inserted before the contacts (e.g. the collection's own response).
fn listing_response(
    state: &AppState,
    user: &DavUser,
    first: &str,
    request: PropRequest,
    kind: ListingKind,
    source: Source,
) -> ApiResult<Response> {
    let mut prefix = carddav::xml::multistatus_open().map_err(anyhow::Error::from)?;
    prefix.push_str(first);
    let listing = Listing {
        db: state.db.clone(),
        user: user.clone(),
        request,
        kind,
        source,
        prefix: Some(prefix),
        done: false,
    };
    let stream = futures_util::stream::unfold(listing, Listing::next_chunk);
    Ok((
        StatusCode::MULTI_STATUS,
        [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
        Body::from_stream(stream),
    )
        .into_response())
}

// ---------------------------------------------------------------------------
// Data access
// ---------------------------------------------------------------------------

async fn fetch_contact(state: &AppState, tenant_id: Uuid, contact_id: Uuid) -> ApiResult<Contact> {
    let row = sqlx::query_as::<_, ContactRow>("SELECT * FROM contacts WHERE tenant_id=$1 AND id=$2 AND is_deleted=false AND is_suppressed=false")
        .bind(tenant_id).bind(contact_id).fetch_optional(&state.db).await?.ok_or(ApiError::NotFound)?;
    Ok(row.into())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Answers read-only violations and `OPTIONS` before authentication.
fn precheck(method: &Method) -> Option<Response> {
    if carddav::methods::READ_ONLY_FORBIDDEN.contains(&method.as_str()) {
        return Some(StatusCode::FORBIDDEN.into_response());
    }
    if method == Method::OPTIONS {
        return Some(options_response());
    }
    None
}

fn parse_propfind(body: &[u8]) -> ApiResult<PropRequest> {
    carddav::xml::parse_propfind(body).map_err(|e| ApiError::BadRequest(e.to_string()))
}

fn parse_report(body: &[u8]) -> ApiResult<ReportRequest> {
    carddav::xml::parse_report(body).map_err(|e| ApiError::BadRequest(e.to_string()))
}

/// Parses the `Depth` header for PROPFIND. A missing header is treated as `0`.
/// `infinity` is refused with `403` and `DAV:propfind-finite-depth` (RFC 4918 9.1).
fn depth(headers: &HeaderMap) -> Result<u8, Box<Response>> {
    let value = headers
        .get("Depth")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("0")
        .trim();
    match value {
        "0" => Ok(0),
        "1" => Ok(1),
        v if v.eq_ignore_ascii_case("infinity") => Err(Box::new(dav_error(
            StatusCode::FORBIDDEN,
            &PropName::dav("propfind-finite-depth"),
        ))),
        _ => Err(Box::new(
            ApiError::BadRequest("Depth must be 0 or 1".into()).into_response(),
        )),
    }
}

fn validate_slug(slug: &str, field: &str) -> ApiResult<()> {
    if slug.is_empty() || slug.len() > 63 {
        return Err(ApiError::BadRequest(format!(
            "{field} must be 1-63 characters"
        )));
    }
    if !slug
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    {
        return Err(ApiError::BadRequest(format!(
            "{field} may only contain lowercase letters, digits, and hyphens"
        )));
    }
    Ok(())
}

fn multistatus_response(responses: &[DavResponse]) -> ApiResult<Response> {
    let body = carddav::xml::multistatus(responses).map_err(anyhow::Error::from)?;
    Ok((
        StatusCode::MULTI_STATUS,
        [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
        body,
    )
        .into_response())
}

fn dav_error(status: StatusCode, condition: &PropName) -> Response {
    match carddav::xml::error_body(condition) {
        Ok(body) => (
            status,
            [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
            body,
        )
            .into_response(),
        Err(_) => status.into_response(),
    }
}

#[allow(clippy::unnecessary_wraps)]
fn unsupported_report() -> ApiResult<Response> {
    Ok(dav_error(
        StatusCode::FORBIDDEN,
        &PropName::dav("supported-report"),
    ))
}

fn redirect_to_root() -> Response {
    (
        StatusCode::MOVED_PERMANENTLY,
        [(header::LOCATION, CARDDAV_ROOT)],
    )
        .into_response()
}

fn options_response() -> Response {
    let mut res = StatusCode::NO_CONTENT.into_response();
    // Class 2 (locking) is deliberately not advertised: LOCK/UNLOCK are refused.
    res.headers_mut()
        .insert("DAV", HeaderValue::from_static("1, 3, addressbook"));
    res.headers_mut().insert(
        header::ALLOW,
        HeaderValue::from_static("OPTIONS, GET, HEAD, PROPFIND, REPORT"),
    );
    res
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::format_push_string)]
mod e2e;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn user() -> DavUser {
        DavUser {
            id: Uuid::nil(),
            tenant_id: Uuid::nil(),
            tenant_slug: "demo".into(),
            tenant_name: "Demo GmbH".into(),
            username: "iphone".into(),
            addressbook_slug: "default".into(),
            password_hash: String::new(),
        }
    }

    #[test]
    fn hrefs_follow_url_scheme() {
        let u = user();
        assert_eq!(
            u.principal_href(),
            "/carddav/_principals/00000000-0000-0000-0000-000000000000/"
        );
        assert_eq!(u.home_href(), "/carddav/demo/");
        assert_eq!(u.addressbook_href(), "/carddav/demo/default/");
    }

    #[test]
    fn select_props_splits_found_and_missing() {
        let request =
            PropRequest::Prop(vec![PropName::calendarserver("getctag"), dav("sync-token")]);
        let DavResponse::Props {
            found, not_found, ..
        } = select_props("/x/".into(), addressbook_props(&user(), "\"c\""), &request)
        else {
            panic!("expected props");
        };
        assert_eq!(found.len(), 1);
        assert_eq!(not_found, vec![dav("sync-token")]);
    }

    #[test]
    fn supported_reports_do_not_include_sync_collection() {
        let xml = carddav::xml::multistatus(&[select_props(
            "/x/".into(),
            addressbook_props(&user(), "\"c\""),
            &PropRequest::AllProp,
        )])
        .unwrap();
        assert!(xml.contains("<C:addressbook-multiget/>"));
        assert!(xml.contains("<C:addressbook-query/>"));
        assert!(!xml.contains("sync-collection"));
    }

    #[test]
    fn options_and_read_only_methods() {
        let res = precheck(&Method::OPTIONS).unwrap();
        assert_eq!(res.status(), StatusCode::NO_CONTENT);
        assert!(res.headers()["DAV"]
            .to_str()
            .unwrap()
            .contains("addressbook"));
        for m in carddav::methods::READ_ONLY_FORBIDDEN {
            let res = precheck(&Method::from_bytes(m.as_bytes()).unwrap()).unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "{m}");
        }
        assert!(precheck(&Method::from_bytes(b"PROPFIND").unwrap()).is_none());
    }
}

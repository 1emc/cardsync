//! WebDAV/CardDAV XML request parsing and multistatus generation.
//!
//! Parsing is deliberately strict and small: request bodies must be UTF-8,
//! DOCTYPE declarations (and thus custom entities) are rejected, only the five
//! predefined XML entities and character references are resolved, and nesting
//! depth and element count are bounded. Element names are matched by
//! namespace URI, never by prefix.

use quick_xml::events::{BytesDecl, BytesEnd, BytesStart, BytesText, Event};
use quick_xml::name::ResolveResult;
use quick_xml::reader::NsReader;
use quick_xml::Writer;
use std::{io::Cursor, string::FromUtf8Error};

/// `DAV:` namespace (RFC 4918).
pub const NS_DAV: &str = "DAV:";
/// `CardDAV` namespace (RFC 6352).
pub const NS_CARDDAV: &str = "urn:ietf:params:xml:ns:carddav";
/// Apple calendarserver namespace, used for `getctag`.
pub const NS_CALENDARSERVER: &str = "http://calendarserver.org/ns/";

const MAX_DEPTH: usize = 32;
const MAX_ELEMENTS: usize = 20_000;

/// A namespaced XML element name such as `{DAV:}getetag`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PropName {
    /// Namespace URI; empty when the element is not in any namespace.
    pub ns: String,
    pub local: String,
}

impl PropName {
    #[must_use]
    pub fn new(ns: &str, local: &str) -> Self {
        Self {
            ns: ns.to_string(),
            local: local.to_string(),
        }
    }
    #[must_use]
    pub fn dav(local: &str) -> Self {
        Self::new(NS_DAV, local)
    }
    #[must_use]
    pub fn carddav(local: &str) -> Self {
        Self::new(NS_CARDDAV, local)
    }
    #[must_use]
    pub fn calendarserver(local: &str) -> Self {
        Self::new(NS_CALENDARSERVER, local)
    }
    #[must_use]
    pub fn is(&self, ns: &str, local: &str) -> bool {
        self.ns == ns && self.local == local
    }
}

/// Which properties a PROPFIND (or REPORT) asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PropRequest {
    /// `<D:allprop/>` or an empty PROPFIND body.
    AllProp,
    /// `<D:propname/>`: only the names of the available properties.
    PropName,
    /// `<D:prop>` with an explicit list of properties.
    Prop(Vec<PropName>),
}

/// A parsed REPORT body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReportRequest {
    /// RFC 6352 section 8.7.
    AddressbookMultiget {
        props: PropRequest,
        hrefs: Vec<String>,
    },
    /// RFC 6352 section 8.6. Filters are parsed away and not evaluated.
    AddressbookQuery { props: PropRequest },
    /// Any other report; the caller answers `403` with `DAV:supported-report`.
    Unsupported(PropName),
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum XmlParseError {
    #[error("request body is not valid UTF-8")]
    NotUtf8,
    #[error("DOCTYPE declarations are not allowed")]
    Doctype,
    #[error("unknown XML entity reference")]
    UnknownEntity,
    #[error("XML nesting too deep")]
    TooDeep,
    #[error("XML body has too many elements")]
    TooManyElements,
    #[error("malformed XML body")]
    Malformed,
    #[error("unexpected XML root element")]
    UnexpectedRoot,
}

impl From<quick_xml::Error> for XmlParseError {
    fn from(_: quick_xml::Error) -> Self {
        // The underlying error may quote parts of the body; keep it out of messages.
        Self::Malformed
    }
}

impl From<quick_xml::encoding::EncodingError> for XmlParseError {
    fn from(_: quick_xml::encoding::EncodingError) -> Self {
        Self::NotUtf8
    }
}

/// Minimal owned element tree used for interpreting request bodies.
#[derive(Debug, Default)]
struct Element {
    name: PropName,
    children: Vec<Element>,
    text: String,
}

impl Default for PropName {
    fn default() -> Self {
        Self::new("", "")
    }
}

fn resolved_ns(result: &ResolveResult<'_>) -> Result<String, XmlParseError> {
    match result {
        ResolveResult::Unbound => Ok(String::new()),
        ResolveResult::Bound(ns) => std::str::from_utf8(ns.as_ref())
            .map(str::to_string)
            .map_err(|_| XmlParseError::NotUtf8),
        // Undeclared prefix.
        ResolveResult::Unknown(_) => Err(XmlParseError::Malformed),
    }
}

fn resolve_entity(name: &str) -> Result<char, XmlParseError> {
    match name {
        "amp" => Ok('&'),
        "lt" => Ok('<'),
        "gt" => Ok('>'),
        "quot" => Ok('"'),
        "apos" => Ok('\''),
        _ => Err(XmlParseError::UnknownEntity),
    }
}

fn parse_tree(body: &[u8]) -> Result<Option<Element>, XmlParseError> {
    let text = std::str::from_utf8(body).map_err(|_| XmlParseError::NotUtf8)?;
    if text.trim().is_empty() {
        return Ok(None);
    }
    let mut reader = NsReader::from_str(text);
    reader.config_mut().expand_empty_elements = true;
    reader.config_mut().check_end_names = true;

    let mut stack: Vec<Element> = Vec::new();
    let mut root: Option<Element> = None;
    let mut count = 0usize;
    loop {
        let (ns, event) = reader.read_resolved_event()?;
        match event {
            Event::Start(start) => {
                if root.is_some() {
                    return Err(XmlParseError::Malformed);
                }
                count += 1;
                if count > MAX_ELEMENTS {
                    return Err(XmlParseError::TooManyElements);
                }
                if stack.len() >= MAX_DEPTH {
                    return Err(XmlParseError::TooDeep);
                }
                let local = std::str::from_utf8(start.local_name().as_ref())
                    .map_err(|_| XmlParseError::NotUtf8)?
                    .to_string();
                stack.push(Element {
                    name: PropName {
                        ns: resolved_ns(&ns)?,
                        local,
                    },
                    ..Element::default()
                });
            }
            Event::End(_) => {
                let element = stack.pop().ok_or(XmlParseError::Malformed)?;
                match stack.last_mut() {
                    Some(parent) => parent.children.push(element),
                    None => root = Some(element),
                }
            }
            Event::Text(t) => {
                let content = t.xml10_content()?;
                match stack.last_mut() {
                    Some(top) => top.text.push_str(&content),
                    None if content.trim().is_empty() => {}
                    None => return Err(XmlParseError::Malformed),
                }
            }
            Event::CData(c) => {
                let content = c.decode()?;
                stack
                    .last_mut()
                    .ok_or(XmlParseError::Malformed)?
                    .text
                    .push_str(&content);
            }
            Event::GeneralRef(r) => {
                let ch = match r.resolve_char_ref().map_err(|_| XmlParseError::Malformed)? {
                    Some(ch) => ch,
                    None => resolve_entity(&r.decode()?)?,
                };
                stack
                    .last_mut()
                    .ok_or(XmlParseError::Malformed)?
                    .text
                    .push(ch);
            }
            // Not emitted because `expand_empty_elements` is set.
            Event::Empty(_) => return Err(XmlParseError::Malformed),
            Event::DocType(_) => return Err(XmlParseError::Doctype),
            Event::Decl(_) | Event::Comment(_) | Event::PI(_) => {}
            Event::Eof => break,
        }
    }
    if !stack.is_empty() {
        return Err(XmlParseError::Malformed);
    }
    root.map(Some).ok_or(XmlParseError::Malformed)
}

fn prop_request_from(element: &Element) -> Option<PropRequest> {
    if element.name.is(NS_DAV, "allprop") {
        Some(PropRequest::AllProp)
    } else if element.name.is(NS_DAV, "propname") {
        Some(PropRequest::PropName)
    } else if element.name.is(NS_DAV, "prop") {
        Some(PropRequest::Prop(
            element.children.iter().map(|c| c.name.clone()).collect(),
        ))
    } else {
        None
    }
}

/// Parses a PROPFIND body. An empty body means `allprop` (RFC 4918 9.1).
///
/// # Errors
/// Returns an error for malformed or disallowed XML, or a root other than `DAV:propfind`.
pub fn parse_propfind(body: &[u8]) -> Result<PropRequest, XmlParseError> {
    let Some(root) = parse_tree(body)? else {
        return Ok(PropRequest::AllProp);
    };
    if !root.name.is(NS_DAV, "propfind") {
        return Err(XmlParseError::UnexpectedRoot);
    }
    // `DAV:include` (only meaningful with allprop) is ignored.
    Ok(root
        .children
        .iter()
        .find_map(prop_request_from)
        .unwrap_or(PropRequest::AllProp))
}

fn default_report_props() -> PropRequest {
    PropRequest::Prop(vec![
        PropName::dav("getetag"),
        PropName::carddav("address-data"),
    ])
}

/// Parses a REPORT body.
///
/// An empty body is treated as an `addressbook-query` for entity tags and vCard
/// data, so that a plain `curl -X REPORT` returns the whole address book.
///
/// # Errors
/// Returns an error for a malformed or disallowed XML body.
pub fn parse_report(body: &[u8]) -> Result<ReportRequest, XmlParseError> {
    let Some(root) = parse_tree(body)? else {
        return Ok(ReportRequest::AddressbookQuery {
            props: default_report_props(),
        });
    };
    // Without an explicit property list, clients expect ETag and vCard data.
    let props = root
        .children
        .iter()
        .find_map(prop_request_from)
        .unwrap_or_else(default_report_props);
    if root.name.is(NS_CARDDAV, "addressbook-multiget") {
        let hrefs = root
            .children
            .iter()
            .filter(|c| c.name.is(NS_DAV, "href"))
            .map(|c| c.text.trim().to_string())
            .filter(|h| !h.is_empty())
            .collect();
        Ok(ReportRequest::AddressbookMultiget { props, hrefs })
    } else if root.name.is(NS_CARDDAV, "addressbook-query") {
        Ok(ReportRequest::AddressbookQuery { props })
    } else {
        Ok(ReportRequest::Unsupported(root.name))
    }
}

/// Element used inside a property value, e.g. `<D:collection/>` in `resourcetype`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub name: PropName,
    pub attrs: Vec<(&'static str, String)>,
    pub children: Vec<Node>,
}

impl Node {
    #[must_use]
    pub fn empty(name: PropName) -> Self {
        Self {
            name,
            attrs: Vec::new(),
            children: Vec::new(),
        }
    }
    #[must_use]
    pub fn with_children(name: PropName, children: Vec<Node>) -> Self {
        Self {
            name,
            attrs: Vec::new(),
            children,
        }
    }
}

/// Value of a found property.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PropValue {
    /// Property without content (also used for `propname` answers).
    Empty,
    /// Text content (escaped when written).
    Text(String),
    /// One or more `<D:href>` children.
    Hrefs(Vec<String>),
    /// Nested elements.
    Nodes(Vec<Node>),
}

/// One `<D:response>` of a multistatus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DavResponse {
    /// Properties grouped into a 200 propstat and a 404 propstat.
    Props {
        href: String,
        found: Vec<(PropName, PropValue)>,
        not_found: Vec<PropName>,
    },
    /// A response that only carries a status, e.g. 404 for an unknown multiget href.
    Status { href: String, status: u16 },
}

#[derive(Debug, thiserror::Error)]
pub enum XmlBuildError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Utf8(#[from] FromUtf8Error),
}

type XmlWriter = Writer<Cursor<Vec<u8>>>;

fn prefix_for(ns: &str) -> Option<&'static str> {
    match ns {
        NS_DAV => Some("D"),
        NS_CARDDAV => Some("C"),
        NS_CALENDARSERVER => Some("CS"),
        _ => None,
    }
}

/// Starts an element; unknown namespaces get a local default-namespace declaration.
fn start_tag(name: &PropName) -> (BytesStart<'static>, String) {
    if let Some(prefix) = prefix_for(&name.ns) {
        let qname = format!("{prefix}:{}", name.local);
        (BytesStart::new(qname.clone()), qname)
    } else {
        let mut start = BytesStart::new(name.local.clone());
        start.push_attribute(("xmlns", name.ns.as_str()));
        (start, name.local.clone())
    }
}

fn write_node(w: &mut XmlWriter, node: &Node) -> Result<(), std::io::Error> {
    let (mut start, qname) = start_tag(&node.name);
    for (k, v) in &node.attrs {
        start.push_attribute((*k, v.as_str()));
    }
    if node.children.is_empty() {
        w.write_event(Event::Empty(start))?;
    } else {
        w.write_event(Event::Start(start))?;
        for child in &node.children {
            write_node(w, child)?;
        }
        w.write_event(Event::End(BytesEnd::new(qname)))?;
    }
    Ok(())
}

fn write_text(w: &mut XmlWriter, name: &str, text: &str) -> Result<(), std::io::Error> {
    w.write_event(Event::Start(BytesStart::new(name)))?;
    w.write_event(Event::Text(BytesText::new(text)))?;
    w.write_event(Event::End(BytesEnd::new(name)))?;
    Ok(())
}

fn write_prop(w: &mut XmlWriter, name: &PropName, value: &PropValue) -> std::io::Result<()> {
    let (start, qname) = start_tag(name);
    match value {
        PropValue::Empty => w.write_event(Event::Empty(start))?,
        PropValue::Text(text) => {
            w.write_event(Event::Start(start))?;
            w.write_event(Event::Text(BytesText::new(text)))?;
            w.write_event(Event::End(BytesEnd::new(qname)))?;
        }
        PropValue::Hrefs(hrefs) => {
            w.write_event(Event::Start(start))?;
            for href in hrefs {
                write_text(w, "D:href", href)?;
            }
            w.write_event(Event::End(BytesEnd::new(qname)))?;
        }
        PropValue::Nodes(nodes) => {
            if nodes.is_empty() {
                w.write_event(Event::Empty(start))?;
            } else {
                w.write_event(Event::Start(start))?;
                for node in nodes {
                    write_node(w, node)?;
                }
                w.write_event(Event::End(BytesEnd::new(qname)))?;
            }
        }
    }
    Ok(())
}

fn status_line(status: u16) -> String {
    let reason = match status {
        200 => "OK",
        403 => "Forbidden",
        404 => "Not Found",
        _ => "",
    };
    format!("HTTP/1.1 {status} {reason}").trim_end().to_string()
}

fn write_propstat<'a, I>(w: &mut XmlWriter, status: u16, props: I) -> std::io::Result<()>
where
    I: IntoIterator<Item = (&'a PropName, &'a PropValue)>,
{
    w.write_event(Event::Start(BytesStart::new("D:propstat")))?;
    w.write_event(Event::Start(BytesStart::new("D:prop")))?;
    for (name, value) in props {
        write_prop(w, name, value)?;
    }
    w.write_event(Event::End(BytesEnd::new("D:prop")))?;
    write_text(w, "D:status", &status_line(status))?;
    w.write_event(Event::End(BytesEnd::new("D:propstat")))?;
    Ok(())
}

fn write_response(w: &mut XmlWriter, response: &DavResponse) -> std::io::Result<()> {
    w.write_event(Event::Start(BytesStart::new("D:response")))?;
    match response {
        DavResponse::Props {
            href,
            found,
            not_found,
        } => {
            write_text(w, "D:href", href)?;
            if !found.is_empty() || not_found.is_empty() {
                write_propstat(w, 200, found.iter().map(|(n, v)| (n, v)))?;
            }
            if !not_found.is_empty() {
                let empty = PropValue::Empty;
                write_propstat(w, 404, not_found.iter().map(|n| (n, &empty)))?;
            }
        }
        DavResponse::Status { href, status } => {
            write_text(w, "D:href", href)?;
            write_text(w, "D:status", &status_line(*status))?;
        }
    }
    w.write_event(Event::End(BytesEnd::new("D:response")))?;
    Ok(())
}

fn root_start(name: &str) -> BytesStart<'_> {
    let mut start = BytesStart::new(name);
    start.push_attribute(("xmlns:D", NS_DAV));
    start.push_attribute(("xmlns:C", NS_CARDDAV));
    start.push_attribute(("xmlns:CS", NS_CALENDARSERVER));
    start
}

/// Serializes a `207 Multi-Status` body.
///
/// # Errors
/// Only fails on internal writer errors.
pub fn multistatus(responses: &[DavResponse]) -> Result<String, XmlBuildError> {
    let mut out = multistatus_open()?;
    out.push_str(&responses_fragment(responses)?);
    out.push_str(MULTISTATUS_CLOSE);
    Ok(out)
}

/// Closing tag of a multistatus body started with [`multistatus_open`].
pub const MULTISTATUS_CLOSE: &str = "</D:multistatus>";

/// XML declaration and opening `<D:multistatus>` tag, for streaming a
/// multistatus body piece by piece: `multistatus_open()`, any number of
/// [`responses_fragment`] calls, then [`MULTISTATUS_CLOSE`].
///
/// # Errors
/// Only fails on internal writer errors.
pub fn multistatus_open() -> Result<String, XmlBuildError> {
    let mut w = Writer::new(Cursor::new(Vec::new()));
    w.write_event(Event::Decl(BytesDecl::new("1.0", Some("utf-8"), None)))?;
    w.write_event(Event::Start(root_start("D:multistatus")))?;
    Ok(String::from_utf8(w.into_inner().into_inner())?)
}

/// Serializes `<D:response>` elements without the surrounding multistatus.
///
/// # Errors
/// Only fails on internal writer errors.
pub fn responses_fragment(responses: &[DavResponse]) -> Result<String, XmlBuildError> {
    let mut w = Writer::new(Cursor::new(Vec::new()));
    for response in responses {
        write_response(&mut w, response)?;
    }
    Ok(String::from_utf8(w.into_inner().into_inner())?)
}

/// Serializes a `<D:error>` body carrying one precondition element.
///
/// # Errors
/// Only fails on internal writer errors.
pub fn error_body(condition: &PropName) -> Result<String, XmlBuildError> {
    let mut w = Writer::new(Cursor::new(Vec::new()));
    w.write_event(Event::Decl(BytesDecl::new("1.0", Some("utf-8"), None)))?;
    w.write_event(Event::Start(root_start("D:error")))?;
    write_node(&mut w, &Node::empty(condition.clone()))?;
    w.write_event(Event::End(BytesEnd::new("D:error")))?;
    Ok(String::from_utf8(w.into_inner().into_inner())?)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn empty_propfind_is_allprop() {
        assert_eq!(parse_propfind(b"").unwrap(), PropRequest::AllProp);
        assert_eq!(parse_propfind(b"  \n").unwrap(), PropRequest::AllProp);
    }

    #[test]
    fn propfind_prop_list_is_namespace_aware() {
        let body = br#"<?xml version="1.0" encoding="UTF-8"?>
            <A:propfind xmlns:A="DAV:" xmlns:B="http://calendarserver.org/ns/">
              <A:prop>
                <A:current-user-principal/>
                <B:getctag/>
                <resourcetype xmlns="DAV:"/>
                <x:foo xmlns:x="urn:example"></x:foo>
              </A:prop>
            </A:propfind>"#;
        assert_eq!(
            parse_propfind(body).unwrap(),
            PropRequest::Prop(vec![
                PropName::dav("current-user-principal"),
                PropName::calendarserver("getctag"),
                PropName::dav("resourcetype"),
                PropName::new("urn:example", "foo"),
            ])
        );
    }

    #[test]
    fn propfind_allprop_and_propname() {
        let all = br#"<propfind xmlns="DAV:"><allprop/></propfind>"#;
        assert_eq!(parse_propfind(all).unwrap(), PropRequest::AllProp);
        let names = br#"<propfind xmlns="DAV:"><propname/></propfind>"#;
        assert_eq!(parse_propfind(names).unwrap(), PropRequest::PropName);
    }

    #[test]
    fn prefix_alone_does_not_match() {
        // "D:" bound to a different namespace must not be treated as DAV:.
        let body = br#"<D:propfind xmlns:D="urn:not-dav"><D:allprop/></D:propfind>"#;
        assert_eq!(
            parse_propfind(body).unwrap_err(),
            XmlParseError::UnexpectedRoot
        );
    }

    #[test]
    fn rejects_doctype_and_entities() {
        let xxe = br#"<?xml version="1.0"?>
            <!DOCTYPE propfind [<!ENTITY xxe SYSTEM "file:///etc/passwd">]>
            <propfind xmlns="DAV:"><prop>&xxe;</prop></propfind>"#;
        assert_eq!(parse_propfind(xxe).unwrap_err(), XmlParseError::Doctype);
        let unknown = br#"<propfind xmlns="DAV:"><prop>&foo;</prop></propfind>"#;
        assert_eq!(
            parse_propfind(unknown).unwrap_err(),
            XmlParseError::UnknownEntity
        );
    }

    #[test]
    fn rejects_malformed_and_undeclared_prefix() {
        assert!(parse_propfind(b"<propfind xmlns=\"DAV:\"><prop>").is_err());
        assert!(parse_propfind(b"<a></b>").is_err());
        assert!(parse_propfind(b"<x:propfind/>").is_err());
        assert!(parse_propfind(b"<propfind xmlns=\"DAV:\"/><second/>").is_err());
        assert!(parse_propfind(&[0xff, 0xfe, 0x00]).is_err());
    }

    #[test]
    fn rejects_deep_nesting() {
        let body = "<a>".repeat(100) + &"</a>".repeat(100);
        assert_eq!(
            parse_propfind(body.as_bytes()).unwrap_err(),
            XmlParseError::TooDeep
        );
    }

    #[test]
    fn parses_multiget_with_hrefs_and_entities() {
        let body = br#"<?xml version="1.0" encoding="utf-8"?>
            <C:addressbook-multiget xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:carddav">
              <D:prop><D:getetag/><C:address-data/></D:prop>
              <D:href>/carddav/demo/default/a.vcf</D:href>
              <D:href>
                /carddav/demo/default/b&amp;c.vcf
              </D:href>
              <D:href><![CDATA[/x&y.vcf]]></D:href>
            </C:addressbook-multiget>"#;
        assert_eq!(
            parse_report(body).unwrap(),
            ReportRequest::AddressbookMultiget {
                props: PropRequest::Prop(vec![
                    PropName::dav("getetag"),
                    PropName::carddav("address-data")
                ]),
                hrefs: vec![
                    "/carddav/demo/default/a.vcf".into(),
                    "/carddav/demo/default/b&c.vcf".into(),
                    "/x&y.vcf".into(),
                ],
            }
        );
    }

    #[test]
    fn parses_query_and_unsupported_reports() {
        let query =
            br#"<C:addressbook-query xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:carddav">
              <D:prop><D:getetag/></D:prop>
              <C:filter><C:prop-filter name="FN"/></C:filter>
            </C:addressbook-query>"#;
        assert_eq!(
            parse_report(query).unwrap(),
            ReportRequest::AddressbookQuery {
                props: PropRequest::Prop(vec![PropName::dav("getetag")])
            }
        );
        let sync = br#"<D:sync-collection xmlns:D="DAV:"><D:sync-token/></D:sync-collection>"#;
        assert_eq!(
            parse_report(sync).unwrap(),
            ReportRequest::Unsupported(PropName::dav("sync-collection"))
        );
        assert_eq!(
            parse_report(b"").unwrap(),
            ReportRequest::AddressbookQuery {
                props: default_report_props()
            }
        );
        assert!(parse_report(b"<a>").is_err());
    }

    #[test]
    fn multistatus_groups_found_and_missing_props() {
        let xml = multistatus(&[
            DavResponse::Props {
                href: "/carddav/demo/default/".into(),
                found: vec![
                    (
                        PropName::dav("resourcetype"),
                        PropValue::Nodes(vec![
                            Node::empty(PropName::dav("collection")),
                            Node::empty(PropName::carddav("addressbook")),
                        ]),
                    ),
                    (
                        PropName::calendarserver("getctag"),
                        PropValue::Text("\"abc\"".into()),
                    ),
                    (
                        PropName::dav("current-user-principal"),
                        PropValue::Hrefs(vec!["/carddav/_principals/x/".into()]),
                    ),
                ],
                not_found: vec![PropName::new("urn:example", "foo")],
            },
            DavResponse::Status {
                href: "/carddav/demo/default/missing.vcf".into(),
                status: 404,
            },
        ])
        .unwrap();
        assert!(xml.contains(r#"xmlns:CS="http://calendarserver.org/ns/""#));
        assert!(xml.contains("<D:resourcetype><D:collection/><C:addressbook/></D:resourcetype>"));
        assert!(xml.contains("<CS:getctag>&quot;abc&quot;</CS:getctag>"));
        assert!(xml.contains(
            "<D:current-user-principal><D:href>/carddav/_principals/x/</D:href></D:current-user-principal>"
        ));
        assert!(xml.contains(
            r#"<D:prop><foo xmlns="urn:example"/></D:prop><D:status>HTTP/1.1 404 Not Found</D:status>"#
        ));
        assert!(xml.contains(
            "<D:href>/carddav/demo/default/missing.vcf</D:href><D:status>HTTP/1.1 404 Not Found</D:status>"
        ));
        // Output must itself be parseable XML.
        assert!(parse_tree(xml.as_bytes()).unwrap().is_some());
    }

    #[test]
    fn text_values_are_escaped() {
        let xml = multistatus(&[DavResponse::Props {
            href: "/a&b".into(),
            found: vec![(
                PropName::carddav("address-data"),
                PropValue::Text("BEGIN:VCARD\r\nFN:A <B> & C\r\nEND:VCARD\r\n".into()),
            )],
            not_found: vec![],
        }])
        .unwrap();
        assert!(xml.contains("<D:href>/a&amp;b</D:href>"));
        assert!(xml.contains("FN:A &lt;B&gt; &amp; C"));
    }

    #[test]
    fn streamed_pieces_equal_complete_multistatus() {
        let responses = vec![
            DavResponse::Status {
                href: "/a".into(),
                status: 404,
            },
            DavResponse::Props {
                href: "/b".into(),
                found: vec![(PropName::dav("getetag"), PropValue::Text("\"1\"".into()))],
                not_found: vec![],
            },
        ];
        let streamed = multistatus_open().unwrap()
            + &responses_fragment(&responses[..1]).unwrap()
            + &responses_fragment(&responses[1..]).unwrap()
            + MULTISTATUS_CLOSE;
        assert_eq!(streamed, multistatus(&responses).unwrap());
        assert!(parse_tree(streamed.as_bytes()).unwrap().is_some());
    }

    #[test]
    fn error_body_contains_condition() {
        let xml = error_body(&PropName::dav("supported-report")).unwrap();
        assert!(xml.contains("<D:error"));
        assert!(xml.contains("<D:supported-report/>"));
    }
}

//! vCard 3.0 (RFC 2426) generation.
//!
//! galcard serves vCard 3.0 only: RFC 6352 (`CardDAV`) requires servers to
//! support it, and it is the format the iOS Contacts app reads and writes
//! natively. Serving a single version keeps one representation, and therefore
//! one entity tag, per contact.

use domain::Contact;
use sha2::{Digest, Sha256};

/// The vCard version produced by [`build_vcard`].
pub const VCARD_VERSION: &str = "3.0";

/// Bumped whenever the generated representation changes, so that the entity tags
/// (and with them the collection ctag) change and clients download the new
/// format even if the contact itself did not change.
const FORMAT_REVISION: &[u8] = b"vcard-3.0/r2";

#[derive(Debug, Clone, Default)]
pub struct VcardOptions {
    pub include_mobile_phone: bool,
}

/// Builds a vCard 3.0 for `contact`, with CRLF line endings and folded lines.
#[must_use]
pub fn build_vcard(contact: &Contact, options: &VcardOptions) -> String {
    let mut lines = vec![
        "BEGIN:VCARD".to_string(),
        format!("VERSION:{VCARD_VERSION}"),
    ];
    push(&mut lines, "UID", &contact.carddav_uid());

    // FN and N are both mandatory in vCard 3.0.
    let fn_value = contact
        .display_name
        .clone()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| name_join(contact.given_name.as_deref(), contact.surname.as_deref()))
        .or_else(|| contact.email.clone())
        .or_else(|| contact.user_principal_name.clone())
        .unwrap_or_default();
    lines.push(format!("FN:{}", escape_text(&fn_value)));
    // N: family; given; additional; prefixes; suffixes
    // iOS Contacts builds the shown name from N and ignores FN. Entra accounts
    // without first and last name (service or shared accounts) would show up
    // without any name, so FN goes into the family component in that case.
    let surname = contact.surname.as_deref().unwrap_or_default();
    let given = contact.given_name.as_deref().unwrap_or_default();
    let (family, given) = if surname.trim().is_empty() && given.trim().is_empty() {
        (fn_value.as_str(), "")
    } else {
        (surname, given)
    };
    lines.push(format!("N:{}", structured(&[family, given, "", "", ""])));

    if let Some(v) = contact
        .email
        .as_deref()
        .or(contact.user_principal_name.as_deref())
    {
        push(&mut lines, "EMAIL;TYPE=INTERNET,WORK", v);
    }
    if let Some(v) = contact.business_phone.as_deref() {
        push(&mut lines, "TEL;TYPE=WORK,VOICE", v);
    }
    if options.include_mobile_phone {
        if let Some(v) = contact.mobile_phone.as_deref() {
            push(&mut lines, "TEL;TYPE=CELL,VOICE", v);
        }
    }
    // ORG: organization name; organizational unit (shown as "department" by iOS).
    let company = contact.company_name.as_deref().unwrap_or_default();
    let department = contact.department.as_deref().unwrap_or_default();
    if !company.trim().is_empty() || !department.trim().is_empty() {
        if department.trim().is_empty() {
            lines.push(format!("ORG:{}", structured(&[company])));
        } else {
            lines.push(format!("ORG:{}", structured(&[company, department])));
        }
    }
    if let Some(v) = contact.job_title.as_deref() {
        push(&mut lines, "TITLE", v);
    }
    if let Some(v) = contact.office_location.as_deref() {
        if !v.trim().is_empty() {
            // ADR: PO box; extended address; street; locality; region; postal code; country.
            // Graph's officeLocation is free text (e.g. "Building 4, Room 2.12"); it goes
            // into the street component so clients actually display it.
            lines.push(format!(
                "ADR;TYPE=WORK:{}",
                structured(&["", "", v, "", "", "", ""])
            ));
        }
    }
    lines.push("END:VCARD".to_string());
    fold_lines(&lines).join("\r\n") + "\r\n"
}

/// Entity tag of the vCard produced for `contact` with `options`.
#[must_use]
pub fn contact_etag(contact: &Contact, options: &VcardOptions) -> String {
    etag_for(contact.id, contact.updated_at.timestamp_micros(), options)
}

/// Same as [`contact_etag`], for callers that only loaded the ID and the
/// `updated_at` timestamp (in microseconds) of a contact.
#[must_use]
pub fn etag_for(id: uuid::Uuid, updated_at_micros: i64, options: &VcardOptions) -> String {
    let mut h = Sha256::new();
    h.update(id.as_bytes());
    h.update(updated_at_micros.to_le_bytes());
    h.update([u8::from(options.include_mobile_phone)]);
    h.update(FORMAT_REVISION);
    format!("\"{}\"", hex::encode(h.finalize()))
}

fn push(lines: &mut Vec<String>, key: &str, value: &str) {
    if !value.trim().is_empty() {
        lines.push(format!("{key}:{}", escape_text(value)));
    }
}

fn name_join(g: Option<&str>, s: Option<&str>) -> Option<String> {
    let n = [g.unwrap_or(""), s.unwrap_or("")]
        .into_iter()
        .filter(|x| !x.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    (!n.is_empty()).then_some(n)
}

/// Escapes a TEXT value per RFC 2426 section 4: backslash, comma, semicolon
/// and newlines. Carriage returns are dropped (a CRLF becomes `\n`).
#[must_use]
pub fn escape_text(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for ch in v.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            ';' => out.push_str("\\;"),
            ',' => out.push_str("\\,"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            c => out.push(c),
        }
    }
    out
}

/// Builds a structured value (N, ORG, ADR): every component is escaped on its
/// own and the components are joined with unescaped `;`.
#[must_use]
pub fn structured(components: &[&str]) -> String {
    components
        .iter()
        .map(|c| escape_text(c))
        .collect::<Vec<_>>()
        .join(";")
}

fn fold_lines(lines: &[String]) -> Vec<String> {
    lines
        .iter()
        .flat_map(|line| fold_line_bytes(line))
        .collect()
}

fn fold_line_bytes(line: &str) -> Vec<String> {
    if line.len() <= 75 {
        return vec![line.to_string()];
    }

    let mut out = Vec::new();
    let mut start = 0usize;
    let mut first = true;
    while start < line.len() {
        let max_bytes = if first { 75 } else { 74 };
        let mut end = (start + max_bytes).min(line.len());
        while end > start && !line.is_char_boundary(end) {
            end -= 1;
        }
        if end == start {
            end = line[start..]
                .char_indices()
                .nth(1)
                .map_or(line.len(), |(idx, _)| start + idx);
        }
        let part = &line[start..end];
        out.push(if first {
            part.to_string()
        } else {
            format!(" {part}")
        });
        start = end;
        first = false;
    }
    out
}

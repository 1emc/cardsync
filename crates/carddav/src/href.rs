//! Helpers for interpreting `DAV:href` values sent by clients.

use uuid::Uuid;

fn hex_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Decodes `%XX` escapes. Returns `None` for invalid escapes or non-UTF-8 results.
#[must_use]
pub fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = hex_value(*bytes.get(i + 1)?)?;
            let lo = hex_value(*bytes.get(i + 2)?)?;
            out.push(hi << 4 | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Returns the decoded path of an href, which may be an absolute URL
/// (`https://host/path`) or an absolute path. Query and fragment are dropped.
#[must_use]
pub fn href_path(href: &str) -> Option<String> {
    let href = href.trim();
    let path = if let Some(pos) = href.find("://") {
        let rest = &href[pos + 3..];
        &rest[rest.find('/')?..]
    } else {
        href
    };
    let path = path.split(['?', '#']).next().unwrap_or_default();
    if !path.starts_with('/') {
        return None;
    }
    percent_decode(path)
}

/// Extracts the contact ID from an href of the form
/// `<collection_path><uuid>.vcf`, where `collection_path` ends with `/`.
#[must_use]
pub fn contact_id_from_href(href: &str, collection_path: &str) -> Option<Uuid> {
    let path = href_path(href)?;
    let rest = path.strip_prefix(collection_path)?;
    let id = rest.strip_suffix(".vcf")?;
    if id.contains('/') {
        return None;
    }
    Uuid::parse_str(id).ok()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const ID: &str = "0b9c6f7e-8f3a-4c7e-9d2a-1f2e3d4c5b6a";

    #[test]
    fn accepts_paths_urls_and_encoded_hrefs() {
        let expected = Uuid::parse_str(ID).unwrap();
        let col = "/carddav/demo/default/";
        for href in [
            format!("/carddav/demo/default/{ID}.vcf"),
            format!("https://carddav.example.com/carddav/demo/default/{ID}.vcf"),
            format!("http://127.0.0.1:3000/carddav/demo/default/{ID}.vcf?x=1"),
            format!("/carddav/demo/%64efault/{ID}%2Evcf"),
        ] {
            assert_eq!(contact_id_from_href(&href, col), Some(expected), "{href}");
        }
    }

    #[test]
    fn rejects_foreign_or_malformed_hrefs() {
        let col = "/carddav/demo/default/";
        for href in [
            format!("/carddav/other/default/{ID}.vcf"),
            format!("/carddav/demo/default/{ID}"),
            format!("/carddav/demo/default/x/{ID}.vcf"),
            "/carddav/demo/default/not-a-uuid.vcf".to_string(),
            format!("carddav/demo/default/{ID}.vcf"),
            "/carddav/demo/default/%zz.vcf".to_string(),
            "https://host".to_string(),
        ] {
            assert_eq!(contact_id_from_href(&href, col), None, "{href}");
        }
    }
}

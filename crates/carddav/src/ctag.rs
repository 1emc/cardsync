//! Collection tag (`CS:getctag`) for an address book.

use sha2::{Digest, Sha256};
use std::fmt::Write as _;

/// Derives a collection tag from the entity tags (`ETag`) of every delivered address object.
///
/// The value changes whenever a contact is added, changed, or removed from the
/// delivered set (deleted or suppressed), because the entity tags of all delivered
/// contacts are hashed together with their count. The order of the input
/// does not matter.
#[must_use]
pub fn collection_ctag<'a, I>(etags: I) -> String
where
    I: IntoIterator<Item = &'a str>,
{
    let mut sorted: Vec<&str> = etags.into_iter().collect();
    sorted.sort_unstable();
    let mut hasher = Sha256::new();
    hasher.update((sorted.len() as u64).to_le_bytes());
    for etag in &sorted {
        hasher.update((etag.len() as u64).to_le_bytes());
        hasher.update(etag.as_bytes());
    }
    let mut out = String::with_capacity(66);
    out.push('"');
    for byte in hasher.finalize() {
        let _ = write!(out, "{byte:02x}");
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::collection_ctag;

    #[test]
    fn ctag_is_order_independent_and_changes_on_membership() {
        let a = collection_ctag(["\"1\"", "\"2\""]);
        assert_eq!(a, collection_ctag(["\"2\"", "\"1\""]));
        assert_ne!(a, collection_ctag(["\"1\""]));
        assert_ne!(a, collection_ctag(["\"1\"", "\"3\""]));
        assert_ne!(collection_ctag([]), collection_ctag(["\"1\""]));
        assert!(a.starts_with('"') && a.ends_with('"') && a.len() == 66);
    }
}

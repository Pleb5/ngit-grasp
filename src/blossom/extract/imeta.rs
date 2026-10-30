//! NIP-92 `imeta` tag parsing.

use nostr_sdk::prelude::Url;

use super::scan::{blob_url, hash_in_url};
use crate::blossom::types::Sha256;

/// One parsed `imeta` tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Imeta {
    pub sha256: Sha256,
    /// `url` first, then each `fallback`, in tag order.
    pub sources: Vec<Url>,
    pub mime: Option<String>,
    pub size: Option<u64>,
}

/// Parse `["imeta", "url https://...", "x <hex>", "m image/png", ...]`.
///
/// The hash comes from `x`, else from the `url`'s last path segment. Tags
/// naming no hash are ignored.
pub fn parse(values: &[String]) -> Option<Imeta> {
    if values.first().map(String::as_str) != Some("imeta") {
        return None;
    }
    let mut url = None;
    let mut fallbacks = Vec::new();
    let mut sha = None;
    let mut mime = None;
    let mut size = None;
    for entry in &values[1..] {
        let Some((key, value)) = entry.split_once(' ') else {
            continue;
        };
        let value = value.trim();
        match key {
            "url" => url = parse_http_url(value),
            "fallback" => fallbacks.extend(parse_http_url(value)),
            "x" => sha = Sha256::parse_hex(value),
            "m" => mime = Some(value.to_ascii_lowercase()),
            "size" => size = value.parse().ok(),
            _ => {}
        }
    }
    let sha = sha.or_else(|| url.as_ref().and_then(hash_in_url))?;
    let sources = url.into_iter().chain(fallbacks).collect();
    Some(Imeta {
        sha256: sha,
        sources,
        mime,
        size,
    })
}

fn parse_http_url(value: &str) -> Option<Url> {
    if let Some((_, url)) = blob_url(value) {
        return Some(url);
    }
    let url = Url::parse(value).ok()?;
    (matches!(url.scheme(), "http" | "https") && url.host_str().is_some()).then_some(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tag(entries: &[&str]) -> Vec<String> {
        entries.iter().map(|entry| entry.to_string()).collect()
    }

    #[test]
    fn x_url_fallback_mime_and_size() {
        let a = "a".repeat(64);
        let parsed = parse(&tag(&[
            "imeta",
            &format!("url https://cdn.example/{a}.png"),
            &format!("x {a}"),
            "m Image/PNG",
            "size 1234",
            &format!("fallback https://other.example/{a}"),
        ]))
        .unwrap();
        assert_eq!(parsed.sha256.to_hex(), a);
        assert_eq!(parsed.sources.len(), 2);
        assert_eq!(parsed.mime.as_deref(), Some("image/png"));
        assert_eq!(parsed.size, Some(1234));
    }

    #[test]
    fn hash_from_url_when_x_missing() {
        let a = "b".repeat(64);
        let parsed = parse(&tag(&["imeta", &format!("url https://cdn.example/{a}")])).unwrap();
        assert_eq!(parsed.sha256.to_hex(), a);
    }

    #[test]
    fn no_hash_is_ignored() {
        assert!(parse(&tag(&["imeta", "url https://cdn.example/photo.png"])).is_none());
        assert!(parse(&tag(&["e", "x"])).is_none());
    }
}

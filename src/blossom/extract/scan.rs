//! Generic URL and `blossom:` URI scanning of tags and content.

use nostr_sdk::prelude::Url;

use crate::blossom::types::Sha256;

/// One hash found by scanning, with whatever the token said about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanHit {
    pub sha256: Sha256,
    pub source: Option<Url>,
    /// BUD-10 `xs` server hints, already joined with the hash.
    pub hinted_sources: Vec<Url>,
    pub size: Option<u64>,
}

const TRAILING: &[char] = &['.', ',', ';', ':', ')', ']', '}', '>', '"', '\''];

/// The hash named by a URL's last path segment, before an optional `.ext`.
pub fn hash_in_url(url: &Url) -> Option<Sha256> {
    let segment = url.path_segments()?.next_back()?;
    let stem = segment.split('.').next()?;
    Sha256::parse_hex(stem)
}

/// Parse an `http(s)` URL whose last path segment names a hash.
pub fn blob_url(token: &str) -> Option<(Sha256, Url)> {
    let url = Url::parse(token).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return None;
    }
    let sha = hash_in_url(&url)?;
    Some((sha, url))
}

/// Parse a BUD-10 `blossom:<sha256>[.ext][?xs=<server>&sz=<bytes>]` URI.
pub fn blossom_uri(token: &str) -> Option<ScanHit> {
    let rest = token.strip_prefix("blossom:")?;
    let (path, query) = match rest.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (rest, None),
    };
    let stem = path.split('.').next()?;
    let sha = Sha256::parse_hex(stem)?;
    let mut hinted_sources = Vec::new();
    let mut size = None;
    for pair in query.unwrap_or("").split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        match key {
            "xs" => {
                let server = if value.contains("://") {
                    value.to_string()
                } else {
                    format!("https://{value}")
                };
                if let Ok(mut server) = Url::parse(&server) {
                    if matches!(server.scheme(), "http" | "https") && server.host_str().is_some() {
                        server.set_query(None);
                        server.set_fragment(None);
                        server.set_path(&format!("/{}", sha.to_hex()));
                        hinted_sources.push(server);
                    }
                }
            }
            "sz" => size = value.parse().ok(),
            _ => {}
        }
    }
    Some(ScanHit {
        sha256: sha,
        source: None,
        hinted_sources,
        size,
    })
}

/// Scan one token (a content word or a tag value).
pub fn scan_token(token: &str, hits: &mut Vec<ScanHit>) {
    let token = token
        .trim_start_matches(['(', '[', '{', '<', '"', '\''])
        .trim_end_matches(TRAILING);
    if token.is_empty() {
        return;
    }
    if let Some(hit) = blossom_uri(token) {
        hits.push(hit);
        return;
    }
    // Markdown such as `![alt](https://...)` puts the URL mid-token.
    let start = token.find("https://").or_else(|| token.find("http://"));
    let Some(start) = start else {
        return;
    };
    let candidate = token[start..].trim_end_matches(TRAILING);
    if let Some((sha, url)) = blob_url(candidate) {
        hits.push(ScanHit {
            sha256: sha,
            source: Some(url),
            hinted_sources: Vec::new(),
            size: None,
        });
    }
}

/// Scan free text: tokens split on whitespace and angle brackets.
pub fn scan_text(text: &str, hits: &mut Vec<ScanHit>) {
    for token in text.split(|c: char| c.is_whitespace() || c == '<' || c == '>') {
        scan_token(token, hits);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(byte: char) -> String {
        std::iter::repeat_n(byte, 64).collect()
    }

    #[test]
    fn urls_with_extensions_and_trailing_punctuation() {
        let mut hits = Vec::new();
        let a = hex('a');
        scan_text(
            &format!("see https://cdn.example/{a}.png). and (http://b.example/x/{a}),"),
            &mut hits,
        );
        assert_eq!(hits.len(), 2);
        assert_eq!(
            hits[0].source.as_ref().unwrap().as_str(),
            format!("https://cdn.example/{a}.png")
        );
        assert_eq!(
            hits[1].source.as_ref().unwrap().as_str(),
            format!("http://b.example/x/{a}")
        );
    }

    #[test]
    fn markdown_and_angle_brackets() {
        let mut hits = Vec::new();
        let a = hex('b');
        scan_text(
            &format!("![shot](https://cdn.example/{a}.jpg) <https://x.example/{a}>"),
            &mut hits,
        );
        assert_eq!(hits.len(), 2);
    }

    #[test]
    fn non_hash_urls_and_other_schemes_are_ignored() {
        let mut hits = Vec::new();
        let a = hex('c');
        scan_text(
            &format!("https://example.com/page ftp://x.example/{a} https://e.example/{a}0"),
            &mut hits,
        );
        assert!(hits.is_empty());
    }

    #[test]
    fn uppercase_hex_is_normalised() {
        let mut hits = Vec::new();
        scan_text(&format!("https://cdn.example/{}", hex('D')), &mut hits);
        assert_eq!(hits[0].sha256.to_hex(), hex('d'));
    }

    #[test]
    fn blossom_uris_require_exactly_64_hex() {
        let a = hex('e');
        let hit = blossom_uri(&format!("blossom:{a}.pdf?xs=cdn.example&sz=42")).unwrap();
        assert_eq!(hit.sha256.to_hex(), a);
        assert_eq!(hit.size, Some(42));
        assert_eq!(
            hit.hinted_sources[0].as_str(),
            format!("https://cdn.example/{a}")
        );
        assert!(blossom_uri(&format!("blossom:{a}0")).is_none());
        assert!(blossom_uri("blossom:abc").is_none());
    }
}

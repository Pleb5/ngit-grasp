//! Blob descriptor parsing and validation, and the URL rules lifted from
//! ngit's Blossom client.

use nostr_sdk::prelude::Url;
use serde::{Deserialize, Serialize};

use super::{BlossomError, Permanent};
use crate::blossom::types::Sha256;

/// Descriptor bodies are capped before and during the read.
pub const MAX_DESCRIPTOR_BYTES: usize = 64 * 1024;
/// Error bodies are capped before logging.
pub const MAX_ERROR_BODY_BYTES: usize = 4 * 1024;
/// List bodies are capped as a whole.
pub const MAX_LIST_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobDescriptor {
    pub url: Url,
    pub sha256: Sha256,
    pub size: u64,
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default)]
    pub uploaded: u64,
}

fn bad(message: impl Into<String>) -> BlossomError {
    BlossomError::permanent(Permanent::BadDescriptor, message)
}

/// Parse a descriptor and check it commits to `sha` and, when known, `size`.
/// MIME is not compared: the same bytes can back differently typed files.
pub fn parse_descriptor(
    body: &[u8],
    sha: Sha256,
    size: Option<u64>,
) -> Result<BlobDescriptor, BlossomError> {
    if body.len() > MAX_DESCRIPTOR_BYTES {
        return Err(bad("descriptor exceeds the 64 KiB limit"));
    }
    if body.iter().all(u8::is_ascii_whitespace) {
        return Err(bad("descriptor missing"));
    }
    let descriptor: BlobDescriptor = serde_json::from_slice(body)
        .map_err(|error| bad(format!("invalid descriptor: {error}")))?;
    validate_descriptor(&descriptor, sha, size)?;
    Ok(descriptor)
}

pub fn validate_descriptor(
    descriptor: &BlobDescriptor,
    sha: Sha256,
    size: Option<u64>,
) -> Result<(), BlossomError> {
    if descriptor.sha256 != sha {
        return Err(bad("descriptor names a different SHA-256"));
    }
    if let Some(size) = size {
        if descriptor.size != size {
            return Err(bad(format!(
                "descriptor size {} differs from the expected {size}",
                descriptor.size
            )));
        }
    }
    validate_blob_url(&descriptor.url, sha)
}

/// Absolute `http(s)`, credential-free, query-free, naming the hash in its
/// last path segment.
pub fn validate_blob_url(url: &Url, sha: Sha256) -> Result<(), BlossomError> {
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(bad("descriptor URL must be an absolute HTTP or HTTPS URL"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(bad("descriptor URL must not contain credentials"));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(bad("descriptor URL must not contain a query or fragment"));
    }
    let named = url
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .and_then(|segment| segment.split('.').next())
        .and_then(Sha256::parse_hex);
    if named != Some(sha) {
        return Err(bad("descriptor URL does not name the requested SHA-256"));
    }
    Ok(())
}

/// Validate the configured keeper server URL: absolute `http(s)`,
/// credential-free, empty path, no query or fragment.
pub fn validate_server_url(url: &str) -> anyhow::Result<Url> {
    let mut server =
        Url::parse(url).map_err(|error| anyhow::anyhow!("invalid Blossom server URL: {error}"))?;
    if !matches!(server.scheme(), "http" | "https") || server.host_str().is_none() {
        anyhow::bail!("Blossom server URL must be an absolute HTTP or HTTPS URL");
    }
    if !server.username().is_empty() || server.password().is_some() {
        anyhow::bail!("Blossom server URL must not contain embedded credentials");
    }
    if !matches!(server.path(), "" | "/") || server.query().is_some() || server.fragment().is_some()
    {
        anyhow::bail!("Blossom server URL must not contain a path, query, or fragment");
    }
    server.set_path("/");
    Ok(server)
}

/// Remote text made safe for logs: control and bidi characters dropped,
/// whitespace collapsed, capped at [`MAX_ERROR_BODY_BYTES`].
pub fn sanitize_remote_text(input: &[u8]) -> String {
    let input = &input[..input.len().min(MAX_ERROR_BODY_BYTES)];
    String::from_utf8_lossy(input)
        .chars()
        .filter_map(|character| {
            if character.is_whitespace() {
                Some(' ')
            } else if character.is_control() || is_bidi_control(character) {
                None
            } else {
                Some(character)
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_bidi_control(character: char) -> bool {
    matches!(
        character,
        '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha() -> Sha256 {
        Sha256([0xcd; 32])
    }

    fn body(url: &str, sha: &str, size: u64) -> Vec<u8> {
        serde_json::json!({"url": url, "sha256": sha, "size": size, "type": "image/png", "uploaded": 1})
            .to_string()
            .into_bytes()
    }

    #[test]
    fn valid_descriptor_parses() {
        let hex = sha().to_hex();
        let descriptor = parse_descriptor(
            &body(&format!("https://b.example/{hex}.png"), &hex, 5),
            sha(),
            Some(5),
        )
        .unwrap();
        assert_eq!(descriptor.size, 5);
        assert_eq!(descriptor.mime.as_deref(), Some("image/png"));
        // Unknown size is not compared.
        parse_descriptor(
            &body(&format!("https://b.example/{hex}"), &hex, 5),
            sha(),
            None,
        )
        .unwrap();
    }

    #[test]
    fn descriptor_must_commit_to_hash_size_and_url() {
        let hex = sha().to_hex();
        let other = Sha256([1; 32]).to_hex();
        let cases = [
            body(&format!("https://b.example/{hex}"), &other, 5),
            body(&format!("https://b.example/{hex}"), &hex, 6),
            body(&format!("https://b.example/{other}"), &hex, 5),
            body(&format!("https://u:p@b.example/{hex}"), &hex, 5),
            body(&format!("https://b.example/{hex}?q=1"), &hex, 5),
            body(&format!("ftp://b.example/{hex}"), &hex, 5),
            b"".to_vec(),
            b"{".to_vec(),
            vec![b' '; MAX_DESCRIPTOR_BYTES + 1],
        ];
        for case in cases {
            let error = parse_descriptor(&case, sha(), Some(5)).unwrap_err();
            assert!(error.is_permanent(Permanent::BadDescriptor), "{error}");
        }
    }

    #[test]
    fn server_url_rules() {
        assert_eq!(
            validate_server_url("https://blossom.example")
                .unwrap()
                .as_str(),
            "https://blossom.example/"
        );
        validate_server_url("http://127.0.0.1:3000/").unwrap();
        for url in [
            "https://blossom.example/path",
            "https://u:p@blossom.example",
            "https://blossom.example/?q",
            "https://blossom.example/#f",
            "ftp://blossom.example",
            "blossom.example",
        ] {
            assert!(validate_server_url(url).is_err(), "{url}");
        }
    }

    #[test]
    fn remote_text_is_sanitised() {
        assert_eq!(
            sanitize_remote_text("bad\u{202e}\x1b[31m  thing\n".as_bytes()),
            "bad[31m thing"
        );
        assert!(sanitize_remote_text(&vec![b'a'; 10_000]).len() <= MAX_ERROR_BODY_BYTES);
    }
}

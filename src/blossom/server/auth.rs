//! BUD-11 authorization tokens signed with the keeper key.
//!
//! One token per request, no cache: tokens are hash-scoped so reuse is rare
//! and signing is cheap.

use std::time::Duration;

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use nostr_sdk::prelude::*;

use crate::blossom::types::Sha256;

pub const TOKEN_CONTENT: &str = "ngit-grasp blob retention";

/// The `t` tag of a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthAction {
    Upload,
    Delete,
    List,
}

impl AuthAction {
    pub fn as_str(self) -> &'static str {
        match self {
            AuthAction::Upload => "upload",
            AuthAction::Delete => "delete",
            AuthAction::List => "list",
        }
    }
}

/// The default `server` tag: the keeper server host, lowercased, no port.
pub fn default_auth_server(base: &Url) -> String {
    base.host_str().unwrap_or_default().to_ascii_lowercase()
}

/// Sign a kind 24242 token.
pub fn token(
    keys: &Keys,
    action: AuthAction,
    sha: Option<Sha256>,
    server: &str,
    lifetime: Duration,
    now: Timestamp,
) -> anyhow::Result<Event> {
    let mut tags = vec![Tag::parse(["t", action.as_str()])?];
    if let Some(sha) = sha {
        tags.push(Tag::parse(["x", sha.to_hex().as_str()])?);
    }
    if !server.is_empty() {
        tags.push(Tag::parse(["server", server])?);
    }
    tags.push(Tag::expiration(Timestamp::from(
        now.as_secs().saturating_add(lifetime.as_secs()),
    )));
    let event = EventBuilder::new(Kind::BlossomAuth, TOKEN_CONTENT)
        .tags(tags)
        .custom_created_at(now)
        .finalize(keys)?;
    Ok(event)
}

/// `Authorization` header values: URL-safe unpadded (current BUD-11) first,
/// then standard padded for servers predating it.
pub fn header_values(event: &Event) -> (String, String) {
    let json = event.as_json();
    (
        format!("Nostr {}", URL_SAFE_NO_PAD.encode(json.as_bytes())),
        format!("Nostr {}", STANDARD.encode(json.as_bytes())),
    )
}

/// Whether a response to the first encoding warrants one retry with the
/// legacy encoding.
pub fn retry_with_legacy_encoding(status: u16) -> bool {
    matches!(status, 400 | 401 | 404)
}

/// Decode either encoding back to the token. Used by tests and the fake.
pub fn decode_header(value: &str) -> Option<Event> {
    let encoded = value.strip_prefix("Nostr ")?;
    let bytes = URL_SAFE_NO_PAD
        .decode(encoded)
        .or_else(|_| STANDARD.decode(encoded))
        .ok()?;
    Event::from_json(bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tag_values(event: &Event, name: &str) -> Vec<String> {
        event
            .tags
            .iter()
            .filter(|tag| tag.as_slice().first().map(String::as_str) == Some(name))
            .filter_map(|tag| tag.as_slice().get(1).cloned())
            .collect()
    }

    #[test]
    fn upload_token_names_one_hash_server_and_expiry() {
        let keys = Keys::generate();
        let sha = Sha256([7; 32]);
        let now = Timestamp::from(1_700_000_000);
        let event = token(
            &keys,
            AuthAction::Upload,
            Some(sha),
            "blossom.example",
            Duration::from_secs(300),
            now,
        )
        .unwrap();
        assert_eq!(event.kind, Kind::BlossomAuth);
        assert_eq!(event.content, TOKEN_CONTENT);
        assert_eq!(event.pubkey, keys.public_key());
        assert_eq!(tag_values(&event, "t"), vec!["upload"]);
        assert_eq!(tag_values(&event, "x"), vec![sha.to_hex()]);
        assert_eq!(tag_values(&event, "server"), vec!["blossom.example"]);
        assert_eq!(
            tag_values(&event, "expiration"),
            vec![(1_700_000_000u64 + 300).to_string()]
        );
        event.verify().unwrap();
    }

    #[test]
    fn list_token_has_no_hash() {
        let event = token(
            &Keys::generate(),
            AuthAction::List,
            None,
            "b.example",
            Duration::from_secs(1),
            Timestamp::now(),
        )
        .unwrap();
        assert!(tag_values(&event, "x").is_empty());
        assert_eq!(tag_values(&event, "t"), vec!["list"]);
    }

    #[test]
    fn both_encodings_decode() {
        let event = token(
            &Keys::generate(),
            AuthAction::Delete,
            Some(Sha256([1; 32])),
            "b.example",
            Duration::from_secs(1),
            Timestamp::now(),
        )
        .unwrap();
        let (url_safe, standard) = header_values(&event);
        assert!(!url_safe.contains('=') && !url_safe.contains('+') && !url_safe.contains('/'));
        assert_eq!(decode_header(&url_safe).unwrap().id, event.id);
        assert_eq!(decode_header(&standard).unwrap().id, event.id);
    }

    #[test]
    fn legacy_retry_only_on_400_401_404() {
        for status in [400, 401, 404] {
            assert!(retry_with_legacy_encoding(status));
        }
        for status in [200, 201, 403, 409, 413, 500] {
            assert!(!retry_with_legacy_encoding(status));
        }
    }

    #[test]
    fn default_server_is_lowercase_host_without_port() {
        let base = Url::parse("https://Blossom.Example:8443").unwrap();
        assert_eq!(default_auth_server(&base), "blossom.example");
    }
}

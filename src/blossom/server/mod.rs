//! Everything that talks to a Blossom server, behind one trait.
//!
//! [`BlossomServer`] covers exactly the standard operations the retention
//! model uses, plus the source fetches of the re-upload fallback, so nothing
//! above it depends on a particular client. The owned HTTP client and the
//! in-memory fake are its two implementations.

pub mod auth;
pub mod descriptor;
pub mod fake;
pub mod http;
pub mod probe;

use std::fmt;
use std::io::Write;

use async_trait::async_trait;
use futures_util::{Stream, StreamExt};
use nostr_sdk::prelude::{PublicKey, Url};
use tokio::time::Instant;

pub use descriptor::BlobDescriptor;

use crate::blossom::types::Sha256;

/// Response to an unauthenticated `HEAD /<sha>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobHead {
    pub size: u64,
    pub mime: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimOutcome {
    Claimed(BlobDescriptor),
    NotPresent,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseOutcome {
    Released,
    NotOwned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListPage {
    pub until: Option<u64>,
    pub cursor: Option<Sha256>,
    pub limit: usize,
}

impl ListPage {
    pub fn first(limit: usize) -> Self {
        Self {
            until: None,
            cursor: None,
            limit,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListResult {
    pub blobs: Vec<BlobDescriptor>,
    pub next: Option<ListPage>,
}

/// A hashed, size-checked temporary file: the body of the re-upload
/// fallback.
pub struct VerifiedBody {
    file: tempfile::NamedTempFile,
    pub sha256: Sha256,
    pub size: u64,
    pub mime: Option<String>,
}

impl fmt::Debug for VerifiedBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VerifiedBody")
            .field("sha256", &self.sha256)
            .field("size", &self.size)
            .field("mime", &self.mime)
            .finish_non_exhaustive()
    }
}

impl VerifiedBody {
    pub fn path(&self) -> &std::path::Path {
        self.file.path()
    }

    /// Read the whole body back. Intended for tests and small bodies.
    pub fn read_all(&self) -> std::io::Result<Vec<u8>> {
        std::fs::read(self.file.path())
    }

    /// Verify an in-memory body against `expected` under `max_bytes`.
    pub fn from_bytes(
        bytes: &[u8],
        expected: Sha256,
        max_bytes: u64,
        mime: Option<String>,
    ) -> Result<Self, BlossomError> {
        if bytes.len() as u64 > max_bytes {
            return Err(BlossomError::permanent(
                Permanent::SourceTooLarge,
                format!(
                    "body of {} bytes exceeds the {max_bytes} byte cap",
                    bytes.len()
                ),
            ));
        }
        let actual = Sha256::digest(bytes);
        if actual != expected {
            return Err(BlossomError::permanent(
                Permanent::HashMismatch,
                format!("body hashes to {actual}, expected {expected}"),
            ));
        }
        let mut file = tempfile::NamedTempFile::new()
            .map_err(|error| BlossomError::local(format!("temporary file: {error}")))?;
        file.write_all(bytes)
            .map_err(|error| BlossomError::local(format!("temporary file: {error}")))?;
        Ok(Self {
            file,
            sha256: expected,
            size: bytes.len() as u64,
            mime,
        })
    }
}

/// Message of a `SourceTooLarge` error for a body that grew past the cap.
pub const BODY_OVER_CAP: &str = "source body exceeds the cap";
/// Message of a `SourceTooLarge` error for a body that grew past the cap
/// after its `Content-Length` claimed to fit: the mark of a lying host.
pub const BODY_OVER_CLAIMED_LENGTH: &str =
    "source body exceeds the cap although its Content-Length fit";

/// Stream a body into a temporary file while hashing it.
///
/// Stops with `SourceTooLarge` the moment the running total exceeds
/// `max_bytes`, with `Retryable(Timeout)` when fewer than
/// `min_bytes_per_minute` arrive in any one-minute window (0 disables the
/// check), and with `HashMismatch` when the digest differs from `expected`.
/// `claimed_length` is the response's `Content-Length`, which decides the
/// message of an oversize error.
pub async fn copy_verified<S, E>(
    mut stream: S,
    expected: Sha256,
    max_bytes: u64,
    min_bytes_per_minute: u64,
    claimed_length: Option<u64>,
    mime: Option<String>,
) -> Result<VerifiedBody, BlossomError>
where
    S: Stream<Item = Result<bytes::Bytes, E>> + Unpin,
    E: fmt::Display,
{
    const WINDOW: std::time::Duration = std::time::Duration::from_secs(60);
    let mut file = tempfile::NamedTempFile::new()
        .map_err(|error| BlossomError::local(format!("temporary file: {error}")))?;
    let mut engine = bitcoin_hashes::sha256::Hash::engine();
    let mut total: u64 = 0;
    let mut window_start = Instant::now();
    let mut window_bytes: u64 = 0;
    loop {
        let next = if min_bytes_per_minute == 0 {
            stream.next().await
        } else {
            let window_end = window_start + WINDOW;
            match tokio::time::timeout_at(window_end, stream.next()).await {
                Ok(next) => next,
                Err(_) if window_bytes >= min_bytes_per_minute => {
                    // A completed rate window is not a transfer deadline.
                    // Keep waiting, but require progress in the next window too.
                    window_start = Instant::now();
                    window_bytes = 0;
                    continue;
                }
                Err(_) => {
                    return Err(BlossomError::retryable(
                        Retryable::Timeout,
                        format!(
                            "source delivered {window_bytes} bytes in one minute, below the \
                             {min_bytes_per_minute} byte minimum"
                        ),
                        false,
                    ))
                }
            }
        };
        let Some(chunk) = next else {
            break;
        };
        let chunk = chunk.map_err(|error| {
            BlossomError::retryable(Retryable::Transport, format!("source body: {error}"), false)
        })?;
        total = total.saturating_add(chunk.len() as u64);
        if total > max_bytes {
            return Err(over_cap(claimed_length, max_bytes));
        }
        bitcoin_hashes::HashEngine::input(&mut engine, &chunk);
        file.write_all(&chunk)
            .map_err(|error| BlossomError::local(format!("temporary file: {error}")))?;
        if min_bytes_per_minute > 0 {
            window_bytes = window_bytes.saturating_add(chunk.len() as u64);
            let now = Instant::now();
            if now >= window_start + WINDOW {
                if window_bytes < min_bytes_per_minute {
                    return Err(BlossomError::retryable(
                        Retryable::Timeout,
                        format!(
                            "source delivered {window_bytes} bytes in one minute, below the \
                             {min_bytes_per_minute} byte minimum"
                        ),
                        false,
                    ));
                }
                window_start = now;
                window_bytes = 0;
            }
        }
    }
    file.flush()
        .map_err(|error| BlossomError::local(format!("temporary file: {error}")))?;
    let actual = Sha256(bitcoin_hashes::sha256::Hash::from_engine(engine).to_byte_array());
    if actual != expected {
        return Err(BlossomError::permanent(
            Permanent::HashMismatch,
            format!("body hashes to {actual}, expected {expected}"),
        ));
    }
    Ok(VerifiedBody {
        file,
        sha256: expected,
        size: total,
        mime,
    })
}

/// The error for a body that exceeded `max_bytes`.
pub fn over_cap(claimed_length: Option<u64>, max_bytes: u64) -> BlossomError {
    let message = if claimed_length.is_some_and(|length| length <= max_bytes) {
        BODY_OVER_CLAIMED_LENGTH
    } else {
        BODY_OVER_CAP
    };
    BlossomError::permanent(
        Permanent::SourceTooLarge,
        format!("{message} of {max_bytes} bytes"),
    )
}

/// What the keeper server is configured to support. Drives behaviour; the
/// probe only reports disagreement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerCapabilities {
    /// Body-less `PUT /upload` adds ownership.
    pub hash_short_circuit: bool,
    /// `PUT /mirror` exists.
    pub mirror: bool,
    /// `GET /list/<pubkey>` exists for the keeper.
    pub list: bool,
}

impl ServerCapabilities {
    pub const NONE: Self = Self {
        hash_short_circuit: false,
        mirror: false,
        list: false,
    };
    pub const ALL: Self = Self {
        hash_short_circuit: true,
        mirror: true,
        list: true,
    };
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Observation {
    Confirmed,
    Contradicted,
    Unverifiable(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeReport {
    pub auth_ok: bool,
    pub hash_short_circuit: Observation,
    pub mirror: Observation,
    pub list: Observation,
}

impl ProbeReport {
    /// The report when the probe does not run.
    pub fn unverifiable(reason: &str) -> Self {
        Self {
            auth_ok: true,
            hash_short_circuit: Observation::Unverifiable(reason.to_string()),
            mirror: Observation::Unverifiable(reason.to_string()),
            list: Observation::Unverifiable(reason.to_string()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retryable {
    Transport,
    Timeout,
    RateLimited,
    ServerError,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permanent {
    Unauthorized,
    Forbidden,
    Banned,
    PaymentRequired,
    NotFound,
    Conflict,
    PayloadTooLarge,
    Unsupported,
    BadDescriptor,
    BadRequest,
    TargetRefused,
    SourceTooLarge,
    HashMismatch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Retryable(Retryable),
    Permanent(Permanent),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlossomError {
    pub kind: ErrorKind,
    pub status: Option<u16>,
    pub message: String,
    /// The server may have stored or changed state before failing.
    pub uncertain: bool,
}

impl fmt::Display for BlossomError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.status {
            Some(status) => write!(f, "{:?} (HTTP {status}): {}", self.kind, self.message),
            None => write!(f, "{:?}: {}", self.kind, self.message),
        }
    }
}

impl std::error::Error for BlossomError {}

impl BlossomError {
    pub fn retryable(kind: Retryable, message: impl Into<String>, uncertain: bool) -> Self {
        Self {
            kind: ErrorKind::Retryable(kind),
            status: None,
            message: message.into(),
            uncertain,
        }
    }

    pub fn permanent(kind: Permanent, message: impl Into<String>) -> Self {
        Self {
            kind: ErrorKind::Permanent(kind),
            status: None,
            message: message.into(),
            uncertain: false,
        }
    }

    /// A local failure (temporary files): retry later.
    pub fn local(message: impl Into<String>) -> Self {
        Self::retryable(Retryable::Transport, message, false)
    }

    pub fn with_status(mut self, status: u16) -> Self {
        self.status = Some(status);
        self
    }

    pub fn is_retryable(&self) -> bool {
        matches!(self.kind, ErrorKind::Retryable(_))
    }

    pub fn is_permanent(&self, kind: Permanent) -> bool {
        self.kind == ErrorKind::Permanent(kind)
    }

    pub fn is_retryable_kind(&self, kind: Retryable) -> bool {
        self.kind == ErrorKind::Retryable(kind)
    }

    /// A source that claimed to fit the cap and then served more.
    pub fn exceeded_claimed_length(&self) -> bool {
        self.is_permanent(Permanent::SourceTooLarge)
            && self.message.starts_with(BODY_OVER_CLAIMED_LENGTH)
    }

    /// Metric label: `retryable` or `permanent`.
    pub fn label(&self) -> &'static str {
        match self.kind {
            ErrorKind::Retryable(_) => "retryable",
            ErrorKind::Permanent(_) => "permanent",
        }
    }
}

/// The keeper server, seen through the standard BUDs.
#[async_trait]
pub trait BlossomServer: Send + Sync {
    fn keeper(&self) -> PublicKey;
    fn configured(&self) -> ServerCapabilities;
    /// Base URL of the keeper server, used to build its own blob URLs.
    fn base_url(&self) -> &Url;
    /// Startup check. Never silently overrides configuration.
    async fn probe(&self) -> Result<ProbeReport, BlossomError>;
    /// BUD-01. Unauthenticated. `Ok(None)` on 404.
    async fn head(&self, sha: Sha256) -> Result<Option<BlobHead>, BlossomError>;
    /// BUD-02/06: `PUT /upload`, `X-SHA-256`, `Content-Length: 0`, keeper
    /// token.
    async fn claim(&self, sha: Sha256) -> Result<ClaimOutcome, BlossomError>;
    /// BUD-04: `PUT /mirror` with `{"url": source}`, keeper token naming
    /// `sha`.
    async fn mirror(&self, sha: Sha256, source: &Url) -> Result<BlobDescriptor, BlossomError>;
    /// BUD-02: `PUT /upload` with body. Used only by the re-upload fallback.
    async fn upload(&self, body: VerifiedBody) -> Result<BlobDescriptor, BlossomError>;
    /// BUD-12: `DELETE /<sha>`. Idempotent: 404 maps to `NotOwned`.
    async fn release(&self, sha: Sha256) -> Result<ReleaseOutcome, BlossomError>;
    /// BUD-12: `GET /list/<keeper>`. `Err(Unsupported)` when the keeper
    /// server lacks it.
    async fn list(&self, page: ListPage) -> Result<ListResult, BlossomError>;
    /// Unauthenticated GET of the keeper server's own copy, for the claim
    /// fallback.
    async fn fetch(&self, sha: Sha256, max_bytes: u64) -> Result<VerifiedBody, BlossomError>;
    /// GET an event-sourced URL for the re-upload fallback. The
    /// implementation applies the outbound target policy before connecting
    /// and to every redirect.
    async fn fetch_source(
        &self,
        sha: Sha256,
        url: &Url,
        max_bytes: u64,
    ) -> Result<VerifiedBody, BlossomError>;
    /// HEAD an event-sourced URL for its `Content-Length`, under the same
    /// policy. Used only in cautious mode.
    async fn head_source(&self, url: &Url) -> Result<Option<u64>, BlossomError>;
}

/// `<base>/<sha>`: a blob URL on a server root.
pub fn blob_url_on(base: &Url, sha: Sha256) -> Url {
    let mut url = base.clone();
    url.set_query(None);
    url.set_fragment(None);
    url.set_path(&format!("/{}", sha.to_hex()));
    url
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunks(
        parts: Vec<&'static [u8]>,
    ) -> impl Stream<Item = Result<bytes::Bytes, String>> + Unpin {
        futures_util::stream::iter(
            parts
                .into_iter()
                .map(|part| Ok(bytes::Bytes::from_static(part))),
        )
    }

    #[tokio::test]
    async fn copy_verified_hashes_and_bounds() {
        let sha = Sha256::digest(b"hello world");
        let body = copy_verified(chunks(vec![b"hello ", b"world"]), sha, 11, 0, None, None)
            .await
            .unwrap();
        assert_eq!(body.size, 11);
        assert_eq!(body.read_all().unwrap(), b"hello world");

        let error = copy_verified(chunks(vec![b"hello ", b"world"]), sha, 10, 0, None, None)
            .await
            .unwrap_err();
        assert!(error.is_permanent(Permanent::SourceTooLarge));
        assert!(!error.exceeded_claimed_length());
        let error = copy_verified(chunks(vec![b"hello ", b"world"]), sha, 10, 0, Some(5), None)
            .await
            .unwrap_err();
        assert!(error.exceeded_claimed_length());

        let error = copy_verified(chunks(vec![b"hello"]), sha, 100, 0, None, None)
            .await
            .unwrap_err();
        assert!(error.is_permanent(Permanent::HashMismatch));
    }

    #[tokio::test(start_paused = true)]
    async fn copy_verified_keeps_healthy_transfers_across_rate_windows() {
        let stream = Box::pin(futures_util::stream::unfold(0u8, |index| async move {
            if index == 3 {
                return None;
            }
            tokio::time::sleep(std::time::Duration::from_secs(40)).await;
            Some((
                Ok::<_, String>(bytes::Bytes::from(vec![b'a' + index])),
                index + 1,
            ))
        }));
        let body = copy_verified(stream, Sha256::digest(b"abc"), 3, 1, None, None)
            .await
            .unwrap();
        assert_eq!(body.read_all().unwrap(), b"abc");
    }

    #[tokio::test(start_paused = true)]
    async fn copy_verified_rejects_a_stall_after_a_healthy_window() {
        let stream = chunks(vec![b"abc"])
            .chain(futures_util::stream::pending::<Result<bytes::Bytes, String>>());
        let started = Instant::now();
        let error = copy_verified(stream, Sha256::digest(b"abc"), 3, 1, None, None)
            .await
            .unwrap_err();
        assert!(error.is_retryable_kind(Retryable::Timeout));
        assert_eq!(started.elapsed(), std::time::Duration::from_secs(120));
        assert!(error.to_string().contains("delivered 0 bytes"));
    }

    #[tokio::test(start_paused = true)]
    async fn copy_verified_cuts_off_a_dripping_source() {
        let sha = Sha256::digest(b"abc");
        let stream = Box::pin(futures_util::stream::unfold(0u8, |index| async move {
            if index == 3 {
                return None;
            }
            tokio::time::sleep(std::time::Duration::from_secs(50)).await;
            Some((
                Ok::<_, String>(bytes::Bytes::from(vec![b'a' + index])),
                index + 1,
            ))
        }));
        let started = Instant::now();
        let error = copy_verified(stream, sha, 100, 64 * 1024, None, None)
            .await
            .unwrap_err();
        assert!(error.is_retryable_kind(Retryable::Timeout));
        assert!(started.elapsed() <= std::time::Duration::from_secs(120));
    }

    #[test]
    fn blob_url_on_server_root() {
        let base = Url::parse("https://blossom.example").unwrap();
        let sha = Sha256([0xab; 32]);
        assert_eq!(
            blob_url_on(&base, sha).as_str(),
            format!("https://blossom.example/{}", sha.to_hex())
        );
    }
}

//! The owned HTTP client: a [`BlossomServer`] over `reqwest`, with the
//! request hardening lifted from ngit's Blossom client.
//!
//! Authenticated requests never follow redirects. `HEAD` follows a few
//! 307/308 redirects to URLs that still name the hash. Event-sourced URLs
//! pass the outbound target policy before every connection and redirect,
//! and the source client's resolver drops every address that is not
//! globally reachable, so a connection cannot land where the policy did
//! not look.

use std::net::SocketAddr;
use std::time::Duration;

use async_trait::async_trait;
use nostr_sdk::prelude::{Keys, PublicKey, Timestamp, Url};
use reqwest::header::{HeaderMap, AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, LOCATION};
use reqwest::redirect::Policy;
use reqwest::{Client, RequestBuilder, Response, StatusCode};

use super::auth::{self, AuthAction};
use super::descriptor::{
    parse_descriptor, sanitize_remote_text, validate_blob_url, validate_server_url,
    MAX_DESCRIPTOR_BYTES, MAX_ERROR_BODY_BYTES, MAX_LIST_BYTES,
};
use super::{
    blob_url_on, copy_verified, BlobDescriptor, BlobHead, BlossomError, BlossomServer,
    ClaimOutcome, ListPage, ListResult, Permanent, ProbeReport, ReleaseOutcome, Retryable,
    ServerCapabilities, VerifiedBody,
};
use crate::blossom::types::Sha256;
use crate::blossom::BlossomConfig;
use crate::outbound::{is_globally_reachable, OutboundTargetKind, OutboundTargetPolicy};

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Total time for `mirror`, `upload`, and `fetch`.
pub const TRANSFER_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Total time for `head`, `claim`, `release`, `list`, and the probe.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_HEAD_REDIRECTS: usize = 5;
const MAX_SOURCE_REDIRECTS: usize = 3;
const NO_GLOBAL_ADDRESS: &str = "no globally reachable address";

/// The operation a request performs, for error mapping and messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Operation {
    Head,
    Claim,
    Mirror,
    Upload,
    Release,
    List,
    Fetch,
    Source,
    Probe,
}

impl Operation {
    fn name(self) -> &'static str {
        match self {
            Operation::Head => "HEAD",
            Operation::Claim => "claim",
            Operation::Mirror => "mirror",
            Operation::Upload => "upload",
            Operation::Release => "delete",
            Operation::List => "list",
            Operation::Fetch => "fetch",
            Operation::Source => "source fetch",
            Operation::Probe => "probe",
        }
    }
}

/// A resolver for the source client that keeps only globally reachable
/// addresses.
#[derive(Debug, Clone, Copy)]
struct GlobalResolver {
    allow_non_global: bool,
}

impl reqwest::dns::Resolve for GlobalResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let allow_non_global = self.allow_non_global;
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .filter(|address| allow_non_global || is_globally_reachable(address.ip()))
                .collect();
            if addresses.is_empty() {
                return Err(format!("{host}: {NO_GLOBAL_ADDRESS}").into());
            }
            Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

pub struct HttpBlossomServer {
    pub(crate) base: Url,
    pub(crate) keys: Keys,
    caps: ServerCapabilities,
    auth_server: String,
    auth_lifetime: Duration,
    pub(crate) client: Client,
    source_client: Client,
    outbound: OutboundTargetPolicy,
    min_bytes_per_minute: u64,
}

impl std::fmt::Debug for HttpBlossomServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpBlossomServer")
            .field("base", &self.base.as_str())
            .field("keeper", &self.keys.public_key())
            .field("caps", &self.caps)
            .finish_non_exhaustive()
    }
}

fn client_builder() -> reqwest::ClientBuilder {
    Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(IDLE_TIMEOUT)
        .redirect(Policy::none())
}

impl HttpBlossomServer {
    /// Build the client from configuration. `server_url` is required and
    /// validated here; `keys` is the dedicated keeper key.
    pub fn new(cfg: &BlossomConfig, keys: Keys) -> anyhow::Result<Self> {
        let server_url = cfg
            .server_url
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Blossom retention needs a keeper server URL"))?;
        let base = validate_server_url(server_url.as_str())?;
        let caps = ServerCapabilities {
            hash_short_circuit: cfg.server_hash_short_circuit,
            mirror: cfg.server_mirror,
            list: cfg.server_list,
        };
        let outbound = cfg.outbound();
        Ok(Self {
            auth_server: cfg
                .auth_server
                .clone()
                .unwrap_or_else(|| auth::default_auth_server(&base)),
            auth_lifetime: Duration::from_secs(cfg.auth_lifetime_secs),
            client: client_builder().build()?,
            source_client: client_builder()
                .dns_resolver(GlobalResolver {
                    allow_non_global: outbound.allow_non_global,
                })
                .build()?,
            base,
            keys,
            caps,
            outbound,
            min_bytes_per_minute: cfg.source_min_kib_per_minute.saturating_mul(1024),
        })
    }

    fn endpoint(&self, path: &str) -> Url {
        let mut url = self.base.clone();
        url.set_path(path);
        url
    }

    pub(crate) fn token_headers(
        &self,
        action: AuthAction,
        sha: Option<Sha256>,
    ) -> Result<(String, String), BlossomError> {
        let token = auth::token(
            &self.keys,
            action,
            sha,
            &self.auth_server,
            self.auth_lifetime,
            Timestamp::now(),
        )
        .map_err(|error| BlossomError::local(format!("signing the authorization: {error}")))?;
        Ok(auth::header_values(&token))
    }

    /// Send an authenticated request, retrying once with the legacy header
    /// encoding on 400, 401, or 404.
    pub(crate) async fn authed<F>(
        &self,
        action: AuthAction,
        sha: Option<Sha256>,
        operation: Operation,
        timeout: Duration,
        build: F,
    ) -> Result<Response, BlossomError>
    where
        F: Fn(&Client) -> Result<RequestBuilder, BlossomError>,
    {
        let (current, legacy) = self.token_headers(action, sha)?;
        let may_store = matches!(
            operation,
            Operation::Mirror | Operation::Upload | Operation::Claim
        );
        let response = build(&self.client)?
            .header(AUTHORIZATION, current)
            .timeout(timeout)
            .send()
            .await
            .map_err(|error| send_error(error, operation, may_store))?;
        if !auth::retry_with_legacy_encoding(response.status().as_u16()) {
            return Ok(response);
        }
        drop(response);
        build(&self.client)?
            .header(AUTHORIZATION, legacy)
            .timeout(timeout)
            .send()
            .await
            .map_err(|error| send_error(error, operation, may_store))
    }

    async fn read_descriptor(
        &self,
        response: Response,
        operation: Operation,
        sha: Sha256,
        size: Option<u64>,
    ) -> Result<BlobDescriptor, BlossomError> {
        let body = read_capped(response, MAX_DESCRIPTOR_BYTES, operation).await?;
        parse_descriptor(&body, sha, size).map_err(|mut error| {
            // The server stored or changed state before answering badly.
            error.uncertain = true;
            error
        })
    }

    /// GET a URL with the source client under the outbound policy,
    /// following up to three redirects, each re-authorized.
    async fn source_request(&self, url: &Url, head: bool) -> Result<Response, BlossomError> {
        let mut url = url.clone();
        for _ in 0..=MAX_SOURCE_REDIRECTS {
            self.outbound
                .authorize_resolved(OutboundTargetKind::EventBlob, url.as_str())
                .await
                .map_err(|reason| BlossomError::permanent(Permanent::TargetRefused, reason))?;
            let request = if head {
                self.source_client
                    .head(url.clone())
                    .timeout(REQUEST_TIMEOUT)
            } else {
                self.source_client
                    .get(url.clone())
                    .timeout(TRANSFER_TIMEOUT)
            };
            let response = request
                .send()
                .await
                .map_err(|error| send_error(error, Operation::Source, false))?;
            match response.status().as_u16() {
                301 | 302 | 303 | 307 | 308 => {
                    url = redirect_target(&response)?;
                }
                _ => return Ok(response),
            }
        }
        Err(BlossomError::permanent(
            Permanent::BadRequest,
            "too many source redirects",
        ))
    }

    async fn stream_body(
        &self,
        response: Response,
        sha: Sha256,
        max_bytes: u64,
        fallback_mime: Option<String>,
    ) -> Result<VerifiedBody, BlossomError> {
        let claimed = header_u64(response.headers(), CONTENT_LENGTH.as_str());
        if claimed.is_some_and(|length| length > max_bytes) {
            return Err(BlossomError::permanent(
                Permanent::SourceTooLarge,
                format!("Content-Length exceeds the {max_bytes} byte cap"),
            ));
        }
        let mime = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(|value| {
                value
                    .split(';')
                    .next()
                    .unwrap_or(value)
                    .trim()
                    .to_ascii_lowercase()
            })
            .filter(|value| !value.is_empty())
            .or(fallback_mime);
        let stream = Box::pin(response.bytes_stream());
        copy_verified(
            stream,
            sha,
            max_bytes,
            self.min_bytes_per_minute,
            claimed,
            mime,
        )
        .await
    }
}

fn header_u64(headers: &HeaderMap, name: &str) -> Option<u64> {
    headers.get(name)?.to_str().ok()?.trim().parse().ok()
}

/// A redirect target: absolute `http(s)`, credential-free.
fn redirect_target(response: &Response) -> Result<Url, BlossomError> {
    let location = response
        .headers()
        .get(LOCATION)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| {
            BlossomError::permanent(Permanent::BadRequest, "redirect without Location")
        })?;
    let target = response.url().join(location).map_err(|error| {
        BlossomError::permanent(Permanent::BadRequest, format!("bad redirect: {error}"))
    })?;
    if !matches!(target.scheme(), "http" | "https") || target.host_str().is_none() {
        return Err(BlossomError::permanent(
            Permanent::BadRequest,
            "redirect must target HTTP or HTTPS",
        ));
    }
    if !target.username().is_empty() || target.password().is_some() {
        return Err(BlossomError::permanent(
            Permanent::BadRequest,
            "redirect must not carry credentials",
        ));
    }
    Ok(target)
}

pub(crate) fn send_error(
    error: reqwest::Error,
    operation: Operation,
    may_have_stored: bool,
) -> BlossomError {
    let detail = format!("{error:?}");
    if detail.contains(NO_GLOBAL_ADDRESS) {
        return BlossomError::permanent(
            Permanent::TargetRefused,
            format!(
                "{} target resolved to no globally reachable address",
                operation.name()
            ),
        );
    }
    let message = format!("{} request failed: {error}", operation.name());
    if error.is_timeout() {
        BlossomError::retryable(Retryable::Timeout, message, true)
    } else if error.is_connect() || error.is_builder() {
        BlossomError::retryable(Retryable::Transport, message, false)
    } else {
        BlossomError::retryable(Retryable::Transport, message, may_have_stored)
    }
}

/// Read a body up to `cap` bytes; more is an error.
async fn read_capped(
    mut response: Response,
    cap: usize,
    operation: Operation,
) -> Result<Vec<u8>, BlossomError> {
    if response
        .content_length()
        .is_some_and(|length| length > cap as u64)
    {
        return Err(BlossomError::permanent(
            Permanent::BadDescriptor,
            format!("{} response exceeds {cap} bytes", operation.name()),
        ));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| send_error(error, operation, true))?
    {
        if body.len() + chunk.len() > cap {
            return Err(BlossomError::permanent(
                Permanent::BadDescriptor,
                format!("{} response exceeds {cap} bytes", operation.name()),
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Map a non-success response to an error, reading at most 4 KiB of its
/// body for the message.
pub(crate) async fn status_error(response: Response, operation: Operation) -> BlossomError {
    let status = response.status().as_u16();
    let reason = response
        .headers()
        .get("x-reason")
        .and_then(|value| value.to_str().ok())
        .map(|value| sanitize_remote_text(value.as_bytes()));
    let html = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("text/html")
        });
    let body = if html {
        "HTML error page".to_string()
    } else {
        let mut response = response;
        let mut bytes = Vec::new();
        while bytes.len() < MAX_ERROR_BODY_BYTES {
            match response.chunk().await {
                Ok(Some(chunk)) => bytes.extend_from_slice(&chunk),
                _ => break,
            }
        }
        sanitize_remote_text(&bytes)
    };
    let detail = reason.unwrap_or(body);
    let message = format!("{} returned HTTP {status}: {detail}", operation.name());
    let unsupported_on_404 = matches!(
        operation,
        Operation::Mirror | Operation::List | Operation::Claim | Operation::Probe
    );
    let error = match status {
        408 | 429 => BlossomError::retryable(Retryable::RateLimited, message, false),
        501 => BlossomError::permanent(Permanent::Unsupported, message),
        502..=504 if operation == Operation::Mirror => {
            BlossomError::retryable(Retryable::Unavailable, message, false)
        }
        500..=599 => BlossomError::retryable(Retryable::ServerError, message, true),
        401 => BlossomError::permanent(Permanent::Unauthorized, message),
        402 => BlossomError::permanent(Permanent::PaymentRequired, message),
        403 if detail.to_ascii_lowercase().contains("ban") => {
            BlossomError::permanent(Permanent::Banned, message)
        }
        403 => BlossomError::permanent(Permanent::Forbidden, message),
        404 if unsupported_on_404 => BlossomError::permanent(Permanent::Unsupported, message),
        404 => BlossomError::permanent(Permanent::NotFound, message),
        405 => BlossomError::permanent(Permanent::Unsupported, message),
        409 => BlossomError::permanent(Permanent::Conflict, message),
        413 => BlossomError::permanent(Permanent::PayloadTooLarge, message),
        _ => BlossomError::permanent(Permanent::BadRequest, message),
    };
    error.with_status(status)
}

fn success(status: StatusCode) -> bool {
    status == StatusCode::OK || status == StatusCode::CREATED
}

#[async_trait]
impl BlossomServer for HttpBlossomServer {
    fn keeper(&self) -> PublicKey {
        self.keys.public_key()
    }

    fn configured(&self) -> ServerCapabilities {
        self.caps
    }

    fn base_url(&self) -> &Url {
        &self.base
    }

    async fn probe(&self) -> Result<ProbeReport, BlossomError> {
        Ok(super::probe::run(self).await)
    }

    async fn head(&self, sha: Sha256) -> Result<Option<BlobHead>, BlossomError> {
        let mut url = blob_url_on(&self.base, sha);
        let hex = sha.to_hex();
        for _ in 0..=MAX_HEAD_REDIRECTS {
            let response = self
                .client
                .head(url.clone())
                .timeout(REQUEST_TIMEOUT)
                .send()
                .await
                .map_err(|error| send_error(error, Operation::Head, false))?;
            match response.status().as_u16() {
                200 => {
                    let size = header_u64(response.headers(), CONTENT_LENGTH.as_str()).ok_or_else(
                        || {
                            BlossomError::permanent(
                                Permanent::BadDescriptor,
                                "HEAD response lacks a valid Content-Length",
                            )
                        },
                    )?;
                    let mime = response
                        .headers()
                        .get(CONTENT_TYPE)
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_string);
                    return Ok(Some(BlobHead { size, mime }));
                }
                404 => return Ok(None),
                307 | 308 => {
                    let target = redirect_target(&response)?;
                    let mut comparable = target.clone();
                    comparable.set_fragment(None);
                    if !comparable.as_str().contains(&hex) {
                        return Err(BlossomError::permanent(
                            Permanent::BadRequest,
                            "HEAD redirect does not name the requested hash",
                        ));
                    }
                    url = target;
                }
                _ => return Err(status_error(response, Operation::Head).await),
            }
        }
        Err(BlossomError::permanent(
            Permanent::BadRequest,
            "too many HEAD redirects",
        ))
    }

    async fn claim(&self, sha: Sha256) -> Result<ClaimOutcome, BlossomError> {
        if !self.caps.hash_short_circuit {
            return Ok(ClaimOutcome::Unsupported);
        }
        let url = self.endpoint("/upload");
        let response = self
            .authed(
                AuthAction::Upload,
                Some(sha),
                Operation::Claim,
                REQUEST_TIMEOUT,
                |client| {
                    Ok(client
                        .put(url.clone())
                        .header("X-SHA-256", sha.to_hex())
                        .header(CONTENT_LENGTH, 0)
                        .body(Vec::<u8>::new()))
                },
            )
            .await?;
        let status = response.status();
        if success(status) {
            return self
                .read_descriptor(response, Operation::Claim, sha, None)
                .await
                .map(ClaimOutcome::Claimed);
        }
        match status.as_u16() {
            411 | 413 => Ok(ClaimOutcome::Unsupported),
            400 | 409 => {
                // The server tried to ingest the empty body: either the blob
                // is absent, or the server does not short-circuit.
                drop(response);
                match self.head(sha).await? {
                    None => Ok(ClaimOutcome::NotPresent),
                    Some(_) => Ok(ClaimOutcome::Unsupported),
                }
            }
            _ => Err(status_error(response, Operation::Claim).await),
        }
    }

    async fn mirror(&self, sha: Sha256, source: &Url) -> Result<BlobDescriptor, BlossomError> {
        if !self.caps.mirror {
            return Err(BlossomError::permanent(
                Permanent::Unsupported,
                "mirror is configured off",
            ));
        }
        let url = self.endpoint("/mirror");
        let body = serde_json::json!({ "url": source.as_str() }).to_string();
        let response = self
            .authed(
                AuthAction::Upload,
                Some(sha),
                Operation::Mirror,
                TRANSFER_TIMEOUT,
                |client| {
                    Ok(client
                        .put(url.clone())
                        .header(CONTENT_TYPE, "application/json")
                        .body(body.clone()))
                },
            )
            .await?;
        if success(response.status()) {
            self.read_descriptor(response, Operation::Mirror, sha, None)
                .await
        } else {
            Err(status_error(response, Operation::Mirror).await)
        }
    }

    async fn upload(&self, body: VerifiedBody) -> Result<BlobDescriptor, BlossomError> {
        let url = self.endpoint("/upload");
        let sha = body.sha256;
        let size = body.size;
        let mime = body
            .mime
            .clone()
            .unwrap_or_else(|| "application/octet-stream".to_string());
        let path = body.path().to_path_buf();
        let response = self
            .authed(
                AuthAction::Upload,
                Some(sha),
                Operation::Upload,
                TRANSFER_TIMEOUT,
                |client| {
                    let file = std::fs::File::open(&path).map_err(|error| {
                        BlossomError::local(format!("reopening the verified body: {error}"))
                    })?;
                    Ok(client
                        .put(url.clone())
                        .header("X-SHA-256", sha.to_hex())
                        .header(CONTENT_LENGTH, size)
                        .header(CONTENT_TYPE, mime.clone())
                        .body(reqwest::Body::from(tokio::fs::File::from_std(file))))
                },
            )
            .await?;
        drop(body);
        if success(response.status()) {
            self.read_descriptor(response, Operation::Upload, sha, Some(size))
                .await
        } else {
            Err(status_error(response, Operation::Upload).await)
        }
    }

    async fn release(&self, sha: Sha256) -> Result<ReleaseOutcome, BlossomError> {
        let url = blob_url_on(&self.base, sha);
        let response = self
            .authed(
                AuthAction::Delete,
                Some(sha),
                Operation::Release,
                REQUEST_TIMEOUT,
                |client| Ok(client.delete(url.clone())),
            )
            .await?;
        match response.status().as_u16() {
            200 | 202 | 204 => Ok(ReleaseOutcome::Released),
            404 => Ok(ReleaseOutcome::NotOwned),
            _ => Err(status_error(response, Operation::Release).await),
        }
    }

    async fn list(&self, page: ListPage) -> Result<ListResult, BlossomError> {
        if !self.caps.list {
            return Err(BlossomError::permanent(
                Permanent::Unsupported,
                "list is configured off",
            ));
        }
        let mut url = self.endpoint(&format!("/list/{}", self.keys.public_key().to_hex()));
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("limit", &page.limit.to_string());
            if let Some(until) = page.until {
                query.append_pair("until", &until.to_string());
            }
            if let Some(cursor) = page.cursor {
                query.append_pair("cursor", &cursor.to_hex());
            }
        }
        let response = self
            .authed(
                AuthAction::List,
                None,
                Operation::List,
                REQUEST_TIMEOUT,
                |client| Ok(client.get(url.clone())),
            )
            .await?;
        if !success(response.status()) {
            return Err(status_error(response, Operation::List).await);
        }
        let body = read_capped(response, MAX_LIST_BYTES, Operation::List).await?;
        let raw: Vec<BlobDescriptor> = serde_json::from_slice(&body).map_err(|error| {
            BlossomError::permanent(
                Permanent::BadDescriptor,
                format!("invalid list body: {error}"),
            )
        })?;
        let mut blobs = Vec::with_capacity(raw.len());
        for descriptor in raw.into_iter().take(page.limit.max(1)) {
            match validate_blob_url(&descriptor.url, descriptor.sha256) {
                Ok(()) => blobs.push(descriptor),
                Err(error) => {
                    tracing::warn!(sha = %descriptor.sha256, %error, "Skipping invalid Blossom list entry")
                }
            }
        }
        let next = (blobs.len() >= page.limit && page.limit > 0).then(|| {
            let last = blobs.last().expect("non-empty page");
            ListPage {
                until: Some(last.uploaded),
                cursor: Some(last.sha256),
                limit: page.limit,
            }
        });
        Ok(ListResult { blobs, next })
    }

    async fn fetch(&self, sha: Sha256, max_bytes: u64) -> Result<VerifiedBody, BlossomError> {
        let response = self
            .client
            .get(blob_url_on(&self.base, sha))
            .timeout(TRANSFER_TIMEOUT)
            .send()
            .await
            .map_err(|error| send_error(error, Operation::Fetch, false))?;
        if response.status() != StatusCode::OK {
            return Err(status_error(response, Operation::Fetch).await);
        }
        self.stream_body(response, sha, max_bytes, None).await
    }

    async fn fetch_source(
        &self,
        sha: Sha256,
        url: &Url,
        max_bytes: u64,
    ) -> Result<VerifiedBody, BlossomError> {
        let response = self.source_request(url, false).await?;
        if response.status() != StatusCode::OK {
            return Err(status_error(response, Operation::Source).await);
        }
        self.stream_body(response, sha, max_bytes, None).await
    }

    async fn head_source(&self, url: &Url) -> Result<Option<u64>, BlossomError> {
        let response = self.source_request(url, true).await?;
        if response.status() != StatusCode::OK {
            return Err(status_error(response, Operation::Source).await);
        }
        Ok(header_u64(response.headers(), CONTENT_LENGTH.as_str()))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use nostr_sdk::prelude::{Event, Kind};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    /// One request as the stub saw it.
    #[derive(Debug, Clone)]
    pub(crate) struct Seen {
        pub method: String,
        pub path: String,
        pub headers: HashMap<String, String>,
        pub body: Vec<u8>,
    }

    impl Seen {
        pub fn token(&self) -> Event {
            auth::decode_header(&self.headers["authorization"]).expect("token decodes")
        }
    }

    /// A canned response.
    #[derive(Debug, Clone)]
    pub(crate) struct Reply {
        pub status: u16,
        pub headers: Vec<(String, String)>,
        pub body: Vec<u8>,
    }

    pub(crate) fn reply(status: u16) -> Reply {
        Reply {
            status,
            headers: vec![],
            body: vec![],
        }
    }

    impl Reply {
        pub fn header(mut self, name: &str, value: impl ToString) -> Self {
            self.headers.push((name.to_string(), value.to_string()));
            self
        }

        pub fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
            self.body = body.into();
            self
        }
    }

    type Handler = Arc<dyn Fn(&Seen) -> Reply + Send + Sync>;

    /// A minimal HTTP/1.1 server on loopback answering from a handler.
    pub(crate) struct Stub {
        pub url: Url,
        pub seen: Arc<Mutex<Vec<Seen>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for Stub {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl Stub {
        pub async fn start(handler: impl Fn(&Seen) -> Reply + Send + Sync + 'static) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let handler: Handler = Arc::new(handler);
            let record = seen.clone();
            let task = tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        return;
                    };
                    let handler = handler.clone();
                    let record = record.clone();
                    tokio::spawn(async move {
                        let Some(request) = read_request(&mut socket).await else {
                            return;
                        };
                        record.lock().unwrap().push(request.clone());
                        let reply = handler(&request);
                        let mut head = format!("HTTP/1.1 {} Stub\r\n", reply.status);
                        let has_length = reply
                            .headers
                            .iter()
                            .any(|(name, _)| name.eq_ignore_ascii_case("content-length"));
                        for (name, value) in &reply.headers {
                            head.push_str(&format!("{name}: {value}\r\n"));
                        }
                        if !has_length {
                            head.push_str(&format!("Content-Length: {}\r\n", reply.body.len()));
                        }
                        head.push_str("Connection: close\r\n\r\n");
                        let _ = socket.write_all(head.as_bytes()).await;
                        if request.method != "HEAD" {
                            let _ = socket.write_all(&reply.body).await;
                        }
                        let _ = socket.shutdown().await;
                    });
                }
            });
            Self { url, seen, task }
        }

        pub fn seen(&self) -> Vec<Seen> {
            self.seen.lock().unwrap().clone()
        }
    }

    async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<Seen> {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let read = socket.read(&mut chunk).await.ok()?;
            if read == 0 {
                return None;
            }
            buffer.extend_from_slice(&chunk[..read]);
            if let Some(index) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                break index;
            }
        };
        let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
        let mut lines = head.split("\r\n");
        let mut request_line = lines.next()?.split(' ');
        let method = request_line.next()?.to_string();
        let path = request_line.next()?.to_string();
        let headers: HashMap<String, String> = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
            .collect();
        let length: usize = headers
            .get("content-length")
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        let mut body = buffer[header_end + 4..].to_vec();
        while body.len() < length {
            let read = socket.read(&mut chunk).await.ok()?;
            if read == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..read]);
        }
        Some(Seen {
            method,
            path,
            headers,
            body,
        })
    }

    pub(crate) fn client_for(stub: &Stub, caps: ServerCapabilities) -> HttpBlossomServer {
        let cfg = BlossomConfig {
            server_url: Some(stub.url.clone()),
            server_hash_short_circuit: caps.hash_short_circuit,
            server_mirror: caps.mirror,
            server_list: caps.list,
            allow_non_global_targets: true,
            ..BlossomConfig::default()
        };
        HttpBlossomServer::new(&cfg, Keys::generate()).unwrap()
    }

    pub(crate) fn descriptor_json(base: &Url, sha: Sha256, size: u64) -> String {
        serde_json::json!({
            "url": blob_url_on(base, sha).as_str(),
            "sha256": sha.to_hex(),
            "size": size,
            "uploaded": 1_700_000_000u64,
        })
        .to_string()
    }

    fn tag(event: &Event, name: &str) -> Vec<String> {
        event
            .tags
            .iter()
            .filter(|tag| tag.as_slice().first().map(String::as_str) == Some(name))
            .filter_map(|tag| tag.as_slice().get(1).cloned())
            .collect()
    }

    #[tokio::test]
    async fn head_maps_presence_and_requires_length() {
        let sha = Sha256([1; 32]);
        let other = Sha256([2; 32]);
        let missing_length = Sha256([3; 32]);
        let stub = Stub::start(move |seen| {
            if seen.path == format!("/{sha}") {
                reply(200)
                    .header("Content-Length", 42)
                    .header("Content-Type", "image/png")
            } else if seen.path == format!("/{missing_length}") {
                reply(500)
            } else {
                reply(404)
            }
        })
        .await;
        let client = client_for(&stub, ServerCapabilities::ALL);
        let head = client.head(sha).await.unwrap().unwrap();
        assert_eq!(head.size, 42);
        assert_eq!(head.mime.as_deref(), Some("image/png"));
        assert!(client.head(other).await.unwrap().is_none());
        let error = client.head(missing_length).await.unwrap_err();
        assert!(error.is_retryable_kind(Retryable::ServerError));
        assert!(stub
            .seen()
            .iter()
            .all(|seen| !seen.headers.contains_key("authorization")));
    }

    #[tokio::test]
    async fn head_follows_redirects_only_to_the_hash() {
        let sha = Sha256([4; 32]);
        let wrong = Sha256([5; 32]);
        let stub = Stub::start(move |seen| {
            if seen.path == format!("/{sha}") {
                reply(307).header("Location", format!("/cdn/{sha}.png"))
            } else if seen.path == format!("/cdn/{sha}.png") {
                reply(200).header("Content-Length", 7)
            } else if seen.path == format!("/{wrong}") {
                reply(308).header("Location", "/elsewhere")
            } else {
                reply(404)
            }
        })
        .await;
        let client = client_for(&stub, ServerCapabilities::ALL);
        assert_eq!(client.head(sha).await.unwrap().unwrap().size, 7);
        assert!(client
            .head(wrong)
            .await
            .unwrap_err()
            .is_permanent(Permanent::BadRequest));
    }

    #[tokio::test]
    async fn claim_request_shape_and_outcomes() {
        let present = Sha256([6; 32]);
        let absent = Sha256([7; 32]);
        let stub_url = Arc::new(Mutex::new(None::<Url>));
        let base = stub_url.clone();
        let stub = Stub::start(move |seen| {
            let base = base.lock().unwrap().clone().unwrap();
            match (
                seen.method.as_str(),
                seen.headers.get("x-sha-256").map(String::as_str),
            ) {
                ("PUT", Some(hex)) if hex == present.to_hex() => {
                    reply(200).body(descriptor_json(&base, present, 9))
                }
                ("PUT", _) => reply(409),
                _ => reply(404),
            }
        })
        .await;
        *stub_url.lock().unwrap() = Some(stub.url.clone());
        let client = client_for(&stub, ServerCapabilities::ALL);
        let ClaimOutcome::Claimed(descriptor) = client.claim(present).await.unwrap() else {
            panic!("expected a claim");
        };
        assert_eq!(descriptor.size, 9);
        let request = &stub.seen()[0];
        assert_eq!(request.method, "PUT");
        assert_eq!(request.path, "/upload");
        assert_eq!(request.headers["content-length"], "0");
        let token = request.token();
        assert_eq!(token.kind, Kind::BlossomAuth);
        assert_eq!(tag(&token, "t"), vec!["upload"]);
        assert_eq!(tag(&token, "x"), vec![present.to_hex()]);
        assert_eq!(tag(&token, "server"), vec!["127.0.0.1"]);
        let expiration: u64 = tag(&token, "expiration")[0].parse().unwrap();
        assert!(expiration > Timestamp::now().as_secs());

        assert_eq!(
            client.claim(absent).await.unwrap(),
            ClaimOutcome::NotPresent
        );

        let without = client_for(&stub, ServerCapabilities::NONE);
        let before = stub.seen().len();
        assert_eq!(
            without.claim(present).await.unwrap(),
            ClaimOutcome::Unsupported
        );
        assert_eq!(stub.seen().len(), before, "no request when configured off");
    }

    #[tokio::test]
    async fn claim_411_is_unsupported() {
        let stub = Stub::start(|_| reply(411)).await;
        let client = client_for(&stub, ServerCapabilities::ALL);
        assert_eq!(
            client.claim(Sha256([8; 32])).await.unwrap(),
            ClaimOutcome::Unsupported
        );
    }

    #[tokio::test]
    async fn legacy_encoding_retry_only_on_400_401_404() {
        let count = Arc::new(Mutex::new(0));
        let counter = count.clone();
        let stub = Stub::start(move |_| {
            let mut count = counter.lock().unwrap();
            *count += 1;
            if *count == 1 {
                reply(401)
            } else {
                reply(204)
            }
        })
        .await;
        let client = client_for(&stub, ServerCapabilities::ALL);
        assert_eq!(
            client.release(Sha256([9; 32])).await.unwrap(),
            ReleaseOutcome::Released
        );
        let seen = stub.seen();
        assert_eq!(seen.len(), 2);
        let first = &seen[0].headers["authorization"];
        let second = &seen[1].headers["authorization"];
        assert!(!first.contains('='), "URL-safe unpadded first");
        assert_ne!(first, second);
        assert_eq!(seen[0].token().id, seen[0].token().id);
        assert_eq!(seen[0].method, "DELETE");
        assert_eq!(seen[0].path, format!("/{}", Sha256([9; 32])));
        assert_eq!(tag(&seen[0].token(), "t"), vec!["delete"]);

        let forbidden = Stub::start(|_| reply(403).header("X-Reason", "pubkey banned")).await;
        let client = client_for(&forbidden, ServerCapabilities::ALL);
        let error = client.release(Sha256([9; 32])).await.unwrap_err();
        assert!(error.is_permanent(Permanent::Banned));
        assert_eq!(forbidden.seen().len(), 1, "403 does not retry");
    }

    #[tokio::test]
    async fn release_404_after_retry_is_not_owned() {
        let stub = Stub::start(|_| reply(404)).await;
        let client = client_for(&stub, ServerCapabilities::ALL);
        assert_eq!(
            client.release(Sha256([1; 32])).await.unwrap(),
            ReleaseOutcome::NotOwned
        );
        assert_eq!(stub.seen().len(), 2);
    }

    #[tokio::test]
    async fn mirror_shape_and_status_mapping() {
        let sha = Sha256([2; 32]);
        let status = Arc::new(Mutex::new(502u16));
        let current = status.clone();
        let stub = Stub::start(move |_| reply(*current.lock().unwrap())).await;
        let client = client_for(&stub, ServerCapabilities::ALL);
        let source = Url::parse(&format!("https://cdn.example/{sha}")).unwrap();
        let error = client.mirror(sha, &source).await.unwrap_err();
        assert!(error.is_retryable_kind(Retryable::Unavailable));
        let request = &stub.seen()[0];
        assert_eq!(request.path, "/mirror");
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["url"], source.as_str());
        assert_eq!(tag(&request.token(), "x"), vec![sha.to_hex()]);

        for (code, check) in [
            (405u16, Permanent::Unsupported),
            (402, Permanent::PaymentRequired),
            (409, Permanent::Conflict),
            (413, Permanent::PayloadTooLarge),
        ] {
            *status.lock().unwrap() = code;
            assert!(
                client
                    .mirror(sha, &source)
                    .await
                    .unwrap_err()
                    .is_permanent(check),
                "{code}"
            );
        }
        *status.lock().unwrap() = 429;
        assert!(client
            .mirror(sha, &source)
            .await
            .unwrap_err()
            .is_retryable_kind(Retryable::RateLimited));
        *status.lock().unwrap() = 500;
        let error = client.mirror(sha, &source).await.unwrap_err();
        assert!(error.is_retryable_kind(Retryable::ServerError) && error.uncertain);

        let off = client_for(&stub, ServerCapabilities::NONE);
        assert!(off
            .mirror(sha, &source)
            .await
            .unwrap_err()
            .is_permanent(Permanent::Unsupported));
    }

    #[tokio::test]
    async fn bad_descriptor_is_uncertain() {
        let sha = Sha256([3; 32]);
        let stub = Stub::start(move |_| {
            reply(200).body(r#"{"url":"https://x.example/nothing","sha256":"00","size":1}"#)
        })
        .await;
        let client = client_for(&stub, ServerCapabilities::ALL);
        let source = Url::parse("https://cdn.example/x").unwrap();
        let error = client.mirror(sha, &source).await.unwrap_err();
        assert!(error.is_permanent(Permanent::BadDescriptor));
        assert!(error.uncertain);
    }

    #[tokio::test]
    async fn upload_streams_the_verified_body() {
        let bytes = b"uploaded body".to_vec();
        let sha = Sha256::digest(&bytes);
        let base = Arc::new(Mutex::new(None::<Url>));
        let shared = base.clone();
        let stub = Stub::start(move |_| {
            let base = shared.lock().unwrap().clone().unwrap();
            reply(201).body(descriptor_json(&base, sha, 13))
        })
        .await;
        *base.lock().unwrap() = Some(stub.url.clone());
        let client = client_for(&stub, ServerCapabilities::ALL);
        let body = VerifiedBody::from_bytes(&bytes, sha, 100, Some("text/plain".into())).unwrap();
        client.upload(body).await.unwrap();
        let request = &stub.seen()[0];
        assert_eq!(request.body, bytes);
        assert_eq!(request.headers["x-sha-256"], sha.to_hex());
        assert_eq!(request.headers["content-type"], "text/plain");
        assert_eq!(request.headers["content-length"], "13");
    }

    #[tokio::test]
    async fn list_pages_and_unsupported() {
        let shas = [Sha256([1; 32]), Sha256([2; 32])];
        let base = Arc::new(Mutex::new(None::<Url>));
        let shared = base.clone();
        let stub = Stub::start(move |seen| {
            let base = shared.lock().unwrap().clone().unwrap();
            if seen.path.starts_with("/list/") {
                let items: Vec<serde_json::Value> = shas
                    .iter()
                    .map(|sha| serde_json::from_str(&descriptor_json(&base, *sha, 1)).unwrap())
                    .collect();
                reply(200).body(serde_json::to_vec(&items).unwrap())
            } else {
                reply(404)
            }
        })
        .await;
        *base.lock().unwrap() = Some(stub.url.clone());
        let client = client_for(&stub, ServerCapabilities::ALL);
        let result = client.list(ListPage::first(2)).await.unwrap();
        assert_eq!(result.blobs.len(), 2);
        assert_eq!(result.next.unwrap().cursor, Some(shas[1]));
        let request = &stub.seen()[0];
        assert_eq!(
            request.path,
            format!("/list/{}?limit=2", client.keeper().to_hex())
        );
        assert_eq!(tag(&request.token(), "t"), vec!["list"]);
        assert!(tag(&request.token(), "x").is_empty());

        let missing = Stub::start(|_| reply(404)).await;
        let client = client_for(&missing, ServerCapabilities::ALL);
        assert!(client
            .list(ListPage::first(1))
            .await
            .unwrap_err()
            .is_permanent(Permanent::Unsupported));
    }

    #[tokio::test]
    async fn fetch_checks_length_and_hash() {
        let bytes = b"keeper copy".to_vec();
        let sha = Sha256::digest(&bytes);
        let served = bytes.clone();
        let stub = Stub::start(move |seen| {
            if seen.path == format!("/{sha}") {
                reply(200).body(served.clone())
            } else {
                reply(200).body(b"wrong".to_vec())
            }
        })
        .await;
        let client = client_for(&stub, ServerCapabilities::ALL);
        assert_eq!(
            client.fetch(sha, 100).await.unwrap().read_all().unwrap(),
            bytes
        );
        assert!(client
            .fetch(sha, 5)
            .await
            .unwrap_err()
            .is_permanent(Permanent::SourceTooLarge));
        assert!(client
            .fetch(Sha256([0; 32]), 100)
            .await
            .unwrap_err()
            .is_permanent(Permanent::HashMismatch));
    }

    #[tokio::test]
    async fn fetch_source_applies_the_outbound_policy() {
        let bytes = b"source bytes".to_vec();
        let sha = Sha256::digest(&bytes);
        let served = bytes.clone();
        let stub = Stub::start(move |seen| {
            if seen.path == "/moved" {
                reply(302).header("Location", format!("/{sha}"))
            } else if seen.path == "/limited" {
                reply(429)
            } else {
                reply(200).body(served.clone())
            }
        })
        .await;
        let permissive = client_for(&stub, ServerCapabilities::ALL);
        let source = stub.url.join("/moved").unwrap();
        assert_eq!(
            permissive
                .fetch_source(sha, &source, 100)
                .await
                .unwrap()
                .size,
            12
        );
        let limited = stub.url.join("/limited").unwrap();
        assert!(permissive
            .fetch_source(sha, &limited, 100)
            .await
            .unwrap_err()
            .is_retryable_kind(Retryable::RateLimited));
        assert_eq!(permissive.head_source(&source).await.unwrap(), Some(12));

        let strict = HttpBlossomServer::new(
            &BlossomConfig {
                server_url: Some(stub.url.clone()),
                ..BlossomConfig::default()
            },
            Keys::generate(),
        )
        .unwrap();
        let before = stub.seen().len();
        let error = strict.fetch_source(sha, &source, 100).await.unwrap_err();
        assert!(error.is_permanent(Permanent::TargetRefused));
        assert_eq!(stub.seen().len(), before, "refused before connecting");
    }

    /// Request shape against `nak serve --blossom`, when nak is installed:
    /// its auth check accepts our tokens for upload and delete. Ownership is
    /// not asserted: nak deletes blobs outright.
    #[tokio::test]
    async fn nak_accepts_upload_and_delete_tokens() {
        let Ok(output) = std::process::Command::new("which").arg("nak").output() else {
            eprintln!("skipping: which is unavailable");
            return;
        };
        if !output.status.success() {
            eprintln!("skipping: nak is not installed");
            return;
        }
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let _nak = tokio::process::Command::new("nak")
            .args([
                "serve",
                "--blossom",
                "--hostname",
                "127.0.0.1",
                "--port",
                &port.to_string(),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            while tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_err()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("nak listens");
        let cfg = BlossomConfig {
            server_url: Some(Url::parse(&format!("http://127.0.0.1:{port}")).unwrap()),
            server_hash_short_circuit: false,
            server_mirror: false,
            server_list: false,
            ..BlossomConfig::default()
        };
        let client = HttpBlossomServer::new(&cfg, Keys::generate()).unwrap();
        let bytes = b"nak request shape".to_vec();
        let sha = Sha256::digest(&bytes);
        let body = VerifiedBody::from_bytes(&bytes, sha, 1024, None).unwrap();
        let descriptor = client.upload(body).await.unwrap();
        assert_eq!(descriptor.sha256, sha);
        assert_eq!(
            client.head(sha).await.unwrap().unwrap().size,
            bytes.len() as u64
        );
        assert_eq!(client.release(sha).await.unwrap(), ReleaseOutcome::Released);
    }

    #[test]
    fn server_url_must_be_a_root() {
        let cfg = BlossomConfig {
            server_url: Some(Url::parse("https://blossom.example/path").unwrap()),
            ..BlossomConfig::default()
        };
        assert!(HttpBlossomServer::new(&cfg, Keys::generate()).is_err());
        assert!(HttpBlossomServer::new(&BlossomConfig::default(), Keys::generate()).is_err());
    }
}

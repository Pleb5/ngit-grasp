//! An in-memory [`BlossomServer`] with standard ownership semantics.
//!
//! Tracks owners per blob, drops bytes with the last owner, and can be
//! configured to lack the hash short-circuit, mirror, or list, so the
//! lifecycle and the fallbacks are testable without a server. Compiled in
//! every build: it is small, and the integration tests need it.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use nostr_sdk::prelude::{Keys, PublicKey, Timestamp, Url};

use super::{
    blob_url_on, copy_verified, BlobDescriptor, BlobHead, BlossomError, BlossomServer,
    ClaimOutcome, ListPage, ListResult, Observation, Permanent, ProbeReport, ReleaseOutcome,
    Retryable, ServerCapabilities, VerifiedBody,
};
use crate::blossom::types::Sha256;

/// An operation, for faults and the call log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Op {
    Probe,
    Head,
    Claim,
    Mirror,
    Upload,
    Release,
    List,
    Fetch,
    FetchSource,
    HeadSource,
}

/// One recorded call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    pub op: Op,
    pub sha: Option<Sha256>,
    pub url: Option<Url>,
}

/// An injected failure, consumed by the next matching call.
#[derive(Debug, Clone)]
pub enum Fault {
    /// Allow one matching call, so later faults can target a specific step.
    Pass {
        op: Op,
    },
    Fail {
        op: Op,
        error: BlossomError,
    },
    /// Applies the operation, then fails: the server stored or changed
    /// state before the error. Honoured by claim, mirror, upload, release.
    FailAfter {
        op: Op,
        error: BlossomError,
    },
    /// Never completes. Pair with a timeout in the caller.
    Hang {
        op: Op,
    },
}

impl Fault {
    fn op(&self) -> Op {
        match self {
            Fault::Pass { op }
            | Fault::Fail { op, .. }
            | Fault::FailAfter { op, .. }
            | Fault::Hang { op } => *op,
        }
    }

    fn after(&self) -> bool {
        matches!(self, Fault::FailAfter { .. })
    }
}

/// A URL on the fake internet.
#[derive(Debug, Clone)]
pub enum FakeSource {
    /// Serves `bytes`, advertising `content_length` on HEAD (the true length
    /// when `None`; `Some(None)` advertises none).
    Bytes {
        bytes: Bytes,
        content_length: Option<Option<u64>>,
    },
    /// Delivers `chunk` bytes every `interval`.
    Drip {
        bytes: Bytes,
        chunk: usize,
        interval: Duration,
    },
}

impl FakeSource {
    fn bytes(&self) -> &Bytes {
        match self {
            FakeSource::Bytes { bytes, .. } | FakeSource::Drip { bytes, .. } => bytes,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FakeBlob {
    pub bytes: Bytes,
    pub mime: Option<String>,
    pub owners: BTreeSet<PublicKey>,
    pub uploaded: Timestamp,
}

/// Blob state, shareable between fakes standing for two keepers on one
/// server.
#[derive(Debug, Default)]
pub struct FakeState {
    pub blobs: BTreeMap<Sha256, FakeBlob>,
    pub keepers: BTreeSet<PublicKey>,
}

pub struct FakeBlossomServer {
    keeper: Keys,
    base: Url,
    caps: ServerCapabilities,
    state: Arc<Mutex<FakeState>>,
    sources: Arc<Mutex<HashMap<Url, FakeSource>>>,
    faults: Mutex<VecDeque<Fault>>,
    pub calls: Mutex<Vec<Call>>,
    grace: Duration,
    now: Arc<AtomicU64>,
    min_bytes_per_minute: AtomicU64,
}

impl FakeBlossomServer {
    pub fn new(keeper: Keys, caps: ServerCapabilities) -> Self {
        Self::with_shared_state(
            Arc::new(Mutex::new(FakeState::default())),
            Arc::new(Mutex::new(HashMap::new())),
            keeper,
            caps,
        )
    }

    /// A second keeper on the same blob state and internet.
    pub fn with_shared_state(
        state: Arc<Mutex<FakeState>>,
        sources: Arc<Mutex<HashMap<Url, FakeSource>>>,
        keeper: Keys,
        caps: ServerCapabilities,
    ) -> Self {
        state.lock().unwrap().keepers.insert(keeper.public_key());
        Self {
            keeper,
            base: Url::parse("https://keeper.example/").expect("static URL"),
            caps,
            state,
            sources,
            faults: Mutex::new(VecDeque::new()),
            calls: Mutex::new(Vec::new()),
            grace: Duration::from_secs(24 * 60 * 60),
            now: Arc::new(AtomicU64::new(Timestamp::now().as_secs())),
            min_bytes_per_minute: AtomicU64::new(64 * 1024),
        }
    }

    /// Another keeper sharing this fake's blobs, internet, and clock.
    pub fn second_keeper(&self, keeper: Keys, caps: ServerCapabilities) -> Self {
        let mut other =
            Self::with_shared_state(self.state.clone(), self.sources.clone(), keeper, caps);
        other.base = self.base.clone();
        other.grace = self.grace;
        other.now = self.now.clone();
        other
    }

    pub fn state(&self) -> Arc<Mutex<FakeState>> {
        self.state.clone()
    }

    pub fn keys(&self) -> &Keys {
        &self.keeper
    }

    pub fn with_grace(mut self, grace: Duration) -> Self {
        self.grace = grace;
        self
    }

    /// The time stamped on new uploads.
    pub fn set_now(&self, now: Timestamp) {
        self.now.store(now.as_secs(), Ordering::SeqCst);
    }

    pub fn set_min_bytes_per_minute(&self, rate: u64) {
        self.min_bytes_per_minute.store(rate, Ordering::SeqCst);
    }

    fn now(&self) -> Timestamp {
        Timestamp::from(self.now.load(Ordering::SeqCst))
    }

    pub fn add_source(&self, url: Url, bytes: impl Into<Bytes>) {
        self.add_source_with(
            url,
            FakeSource::Bytes {
                bytes: bytes.into(),
                content_length: None,
            },
        );
    }

    pub fn add_source_with(&self, url: Url, source: FakeSource) {
        self.sources.lock().unwrap().insert(url, source);
    }

    pub fn remove_source(&self, url: &Url) {
        self.sources.lock().unwrap().remove(url);
    }

    pub fn inject(&self, fault: Fault) {
        self.faults.lock().unwrap().push_back(fault);
    }

    pub fn fail(&self, op: Op, error: BlossomError) {
        self.inject(Fault::Fail { op, error });
    }

    /// Test helper: a user uploads directly.
    pub fn user_upload(
        &self,
        bytes: impl Into<Bytes>,
        user: PublicKey,
        mime: Option<&str>,
    ) -> Sha256 {
        let bytes = bytes.into();
        let sha = Sha256::digest(&bytes);
        let now = self.now();
        let mut state = self.state.lock().unwrap();
        state
            .blobs
            .entry(sha)
            .or_insert_with(|| FakeBlob {
                bytes,
                mime: mime.map(str::to_string),
                owners: BTreeSet::new(),
                uploaded: now,
            })
            .owners
            .insert(user);
        sha
    }

    /// Test helper: a user deletes their own ownership.
    pub fn user_delete(&self, sha: Sha256, user: PublicKey) -> bool {
        remove_owner(&mut self.state.lock().unwrap(), sha, user)
    }

    /// Test helper: the operator removes the blob outright.
    pub fn remove_blob(&self, sha: Sha256) -> bool {
        self.state.lock().unwrap().blobs.remove(&sha).is_some()
    }

    /// Test helper: emulate the server-side keeper rule.
    pub fn sweep_unkept(&self, now: Timestamp) -> usize {
        let grace = self.grace.as_secs();
        let mut state = self.state.lock().unwrap();
        let keepers = state.keepers.clone();
        let before = state.blobs.len();
        state.blobs.retain(|_, blob| {
            blob.owners.iter().any(|owner| keepers.contains(owner))
                || blob.uploaded.as_secs().saturating_add(grace) > now.as_secs()
        });
        before - state.blobs.len()
    }

    pub fn owners(&self, sha: Sha256) -> BTreeSet<PublicKey> {
        self.state
            .lock()
            .unwrap()
            .blobs
            .get(&sha)
            .map(|blob| blob.owners.clone())
            .unwrap_or_default()
    }

    pub fn has(&self, sha: Sha256) -> bool {
        self.state.lock().unwrap().blobs.contains_key(&sha)
    }

    pub fn keeper_owns(&self, sha: Sha256) -> bool {
        self.owners(sha).contains(&self.keeper.public_key())
    }

    pub fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    pub fn ops(&self) -> Vec<Op> {
        self.calls().into_iter().map(|call| call.op).collect()
    }

    pub fn count(&self, op: Op) -> usize {
        self.ops()
            .into_iter()
            .filter(|candidate| *candidate == op)
            .count()
    }

    pub fn clear_calls(&self) {
        self.calls.lock().unwrap().clear();
    }

    async fn enter(
        &self,
        op: Op,
        sha: Option<Sha256>,
        url: Option<&Url>,
    ) -> Result<(), BlossomError> {
        self.calls.lock().unwrap().push(Call {
            op,
            sha,
            url: url.cloned(),
        });
        let fault = {
            let mut faults = self.faults.lock().unwrap();
            faults
                .iter()
                .position(|fault| fault.op() == op && !fault.after())
                .and_then(|index| faults.remove(index))
        };
        match fault {
            None | Some(Fault::Pass { .. } | Fault::FailAfter { .. }) => Ok(()),
            Some(Fault::Fail { error, .. }) => Err(error),
            Some(Fault::Hang { .. }) => std::future::pending().await,
        }
    }

    /// The error of a pending `FailAfter` fault for `op`, consumed.
    fn fail_after(&self, op: Op) -> Result<(), BlossomError> {
        let mut faults = self.faults.lock().unwrap();
        let fault = faults
            .iter()
            .position(|fault| fault.op() == op && fault.after())
            .and_then(|index| faults.remove(index));
        match fault {
            Some(Fault::FailAfter { error, .. }) => Err(error),
            _ => Ok(()),
        }
    }

    fn descriptor(&self, sha: Sha256, blob: &FakeBlob) -> BlobDescriptor {
        BlobDescriptor {
            url: blob_url_on(&self.base, sha),
            sha256: sha,
            size: blob.bytes.len() as u64,
            mime: blob.mime.clone(),
            uploaded: blob.uploaded.as_secs(),
        }
    }

    fn store_owned(&self, sha: Sha256, bytes: Bytes, mime: Option<String>) -> BlobDescriptor {
        let now = self.now();
        let mut state = self.state.lock().unwrap();
        let blob = state.blobs.entry(sha).or_insert_with(|| FakeBlob {
            bytes,
            mime,
            owners: BTreeSet::new(),
            uploaded: now,
        });
        blob.owners.insert(self.keeper.public_key());
        let blob = blob.clone();
        drop(state);
        self.descriptor(sha, &blob)
    }

    fn source(&self, url: &Url) -> Option<FakeSource> {
        self.sources.lock().unwrap().get(url).cloned()
    }
}

fn remove_owner(state: &mut FakeState, sha: Sha256, owner: PublicKey) -> bool {
    let Some(blob) = state.blobs.get_mut(&sha) else {
        return false;
    };
    if !blob.owners.remove(&owner) {
        return false;
    }
    if blob.owners.is_empty() {
        state.blobs.remove(&sha);
    }
    true
}

fn unsupported(what: &str) -> BlossomError {
    BlossomError::permanent(Permanent::Unsupported, format!("{what} is not supported"))
}

fn observe(supported: bool) -> Observation {
    if supported {
        Observation::Confirmed
    } else {
        Observation::Contradicted
    }
}

#[async_trait]
impl BlossomServer for FakeBlossomServer {
    fn keeper(&self) -> PublicKey {
        self.keeper.public_key()
    }

    fn configured(&self) -> ServerCapabilities {
        self.caps
    }

    fn base_url(&self) -> &Url {
        &self.base
    }

    async fn probe(&self) -> Result<ProbeReport, BlossomError> {
        self.enter(Op::Probe, None, None).await?;
        Ok(ProbeReport {
            auth_ok: true,
            hash_short_circuit: observe(self.caps.hash_short_circuit),
            mirror: observe(self.caps.mirror),
            list: observe(self.caps.list),
        })
    }

    async fn head(&self, sha: Sha256) -> Result<Option<BlobHead>, BlossomError> {
        self.enter(Op::Head, Some(sha), None).await?;
        Ok(self
            .state
            .lock()
            .unwrap()
            .blobs
            .get(&sha)
            .map(|blob| BlobHead {
                size: blob.bytes.len() as u64,
                mime: blob.mime.clone(),
            }))
    }

    async fn claim(&self, sha: Sha256) -> Result<ClaimOutcome, BlossomError> {
        if !self.caps.hash_short_circuit {
            return Ok(ClaimOutcome::Unsupported);
        }
        self.enter(Op::Claim, Some(sha), None).await?;
        let mut state = self.state.lock().unwrap();
        let Some(blob) = state.blobs.get_mut(&sha) else {
            return Ok(ClaimOutcome::NotPresent);
        };
        blob.owners.insert(self.keeper.public_key());
        let blob = blob.clone();
        drop(state);
        self.fail_after(Op::Claim)?;
        Ok(ClaimOutcome::Claimed(self.descriptor(sha, &blob)))
    }

    async fn mirror(&self, sha: Sha256, source: &Url) -> Result<BlobDescriptor, BlossomError> {
        if !self.caps.mirror {
            return Err(unsupported("mirror"));
        }
        self.enter(Op::Mirror, Some(sha), Some(source)).await?;
        let own = blob_url_on(&self.base, sha);
        let (bytes, mime) = if *source == own {
            let state = self.state.lock().unwrap();
            let blob = state.blobs.get(&sha).ok_or_else(|| {
                BlossomError::retryable(Retryable::Unavailable, "source returned 404", false)
                    .with_status(502)
            })?;
            (blob.bytes.clone(), blob.mime.clone())
        } else {
            let source = self.source(source).ok_or_else(|| {
                BlossomError::retryable(Retryable::Unavailable, "source unreachable", false)
                    .with_status(502)
            })?;
            (source.bytes().clone(), None)
        };
        if Sha256::digest(&bytes) != sha {
            return Err(BlossomError::permanent(
                Permanent::Conflict,
                "source bytes hash differently",
            )
            .with_status(409));
        }
        let descriptor = self.store_owned(sha, bytes, mime);
        self.fail_after(Op::Mirror)?;
        Ok(descriptor)
    }

    async fn upload(&self, body: VerifiedBody) -> Result<BlobDescriptor, BlossomError> {
        self.enter(Op::Upload, Some(body.sha256), None).await?;
        let bytes = body
            .read_all()
            .map_err(|error| BlossomError::local(error.to_string()))?;
        if Sha256::digest(&bytes) != body.sha256 {
            return Err(
                BlossomError::permanent(Permanent::Conflict, "hash mismatch").with_status(409),
            );
        }
        let descriptor = self.store_owned(body.sha256, Bytes::from(bytes), body.mime.clone());
        self.fail_after(Op::Upload)?;
        Ok(descriptor)
    }

    async fn release(&self, sha: Sha256) -> Result<ReleaseOutcome, BlossomError> {
        self.enter(Op::Release, Some(sha), None).await?;
        let removed = remove_owner(
            &mut self.state.lock().unwrap(),
            sha,
            self.keeper.public_key(),
        );
        self.fail_after(Op::Release)?;
        if removed {
            Ok(ReleaseOutcome::Released)
        } else {
            Ok(ReleaseOutcome::NotOwned)
        }
    }

    async fn list(&self, page: ListPage) -> Result<ListResult, BlossomError> {
        if !self.caps.list {
            return Err(unsupported("list"));
        }
        self.enter(Op::List, None, None).await?;
        let keeper = self.keeper.public_key();
        let state = self.state.lock().unwrap();
        let mut owned: Vec<(u64, Sha256, &FakeBlob)> = state
            .blobs
            .iter()
            .filter(|(_, blob)| blob.owners.contains(&keeper))
            .map(|(sha, blob)| (blob.uploaded.as_secs(), *sha, blob))
            .collect();
        // Newest first, ties by hash descending so the cursor is total.
        owned.sort_by_key(|entry| std::cmp::Reverse((entry.0, entry.1)));
        let blobs: Vec<BlobDescriptor> = owned
            .into_iter()
            .filter(|(uploaded, sha, _)| match (page.until, page.cursor) {
                (Some(until), Some(cursor)) => (*uploaded, *sha) < (until, cursor),
                (Some(until), None) => *uploaded <= until,
                _ => true,
            })
            .take(page.limit)
            .map(|(_, sha, blob)| self.descriptor(sha, blob))
            .collect();
        let next = (blobs.len() == page.limit && page.limit > 0).then(|| {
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
        self.enter(Op::Fetch, Some(sha), None).await?;
        let (bytes, mime) = {
            let state = self.state.lock().unwrap();
            let blob = state.blobs.get(&sha).ok_or_else(|| {
                BlossomError::permanent(Permanent::NotFound, "blob not found").with_status(404)
            })?;
            (blob.bytes.clone(), blob.mime.clone())
        };
        VerifiedBody::from_bytes(&bytes, sha, max_bytes, mime)
    }

    async fn fetch_source(
        &self,
        sha: Sha256,
        url: &Url,
        max_bytes: u64,
    ) -> Result<VerifiedBody, BlossomError> {
        self.enter(Op::FetchSource, Some(sha), Some(url)).await?;
        let source = self.source(url).ok_or_else(|| {
            BlossomError::retryable(Retryable::Transport, "source unreachable", false)
        })?;
        match source {
            FakeSource::Bytes {
                bytes,
                content_length,
            } => {
                let advertised = content_length.unwrap_or(Some(bytes.len() as u64));
                if advertised.is_some_and(|length| length > max_bytes) {
                    return Err(BlossomError::permanent(
                        Permanent::SourceTooLarge,
                        "Content-Length exceeds the cap",
                    ));
                }
                if bytes.len() as u64 > max_bytes {
                    return Err(super::over_cap(advertised, max_bytes));
                }
                VerifiedBody::from_bytes(&bytes, sha, max_bytes, None)
            }
            FakeSource::Drip {
                bytes,
                chunk,
                interval,
            } => {
                let chunks: Vec<Bytes> = bytes
                    .chunks(chunk.max(1))
                    .map(Bytes::copy_from_slice)
                    .collect();
                let stream = Box::pin(futures_util::stream::unfold(
                    chunks.into_iter(),
                    move |mut chunks| async move {
                        let next = chunks.next()?;
                        tokio::time::sleep(interval).await;
                        Some((Ok::<_, String>(next), chunks))
                    },
                ));
                copy_verified(
                    stream,
                    sha,
                    max_bytes,
                    self.min_bytes_per_minute.load(Ordering::SeqCst),
                    Some(bytes.len() as u64),
                    None,
                )
                .await
            }
        }
    }

    async fn head_source(&self, url: &Url) -> Result<Option<u64>, BlossomError> {
        self.enter(Op::HeadSource, None, Some(url)).await?;
        match self.source(url) {
            None => Err(
                BlossomError::permanent(Permanent::NotFound, "source not found").with_status(404),
            ),
            Some(FakeSource::Bytes {
                bytes,
                content_length,
            }) => Ok(content_length.unwrap_or(Some(bytes.len() as u64))),
            Some(FakeSource::Drip { bytes, .. }) => Ok(Some(bytes.len() as u64)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake(caps: ServerCapabilities) -> FakeBlossomServer {
        FakeBlossomServer::new(Keys::generate(), caps)
    }

    fn user() -> PublicKey {
        Keys::generate().public_key()
    }

    #[tokio::test]
    async fn claim_adds_keeper_without_moving_bytes() {
        let server = fake(ServerCapabilities::ALL);
        let alice = user();
        let sha = server.user_upload(&b"blob"[..], alice, Some("text/plain"));
        let ClaimOutcome::Claimed(descriptor) = server.claim(sha).await.unwrap() else {
            panic!("expected claim");
        };
        assert_eq!(descriptor.size, 4);
        assert_eq!(server.owners(sha), BTreeSet::from([alice, server.keeper()]));
        assert_eq!(
            server.claim(Sha256([9; 32])).await.unwrap(),
            ClaimOutcome::NotPresent
        );
        let without = fake(ServerCapabilities::NONE);
        assert_eq!(without.claim(sha).await.unwrap(), ClaimOutcome::Unsupported);
        assert!(without.calls().is_empty());
    }

    #[tokio::test]
    async fn mirror_fetches_from_the_fake_internet() {
        let server = fake(ServerCapabilities::ALL);
        let bytes = Bytes::from_static(b"mirrored");
        let sha = Sha256::digest(&bytes);
        let url = Url::parse(&format!("https://cdn.example/{sha}")).unwrap();
        let error = server.mirror(sha, &url).await.unwrap_err();
        assert!(error.is_retryable_kind(Retryable::Unavailable));
        server.add_source(url.clone(), bytes);
        server.mirror(sha, &url).await.unwrap();
        assert_eq!(server.owners(sha), BTreeSet::from([server.keeper()]));

        let wrong = Url::parse("https://cdn.example/wrong").unwrap();
        server.add_source(wrong.clone(), &b"other"[..]);
        let error = server.mirror(Sha256([1; 32]), &wrong).await.unwrap_err();
        assert!(error.is_permanent(Permanent::Conflict));

        let error = fake(ServerCapabilities::NONE)
            .mirror(sha, &url)
            .await
            .unwrap_err();
        assert!(error.is_permanent(Permanent::Unsupported));
    }

    #[tokio::test]
    async fn self_mirror_reads_own_copy() {
        let server = fake(ServerCapabilities::ALL);
        let sha = server.user_upload(&b"own"[..], user(), None);
        server
            .mirror(sha, &blob_url_on(server.base_url(), sha))
            .await
            .unwrap();
        assert!(server.keeper_owns(sha));
    }

    #[tokio::test]
    async fn release_removes_only_keeper_and_drops_with_last_owner() {
        let server = fake(ServerCapabilities::ALL);
        let alice = user();
        let sha = server.user_upload(&b"shared"[..], alice, None);
        server.claim(sha).await.unwrap();
        assert_eq!(server.release(sha).await.unwrap(), ReleaseOutcome::Released);
        assert_eq!(server.owners(sha), BTreeSet::from([alice]));
        assert_eq!(server.release(sha).await.unwrap(), ReleaseOutcome::NotOwned);
        server.claim(sha).await.unwrap();
        assert!(server.user_delete(sha, alice));
        assert!(server.has(sha));
        server.release(sha).await.unwrap();
        assert!(!server.has(sha));
    }

    #[tokio::test]
    async fn list_pages_newest_first() {
        let server = fake(ServerCapabilities::ALL);
        let mut hashes = Vec::new();
        for index in 0..5u8 {
            server.set_now(Timestamp::from(100 + u64::from(index)));
            let sha = server.user_upload(vec![index], user(), None);
            server.claim(sha).await.unwrap();
            hashes.push(sha);
        }
        server.user_upload(&b"unowned"[..], user(), None);
        let first = server.list(ListPage::first(2)).await.unwrap();
        assert_eq!(
            first.blobs.iter().map(|d| d.sha256).collect::<Vec<_>>(),
            vec![hashes[4], hashes[3]]
        );
        let second = server.list(first.next.unwrap()).await.unwrap();
        assert_eq!(
            second.blobs.iter().map(|d| d.sha256).collect::<Vec<_>>(),
            vec![hashes[2], hashes[1]]
        );
        let third = server.list(second.next.unwrap()).await.unwrap();
        assert_eq!(third.blobs.len(), 1);
        assert!(third.next.is_none());
        assert!(fake(ServerCapabilities::NONE)
            .list(ListPage::first(1))
            .await
            .unwrap_err()
            .is_permanent(Permanent::Unsupported));
    }

    #[tokio::test]
    async fn sweep_unkept_spares_keeper_owned() {
        let server = fake(ServerCapabilities::ALL).with_grace(Duration::from_secs(10));
        server.set_now(Timestamp::from(1_000));
        let kept = server.user_upload(&b"kept"[..], user(), None);
        let unkept = server.user_upload(&b"unkept"[..], user(), None);
        server.claim(kept).await.unwrap();
        assert_eq!(server.sweep_unkept(Timestamp::from(1_009)), 0);
        assert_eq!(server.sweep_unkept(Timestamp::from(1_010)), 1);
        assert!(server.has(kept));
        assert!(!server.has(unkept));
    }

    #[tokio::test]
    async fn two_keepers_share_state() {
        let first = fake(ServerCapabilities::ALL);
        let second = first.second_keeper(Keys::generate(), ServerCapabilities::ALL);
        let sha = first.user_upload(&b"both"[..], user(), None);
        first.claim(sha).await.unwrap();
        second.claim(sha).await.unwrap();
        first.sweep_unkept(Timestamp::from(u64::MAX / 2));
        first.release(sha).await.unwrap();
        assert!(second.keeper_owns(sha));
        assert!(!first.keeper_owns(sha));
    }

    #[tokio::test]
    async fn faults_are_consumed_in_order() {
        let server = fake(ServerCapabilities::ALL);
        server.fail(
            Op::Head,
            BlossomError::retryable(Retryable::ServerError, "boom", true),
        );
        assert!(server.head(Sha256([0; 32])).await.is_err());
        assert!(server.head(Sha256([0; 32])).await.unwrap().is_none());
        assert_eq!(server.count(Op::Head), 2);
    }

    #[tokio::test]
    async fn fetch_and_fetch_source_enforce_caps() {
        let server = fake(ServerCapabilities::ALL);
        let sha = server.user_upload(&b"0123456789"[..], user(), None);
        assert!(server
            .fetch(sha, 5)
            .await
            .unwrap_err()
            .is_permanent(Permanent::SourceTooLarge));
        assert_eq!(server.fetch(sha, 10).await.unwrap().size, 10);
        assert!(server
            .fetch(Sha256([3; 32]), 10)
            .await
            .unwrap_err()
            .is_permanent(Permanent::NotFound));

        let url = Url::parse("https://cdn.example/x").unwrap();
        server.add_source(url.clone(), &b"0123456789"[..]);
        assert_eq!(server.fetch_source(sha, &url, 10).await.unwrap().size, 10);
        assert!(server
            .fetch_source(Sha256([3; 32]), &url, 10)
            .await
            .unwrap_err()
            .is_permanent(Permanent::HashMismatch));
        assert_eq!(server.head_source(&url).await.unwrap(), Some(10));
    }
}

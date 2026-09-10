//! GRASP-06 `/prs/` `git-receive-pack` handler.
//!
//! Spec 06.md line 13:
//!
//! > MUST accept pushes to `refs/nostr/<event-id>`. MUST reject pushes to any
//! > other ref namespace.
//!
//! The handler:
//!
//! 1. Pre-scans the pkt-line ref-update list and rejects the entire push (via
//!    an `ERR` pkt-line on a 200 response) if *any* ref name is not of the
//!    exact shape `refs/nostr/<64-lowercase-hex>`. The repo on disk is not
//!    touched in this path — probe pushes that would have been rejected
//!    leave no trace.
//! 2. Pre-validates every ref against the database and purgatory via the
//!    **shared** [`crate::git::authorization::pre_validate_refs_nostr_push`]
//!    helper. The check is parameterised with `PrsUrlConstraints` so signer
//!    / `a`-tag identifier / `c`-tag commit mismatches against a known event
//!    reject the whole push with an `ERR` pkt-line — matching the
//!    standard-endpoint UX. Nothing on disk has been touched yet so failed
//!    probes leave no state.
//! 3. Acquires the identifier-family write lease and the per-path coordination
//!    state from [`RepoInitLocks`] briefly: under the path mutex it creates an
//!    on-demand thin view
//!    and increments the `in_flight` counter, then releases the mutex.
//!    Steps 4 and 5 run *without* the per-path lock. The family write lease
//!    serializes object-producing operations for the identifier, while the
//!    `in_flight` counter is what off-push cleanup paths consult to know a push
//!    is active.
//! 4. Starts `git-receive-pack` with the family as its writable object database,
//!    writes the full request body to the child, and
//!    immediately returns an HTTP response whose body is backed by a bounded
//!    channel. From this point on Hyper can stream stdout to the client while a
//!    detached task owns the subprocess, stderr, and all post-push work.
//! 5. In the detached task, progress is forwarded while the terminal flush is
//!    retained until family roots and GRASP post-processing are complete. Git or
//!    finalization failures replace the retained flush with a protocol-valid
//!    error; without a retained boundary, the response is closed instead.
//! 6. After a successful receive-pack, for each accepted
//!    `refs/nostr/<event-id>` ref, re-runs the shared pre-validation as a
//!    **race safety net** — an event for one of the pushed ids may have arrived
//!    via WebSocket during the receive-pack window. On mismatch the ref is
//!    deleted (and any populated purgatory entry is dropped). When neither the
//!    DB nor purgatory knows about the event a scoped PR placeholder is added so
//!    the standard 30-minute purgatory sweep can clean it up if the event never
//!    arrives.
//! 7. The detached task re-acquires the per-path mutex briefly, decrements
//!    `in_flight`, and — if no other push is in flight and the repo has zero
//!    refs left — removes the bare directory. This runs on success, protocol
//!    errors, client disconnects, and subprocess I/O failures, so a failed push
//!    that has just initialised an empty repo does not leak it.
//! 8. Finally, on successful pushes where the repo still exists, the detached
//!    task triggers the standard purgatory-release path and verifies every PR
//!    event that authorized the push by exact ID. The retained flush is released
//!    only after verification; otherwise a protocol error reports that Git refs
//!    changed but GRASP finalization failed.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use dashmap::DashMap;
use hyper::body::{Bytes, Frame};
use hyper::Response;
use nostr_sdk::local_relay::LocalRelay;
use nostr_sdk::prelude::*;
use std::sync::Mutex;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

use crate::git::authorization::{
    parse_pushed_refs, pre_validate_refs_nostr_push, NostrRefPreValidation, PrsUrlConstraints,
};
use crate::git::handlers::{
    build_git_protocol_error_response, err_pktline_frame, is_git_protocol_error,
    pump_receive_pack_stdout_to_channel, read_stderr_to_end, record_git_operation,
    retain_accepted_tips, send_body_bytes, streaming_response, verify_required_promotions,
    GitError, PumpResult, ReceivePackKeepalive, POST_PUSH_FINALIZATION_ERROR_MESSAGE,
    POST_PUSH_KEEPALIVE_INTERVAL, STREAM_CHANNEL_DEPTH,
};
use crate::git::protocol::GitService;
use crate::git::storage::{FamilyKey, FamilyWriteLease, LocalGitStorage};
use crate::git::subprocess::GitSubprocess;
use crate::git::sync::process_newly_available_git_data;
use crate::git::{delete_ref_if_matches, get_ref_commit, list_refs, GitResponseBody};
use crate::grasp06::endpoint::PrsUrl;
use crate::grasp06::paths::prs_repo_path;
use crate::metrics::Metrics;
use crate::nostr::builder::Nip34WritePolicy;
use crate::nostr::SharedDatabase;
use crate::purgatory::promotion_hooks::NostrPurgatoryPromotionHooks;
use crate::purgatory::Purgatory;
use crate::sync::rejected_index::RejectedEventsIndex;

/// Per-`(submitter, identifier)` coordination state shared between
/// `/prs/` receive-pack pushes and the cleanup paths that may delete the
/// bare repo.
///
/// `mu` is held only briefly:
///
/// * by the receive handler to perform `git init --bare` and register
///   the request as in-flight (`fetch_add` on `in_flight`),
/// * by the detached receive-pack streaming task at end-of-push to decrement
///   `in_flight` and, if no other push is in flight and the repo has zero refs,
///   remove the bare directory,
/// * by off-push cleanup paths (PR-event validation discard, purgatory
///   expiry) for the duration of one `delete_ref` + optional
///   `remove_dir_all`.
///
/// `git-receive-pack` itself and per-ref validation run *without* the path
/// mutex held. A separate identifier-family lease serializes their shared
/// object inventory.
///
/// Off-push cleanup paths only `rm -rf` the bare repo when both
/// `in_flight.load() == 0` *and* `list_refs` returns empty while they
/// hold `mu` — the same mutex that gates `in_flight` updates — so a
/// repo can never be deleted while a push is mid-receive.
///
/// `mu` is a `std::sync::Mutex` (not `tokio::sync::Mutex`) because every
/// critical section is purely synchronous (git I/O, no `.await`). This
/// lets the purgatory sweep call `lock()` directly from sync context
/// instead of `try_lock()`, eliminating the leak-on-contention bug where
/// a purgatory entry was dropped even when the lock was busy.
pub struct PrsPathState {
    pub mu: Mutex<()>,
    pub in_flight: AtomicUsize,
}

impl PrsPathState {
    fn new() -> Self {
        Self {
            mu: Mutex::new(()),
            in_flight: AtomicUsize::new(0),
        }
    }
}

/// Shared per-path state map for the GRASP-06 `/prs/` endpoint. See
/// [`PrsPathState`] for the locking discipline.
pub type RepoInitLocks = Arc<DashMap<PathBuf, Arc<PrsPathState>>>;

/// Create a fresh, empty [`RepoInitLocks`] for use as an [`HttpService`]
/// field.
///
/// [`HttpService`]: crate::http
pub fn new_repo_init_locks() -> RepoInitLocks {
    Arc::new(DashMap::new())
}

/// Look up (or insert) the [`PrsPathState`] for `repo_path` in `locks`.
/// Used by off-push cleanup paths so they take the same Arc the receive
/// handler will see.
pub fn path_state(locks: &RepoInitLocks, repo_path: &Path) -> Arc<PrsPathState> {
    locks
        .entry(repo_path.to_path_buf())
        .or_insert_with(|| Arc::new(PrsPathState::new()))
        .value()
        .clone()
}

/// Handle `POST /prs/<npub>/<identifier>.git/git-receive-pack`.
///
/// See the module-level docs for the full algorithm. All application-level
/// rejections are returned as HTTP 200 with an `ERR` pkt-line so the git
/// client can display the message and exit non-zero.
#[allow(clippy::too_many_arguments)]
pub async fn handle_prs_receive_pack(
    prs: &PrsUrl,
    request_body: Bytes,
    database: SharedDatabase,
    relay: LocalRelay,
    purgatory: Arc<Purgatory>,
    write_policy: Arc<Nip34WritePolicy>,
    rejected_events_index: Arc<RejectedEventsIndex>,
    git_data_path: &str,
    git_protocol: Option<&str>,
    repo_init_locks: RepoInitLocks,
    domain: &str,
    metrics: Option<Arc<Metrics>>,
) -> Result<Response<GitResponseBody>, GitError> {
    let operation_guard = purgatory
        .track_git_operation()
        .ok_or(GitError::ShuttingDown)?;
    // 1. Pre-scan refs and reject the whole push if any ref name is not
    //    `refs/nostr/<64-lowercase-hex>`. We use the same parser as the
    //    standard receive-pack path so behaviour stays in lock-step.
    let pushed_refs = parse_pushed_refs(&request_body);
    if pushed_refs.is_empty() {
        warn!(
            "/prs/ receive-pack: no parsable refs in push to {}/{}",
            prs.submitter.to_hex(),
            prs.identifier
        );
        record_git_operation(&metrics, "push", "error");
        return Ok(build_git_protocol_error_response(
            GitService::ReceivePack,
            "no ref updates found in push",
            Some(&request_body),
        ));
    }

    for (_, _, ref_name) in &pushed_refs {
        if let Some(reason) = invalid_ref_reason(ref_name) {
            warn!(
                "/prs/ receive-pack: rejecting push to {}/{} — {}",
                prs.submitter.to_hex(),
                prs.identifier,
                reason
            );
            record_git_operation(&metrics, "push", "error");
            return Ok(build_git_protocol_error_response(
                GitService::ReceivePack,
                &format!(
                    "GRASP-06: only pushes to refs/nostr/<event-id> are accepted ({})",
                    reason
                ),
                Some(&request_body),
            ));
        }
    }

    // 2. Pre-validate every ref against the DB + purgatory. Same logic the
    //    standard endpoint uses in `authorize_push`, parameterised with the
    //    `/prs/<npub>/<identifier>` URL constraints so signer / a-tag
    //    identifier mismatches are caught alongside the commit mismatch.
    //    Any rejection returns an ERR pkt-line *before* the bare repo is
    //    initialised — failed probes leave no on-disk state.
    let prs_constraints = PrsUrlConstraints {
        submitter: &prs.submitter,
        identifier: &prs.identifier,
        domain,
    };
    let mut required_events = Vec::new();
    for (_, new_oid, ref_name) in &pushed_refs {
        match pre_validate_refs_nostr_push(
            &database,
            &purgatory,
            new_oid,
            ref_name,
            Some(prs_constraints),
        )
        .await
        {
            NostrRefPreValidation::Rejected { reason } => {
                warn!(
                    "/prs/ receive-pack: rejecting push to {}/{} — {}",
                    prs.submitter.to_hex(),
                    prs.identifier,
                    reason
                );
                record_git_operation(&metrics, "push", "error");
                return Ok(build_git_protocol_error_response(
                    GitService::ReceivePack,
                    &format!("GRASP-06: {}", reason),
                    Some(&request_body),
                ));
            }
            NostrRefPreValidation::Error { reason } => {
                warn!(
                    "/prs/ receive-pack: validation error for {}/{} — {}",
                    prs.submitter.to_hex(),
                    prs.identifier,
                    reason
                );
                record_git_operation(&metrics, "push", "error");
                return Ok(build_git_protocol_error_response(
                    GitService::ReceivePack,
                    &format!("GRASP-06: {reason}"),
                    Some(&request_body),
                ));
            }
            NostrRefPreValidation::Authorized {
                event_from_purgatory,
            } => {
                if let Some(event) = event_from_purgatory {
                    if !required_events
                        .iter()
                        .any(|required: &Event| required.id == event.id)
                    {
                        required_events.push(event);
                    }
                }
            }
            NostrRefPreValidation::Unknown => {}
        }
    }

    // 3. Acquire the per-path coordination state and, under its mutex,
    //    initialise the bare repo on demand and register this request as
    //    in-flight. The mutex is then released — `git-receive-pack` and
    //    per-ref validation run WITHOUT the path lock. The family lease above
    //    serializes object-producing work for the identifier. Cleanup paths
    //    consult `in_flight` (under the same mutex) before
    //    deleting the bare repo, so a repo can never vanish mid-receive.
    let repo_path = prs_repo_path(
        Path::new(git_data_path),
        &prs.submitter.to_hex(),
        &prs.identifier,
    );
    let storage = LocalGitStorage::new(git_data_path);
    let family_key =
        FamilyKey::sha1(&prs.identifier).map_err(|e| GitError::Storage(e.to_string()))?;
    let family_lease = storage
        .write_lease(&family_key)
        .await
        .map_err(|e| GitError::Storage(e.to_string()))?;
    let state = path_state(&repo_init_locks, &repo_path);

    {
        let _g = state.mu.lock().expect("prs path mutex poisoned");
        if let Err(e) = ensure_repo_initialised(&storage, &family_key, &repo_path) {
            error!(
                "/prs/ receive-pack: failed to initialise repo at {}: {}",
                repo_path.display(),
                e
            );
            record_git_operation(&metrics, "push", "error");
            return Err(e);
        }
        state.in_flight.fetch_add(1, Ordering::Relaxed);
    }

    // 4. The pre-validation and repo creation work above must stay buffered so
    //    rejections can be returned as a complete Git `ERR` response before any
    //    repository state is touched. Once we start `git-receive-pack`, switch
    //    to the same streaming shape as the standard receive-pack endpoint:
    //    write stdin here, then hand stdout/stderr and all follow-up state to a
    //    detached task that feeds the response body channel.
    let use_family = storage.is_thin_view(&family_key, &repo_path);
    let mut git = match GitSubprocess::spawn_with_object_directory(
        GitService::ReceivePack,
        &repo_path,
        false,
        git_protocol,
        use_family.then_some(&family_lease.family_objects_path),
    )
    .map_err(GitError::ProcessSpawnFailed)
    {
        Ok(git) => git,
        Err(e) => {
            finish_prs_receive_pack(&state, &repo_path);
            record_git_operation(&metrics, "push", "error");
            return Err(e);
        }
    };

    if let Some(mut stdin) = git.take_stdin() {
        if let Err(e) = stdin.write_all(&request_body).await {
            let _ = git.kill().await;
            finish_prs_receive_pack(&state, &repo_path);
            record_git_operation(&metrics, "push", "error");
            return Err(GitError::IoError(e));
        }
        drop(stdin);
    }

    let stdout = match git.take_stdout() {
        Some(stdout) => stdout,
        None => {
            let _ = git.kill().await;
            finish_prs_receive_pack(&state, &repo_path);
            record_git_operation(&metrics, "push", "error");
            return Err(GitError::IoError(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "git receive-pack stdout unavailable",
            )));
        }
    };
    let stderr = git.take_stderr();
    let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, io::Error>>(STREAM_CHANNEL_DEPTH);

    // The request future returns as soon as the channel-backed response is
    // built. Everything that previously happened after the buffered
    // `run_receive_pack` call must therefore move into this task: forwarding
    // stdout, classifying Git failures, decrementing `in_flight`, race-window
    // validation, empty-repo cleanup, purgatory promotion, and metrics.
    tokio::spawn(stream_prs_receive_pack_output(
        git,
        stdout,
        stderr,
        tx,
        repo_path,
        state,
        pushed_refs,
        required_events,
        database,
        relay,
        purgatory,
        write_policy,
        rejected_events_index,
        git_data_path.to_string(),
        request_body,
        prs.submitter,
        prs.identifier.clone(),
        domain.to_string(),
        metrics,
        operation_guard,
        storage,
        family_key,
        use_family.then_some(family_lease),
    ));

    Ok(streaming_response(GitService::ReceivePack, rx))
}

/// Return `Some(reason)` if `ref_name` is not exactly
/// `refs/nostr/<64-lowercase-hex>`.
///
/// The shape is deliberately strict: anything else (including upper-case
/// hex, short/long event IDs, or `refs/heads/*`) is "any other ref
/// namespace" per the spec and must be rejected.
fn invalid_ref_reason(ref_name: &str) -> Option<String> {
    let Some(event_id) = ref_name.strip_prefix("refs/nostr/") else {
        return Some(format!("ref {} is outside refs/nostr/", ref_name));
    };
    if event_id.len() != 64 {
        return Some(format!(
            "event-id segment of {} is {} chars, expected 64",
            ref_name,
            event_id.len()
        ));
    }
    if !event_id
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Some(format!(
            "event-id segment of {} is not lowercase hex",
            ref_name
        ));
    }
    None
}

/// `mkdir -p` the parent and `git init --bare --initial-branch=main
/// --quiet` into `repo_path` if it does not already exist.
///
/// The caller must hold the per-path mutex from [`PrsPathState`] for
/// `repo_path` before invoking this function.
fn ensure_repo_initialised(
    storage: &LocalGitStorage,
    family_key: &FamilyKey,
    repo_path: &Path,
) -> Result<(), GitError> {
    if repo_path.exists() {
        return Ok(());
    }

    storage
        .create_thin_view(family_key, repo_path)
        .map_err(|error| GitError::Storage(error.to_string()))?;

    info!(
        "/prs/ initialised bare repo at {} on demand",
        repo_path.display()
    );
    Ok(())
}

/// End-of-push cleanup. Always runs — including on receive-pack protocol
/// errors and client disconnects — so a failed push that has just initialised
/// an empty repo does not leak it. Decrements `in_flight`; if no other push is
/// in flight and the repo has zero refs left, removes the bare directory.
fn finish_prs_receive_pack(state: &PrsPathState, repo_path: &Path) {
    let _g = state.mu.lock().expect("prs path mutex poisoned");
    state.in_flight.fetch_sub(1, Ordering::Relaxed);
    if state.in_flight.load(Ordering::Relaxed) == 0 {
        if let Ok(refs) = list_refs(repo_path) {
            if refs.is_empty() {
                if let Err(e) = std::fs::remove_dir_all(repo_path) {
                    warn!(
                        "/prs/ receive-pack: failed to clean up empty repo {}: {}",
                        repo_path.display(),
                        e
                    );
                } else {
                    debug!(
                        "/prs/ receive-pack: removed empty repo {} (no refs after push)",
                        repo_path.display()
                    );
                }
            }
        }
    }
}

/// Own the live `/prs/` receive-pack after the request handler has returned its
/// streaming response.
///
/// This task is the continuation of [`handle_prs_receive_pack`], not just a
/// stdout pump. It must preserve the old buffered handler's guarantees while the
/// HTTP body is already streaming:
///
/// * if stdout reaches EOF cleanly, inspect Git's exit status and stderr;
/// * if Git failed before sending stdout, synthesize a final Git `ERR` pkt-line
///   through the response channel;
/// * always run `finish_prs_receive_pack` on every terminal path after
///   `in_flight` was incremented;
/// * only run race-window validation and purgatory promotion after a successful
///   receive-pack.
#[allow(clippy::too_many_arguments)]
async fn stream_prs_receive_pack_output<S, E>(
    mut git: GitSubprocess,
    stdout: S,
    stderr: Option<E>,
    tx: mpsc::Sender<Result<Frame<Bytes>, io::Error>>,
    repo_path: PathBuf,
    state: Arc<PrsPathState>,
    pushed_refs: Vec<(String, String, String)>,
    mut required_events: Vec<Event>,
    database: SharedDatabase,
    relay: LocalRelay,
    purgatory: Arc<Purgatory>,
    write_policy: Arc<Nip34WritePolicy>,
    rejected_events_index: Arc<RejectedEventsIndex>,
    git_data_path: String,
    request_body: Bytes,
    submitter: PublicKey,
    identifier: String,
    domain: String,
    metrics: Option<Arc<Metrics>>,
    _operation_guard: crate::purgatory::GitOperationGuard,
    storage: LocalGitStorage,
    family_key: FamilyKey,
    family_lease: Option<FamilyWriteLease>,
) where
    S: tokio::io::AsyncRead + Unpin + Send + 'static,
    E: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    // Drain stderr concurrently with stdout. Git can write enough diagnostics to
    // fill its stderr pipe while still producing stdout; draining both prevents
    // child-process deadlock and preserves stderr for protocol-error reporting.
    let stderr_task = stderr.map(|stderr| tokio::spawn(read_stderr_to_end(stderr)));
    let (pump_result, terminal_flush) = pump_receive_pack_stdout_to_channel(stdout, &tx).await;

    // If the client goes away or stdout read fails, stop Git rather than letting
    // it continue writing into a response nobody can receive. Cleanup below will
    // still release `in_flight` after `wait()` observes process termination.
    if !matches!(pump_result, PumpResult::Eof { .. }) {
        let _ = git.kill().await;
    }

    let status = match git.wait().await {
        Ok(status) => status,
        Err(e) => {
            let _ = tx.send(Err(e)).await;
            finish_prs_receive_pack(&state, &repo_path);
            record_git_operation(&metrics, "push", "error");
            return;
        }
    };

    let stderr_output = match stderr_task {
        Some(task) => task.await.unwrap_or_default(),
        None => Vec::new(),
    };

    let sent_stdout = match pump_result {
        PumpResult::Eof { sent_stdout } => sent_stdout,
        PumpResult::ClientDisconnected | PumpResult::ReadError => {
            finish_prs_receive_pack(&state, &repo_path);
            record_git_operation(&metrics, "push", "error");
            return;
        }
    };

    if !status.success() {
        record_git_operation(&metrics, "push", "error");
        let stderr_str = String::from_utf8_lossy(&stderr_output);
        if terminal_flush.is_none() && sent_stdout {
            warn!(
                "/prs/ git-receive-pack failed without a retained packet boundary; closing response"
            );
            finish_prs_receive_pack(&state, &repo_path);
            return;
        }
        if is_git_protocol_error(status.code(), &stderr_output) {
            warn!(
                "/prs/ git-receive-pack protocol error (returning ERR pkt-line): {}",
                stderr_str.trim()
            );
            let _ = tx
                .send(Ok(err_pktline_frame(
                    GitService::ReceivePack,
                    &stderr_str,
                    Some(&request_body),
                )))
                .await;
        } else {
            error!(
                "/prs/ git-receive-pack failed (transport): {}",
                stderr_str.trim()
            );
            let msg = if stderr_str.trim().is_empty() {
                format!("git receive-pack failed with code {:?}", status.code())
            } else {
                stderr_str.to_string()
            };
            let _ = tx
                .send(Ok(err_pktline_frame(
                    GitService::ReceivePack,
                    &msg,
                    Some(&request_body),
                )))
                .await;
        }
        // Whether or not an ERR frame could be sent, the HTTP headers are
        // already committed as a streaming 200 response. The only remaining
        // safe action is to close the body after cleanup.
        finish_prs_receive_pack(&state, &repo_path);
        return;
    }

    debug!("/prs/ git-receive-pack stream completed successfully");

    let keepalive_task = if terminal_flush.is_some()
        && crate::git::handlers::client_negotiated_sideband_64k(&request_body)
    {
        Some(ReceivePackKeepalive::spawn(
            tx.clone(),
            POST_PUSH_KEEPALIVE_INTERVAL,
        ))
    } else {
        None
    };

    // Race safety net. The pre-validation in `handle_prs_receive_pack` was
    // performed before `git-receive-pack` ran, so an event with one of the
    // pushed ids may have arrived via WebSocket during the receive-pack window.
    // Re-run the same shared check now and delete the ref on any mismatch.
    let mut finalization_error = None;
    for (_, new_oid, ref_name) in &pushed_refs {
        let event_id_hex = ref_name
            .strip_prefix("refs/nostr/")
            .expect("ref shape validated above");
        let post_push_constraints = PrsUrlConstraints {
            submitter: &submitter,
            identifier: &identifier,
            domain: &domain,
        };
        match post_push_validate(
            &database,
            &purgatory,
            &repo_path,
            post_push_constraints,
            event_id_hex,
            new_oid,
            ref_name,
        )
        .await
        {
            Ok(Some(event)) => {
                if !required_events
                    .iter()
                    .any(|required| required.id == event.id)
                {
                    required_events.push(event);
                }
            }
            Ok(None) => {}
            Err(error) => {
                finalization_error.get_or_insert_with(|| anyhow::anyhow!(error));
            }
        }
    }

    if family_lease.is_some() {
        retain_accepted_tips(&storage, &family_key, &repo_path, &pushed_refs);
    }

    // Promotion and recovery may initialize another view in this identifier
    // family. Do not hold its writer while entering those higher-level paths.
    drop(family_lease);

    finish_prs_receive_pack(&state, &repo_path);

    // Drive the standard purgatory-release pipeline so PR events already
    // waiting on these commits can be promoted out of purgatory. Only fires on
    // a successful push, and only if the repo still exists (it may have been
    // removed by end-of-push cleanup).
    if repo_path.exists() {
        let new_oids: HashSet<String> = pushed_refs
            .iter()
            .filter(|(_, new_oid, _)| new_oid != "0000000000000000000000000000000000000000")
            .map(|(_, new_oid, _)| new_oid.clone())
            .collect();

        let promotion_hooks = NostrPurgatoryPromotionHooks::git_push(
            write_policy,
            rejected_events_index,
            Some(relay.clone()),
        );

        match process_newly_available_git_data(
            &repo_path,
            &new_oids,
            &database,
            Some(&relay),
            &purgatory,
            Path::new(&git_data_path),
            Some(&promotion_hooks),
        )
        .await
        {
            Ok(result) => {
                for error in result.errors {
                    warn!(
                        submitter = %submitter.to_hex(),
                        identifier = %identifier,
                        error = %error,
                        "/prs/ post-push processing warning"
                    );
                }
            }
            Err(error) => finalization_error = Some(error),
        }
    }

    if finalization_error.is_none() {
        finalization_error = verify_required_promotions(&database, &purgatory, &required_events)
            .await
            .err();
    }
    if finalization_error.is_none() {
        finalization_error = verify_pushed_refs(&repo_path, &pushed_refs).err();
    }

    if let Some(task) = keepalive_task {
        task.stop().await;
    }

    if let Some(error) = finalization_error {
        warn!(
            submitter = %submitter.to_hex(),
            identifier = %identifier,
            error = %error,
            "/prs/ Git refs were updated but required event promotion failed"
        );
        let _ = tx
            .send(Ok(err_pktline_frame(
                GitService::ReceivePack,
                POST_PUSH_FINALIZATION_ERROR_MESSAGE,
                Some(&request_body),
            )))
            .await;
        record_git_operation(&metrics, "push", "error");
        return;
    }

    if let Some(flush) = terminal_flush {
        if send_body_bytes(&tx, flush).await.is_err() {
            record_git_operation(&metrics, "push", "error");
            return;
        }
    }

    record_git_operation(&metrics, "push", "success");
}

/// Race safety net for the `/prs/` receive-pack post-push phase.
///
/// Pre-validation (step 2 of [`handle_prs_receive_pack`]) already gates
/// every ref against the DB and purgatory *before* `git-receive-pack`
/// runs, so the common case here is `Authorized` (event was found and
/// matched at pre-validation, or matched again after a no-op race) or
/// `Unknown` (no event known yet — register a scoped placeholder).
///
/// A `Rejected` outcome here means an event for this `event_id` arrived
/// via WebSocket during the receive-pack window and either:
///
/// - mismatches commit / signer / a-tag identifier (delete the ref), or
/// - was held in purgatory with a populated entry that also mismatches
///   (delete the ref AND drop the purgatory entry — its event is wrong).
///
/// A race-window rejection is fatal to finalization even if deleting the ref
/// succeeds. The caller retains Git's terminal flush until this result has been
/// handled, so it can replace success with an explicit protocol error.
async fn post_push_validate(
    database: &SharedDatabase,
    purgatory: &Purgatory,
    repo_path: &Path,
    prs_constraints: PrsUrlConstraints<'_>,
    event_id_hex: &str,
    pushed_commit: &str,
    ref_name: &str,
) -> Result<Option<Event>, String> {
    match pre_validate_refs_nostr_push(
        database,
        purgatory,
        pushed_commit,
        ref_name,
        Some(prs_constraints),
    )
    .await
    {
        NostrRefPreValidation::Rejected { reason } => {
            warn!(
                "/prs/ post-push: deleting {} — race-window mismatch ({})",
                ref_name, reason
            );
            let delete_error = delete_ref_if_matches(repo_path, ref_name, pushed_commit).err();
            // If the rejection came from a populated purgatory entry whose
            // event is itself wrong for this URL, drop it so the
            // 30-minute sweep doesn't try to re-validate it again.
            if let Some(entry) = purgatory.find_pr(event_id_hex) {
                if entry.event.is_some() {
                    purgatory.remove_pr(event_id_hex);
                }
            }
            let mut error = format!("{} failed race-window validation: {}", ref_name, reason);
            if let Some(delete_error) = delete_error {
                error.push_str(&format!("; failed to delete rejected ref: {delete_error}"));
            }
            Err(error)
        }
        NostrRefPreValidation::Error { reason } => Err(reason),
        NostrRefPreValidation::Authorized {
            event_from_purgatory,
        } => {
            debug!(
                "/prs/ post-push: {} validated against DB/purgatory",
                ref_name
            );
            // Edge case B2: a standard-endpoint push with the *wrong* commit
            // may have created an un-scoped placeholder for this event_id
            // before the /prs/ push arrived.  When the PR event eventually
            // arrives it would find an un-scoped placeholder, enter the
            // "supersedes" branch (because placeholder commit X ≠ event
            // commit Y), discard the placeholder, and then fail to find
            // commit Y in any announced repo — sending the event to
            // purgatory with no trigger to release it.
            //
            // Fix: if the placeholder is un-scoped (no event, no scope),
            // upgrade it in-place to a scoped placeholder referencing
            // this /prs/ URL and the commit we just received.  The event
            // arrival will then take the scope-match branch in
            // PrEventPolicy::git_data_check, find commit Y in the /prs/
            // repo, and mirror it (overwriting the incorrect ref) into
            // every matching announced repo.
            if let Some(entry) = purgatory.find_pr(event_id_hex) {
                if entry.event.is_none() && entry.prs_scope.is_none() {
                    purgatory.add_prs_pr_placeholder(
                        event_id_hex.to_string(),
                        pushed_commit.to_string(),
                        *prs_constraints.submitter,
                        prs_constraints.identifier.to_string(),
                    );
                    debug!(
                        "/prs/ post-push: upgraded un-scoped placeholder to scoped for {} (commit {})",
                        ref_name, pushed_commit
                    );
                }
            }
            Ok(event_from_purgatory)
        }
        NostrRefPreValidation::Unknown => {
            // No event known. Register a scoped placeholder so the
            // 30-minute purgatory sweep deletes the ref if the event
            // never arrives, and so an unrelated event of the same id
            // can't later claim this ref. See
            // [`Purgatory::add_prs_pr_placeholder`].
            purgatory.add_prs_pr_placeholder(
                event_id_hex.to_string(),
                pushed_commit.to_string(),
                *prs_constraints.submitter,
                prs_constraints.identifier.to_string(),
            );
            debug!(
                "/prs/ post-push: added scoped PR placeholder for {} awaiting matching event",
                ref_name
            );
            Ok(None)
        }
    }
}

fn verify_pushed_refs(
    repo_path: &Path,
    pushed_refs: &[(String, String, String)],
) -> anyhow::Result<()> {
    const ZERO_OID: &str = "0000000000000000000000000000000000000000";
    for (_, expected, ref_name) in pushed_refs {
        let current = get_ref_commit(repo_path, ref_name);
        if (expected == ZERO_OID && current.is_some())
            || (expected != ZERO_OID && current.as_deref() != Some(expected))
        {
            anyhow::bail!(
                "{} changed during post-push finalization (expected {}, found {:?})",
                ref_name,
                expected,
                current
            );
        }
    }
    Ok(())
}

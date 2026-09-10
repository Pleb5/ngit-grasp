//! Git Data Synchronization Across Owner Repositories
//!
//! This module provides functions to sync git data across multiple owner repositories
//! that are authorized by the same state event. This is used when:
//!
//! 1. A push is received that satisfies a state event - the git data needs to be
//!    copied to other owner repos that authorize the same state
//! 2. Purgatory sync fetches git data from remote - needs to distribute to all
//!    authorized owner repos
//! 3. A push to refs/nostr/<event-id> (PR data) is received - needs to be synced
//!    to all other owner repos that share maintainers
//!
//! ## Architecture
//!
//! The key insight is that multiple owners can have announcements for the same
//! repository identifier, and they may share maintainers. When a state event
//! authorizes a push, that push should be reflected in ALL owner repositories
//! that would authorize the same state.
//!
//! ## Unified Processing
//!
//! The `process_newly_available_git_data` function provides unified processing
//! for newly available git data, regardless of how it arrived (git push or
//! purgatory sync). This ensures consistent behavior for:
//! - Discovering satisfiable events from purgatory
//! - Syncing OIDs to authorized owner repos
//! - Aligning refs (+ setting HEAD)
//! - Saving events to database
//! - Notifying WebSocket subscribers
//! - Removing from purgatory

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::process::Command;
use tracing::{debug, info, warn};

use async_trait::async_trait;
use nostr_sdk::prelude::{Event, PublicKey, RejectedReason, SaveEventStatus};

use crate::git::authorization::{
    collect_state_maintainers_by_coordinate, fetch_repository_data_excluding_purgatory,
    fetch_repository_data_with_purgatory, RepositoryData,
};
use crate::git::{self, oid_exists};
use crate::nostr::events::RepositoryState;
use crate::nostr::lifecycle::{LifecycleWriteGuard, RecoveryScope};
use crate::nostr::SharedDatabase;
use crate::purgatory::{can_apply_state, Purgatory};

/// Result of processing newly available git data.
///
/// This struct captures what happened when we tried to release events from
/// purgatory after new git data became available (whether from a git push
/// or from purgatory sync fetching OIDs from remote servers).
#[derive(Debug, Default, Clone)]
pub struct ProcessResult {
    /// Number of announcements released from purgatory
    pub announcements_released: usize,
    /// Number of state events released from purgatory
    pub states_released: usize,
    /// Number of PR events released from purgatory
    pub prs_released: usize,
    /// Number of repositories synced (OIDs copied + refs aligned)
    pub repos_synced: usize,
    /// Number of refs created across all repos
    pub refs_created: usize,
    /// Number of refs updated across all repos
    pub refs_updated: usize,
    /// Number of refs deleted across all repos
    pub refs_deleted: usize,
    /// Errors encountered (non-fatal)
    pub errors: Vec<String>,
}

impl ProcessResult {
    /// Check if any events were released
    pub fn released_any(&self) -> bool {
        self.announcements_released > 0 || self.states_released > 0 || self.prs_released > 0
    }

    /// Merge another ProcessResult into this one
    pub fn merge(&mut self, other: ProcessResult) {
        self.announcements_released += other.announcements_released;
        self.states_released += other.states_released;
        self.prs_released += other.prs_released;
        self.repos_synced += other.repos_synced;
        self.refs_created += other.refs_created;
        self.refs_updated += other.refs_updated;
        self.refs_deleted += other.refs_deleted;
        self.errors.extend(other.errors);
    }
}

/// Result of syncing git data to owner repositories
#[derive(Debug, Default)]
pub struct SyncResult {
    /// Number of repositories synced
    pub repos_synced: usize,
    /// Number of refs created across all repos
    pub refs_created: usize,
    /// Number of refs updated across all repos
    pub refs_updated: usize,
    /// Number of refs deleted across all repos
    pub refs_deleted: usize,
    /// Number of repositories where HEAD was set
    pub heads_set: usize,
    /// Errors encountered (repo path -> error message)
    pub errors: Vec<(String, String)>,
}

/// Result of aligning a single repository with state
#[derive(Debug, Default)]
pub struct AlignmentResult {
    /// Number of refs created
    pub refs_created: usize,
    /// Number of refs updated
    pub refs_updated: usize,
    /// Number of refs deleted
    pub refs_deleted: usize,
    /// Whether HEAD was set
    pub head_set: bool,
    /// Ref or HEAD operations that prevented exact alignment.
    pub errors: Vec<String>,
}

/// Result of syncing PR refs to owner repositories
#[derive(Debug, Default)]
pub struct PrSyncResult {
    /// Number of repositories synced
    pub repos_synced: usize,
    /// Number of refs created across all repos
    pub refs_created: usize,
    /// Errors encountered (repo path -> error message)
    pub errors: Vec<(String, String)>,
}

/// Extract owner pubkeys from PR events' `a` tags.
///
/// PR events reference repositories via `a` tags with format `30617:<owner_pubkey>:<identifier>`.
/// This function extracts all unique owner pubkeys from these tags.
///
/// # Arguments
/// * `pr_events` - List of PR events to extract owner pubkeys from
///
/// # Returns
/// A HashSet of owner pubkeys (hex strings) referenced by the PR events
pub fn extract_tagged_owners_from_pr_events(pr_events: &[Event]) -> HashSet<String> {
    let mut owners = HashSet::new();

    for event in pr_events {
        for tag in event.tags.iter() {
            let tag_vec = tag.clone().to_vec();
            if tag_vec.len() >= 2 && tag_vec[0] == "a" && tag_vec[1].starts_with("30617:") {
                // Format: 30617:<owner_pubkey>:<identifier>
                let parts: Vec<&str> = tag_vec[1].split(':').collect();
                if parts.len() >= 2 {
                    owners.insert(parts[1].to_string());
                }
            }
        }
    }

    owners
}

/// Sync PR data (refs/nostr/<event-id>) from a source repository to owner
/// repositories that list any of the tagged owners as a maintainer.
///
/// This function is used when PR events from purgatory have been authorized.
/// It extracts the owner pubkeys from the PR events' `a` tags and syncs to
/// any owner repo that lists any of those owners as a maintainer.
///
/// # Arguments
/// * `source_repo_path` - Path to the repository that has the PR git data
/// * `pr_refs` - List of (event_id, commit_hash) tuples for PR refs that were pushed
/// * `purgatory_pr_events` - PR events from purgatory that authorized this push
/// * `db_repo_data` - Repository data from database (announcements + states)
/// * `git_data_path` - Base path for git repositories
/// * `source_owner_pubkey` - The owner pubkey of the source repository (to skip)
///
/// # Returns
/// A `PrSyncResult` with statistics about what was synced
pub fn sync_pr_refs_to_tagged_owner_repos(
    source_repo_path: &Path,
    pr_refs: &[(String, String)], // (event_id, commit_hash)
    purgatory_pr_events: &[Event],
    db_repo_data: &RepositoryData,
    git_data_path: &Path,
    source_owner_pubkey: &str,
) -> PrSyncResult {
    let mut result = PrSyncResult::default();

    if pr_refs.is_empty() {
        return result;
    }

    // Extract owner pubkeys from PR events' `a` tags
    let tagged_owners = extract_tagged_owners_from_pr_events(purgatory_pr_events);

    if tagged_owners.is_empty() {
        debug!("No tagged owners found in PR events");
        return result;
    }

    debug!(
        tagged_owners = ?tagged_owners,
        pr_refs_count = pr_refs.len(),
        "Syncing PR refs to owner repositories that list tagged owners as maintainers"
    );

    // Collect authorized maintainers per owner
    let by_owner = collect_state_maintainers_by_coordinate(&db_repo_data.announcements);

    for (owner, maintainers) in &by_owner {
        // Skip the source owner - we already have the data there
        if owner == source_owner_pubkey {
            continue;
        }

        // Check if this owner's maintainer set includes any of the tagged owners
        let has_tagged_owner_as_maintainer = maintainers.iter().any(|m| tagged_owners.contains(m));

        if !has_tagged_owner_as_maintainer {
            debug!(
                owner = %owner,
                "Skipping owner - does not list any tagged owner as maintainer"
            );
            continue;
        }

        // Find the announcement for this owner
        let announcement = db_repo_data
            .announcements
            .iter()
            .find(|a| a.event.pubkey.to_hex() == *owner);

        let Some(announcement) = announcement else {
            continue;
        };

        let target_repo_path = git_data_path.join(announcement.repo_path());

        if !target_repo_path.exists() {
            debug!(
                owner = %owner,
                repo_path = %target_repo_path.display(),
                "Skipping owner - repository doesn't exist"
            );
            continue;
        }

        // Sync each PR ref
        let mut refs_created_for_owner = 0;
        for (event_id, commit_hash) in pr_refs {
            // Copy the commit if missing
            if !oid_exists(&target_repo_path, commit_hash) {
                if let Err(e) = copy_single_commit_between_repos(
                    source_repo_path,
                    &target_repo_path,
                    commit_hash,
                ) {
                    warn!(
                        event_id = %event_id,
                        source = %source_repo_path.display(),
                        target = %target_repo_path.display(),
                        error = %e,
                        "Failed to copy PR commit between repos"
                    );
                    result
                        .errors
                        .push((target_repo_path.display().to_string(), e));
                    continue;
                }
            }

            // Create the refs/nostr/<event-id> ref
            let ref_name = format!("refs/nostr/{}", event_id);
            match git::update_ref(&target_repo_path, &ref_name, commit_hash) {
                Ok(()) => {
                    info!(
                        event_id = %event_id,
                        commit = %commit_hash,
                        target = %target_repo_path.display(),
                        "Created PR ref in target repository (via tagged owner)"
                    );
                    refs_created_for_owner += 1;
                }
                Err(e) => {
                    warn!(
                        event_id = %event_id,
                        target = %target_repo_path.display(),
                        error = %e,
                        "Failed to create PR ref in target repository"
                    );
                    result
                        .errors
                        .push((target_repo_path.display().to_string(), e));
                }
            }
        }

        if refs_created_for_owner > 0 {
            result.repos_synced += 1;
            result.refs_created += refs_created_for_owner;

            info!(
                owner = %owner,
                repo_path = %target_repo_path.display(),
                refs_created = refs_created_for_owner,
                "Synced PR refs to owner repository (via tagged owner)"
            );
        }
    }

    info!(
        repos_synced = result.repos_synced,
        refs_created = result.refs_created,
        errors = result.errors.len(),
        tagged_owners = tagged_owners.len(),
        "Completed PR ref sync to owner repositories via tagged owners"
    );

    result
}

/// Copy a single commit from source repository to target repository
pub(crate) fn copy_single_commit_between_repos(
    source_repo: &Path,
    target_repo: &Path,
    commit_hash: &str,
) -> Result<(), String> {
    debug!(
        "Copying commit {} from {} to {}",
        commit_hash,
        source_repo.display(),
        target_repo.display()
    );

    let output = Command::new("git")
        .args([
            "fetch",
            source_repo.to_str().ok_or("Invalid source path")?,
            commit_hash,
        ])
        .current_dir(target_repo)
        .output()
        .map_err(|e| format!("Failed to execute git fetch: {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "git fetch failed for commit {}: {}",
            commit_hash, stderr
        ));
    }

    debug!("Copied commit {} to {}", commit_hash, target_repo.display());
    Ok(())
}

/// Sync git data from a source repository to all other owner repositories
/// that authorize the given state event.
///
/// This function:
/// 1. Collects all authorized maintainers per owner from announcements
/// 2. For each owner whose maintainer set authorizes the state author:
///    - Skips if a newer state already exists for that owner
///    - Copies missing OIDs from source repo to target repo
///    - Aligns refs with the state
///
/// # Arguments
/// * `source_repo_path` - Path to the repository that has the git data
/// * `state` - The repository state event that authorized the push
/// * `db_repo_data` - Repository data from database (announcements + states)
/// * `git_data_path` - Base path for git repositories
///
/// # Returns
/// A `SyncResult` with statistics about what was synced
pub fn sync_to_owner_repos(
    source_repo_path: &Path,
    state: &RepositoryState,
    db_repo_data: &RepositoryData,
    git_data_path: &Path,
) -> SyncResult {
    let mut result = SyncResult::default();

    // Collect authorized maintainers per owner
    let by_owner = collect_state_maintainers_by_coordinate(&db_repo_data.announcements);
    let state_author = state.event.pubkey.to_hex();

    debug!(
        identifier = %state.identifier,
        owners = by_owner.len(),
        "Syncing git data to owner repositories"
    );

    for (owner, maintainers) in &by_owner {
        // Check if this state's author is authorized for this owner
        if !maintainers.contains(&state_author) {
            debug!(
                identifier = %state.identifier,
                owner = %owner,
                "Skipping owner - state author not in maintainer set"
            );
            continue;
        }

        // Find the previous latest state for this owner's maintainer set
        let previous_state = db_repo_data
            .states
            .iter()
            .filter(|s| maintainers.contains(&s.event.pubkey.to_hex()))
            .max_by_key(|s| s.event.created_at);

        // Only update if this state is newer than any existing state
        // TODO: in event of a tie, the event with the biggest event id wins
        if let Some(prev) = previous_state {
            if state.event.created_at <= prev.event.created_at {
                debug!(
                    identifier = %state.identifier,
                    owner = %owner,
                    "Skipping owner - existing state is newer or equal"
                );
                continue;
            }
        }

        // Find the announcement for this owner
        let announcement = db_repo_data
            .announcements
            .iter()
            .find(|a| a.event.pubkey.to_hex() == *owner);

        let Some(announcement) = announcement else {
            continue;
        };

        let target_repo_path = git_data_path.join(announcement.repo_path());

        if !target_repo_path.exists() {
            // Repository doesn't exist (e.g., announcement doesn't list this service)
            debug!(
                identifier = %state.identifier,
                owner = %owner,
                repo_path = %target_repo_path.display(),
                "Skipping owner - repository doesn't exist"
            );
            continue;
        }

        // Copy missing OIDs from source repo to target repo if different
        if target_repo_path != source_repo_path {
            if let Err(e) =
                copy_missing_oids_between_repos(source_repo_path, &target_repo_path, state)
            {
                warn!(
                    identifier = %state.identifier,
                    source = %source_repo_path.display(),
                    target = %target_repo_path.display(),
                    error = %e,
                    "Failed to copy OIDs between repos"
                );
                result
                    .errors
                    .push((target_repo_path.display().to_string(), e));
                // Continue anyway - we'll try to align what we can
            }
        }

        // Align refs with state
        let align_result = align_repository_with_state(&target_repo_path, state);
        result.repos_synced += 1;
        result.refs_created += align_result.refs_created;
        result.refs_updated += align_result.refs_updated;
        result.refs_deleted += align_result.refs_deleted;
        if align_result.head_set {
            result.heads_set += 1;
        }

        info!(
            identifier = %state.identifier,
            owner = %owner,
            repo_path = %target_repo_path.display(),
            refs_created = align_result.refs_created,
            refs_updated = align_result.refs_updated,
            refs_deleted = align_result.refs_deleted,
            head_set = align_result.head_set,
            "Aligned repository with state"
        );
    }

    info!(
        identifier = %state.identifier,
        repos_synced = result.repos_synced,
        refs_created = result.refs_created,
        refs_updated = result.refs_updated,
        refs_deleted = result.refs_deleted,
        heads_set = result.heads_set,
        "Completed git data sync to owner repositories"
    );

    result
}

/// Copy missing OIDs from a source repository to a target repository.
///
/// Identifies commits referenced in the state that are missing from the target
/// repository and copies them from the source repository using git fetch.
pub fn copy_missing_oids_between_repos(
    source_repo: &Path,
    target_repo: &Path,
    state: &RepositoryState,
) -> Result<(), String> {
    // Collect all commits referenced in the state
    let mut commits_to_check = Vec::new();

    for branch in &state.branches {
        if !branch.commit.starts_with("ref: ") {
            commits_to_check.push(&branch.commit);
        }
    }

    for tag in &state.tags {
        if !tag.commit.starts_with("ref: ") {
            commits_to_check.push(&tag.commit);
        }
    }

    // Identify missing commits
    let mut missing_commits = Vec::new();
    for commit in commits_to_check {
        if !oid_exists(target_repo, commit) {
            missing_commits.push(commit);
        }
    }

    if missing_commits.is_empty() {
        debug!(
            "No missing commits to copy from {} to {}",
            source_repo.display(),
            target_repo.display()
        );
        return Ok(());
    }

    info!(
        "Copying {} missing commits from {} to {}",
        missing_commits.len(),
        source_repo.display(),
        target_repo.display()
    );

    // Fetch each missing commit from source to target
    for commit in &missing_commits {
        let output = Command::new("git")
            .args([
                "fetch",
                source_repo.to_str().ok_or("Invalid source path")?,
                commit,
            ])
            .current_dir(target_repo)
            .output()
            .map_err(|e| format!("Failed to execute git fetch: {}", e))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "git fetch failed for commit {}: {}",
                commit, stderr
            ));
        }

        debug!("Copied commit {} to {}", commit, target_repo.display());
    }

    Ok(())
}

/// Align a repository's refs with the authorized state.
///
/// This function:
/// 1. Deletes refs that are in the repo but not in the state (for refs/heads/ and refs/tags/)
/// 2. Updates refs that exist in state if we have the commit
/// 3. Sets HEAD if the HEAD branch's commit is available
pub fn align_repository_with_state(repo_path: &Path, state: &RepositoryState) -> AlignmentResult {
    let mut result = AlignmentResult::default();

    // Check if repository exists
    if !repo_path.exists() {
        let error = format!(
            "Repository not found at {}, cannot align with state",
            repo_path.display()
        );
        debug!("{error}");
        result.errors.push(error);
        return result;
    }

    // Get current refs from the repository
    let current_refs = match git::list_refs(repo_path) {
        Ok(refs) => refs,
        Err(e) => {
            warn!("Failed to list refs in {}: {}", repo_path.display(), e);
            result.errors.push(format!(
                "Failed to list refs in {}: {}",
                repo_path.display(),
                e
            ));
            return result;
        }
    };

    // Build expected refs from state
    let mut expected_refs: HashMap<String, String> = HashMap::new();

    for branch in &state.branches {
        let ref_name = format!("refs/heads/{}", branch.name);
        expected_refs.insert(ref_name, branch.commit.clone());
    }

    for tag in &state.tags {
        let ref_name = format!("refs/tags/{}", tag.name);
        expected_refs.insert(ref_name, tag.commit.clone());
    }

    // Delete refs that exist in repo but not in state (only for refs/heads/ and refs/tags/)
    for (ref_name, _current_commit) in &current_refs {
        if (ref_name.starts_with("refs/heads/") || ref_name.starts_with("refs/tags/"))
            && !expected_refs.contains_key(ref_name)
        {
            match git::delete_ref(repo_path, ref_name) {
                Ok(()) => {
                    info!(
                        "Deleted {} from {} (not in state)",
                        ref_name,
                        repo_path.display()
                    );
                    result.refs_deleted += 1;
                }
                Err(e) => {
                    warn!(
                        "Failed to delete {} from {}: {}",
                        ref_name,
                        repo_path.display(),
                        e
                    );
                    result.errors.push(format!(
                        "Failed to delete {} from {}: {}",
                        ref_name,
                        repo_path.display(),
                        e
                    ));
                }
            }
        }
    }

    // Update refs that exist in state (if we have the commit)
    for (ref_name, expected_commit) in &expected_refs {
        // Skip symbolic refs
        if expected_commit.starts_with("ref: ") {
            continue;
        }

        // Check if we have the commit
        if !git::oid_exists(repo_path, expected_commit) {
            debug!(
                "Commit {} not available for {} in {}",
                expected_commit,
                ref_name,
                repo_path.display()
            );
            result.errors.push(format!(
                "Commit {} is unavailable for {} in {}",
                expected_commit,
                ref_name,
                repo_path.display()
            ));
            continue;
        }

        // Check current value
        let current_commit = current_refs
            .iter()
            .find(|(r, _)| r == ref_name)
            .map(|(_, c)| c.as_str());

        if current_commit == Some(expected_commit.as_str()) {
            // Already correct
            continue;
        }

        // Update or create the ref
        match git::update_ref(repo_path, ref_name, expected_commit) {
            Ok(()) => {
                if current_commit.is_some() {
                    debug!(
                        "Updated {} to {} in {}",
                        ref_name,
                        expected_commit,
                        repo_path.display()
                    );
                    result.refs_updated += 1;
                } else {
                    debug!(
                        "Created {} at {} in {}",
                        ref_name,
                        expected_commit,
                        repo_path.display()
                    );
                    result.refs_created += 1;
                }
            }
            Err(e) => {
                warn!(
                    "Failed to update {} in {}: {}",
                    ref_name,
                    repo_path.display(),
                    e
                );
                result.errors.push(format!(
                    "Failed to update {} in {}: {}",
                    ref_name,
                    repo_path.display(),
                    e
                ));
            }
        }
    }

    // Set HEAD if specified in state
    if let Some(head_ref) = &state.head {
        if let Some(branch_name) = state.get_head_branch() {
            if let Some(head_commit) = state.get_branch_commit(branch_name) {
                match git::try_set_head_if_available(repo_path, head_ref, head_commit) {
                    Ok(true) => {
                        debug!("Set HEAD to {} in {}", head_ref, repo_path.display());
                        result.head_set = true;
                    }
                    Ok(false) => {
                        debug!(
                            "HEAD commit {} not available yet in {}",
                            head_commit,
                            repo_path.display()
                        );
                        result.errors.push(format!(
                            "HEAD commit {} is unavailable in {}",
                            head_commit,
                            repo_path.display()
                        ));
                    }
                    Err(e) => {
                        warn!("Failed to set HEAD in {}: {}", repo_path.display(), e);
                        result.errors.push(format!(
                            "Failed to set HEAD in {}: {}",
                            repo_path.display(),
                            e
                        ));
                    }
                }
            } else {
                result.errors.push(format!(
                    "HEAD {} does not name a branch declared by state event {}",
                    head_ref, state.event.id
                ));
            }
        } else {
            result.errors.push(format!(
                "Invalid HEAD {} in state event {}",
                head_ref, state.event.id
            ));
        }
    }

    result
}

// =============================================================================
// Unified Git Data Processing
// =============================================================================

/// Extract repository identifier from a repository path.
///
/// Supports two on-disk layouts:
///
/// - Standard endpoint: `{git_data_path}/{npub}/{identifier}.git` — two
///   components after `git_data_path`. The identifier is the last
///   component minus the `.git` suffix.
/// - GRASP-06 `/prs/` endpoint (06.md line 12): the `/prs/`
///   contributor-submission subtree at
///   `{git_data_path}/prs/{submitter-hex}/{identifier}.git` — three
///   components, where the leading `prs` is the namespace marker (see
///   [`crate::grasp06::paths`]). The identifier is again the last
///   component minus `.git`.
///
/// Any other shape returns `None`.
///
/// # Arguments
/// * `repo_path` - Full path to the git repository
/// * `git_data_path` - Base path for git repositories
pub fn extract_identifier_from_repo_path(repo_path: &Path, git_data_path: &Path) -> Option<String> {
    // Get the relative path from git_data_path
    let relative = repo_path.strip_prefix(git_data_path).ok()?;

    let components: Vec<_> = relative.components().collect();

    // Standard layout: <npub>/<id>.git
    // /prs/ layout (06.md): prs/<submitter-hex>/<id>.git
    let repo_name = match components.len() {
        2 => components[1].as_os_str().to_str()?,
        3 if components[0].as_os_str().to_str() == Some(crate::grasp06::paths::PRS_DISK_PREFIX) => {
            components[2].as_os_str().to_str()?
        }
        _ => return None,
    };

    // Strip the .git suffix
    repo_name.strip_suffix(".git").map(|s| s.to_string())
}

/// Extract repository identifier from a PR event.
///
/// PR events reference repositories via `a` tags with format `30617:<owner_pubkey>:<identifier>`.
/// This function extracts the identifier from the first matching `a` tag.
///
/// # Arguments
/// * `event` - The PR event (kind 1617 or 1618)
///
/// # Returns
/// The identifier if found, None otherwise
pub fn extract_identifier_from_pr_event(event: &Event) -> Option<String> {
    for tag in event.tags.iter() {
        let tag_vec = tag.clone().to_vec();
        if tag_vec.len() >= 2 && tag_vec[0] == "a" && tag_vec[1].starts_with("30617:") {
            // Format: 30617:<owner_pubkey>:<identifier>
            let parts: Vec<&str> = tag_vec[1].split(':').collect();
            if parts.len() >= 3 {
                return Some(parts[2].to_string());
            }
        }
    }
    None
}

fn repository_identifiers_from_event(event: &Event) -> Vec<String> {
    let mut identifiers = HashSet::new();
    for tag in event.tags.iter() {
        let values = tag.as_slice();
        if values.len() >= 2 && values[0] == "d" {
            identifiers.insert(values[1].clone());
        } else if values.len() >= 2 && values[0] == "a" {
            let parts: Vec<&str> = values[1].splitn(3, ':').collect();
            if parts.len() == 3 && parts[0] == "30617" {
                identifiers.insert(parts[2].to_string());
            }
        }
    }
    identifiers.into_iter().collect()
}

/// Unified processing of newly available git data.
///
/// This function is called whenever git data becomes available, whether from:
/// - A successful `git push` (handle_receive_pack)
/// - Purgatory sync fetching OIDs from remote servers
///
/// It handles all post-git-data-available processing:
/// 1. Discovers satisfiable events from purgatory (state events and PR events)
/// 2. For each satisfiable state event:
///    - Syncs OIDs to authorized owner repos
///    - Aligns refs (+ sets HEAD)
///    - Saves event to database
///    - Notifies WebSocket subscribers
///    - Removes from purgatory
/// 3. For each satisfiable PR event:
///    - Syncs commit to owner repos
///    - Creates refs/nostr/<event-id> refs
///    - Saves event to database
///    - Notifies WebSocket subscribers
///    - Removes from purgatory
///
/// # Arguments
/// * `source_repo_path` - Path to the repository that has the new git data
/// * `new_oids` - Set of OIDs that were just made available (used for logging/debugging)
/// * `database` - Database for saving events and querying repository data
/// * `local_relay` - Local relay for notifying WebSocket subscribers (optional)
/// * `purgatory` - Purgatory instance to check for satisfiable events
/// * `git_data_path` - Base path for git repositories
///
/// # Returns
/// A `ProcessResult` describing what was processed
/// Neutral lifecycle hooks for purgatory promotion.
///
/// This trait is owned by `git::sync` so this module can report promotion
/// lifecycle events without depending on Nostr write policy, deletion recovery,
/// or hot-cache internals. Higher layers may implement these hooks to react to
/// git/purgatory lifecycle events.
#[async_trait]
pub trait PurgatoryPromotionHooks: Send + Sync {
    /// Called immediately before an accepted purgatory event is saved to the
    /// main database.
    async fn before_event_saved(&self, _event: &Event, _context: PurgatorySaveContext) {}

    /// Called immediately before a purgatory announcement is promoted.
    async fn before_announcement_promote(&self, _event: &Event, _identifier: &str) {}

    /// Acquire the repository lifecycle lock for an announcement promotion.
    async fn lock_announcement_promotion(
        &self,
        _event: &Event,
        _identifier: &str,
    ) -> Option<LifecycleWriteGuard> {
        None
    }

    /// Re-run deletion/vanish admission while the lifecycle lock is held.
    async fn announcement_promotion_blocked(&self, _event: &Event) -> bool {
        false
    }

    /// Acquire lifecycle locks for state or PR promotion scopes.
    async fn lock_event_promotion(&self, _scopes: &[RecoveryScope]) -> Vec<LifecycleWriteGuard> {
        Vec::new()
    }

    /// Re-run deletion/vanish admission while event lifecycle locks are held.
    async fn event_promotion_blocked(&self, _event: &Event) -> bool {
        false
    }

    /// Called after an announcement has been saved to the main database.
    async fn after_announcement_saved(&self, _event: &Event) {}

    /// Called after a state event has been saved to the main database.
    async fn after_state_saved(&self, _event: &Event) {}

    /// Called after a PR event has been saved to the main database.
    async fn after_pr_saved(&self, _event: &Event) {}
}

/// Neutral save context for purgatory events promoted by git sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PurgatorySaveContext {
    State,
    Announcement,
    Pr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PromotionSaveOutcome {
    /// The exact event is currently readable from the main database.
    Durable,
    /// Persistence may succeed on retry. Keep the event in purgatory.
    Retryable(String),
    /// The database definitively rejected this exact event.
    Rejected(String),
}

async fn save_promoted_event(
    database: &SharedDatabase,
    event: &Event,
    context: PurgatorySaveContext,
    promotion_hooks: Option<&dyn PurgatoryPromotionHooks>,
) -> PromotionSaveOutcome {
    if let Some(hooks) = promotion_hooks {
        hooks.before_event_saved(event, context).await;
    }

    let save_result = database.save_event(event).await;
    let stored_event = database.event_by_id(&event.id).await;

    match stored_event {
        Ok(Some(stored)) if stored == *event => {
            if !matches!(save_result, Ok(SaveEventStatus::Success)) {
                debug!(
                    event_id = %event.id,
                    ?save_result,
                    "Exact promoted event is durable despite non-success save result"
                );
            }
            PromotionSaveOutcome::Durable
        }
        Ok(Some(_)) => PromotionSaveOutcome::Retryable(format!(
            "Database returned a different event for exact ID {}",
            event.id
        )),
        Err(e) => PromotionSaveOutcome::Retryable(format!(
            "Failed to verify promoted event {} after save: {}",
            event.id, e
        )),
        Ok(None) => match save_result {
            Err(e) => PromotionSaveOutcome::Retryable(format!(
                "Failed to save promoted event {}: {}",
                event.id, e
            )),
            Ok(SaveEventStatus::Success) => PromotionSaveOutcome::Retryable(format!(
                "Database reported success but exact promoted event {} is absent",
                event.id
            )),
            Ok(SaveEventStatus::Rejected(RejectedReason::Duplicate)) => {
                PromotionSaveOutcome::Retryable(format!(
                    "Database reported duplicate but exact promoted event {} is absent",
                    event.id
                ))
            }
            Ok(SaveEventStatus::Rejected(reason)) => PromotionSaveOutcome::Rejected(format!(
                "Database rejected promoted event {}: {:?}",
                event.id, reason
            )),
        },
    }
}

#[allow(clippy::too_many_arguments)]
async fn promote_purgatory_announcement(
    owner: &nostr_sdk::prelude::PublicKey,
    identifier: &str,
    database: &SharedDatabase,
    local_relay: Option<&nostr_sdk::local_relay::LocalRelay>,
    purgatory: &Purgatory,
    promotion_hooks: Option<&dyn PurgatoryPromotionHooks>,
) -> ProcessResult {
    let mut result = ProcessResult::default();
    let Some(entry) = purgatory.find_announcement(owner, identifier) else {
        return result;
    };
    if entry.soft_expired || !entry.repo_path.exists() {
        return result;
    }
    let event = entry.event;
    let retry_repo_path = entry.repo_path;

    if let Some(hooks) = promotion_hooks {
        hooks.before_announcement_promote(&event, identifier).await;
    }

    let lifecycle_guard = match promotion_hooks {
        Some(hooks) => hooks.lock_announcement_promotion(&event, identifier).await,
        None => None,
    };

    // Recovery and lock acquisition both await. Re-check the exact candidate
    // before persisting so a stale attempt cannot save a replacement that has
    // already been deleted or superseded in purgatory.
    if purgatory
        .find_announcement(owner, identifier)
        .is_none_or(|current| current.event.id != event.id)
    {
        return result;
    }

    if let Some(hooks) = promotion_hooks {
        if hooks.announcement_promotion_blocked(&event).await {
            purgatory.remove_announcement_event(owner, identifier, &event.id);
            result.errors.push(format!(
                "Announcement {} is blocked by deletion or vanish semantics",
                event.id
            ));
            return result;
        }
    }
    // A retry for another event (or merely an existing provisional directory)
    // is not evidence that this exact announcement has received Git data.
    if !purgatory.has_exact_promotion_retry(&event.id, &retry_repo_path)
        && !announcement_git_data_ready(owner, identifier, &retry_repo_path, database, purgatory)
            .await
    {
        return result;
    }
    if !purgatory.mark_promotion_in_flight(event.id, identifier, &retry_repo_path) {
        return result;
    }

    match save_promoted_event(
        database,
        &event,
        PurgatorySaveContext::Announcement,
        promotion_hooks,
    )
    .await
    {
        PromotionSaveOutcome::Durable => {
            if !purgatory.remove_announcement_event(owner, identifier, &event.id) {
                debug!(
                    identifier = %identifier,
                    owner = %owner,
                    event_id = %event.id,
                    "Announcement changed while promotion was in flight"
                );
                return result;
            }

            drop(lifecycle_guard);

            if let Some(hooks) = promotion_hooks {
                hooks.after_announcement_saved(&event).await;
            }

            if let Some(relay) = local_relay {
                if relay.notify_event(event.clone()) {
                    debug!(
                        identifier = %identifier,
                        event_id = %event.id,
                        "Broadcast announcement event to WebSocket listeners"
                    );
                }
            }

            result.announcements_released += 1;
            info!(
                identifier = %identifier,
                owner = %owner,
                event_id = %event.id,
                "Promoted exact announcement from purgatory to database"
            );
        }
        PromotionSaveOutcome::Retryable(error) => {
            warn!(
                identifier = %identifier,
                owner = %owner,
                event_id = %event.id,
                error = %error,
                "Announcement promotion remains pending"
            );
            purgatory.enqueue_promotion_retry(event.id, identifier, &retry_repo_path);
            result.errors.push(error);
        }
        PromotionSaveOutcome::Rejected(error) => {
            purgatory.remove_announcement_event(owner, identifier, &event.id);
            warn!(
                identifier = %identifier,
                owner = %owner,
                event_id = %event.id,
                error = %error,
                "Announcement promotion was terminally rejected"
            );
            result.errors.push(error);
        }
    }

    result
}

async fn announcement_git_data_ready(
    owner: &PublicKey,
    identifier: &str,
    repo_path: &Path,
    database: &SharedDatabase,
    purgatory: &Purgatory,
) -> bool {
    // Foreground pushes install view refs; remote object-only fetches may not.
    if crate::git::list_refs(repo_path)
        .is_ok_and(|refs| refs.iter().any(|(_, oid)| oid_exists(repo_path, oid)))
    {
        return true;
    }
    let Ok(data) = fetch_repository_data_with_purgatory(database, purgatory, identifier).await
    else {
        return false;
    };
    let membership = crate::git::authorization::compute_membership(
        &data.announcements,
        &owner.to_hex(),
        identifier,
    );
    purgatory.find_state(identifier).iter().any(|pending| {
        membership
            .state_maintainers
            .contains(&pending.event.pubkey.to_hex())
            && RepositoryState::from_event(pending.event.clone()).is_ok_and(|state| {
                (state
                    .branches
                    .iter()
                    .any(|branch| !branch.commit.starts_with("ref: "))
                    || state
                        .tags
                        .iter()
                        .any(|tag| !tag.commit.starts_with("ref: ")))
                    && can_apply_state(&state.event, repo_path)
            })
    })
}

#[allow(clippy::too_many_arguments)]
pub async fn process_newly_available_git_data(
    source_repo_path: &Path,
    new_oids: &HashSet<String>,
    database: &SharedDatabase,
    local_relay: Option<&nostr_sdk::local_relay::LocalRelay>,
    purgatory: &Purgatory,
    git_data_path: &Path,
    promotion_hooks: Option<&dyn PurgatoryPromotionHooks>,
) -> anyhow::Result<ProcessResult> {
    let operation_guard = purgatory
        .track_git_operation()
        .ok_or_else(|| anyhow::anyhow!("server is shutting down"))?;
    operation_guard
        .run(async {
            let mut result = ProcessResult::default();

            // Extract identifier from repo path
            let identifier =
                match extract_identifier_from_repo_path(source_repo_path, git_data_path) {
                    Some(id) => id,
                    None => {
                        debug!(
                            repo_path = %source_repo_path.display(),
                            "Could not extract identifier from repo path"
                        );
                        return Ok(result);
                    }
                };

            debug!(
                identifier = %identifier,
                new_oids_count = new_oids.len(),
                "Processing newly available git data"
            );

            // Process announcements from purgatory
            let announcement_result = process_purgatory_announcements(
                &identifier,
                source_repo_path,
                database,
                local_relay,
                purgatory,
                git_data_path,
                promotion_hooks,
            )
            .await;
            result.merge(announcement_result);

            // Process state events from purgatory
            let state_result = process_purgatory_state_events(
                &identifier,
                source_repo_path,
                database,
                local_relay,
                purgatory,
                git_data_path,
                promotion_hooks,
            )
            .await;
            result.merge(state_result);

            // Process PR events from purgatory
            let pr_result = process_purgatory_pr_events(
                &identifier,
                source_repo_path,
                database,
                local_relay,
                purgatory,
                git_data_path,
                promotion_hooks,
            )
            .await;
            result.merge(pr_result);

            if result.released_any() {
                info!(
                    identifier = %identifier,
                    announcements_released = result.announcements_released,
                    states_released = result.states_released,
                    prs_released = result.prs_released,
                    repos_synced = result.repos_synced,
                    "Released events from purgatory after git data became available"
                );
            }

            Ok(result)
        })
        .await
}

/// Process purgatory promotions for owner repos aligned by state processing.
///
/// [`crate::git::process::process_state_with_git_data`] copies OIDs from the
/// source repo to other authorized owner repos for the same identifier. Those
/// target repos may now satisfy purgatory announcements even though no direct
/// push or fetch happened for the target repo path. The source repo can also
/// have a maintainer-topology replacement waiting in purgatory while its
/// existing Git data is re-evaluated. This helper runs the normal
/// newly-available-git-data pipeline only for repos authorized by the preferred
/// state and containing every required OID, so an unrelated or failed copy
/// cannot promote an empty announcement.
pub async fn process_repos_populated_by_state_copy(
    state: &RepositoryState,
    repo_data: &RepositoryData,
    database: &SharedDatabase,
    local_relay: Option<&nostr_sdk::local_relay::LocalRelay>,
    purgatory: &Purgatory,
    git_data_path: &Path,
    promotion_hooks: Option<&dyn PurgatoryPromotionHooks>,
) -> ProcessResult {
    let empty_oids: HashSet<String> = HashSet::new();
    let mut aggregate = ProcessResult::default();
    let maintainers_by_owner = collect_state_maintainers_by_coordinate(&repo_data.announcements);

    for announcement in &repo_data.announcements {
        let target_repo_path = git_data_path.join(announcement.repo_path());

        let owner = announcement.event.pubkey.to_hex();
        let Some(maintainers) = maintainers_by_owner.get(&owner) else {
            continue;
        };
        if !maintainers.contains(&state.event.pubkey.to_hex())
            || !is_latest_authorized_state(state, maintainers, &repo_data.states)
            || !can_apply_state(&state.event, &target_repo_path)
        {
            continue;
        }

        match process_newly_available_git_data(
            &target_repo_path,
            &empty_oids,
            database,
            local_relay,
            purgatory,
            git_data_path,
            promotion_hooks,
        )
        .await
        {
            Ok(result) => aggregate.merge(result),
            Err(e) => {
                aggregate.errors.push(format!(
                    "Failed to process purgatory announcements for repo {}: {}",
                    target_repo_path.display(),
                    e
                ));
            }
        }
    }

    aggregate
}

async fn lock_state_promotion_snapshot(
    event: &Event,
    identifier: &str,
    database: &SharedDatabase,
    purgatory: &Purgatory,
    promotion_hooks: Option<&dyn PurgatoryPromotionHooks>,
) -> anyhow::Result<(RepositoryData, Vec<LifecycleWriteGuard>, Vec<String>)> {
    let Some(hooks) = promotion_hooks else {
        let repo_data =
            fetch_repository_data_with_purgatory(database, purgatory, identifier).await?;
        let owners = crate::git::authorization::repository_coordinates_authorized_by(
            &event.pubkey,
            &repo_data,
        );
        return Ok((repo_data, Vec::new(), owners));
    };

    let mut scopes = BTreeSet::from([RecoveryScope {
        owner_pubkey_hex: event.pubkey.to_hex(),
        identifier: identifier.to_string(),
    }]);
    loop {
        let snapshot =
            fetch_repository_data_with_purgatory(database, purgatory, identifier).await?;
        scopes.extend(
            crate::git::authorization::repository_coordinates_authorized_by(
                &event.pubkey,
                &snapshot,
            )
            .into_iter()
            .map(|owner_pubkey_hex| RecoveryScope {
                owner_pubkey_hex,
                identifier: identifier.to_string(),
            }),
        );

        let guards = hooks
            .lock_event_promotion(&scopes.iter().cloned().collect::<Vec<_>>())
            .await;
        let current = fetch_repository_data_with_purgatory(database, purgatory, identifier).await?;
        let owners = crate::git::authorization::repository_coordinates_authorized_by(
            &event.pubkey,
            &current,
        );
        let current_scopes = owners
            .iter()
            .cloned()
            .map(|owner_pubkey_hex| RecoveryScope {
                owner_pubkey_hex,
                identifier: identifier.to_string(),
            })
            .chain(std::iter::once(RecoveryScope {
                owner_pubkey_hex: event.pubkey.to_hex(),
                identifier: identifier.to_string(),
            }))
            .collect::<BTreeSet<_>>();
        if current_scopes.is_subset(&scopes) {
            return Ok((current, guards, owners));
        }
        drop(guards);
        scopes.extend(current_scopes);
    }
}

fn pr_promotion_scopes(
    event: &Event,
    identifier: &str,
    repo_data: &RepositoryData,
) -> BTreeSet<RecoveryScope> {
    let identifiers = repository_identifiers_from_event(event);
    let tagged_owners = extract_tagged_owners_from_pr_events(std::slice::from_ref(event));
    let mut scopes = identifiers
        .iter()
        .flat_map(|identifier| {
            tagged_owners
                .iter()
                .cloned()
                .map(|owner_pubkey_hex| RecoveryScope {
                    owner_pubkey_hex,
                    identifier: identifier.clone(),
                })
        })
        .collect::<BTreeSet<_>>();
    scopes.extend(identifiers.into_iter().map(|identifier| RecoveryScope {
        owner_pubkey_hex: event.pubkey.to_hex(),
        identifier,
    }));
    scopes.extend(
        collect_state_maintainers_by_coordinate(&repo_data.announcements)
            .into_iter()
            .filter(|(_, maintainers)| {
                maintainers
                    .iter()
                    .any(|maintainer| tagged_owners.contains(maintainer))
            })
            .map(|(owner_pubkey_hex, _)| RecoveryScope {
                owner_pubkey_hex,
                identifier: identifier.to_string(),
            }),
    );
    scopes
}

async fn lock_pr_promotion_snapshot(
    event: &Event,
    identifier: &str,
    database: &SharedDatabase,
    promotion_hooks: Option<&dyn PurgatoryPromotionHooks>,
) -> anyhow::Result<(RepositoryData, Vec<LifecycleWriteGuard>)> {
    let Some(hooks) = promotion_hooks else {
        return Ok((
            fetch_repository_data_excluding_purgatory(database, identifier).await?,
            Vec::new(),
        ));
    };

    let mut scopes = BTreeSet::new();
    loop {
        let snapshot = fetch_repository_data_excluding_purgatory(database, identifier).await?;
        scopes.extend(pr_promotion_scopes(event, identifier, &snapshot));
        let guards = hooks
            .lock_event_promotion(&scopes.iter().cloned().collect::<Vec<_>>())
            .await;
        let current = fetch_repository_data_excluding_purgatory(database, identifier).await?;
        let current_scopes = pr_promotion_scopes(event, identifier, &current);
        if current_scopes.is_subset(&scopes) {
            return Ok((current, guards));
        }
        drop(guards);
        scopes.extend(current_scopes);
    }
}

/// Process state events from purgatory that can now be applied.
///
/// This checks if we have all the git OIDs needed to apply each state event.
/// Unlike push authorization (which uses `can_satisfy_state` to check if a push
/// would transform refs correctly), this uses `can_apply_state` to simply check
/// if the required git data is available.
async fn process_purgatory_state_events(
    identifier: &str,
    source_repo_path: &Path,
    database: &SharedDatabase,
    local_relay: Option<&nostr_sdk::local_relay::LocalRelay>,
    purgatory: &Purgatory,
    git_data_path: &Path,
    promotion_hooks: Option<&dyn PurgatoryPromotionHooks>,
) -> ProcessResult {
    let mut result = ProcessResult::default();
    let mut promoted_states = Vec::new();

    // Find state events in purgatory for this identifier
    let mut purgatory_states = purgatory.find_state(identifier);
    if purgatory_states.is_empty() {
        return result;
    }

    // Process oldest states first. NIP-01 breaks equal-timestamp replaceable
    // event ties by retaining the lexicographically lowest event ID, so include
    // that ordering here instead of relying on insertion order.
    purgatory_states.sort_by(|a, b| {
        a.event
            .created_at
            .cmp(&b.event.created_at)
            .then_with(|| a.event.id.cmp(&b.event.id))
    });

    debug!(
        identifier = %identifier,
        purgatory_states_count = purgatory_states.len(),
        "Checking purgatory state events for available git data (processing oldest first)"
    );

    // Process each state event in chronological order
    for entry in &purgatory_states {
        // Check if we have all the git data needed to apply this state event
        if !can_apply_state(&entry.event, source_repo_path) {
            debug!(
                identifier = %identifier,
                event_id = %entry.event.id,
                "State event cannot be applied - missing git OIDs in source repo"
            );
            continue;
        }

        // Parse the state event
        let state = match RepositoryState::from_event(entry.event.clone()) {
            Ok(s) => s,
            Err(e) => {
                warn!(
                    identifier = %identifier,
                    event_id = %entry.event.id,
                    error = %e,
                    "Failed to parse state event from purgatory"
                );
                result
                    .errors
                    .push(format!("Failed to parse state event: {}", e));
                continue;
            }
        };

        // Fetch authorization once to discover lifecycle scopes, then refresh
        // it under those locks. If the graph gained another affected owner
        // while locks were acquired, retry with the stable union.
        let (mut db_repo_data, lifecycle_guards, authorized_coordinates) =
            match lock_state_promotion_snapshot(
                &entry.event,
                identifier,
                database,
                purgatory,
                promotion_hooks,
            )
            .await
            {
                Ok(snapshot) => snapshot,
                Err(e) => {
                    warn!(
                        identifier = %identifier,
                        event_id = %entry.event.id,
                        error = %e,
                        "Failed to refresh repository data for state promotion"
                    );
                    result.errors.push(format!(
                        "Failed to refresh repository data for state {}: {}",
                        entry.event.id, e
                    ));
                    continue;
                }
            };
        if !purgatory
            .find_state(identifier)
            .iter()
            .any(|current| current.event.id == entry.event.id)
        {
            continue;
        }
        if let Some(hooks) = promotion_hooks {
            if hooks.event_promotion_blocked(&entry.event).await {
                purgatory.remove_state_event(identifier, &entry.event.id);
                result.errors.push(format!(
                    "State event {} is blocked by deletion or vanish semantics",
                    entry.event.id
                ));
                continue;
            }
        }
        if authorized_coordinates.is_empty() {
            warn!(
                identifier = %identifier,
                event_id = %entry.event.id,
                author = %entry.event.pubkey.to_hex(),
                "Rejecting state event from purgatory: author not in maintainer set"
            );
            purgatory.remove_state_event(identifier, &entry.event.id);
            result.errors.push(format!(
                "State event {} rejected: author {} not in maintainer set",
                entry.event.id,
                entry.event.pubkey.to_hex()
            ));
            continue;
        };

        debug!(
            identifier = %identifier,
            event_id = %entry.event.id,
            author = %entry.event.pubkey.to_hex(),
            authorized_coordinates = ?authorized_coordinates,
            "State event author authorized via maintainer set"
        );
        if !purgatory.mark_promotion_in_flight(entry.event.id, identifier, source_repo_path) {
            continue;
        }

        // Use unified processing function
        let process_result = crate::git::process::process_state_with_git_data(
            &state,
            source_repo_path,
            &db_repo_data,
            git_data_path,
        );

        let processing_failed = !process_result.errors.is_empty();
        result.repos_synced += process_result.repos_synced;
        result.refs_created += process_result.refs_created;
        result.refs_updated += process_result.refs_updated;
        result.refs_deleted += process_result.refs_deleted;
        result.errors.extend(process_result.errors);

        if processing_failed {
            purgatory.enqueue_promotion_retry(entry.event.id, identifier, source_repo_path);
            warn!(
                identifier = %identifier,
                event_id = %entry.event.id,
                "State alignment failed; keeping event in purgatory for retry"
            );
            continue;
        }

        // Check whether the database already has the NIP-01-preferred state
        // for this author and coordinate. For equal timestamps, the lower
        // event ID wins.
        let has_preferred_state_from_same_author = db_repo_data.states.iter().any(|s| {
            s.event.pubkey == state.event.pubkey
                && (s.event.created_at > state.event.created_at
                    || (s.event.created_at == state.event.created_at
                        && s.event.id < state.event.id))
        });

        if has_preferred_state_from_same_author {
            // Just remove from purgatory without saving: a newer or NIP-01
            // tie-break-preferred state from the same author already exists.
            purgatory.remove_state_event(identifier, &entry.event.id);

            debug!(
                identifier = %identifier,
                event_id = %entry.event.id,
                "Removed superseded state event from purgatory - preferred event from same author exists in DB"
            );
        } else {
            // Save to database
            match save_promoted_event(
                database,
                &entry.event,
                PurgatorySaveContext::State,
                promotion_hooks,
            )
            .await
            {
                PromotionSaveOutcome::Durable => {
                    if !db_repo_data
                        .states
                        .iter()
                        .any(|existing| existing.event.id == state.event.id)
                    {
                        db_repo_data.states.push(state.clone());
                    }

                    if !purgatory.remove_state_event(identifier, &entry.event.id) {
                        debug!(
                            identifier = %identifier,
                            event_id = %entry.event.id,
                            "State event changed while promotion was in flight"
                        );
                        continue;
                    }
                    drop(lifecycle_guards);

                    info!(
                        identifier = %identifier,
                        event_id = %entry.event.id,
                        repos_synced = process_result.repos_synced,
                        "Saved purgatory state event to database"
                    );

                    if let Some(hooks) = promotion_hooks {
                        hooks.after_state_saved(&entry.event).await;
                    }

                    // Notify WebSocket subscribers
                    if let Some(relay) = local_relay {
                        if relay.notify_event(entry.event.clone()) {
                            debug!(
                                identifier = %identifier,
                                event_id = %entry.event.id,
                                "Broadcast state event to WebSocket listeners"
                            );
                        }
                    }

                    result.states_released += 1;
                    promoted_states.push(entry.event.clone());

                    info!(
                        identifier = %identifier,
                        event_id = %entry.event.id,
                        "Released state event from purgatory"
                    );

                    // Promote purgatory announcements for repos that received OIDs via
                    // the state event copy above.
                    //
                    // process_state_with_git_data copies OIDs from source_repo_path to every
                    // other owner repo listed in db_repo_data.announcements.  When an
                    // announcement for one of those owners is still in purgatory (e.g. the
                    // meshman announcement waiting while c03rad0's state event triggered the
                    // copy), the announcement would never be promoted because
                    // process_purgatory_announcements only promotes the owner derived from
                    // source_repo_path.  Without this promotion the purgatory expiry timer
                    // keeps running and eventually deletes the bare repo even though the
                    // announcement was effectively satisfied.
                    for announcement in &db_repo_data.announcements {
                        if !authorized_coordinates.contains(&announcement.event.pubkey.to_hex()) {
                            continue;
                        }
                        let target_repo_path = git_data_path.join(announcement.repo_path());
                        if target_repo_path == source_repo_path {
                            // This is the source repo — already handled by
                            // process_purgatory_announcements called before us.
                            continue;
                        }
                        if !can_apply_state(&state.event, &target_repo_path) {
                            continue;
                        }

                        result.merge(
                            promote_purgatory_announcement(
                                &announcement.event.pubkey,
                                identifier,
                                database,
                                local_relay,
                                purgatory,
                                promotion_hooks,
                            )
                            .await,
                        );
                    }
                }
                PromotionSaveOutcome::Retryable(error) => {
                    warn!(
                        identifier = %identifier,
                        event_id = %entry.event.id,
                        error = %error,
                        "State event promotion remains pending"
                    );
                    purgatory.enqueue_promotion_retry(entry.event.id, identifier, source_repo_path);
                    result.errors.push(error);
                }
                PromotionSaveOutcome::Rejected(error) => {
                    result.merge(
                        repair_after_rejected_state(
                            &state,
                            source_repo_path,
                            database,
                            purgatory,
                            git_data_path,
                        )
                        .await,
                    );
                    purgatory.remove_state_event(identifier, &entry.event.id);
                    warn!(
                        identifier = %identifier,
                        event_id = %entry.event.id,
                        error = %error,
                        "State event promotion was terminally rejected"
                    );
                    result.errors.push(error);
                }
            }
        }
    }

    let removed = purgatory.remove_unreconstructable_state_replacements(
        identifier,
        &promoted_states,
        source_repo_path,
    );
    if removed > 0 {
        info!(
            identifier = %identifier,
            removed,
            "Removed unreconstructable superseded state events from purgatory"
        );
    }

    result
}

async fn repair_after_rejected_state(
    rejected: &RepositoryState,
    source_repo_path: &Path,
    database: &SharedDatabase,
    purgatory: &Purgatory,
    git_data_path: &Path,
) -> ProcessResult {
    let mut result = ProcessResult::default();
    let repo_data =
        match fetch_repository_data_excluding_purgatory(database, &rejected.identifier).await {
            Ok(repo_data) => repo_data,
            Err(error) => {
                result.errors.push(format!(
                    "Failed to load durable state after rejecting {}: {}",
                    rejected.event.id, error
                ));
                return result;
            }
        };
    let preferred = repo_data
        .states
        .iter()
        .filter(|state| state.event.pubkey == rejected.event.pubkey)
        .max_by(|left, right| {
            left.event
                .created_at
                .cmp(&right.event.created_at)
                .then_with(|| right.event.id.cmp(&left.event.id))
        });
    let Some(preferred) = preferred else {
        result.errors.push(format!(
            "Rejected state {} changed Git refs but no durable replacement is available",
            rejected.event.id
        ));
        return result;
    };
    let repair_source = std::iter::once(source_repo_path.to_path_buf())
        .chain(
            repo_data
                .announcements
                .iter()
                .map(|announcement| git_data_path.join(announcement.repo_path())),
        )
        .find(|repo_path| can_apply_state(&preferred.event, repo_path));
    let Some(repair_source) = repair_source else {
        result.errors.push(format!(
            "Durable replacement state {} cannot be reconstructed from local Git data",
            preferred.event.id
        ));
        return result;
    };

    let repair = crate::git::process::process_state_with_git_data(
        preferred,
        &repair_source,
        &repo_data,
        git_data_path,
    );
    result.repos_synced += repair.repos_synced;
    result.refs_created += repair.refs_created;
    result.refs_updated += repair.refs_updated;
    result.refs_deleted += repair.refs_deleted;
    if !repair.errors.is_empty() {
        purgatory.add_state(
            preferred.event.clone(),
            preferred.identifier.clone(),
            preferred.event.pubkey,
            false,
        );
        purgatory.enqueue_promotion_retry(
            preferred.event.id,
            &preferred.identifier,
            &repair_source,
        );
        result.errors.extend(repair.errors);
    }
    result
}

/// Select the latest authorized State event for a given maintainer set.
///
/// Only considers states already in the database, not other purgatory states.
///
/// # Arguments
/// * `maintainers` - The set of authorized maintainers for the owner
/// * `db_states` - State events from the database
///
/// # Returns
/// The NIP-01-preferred State: newest timestamp, then lowest event ID.
pub fn latest_authorized_state<'a>(
    maintainers: &[String],
    db_states: &'a [RepositoryState],
) -> Option<&'a RepositoryState> {
    // Find the NIP-01-preferred authorized state from the database: newest
    // timestamp wins, and the lowest event ID wins an equal-timestamp tie.
    db_states
        .iter()
        .filter(|s| maintainers.contains(&s.event.pubkey.to_hex()))
        .max_by(|a, b| {
            // Compare by created_at, then reverse event-ID order so `max_by`
            // selects the lexicographically lowest ID on equal timestamps.
            a.event
                .created_at
                .cmp(&b.event.created_at)
                .then_with(|| b.event.id.cmp(&a.event.id))
        })
}

fn is_latest_authorized_state(
    state: &RepositoryState,
    maintainers: &[String],
    db_states: &[RepositoryState],
) -> bool {
    let latest_db_state = latest_authorized_state(maintainers, db_states);

    match latest_db_state {
        None => true, // No other states exist in DB, this is the latest
        Some(latest) => {
            // This state is preferred if it's newer, or if an equal timestamp
            // has a lower event ID under NIP-01's replaceable-event tie-break.
            state.event.created_at > latest.event.created_at
                || (state.event.created_at == latest.event.created_at
                    && state.event.id <= latest.event.id)
        }
    }
}

/// Check if a state event is the latest authorized state for a given maintainer set.
///
/// Only considers states already in the database, not other purgatory states.
///
/// # Arguments
/// * `state` - The state event to check
/// * `maintainers` - The set of authorized maintainers for the owner
/// * `db_states` - State events from the database
///
/// # Returns
/// true if this state is the latest (or equal latest) among all authorized states in the DB
pub fn is_latest_authorized_state_public(
    state: &RepositoryState,
    maintainers: &[String],
    db_states: &[RepositoryState],
) -> bool {
    is_latest_authorized_state(state, maintainers, db_states)
}

/// Process PR events from purgatory that can now be satisfied.
async fn process_purgatory_pr_events(
    identifier: &str,
    source_repo_path: &Path,
    database: &SharedDatabase,
    local_relay: Option<&nostr_sdk::local_relay::LocalRelay>,
    purgatory: &Purgatory,
    git_data_path: &Path,
    promotion_hooks: Option<&dyn PurgatoryPromotionHooks>,
) -> ProcessResult {
    let mut result = ProcessResult::default();

    // Find PR events in purgatory for this identifier
    let purgatory_prs = purgatory.find_prs_for_identifier(identifier);
    if purgatory_prs.is_empty() {
        return result;
    }

    debug!(
        identifier = %identifier,
        purgatory_prs_count = purgatory_prs.len(),
        "Checking purgatory PR events for satisfaction"
    );

    for entry in purgatory_prs {
        // Only process entries that have actual events (not placeholders)
        let event = match &entry.event {
            Some(e) => e,
            None => continue,
        };

        // Check if the commit exists in the source repo
        if !oid_exists(source_repo_path, &entry.commit) {
            debug!(
                identifier = %identifier,
                event_id = %event.id,
                commit = %entry.commit,
                "PR commit not available yet"
            );
            continue;
        }

        let (db_repo_data, lifecycle_guards) =
            match lock_pr_promotion_snapshot(event, identifier, database, promotion_hooks).await {
                Ok(snapshot) => snapshot,
                Err(e) => {
                    warn!(
                        identifier = %identifier,
                        event_id = %event.id,
                        error = %e,
                        "Failed to refresh repository data for PR promotion"
                    );
                    result.errors.push(format!(
                        "Failed to refresh repository data for PR {}: {}",
                        event.id, e
                    ));
                    continue;
                }
            };
        if purgatory
            .find_pr(&event.id.to_hex())
            .and_then(|current| current.event)
            .is_none_or(|current| current.id != event.id)
        {
            continue;
        }
        if let Some(hooks) = promotion_hooks {
            if hooks.event_promotion_blocked(event).await {
                purgatory.remove_pr_event(&event.id.to_hex(), &event.id);
                result.errors.push(format!(
                    "PR event {} is blocked by deletion or vanish semantics",
                    event.id
                ));
                continue;
            }
        }
        if !purgatory.mark_promotion_in_flight(event.id, identifier, source_repo_path) {
            continue;
        }

        // Extract owner pubkey. For `/prs/` sources this returns None — the
        // submitter in the URL is the contributor, not a maintainer of any
        // announced repo. We pass an empty string so the tagged-owner sync
        // loop doesn't accidentally skip a real owner.
        let owner_pubkey =
            extract_owner_from_repo_path(source_repo_path, git_data_path).unwrap_or_default();

        // Use unified processing function
        let process_result = crate::git::process::process_pr_with_git_data(
            event,
            &entry.commit,
            source_repo_path,
            &db_repo_data,
            git_data_path,
            &owner_pubkey,
        );

        let processing_failed = !process_result.errors.is_empty();
        result.repos_synced += process_result.repos_synced;
        result.refs_created += process_result.refs_created;
        result.errors.extend(process_result.errors);

        if processing_failed {
            purgatory.enqueue_promotion_retry(event.id, identifier, source_repo_path);
            warn!(
                identifier = %identifier,
                event_id = %event.id,
                "PR Git processing failed; keeping event in purgatory for retry"
            );
            continue;
        }

        // `/prs/` events must be mirrored while the same lifecycle guards
        // protect both the PR and every tagged/authorized destination. A
        // deletion that wins afterward will remove the event and mirrored refs
        // together instead of racing a deferred mirror.
        if crate::grasp06::paths::is_prs_repo_path(source_repo_path, git_data_path) {
            let errors_before_mirror = result.errors.len();
            mirror_prs_pr_to_announced_repos(
                source_repo_path,
                event,
                &entry.commit,
                database,
                git_data_path,
                None,
                &mut result,
            )
            .await;
            if result.errors.len() != errors_before_mirror {
                purgatory.enqueue_promotion_retry(event.id, identifier, source_repo_path);
                continue;
            }
        }

        // Save event to database
        match save_promoted_event(database, event, PurgatorySaveContext::Pr, promotion_hooks).await
        {
            PromotionSaveOutcome::Durable => {
                let event_id_hex = event.id.to_hex();
                if !purgatory.remove_pr_event(&event_id_hex, &event.id) {
                    debug!(
                        identifier = %identifier,
                        event_id = %event.id,
                        "PR event changed while promotion was in flight"
                    );
                    continue;
                }
                info!(
                    identifier = %identifier,
                    event_id = %event.id,
                    "Saved purgatory PR event to database"
                );

                if let Some(hooks) = promotion_hooks {
                    hooks.after_pr_saved(event).await;
                }

                // Notify WebSocket subscribers
                if let Some(relay) = local_relay {
                    if relay.notify_event(event.clone()) {
                        debug!(
                            identifier = %identifier,
                            event_id = %event.id,
                            "Broadcast PR event to WebSocket listeners"
                        );
                    }
                }

                result.prs_released += 1;

                info!(
                    identifier = %identifier,
                    event_id = %event.id,
                    "Released PR event from purgatory"
                );
            }
            PromotionSaveOutcome::Retryable(error) => {
                warn!(
                    identifier = %identifier,
                    event_id = %event.id,
                    error = %error,
                    "PR event promotion remains pending"
                );
                purgatory.enqueue_promotion_retry(event.id, identifier, source_repo_path);
                result.errors.push(error);
            }
            PromotionSaveOutcome::Rejected(error) => {
                let event_id_hex = event.id.to_hex();
                purgatory.remove_pr_event(&event_id_hex, &event.id);
                warn!(
                    identifier = %identifier,
                    event_id = %event.id,
                    error = %error,
                    "PR event promotion was terminally rejected"
                );
                result.errors.push(error);
            }
        }
        drop(lifecycle_guards);
    }

    result
}

/// Process announcements from purgatory that can now be promoted.
///
/// When git data arrives for a repository, any announcements in purgatory
/// for that repository should be promoted to the database and served to clients.
///
#[allow(clippy::too_many_arguments)]
async fn process_purgatory_announcements(
    identifier: &str,
    source_repo_path: &Path,
    database: &SharedDatabase,
    local_relay: Option<&nostr_sdk::local_relay::LocalRelay>,
    purgatory: &Purgatory,
    git_data_path: &Path,
    promotion_hooks: Option<&dyn PurgatoryPromotionHooks>,
) -> ProcessResult {
    let mut result = ProcessResult::default();

    // Extract owner pubkey from the source repo path
    let owner_pubkey = match extract_owner_from_repo_path(source_repo_path, git_data_path) {
        Some(npub) => npub,
        None => {
            debug!(
                identifier = %identifier,
                "Could not extract owner from repo path"
            );
            return result;
        }
    };

    // Parse the npub back to PublicKey
    let owner = match nostr_sdk::prelude::PublicKey::parse(&owner_pubkey) {
        Ok(pk) => pk,
        Err(e) => {
            warn!(
                identifier = %identifier,
                owner_pubkey = %owner_pubkey,
                error = %e,
                "Failed to parse owner pubkey"
            );
            result
                .errors
                .push(format!("Failed to parse owner pubkey: {}", e));
            return result;
        }
    };

    result.merge(
        promote_purgatory_announcement(
            &owner,
            identifier,
            database,
            local_relay,
            purgatory,
            promotion_hooks,
        )
        .await,
    );

    result
}

/// Mirror a PR event's `refs/nostr/<event-id>` (and reachable objects)
/// from a GRASP-06 `/prs/` source repo into every announced repo on this
/// relay whose coord appears in the event's `a` tags.
///
/// Triggered both by [`process_newly_available_git_data`] (event-first
/// ordering: push releases an event already waiting in purgatory) and by
/// [`crate::nostr::policy::pr_event::PrEventPolicy::git_data_check`]
/// (git-first ordering: event arrives matching a scoped placeholder that
/// an earlier `/prs/` push created). Both call sites require the source
/// repo to live under [`crate::grasp06::paths::prs_base_path`]. The
/// destination repo must (a) exist on disk and (b) have an accepted
/// announcement in the database for that coord. Absent either, nothing
/// is mirrored — the PR stays fetchable via the `clone` tag at `/prs/`.
/// See the design doc `docs/explanation/grasp-06-contributor-pr-submission.md`,
/// "Cross-service mirror" section.
///
/// Back-fill on a later announcement (i.e. an announcement accepted
/// *after* a `/prs/` push) is intentionally not handled here; the design
/// doc lists it as a follow-up.
pub(crate) async fn mirror_prs_pr_to_announced_repos(
    source_repo_path: &Path,
    event: &Event,
    commit: &str,
    database: &SharedDatabase,
    git_data_path: &Path,
    lifecycle_snapshots: Option<&HashMap<String, RepositoryData>>,
    result: &mut ProcessResult,
) {
    let event_id = event.id.to_hex();
    let ref_name = format!("refs/nostr/{}", event_id);

    for tag in event.tags.iter() {
        let tag_vec = tag.clone().to_vec();
        if tag_vec.len() < 2 || tag_vec[0] != "a" || !tag_vec[1].starts_with("30617:") {
            continue;
        }
        let parts: Vec<&str> = tag_vec[1].splitn(3, ':').collect();
        if parts.len() != 3 {
            continue;
        }
        let maintainer_hex = parts[1];
        let identifier = parts[2];

        let maintainer = match nostr_sdk::prelude::PublicKey::parse(maintainer_hex) {
            Ok(pk) => pk,
            Err(e) => {
                debug!(
                    event_id = %event_id,
                    a_tag = %tag_vec[1],
                    error = %e,
                    "Skipping a-tag for /prs/ mirror — maintainer pubkey unparseable"
                );
                continue;
            }
        };

        // Require an accepted announcement (DB, not purgatory) at this
        // coord. Without it we have no authoritative repo to mirror into.
        let fetched_db_data;
        let db_data = if let Some(snapshot) =
            lifecycle_snapshots.and_then(|snapshots| snapshots.get(identifier))
        {
            snapshot
        } else {
            fetched_db_data =
                match fetch_repository_data_excluding_purgatory(database, identifier).await {
                    Ok(data) => data,
                    Err(e) => {
                        debug!(
                            event_id = %event_id,
                            identifier = %identifier,
                            error = %e,
                            "Skipping /prs/ mirror coord — failed to fetch announcement data"
                        );
                        continue;
                    }
                };
            &fetched_db_data
        };
        let announcement = match db_data
            .announcements
            .iter()
            .find(|a| a.event.pubkey == maintainer)
        {
            Some(a) => a,
            None => {
                debug!(
                    event_id = %event_id,
                    identifier = %identifier,
                    maintainer = %maintainer.to_hex(),
                    "No accepted announcement for /prs/ mirror coord — leaving PR at /prs/ only"
                );
                continue;
            }
        };

        let target_repo_path = git_data_path.join(announcement.repo_path());
        if !target_repo_path.exists() {
            debug!(
                event_id = %event_id,
                target = %target_repo_path.display(),
                "Announced repo path missing on disk — skipping /prs/ mirror"
            );
            continue;
        }

        if !oid_exists(&target_repo_path, commit) {
            if let Err(e) =
                copy_single_commit_between_repos(source_repo_path, &target_repo_path, commit)
            {
                warn!(
                    event_id = %event_id,
                    source = %source_repo_path.display(),
                    target = %target_repo_path.display(),
                    error = %e,
                    "Failed to copy PR commit from /prs/ to announced repo"
                );
                result.errors.push(e);
                continue;
            }
        }

        match git::update_ref(&target_repo_path, &ref_name, commit) {
            Ok(()) => {
                info!(
                    event_id = %event_id,
                    commit = %commit,
                    target = %target_repo_path.display(),
                    "Mirrored /prs/ PR ref into announced repo"
                );
                result.repos_synced += 1;
                result.refs_created += 1;
            }
            Err(e) => {
                warn!(
                    event_id = %event_id,
                    target = %target_repo_path.display(),
                    error = %e,
                    "Failed to write mirrored /prs/ PR ref into announced repo"
                );
                result.errors.push(e);
            }
        }
    }
}

///
/// For the standard endpoint layout (`{git_data_path}/{npub}/{identifier}.git`)
/// this returns the npub (as a string).
///
/// For the GRASP-06 `/prs/` layout
/// (`{git_data_path}/prs/{submitter-hex}/{identifier}.git`) there is no
/// "owner" in the announcement sense — the submitter is the contributor,
/// not a maintainer of the announced repo. `None` is returned so callers
/// can branch explicitly rather than treating the literal `"prs"` as a
/// pubkey.
pub fn extract_owner_from_repo_path(repo_path: &Path, git_data_path: &Path) -> Option<String> {
    let relative = repo_path.strip_prefix(git_data_path).ok()?;
    let components: Vec<_> = relative.components().collect();
    let first = components.first()?.as_os_str().to_str()?;
    if first == crate::grasp06::paths::PRS_DISK_PREFIX {
        // /prs/ has no owner-in-the-announcement-sense; callers must
        // handle this case explicitly.
        return None;
    }
    Some(first.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr_sdk::prelude::Keys;

    #[test]
    fn test_process_result_default() {
        let result = ProcessResult::default();
        assert_eq!(result.announcements_released, 0);
        assert_eq!(result.states_released, 0);
        assert_eq!(result.prs_released, 0);
        assert_eq!(result.repos_synced, 0);
        assert!(!result.released_any());
    }

    #[test]
    fn test_process_result_released_any() {
        let mut result = ProcessResult::default();
        assert!(!result.released_any());

        result.announcements_released = 1;
        assert!(result.released_any());

        result.announcements_released = 0;
        result.states_released = 1;
        assert!(result.released_any());

        result.states_released = 0;
        result.prs_released = 1;
        assert!(result.released_any());
    }

    #[test]
    fn test_process_result_merge() {
        let mut result1 = ProcessResult {
            announcements_released: 0,
            states_released: 1,
            prs_released: 2,
            repos_synced: 3,
            refs_created: 4,
            refs_updated: 5,
            refs_deleted: 6,
            errors: vec!["error1".to_string()],
        };

        let result2 = ProcessResult {
            announcements_released: 5,
            states_released: 10,
            prs_released: 20,
            repos_synced: 30,
            refs_created: 40,
            refs_updated: 50,
            refs_deleted: 60,
            errors: vec!["error2".to_string()],
        };

        result1.merge(result2);

        assert_eq!(result1.announcements_released, 5);
        assert_eq!(result1.states_released, 11);
        assert_eq!(result1.prs_released, 22);
        assert_eq!(result1.repos_synced, 33);
        assert_eq!(result1.refs_created, 44);
        assert_eq!(result1.refs_updated, 55);
        assert_eq!(result1.refs_deleted, 66);
        assert_eq!(result1.errors.len(), 2);
    }

    #[test]
    fn test_extract_identifier_from_repo_path_valid() {
        use std::path::PathBuf;

        let git_data_path = PathBuf::from("/data/git");
        let repo_path = PathBuf::from("/data/git/npub1abc123/my-repo.git");

        let result = extract_identifier_from_repo_path(&repo_path, &git_data_path);
        assert_eq!(result, Some("my-repo".to_string()));
    }

    #[test]
    fn test_extract_identifier_from_repo_path_nested() {
        use std::path::PathBuf;

        let git_data_path = PathBuf::from("/var/lib/ngit/git");
        let repo_path = PathBuf::from("/var/lib/ngit/git/npub1xyz/ngit-grasp.git");

        let result = extract_identifier_from_repo_path(&repo_path, &git_data_path);
        assert_eq!(result, Some("ngit-grasp".to_string()));
    }

    #[test]
    fn test_extract_identifier_from_repo_path_invalid_no_git_suffix() {
        use std::path::PathBuf;

        let git_data_path = PathBuf::from("/data/git");
        let repo_path = PathBuf::from("/data/git/npub1abc123/my-repo");

        let result = extract_identifier_from_repo_path(&repo_path, &git_data_path);
        assert_eq!(result, None);
    }

    #[test]
    fn test_extract_identifier_from_repo_path_invalid_wrong_depth() {
        use std::path::PathBuf;

        let git_data_path = PathBuf::from("/data/git");
        let repo_path = PathBuf::from("/data/git/my-repo.git"); // Missing npub level

        let result = extract_identifier_from_repo_path(&repo_path, &git_data_path);
        assert_eq!(result, None);
    }

    #[test]
    fn test_extract_identifier_from_pr_event_valid() {
        use nostr_sdk::prelude::{EventBuilder, FinalizeEvent, Keys, Kind, Tag};

        let keys = Keys::generate();
        let tags = vec![Tag::custom(
            "a",
            vec!["30617:abc123def456:test-repo".to_string()],
        )];

        let event = EventBuilder::new(Kind::from(1618), "PR content")
            .tags(tags)
            .finalize(&keys)
            .unwrap();

        let result = extract_identifier_from_pr_event(&event);
        assert_eq!(result, Some("test-repo".to_string()));
    }

    #[test]
    fn test_extract_identifier_from_pr_event_missing_tag() {
        use nostr_sdk::prelude::{EventBuilder, FinalizeEvent, Keys, Kind, Tag};

        let keys = Keys::generate();
        let tags = vec![Tag::custom("c", vec!["commit123".to_string()])];

        let event = EventBuilder::new(Kind::from(1618), "PR content")
            .tags(tags)
            .finalize(&keys)
            .unwrap();

        let result = extract_identifier_from_pr_event(&event);
        assert_eq!(result, None);
    }

    #[test]
    fn test_extract_identifier_from_pr_event_wrong_kind_a_tag() {
        use nostr_sdk::prelude::{EventBuilder, FinalizeEvent, Keys, Kind, Tag};

        let keys = Keys::generate();
        let tags = vec![Tag::custom(
            "a",
            vec!["30618:abc123:test-repo".to_string()], // 30618 not 30617
        )];

        let event = EventBuilder::new(Kind::from(1618), "PR content")
            .tags(tags)
            .finalize(&keys)
            .unwrap();

        let result = extract_identifier_from_pr_event(&event);
        assert_eq!(result, None);
    }

    #[test]
    fn test_sync_result_default() {
        let result = SyncResult::default();
        assert_eq!(result.repos_synced, 0);
        assert_eq!(result.refs_created, 0);
        assert_eq!(result.refs_updated, 0);
        assert_eq!(result.refs_deleted, 0);
        assert_eq!(result.heads_set, 0);
        assert!(result.errors.is_empty());
    }

    #[test]
    fn test_alignment_result_default() {
        let result = AlignmentResult::default();
        assert_eq!(result.refs_created, 0);
        assert_eq!(result.refs_updated, 0);
        assert_eq!(result.refs_deleted, 0);
        assert!(!result.head_set);
    }

    #[test]
    fn test_pr_sync_result_default() {
        let result = PrSyncResult::default();
        assert_eq!(result.repos_synced, 0);
        assert_eq!(result.refs_created, 0);
        assert!(result.errors.is_empty());
    }

    #[test]
    fn test_extract_tagged_owners_from_pr_events_empty() {
        let events: Vec<Event> = vec![];
        let owners = extract_tagged_owners_from_pr_events(&events);
        assert!(owners.is_empty());
    }

    #[test]
    fn test_extract_tagged_owners_from_pr_events_with_a_tags() {
        use nostr_sdk::prelude::{EventBuilder, FinalizeEvent, Keys, Kind, Tag};

        let keys = Keys::generate();

        // Create a PR event with `a` tags referencing repos
        let tags = vec![
            Tag::custom("a", vec!["30617:abc123def456:test-repo".to_string()]),
            Tag::custom("a", vec!["30617:789xyz000111:another-repo".to_string()]),
            Tag::custom("c", vec!["commit123".to_string()]),
        ];

        let event = EventBuilder::new(Kind::from(1618), "PR content")
            .tags(tags)
            .finalize(&keys)
            .unwrap();

        let owners = extract_tagged_owners_from_pr_events(&[event]);
        assert_eq!(owners.len(), 2);
        assert!(owners.contains("abc123def456"));
        assert!(owners.contains("789xyz000111"));
    }

    #[test]
    fn test_extract_tagged_owners_from_pr_events_deduplicates() {
        use nostr_sdk::prelude::{EventBuilder, FinalizeEvent, Keys, Kind, Tag};

        let keys = Keys::generate();

        // Create two events with overlapping owners
        let tags1 = vec![Tag::custom("a", vec!["30617:same_owner:repo1".to_string()])];

        let tags2 = vec![Tag::custom("a", vec!["30617:same_owner:repo2".to_string()])];

        let event1 = EventBuilder::new(Kind::from(1618), "PR 1")
            .tags(tags1)
            .finalize(&keys)
            .unwrap();

        let event2 = EventBuilder::new(Kind::from(1618), "PR 2")
            .tags(tags2)
            .finalize(&keys)
            .unwrap();

        let owners = extract_tagged_owners_from_pr_events(&[event1, event2]);
        assert_eq!(owners.len(), 1);
        assert!(owners.contains("same_owner"));
    }

    #[test]
    fn test_extract_tagged_owners_ignores_non_30617_a_tags() {
        use nostr_sdk::prelude::{EventBuilder, FinalizeEvent, Keys, Kind, Tag};

        let keys = Keys::generate();

        // Create a PR event with a non-30617 `a` tag
        let tags = vec![
            Tag::custom("a", vec!["30617:valid_owner:test-repo".to_string()]),
            Tag::custom(
                "a",
                vec!["30618:state_event:test-repo".to_string()], // Not 30617
            ),
        ];

        let event = EventBuilder::new(Kind::from(1618), "PR content")
            .tags(tags)
            .finalize(&keys)
            .unwrap();

        let owners = extract_tagged_owners_from_pr_events(&[event]);
        assert_eq!(owners.len(), 1);
        assert!(owners.contains("valid_owner"));
    }

    // Helper function to create a test state event with specific timestamp
    // The `nonce` parameter ensures different events have different IDs even with same timestamp
    fn create_test_state_event_with_nonce(
        keys: &Keys,
        identifier: &str,
        created_at: u64,
        nonce: &str,
    ) -> RepositoryState {
        use nostr_sdk::prelude::{EventBuilder, FinalizeEvent, Kind, Tag, Timestamp};

        let tags = vec![
            Tag::custom("d", vec![identifier.to_string()]),
            Tag::custom("refs/heads/main", vec![format!("abc123{}", nonce)]),
        ];

        let event = EventBuilder::new(Kind::from(30618), nonce)
            .tags(tags)
            .custom_created_at(Timestamp::from(created_at))
            .finalize(keys)
            .unwrap();

        RepositoryState::from_event(event).unwrap()
    }

    // Helper function to create a test state event with specific timestamp
    fn create_test_state_event(keys: &Keys, identifier: &str, created_at: u64) -> RepositoryState {
        create_test_state_event_with_nonce(keys, identifier, created_at, "")
    }

    #[test]
    fn test_is_latest_authorized_state_no_other_states() {
        let keys = Keys::generate();
        let state = create_test_state_event(&keys, "test-repo", 1000);
        let maintainers = vec![keys.public_key().to_hex()];

        // No other states - should be latest
        let result = is_latest_authorized_state(&state, &maintainers, &[]);
        assert!(result);
    }

    #[test]
    fn test_is_latest_authorized_state_newer_than_db() {
        let keys = Keys::generate();
        let old_state = create_test_state_event(&keys, "test-repo", 1000);
        let new_state = create_test_state_event(&keys, "test-repo", 2000);
        let maintainers = vec![keys.public_key().to_hex()];

        // new_state is newer than old_state in db
        let result = is_latest_authorized_state(&new_state, &maintainers, &[old_state]);
        assert!(result);
    }

    #[test]
    fn test_is_latest_authorized_state_older_than_db() {
        let keys = Keys::generate();
        let old_state = create_test_state_event(&keys, "test-repo", 1000);
        let new_state = create_test_state_event(&keys, "test-repo", 2000);
        let maintainers = vec![keys.public_key().to_hex()];

        // old_state is older than new_state in db
        let result = is_latest_authorized_state(&old_state, &maintainers, &[new_state]);
        assert!(!result);
    }

    #[test]
    fn test_is_latest_authorized_state_ignores_unauthorized_states() {
        let keys1 = Keys::generate();
        let keys2 = Keys::generate();

        let state1 = create_test_state_event(&keys1, "test-repo", 1000);
        let state2 = create_test_state_event(&keys2, "test-repo", 2000);

        // Only keys1 is authorized
        let maintainers = vec![keys1.public_key().to_hex()];

        // state1 should be latest because state2 is not authorized
        let result = is_latest_authorized_state(&state1, &maintainers, &[state2]);
        assert!(result);
    }

    #[test]
    fn test_is_latest_authorized_state_same_timestamp_uses_event_id() {
        let keys = Keys::generate();

        // Create two states with same timestamp but different content (different event IDs)
        let state1 = create_test_state_event_with_nonce(&keys, "test-repo", 1000, "nonce1");
        let state2 = create_test_state_event_with_nonce(&keys, "test-repo", 1000, "nonce2");

        let maintainers = vec![keys.public_key().to_hex()];

        // NIP-01 retains the lexicographically lower event ID on an
        // equal-timestamp replaceable-event tie.
        let (latest, older) = if state1.event.id < state2.event.id {
            (state1, state2)
        } else {
            (state2, state1)
        };

        // latest should be considered latest
        let result =
            is_latest_authorized_state(&latest, &maintainers, std::slice::from_ref(&older));
        assert!(result);

        // older should not be considered latest
        let result = is_latest_authorized_state(&older, &maintainers, &[latest]);
        assert!(!result);
    }

    #[test]
    fn test_is_latest_authorized_state_same_event_is_latest() {
        let keys = Keys::generate();
        let state = create_test_state_event(&keys, "test-repo", 1000);
        let maintainers = vec![keys.public_key().to_hex()];

        // When the state being checked is also in the db_states, it should be considered latest
        let result = is_latest_authorized_state(&state, &maintainers, std::slice::from_ref(&state));
        assert!(result);
    }
}

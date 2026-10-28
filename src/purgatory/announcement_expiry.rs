//! Announcement expiry protects admitted repositories and removes abandoned views.
use super::*;
use crate::nostr::{lifecycle::RepositoryLifecycle, SharedDatabase};
use tokio::sync::{OwnedRwLockReadGuard, RwLock};

impl Purgatory {
    fn announcement_activity_lock(&self, identifier: &str) -> Arc<RwLock<()>> {
        let mut entry = self
            .announcement_activity
            .entry(identifier.to_owned())
            .or_default();
        if let Some(lock) = entry.upgrade() {
            return lock;
        }
        let lock = Arc::new(RwLock::new(()));
        *entry = Arc::downgrade(&lock);
        lock
    }

    /// Keep expiry out of admission, Git writes, and promotion for this family.
    /// Nested readers are safe: cleanup only tries the writer, never queues it.
    /// Recovery may acquire lifecycle locks while holding this guard; cleanup
    /// takes lifecycle first, then *tries* the writer and backs off on activity.
    pub(crate) async fn announcement_activity(&self, identifier: &str) -> OwnedRwLockReadGuard<()> {
        self.announcement_activity_lock(identifier)
            .read_owned()
            .await
    }

    /// Expire metadata and delete views with no admitted announcement.
    /// DB failures and deletion failures retain the entry/deadline for retry.
    /// The lifecycle lock protects HTTP and recovery; the activity guard protects
    /// admission, promotion and background writes. No map guard crosses an await.
    pub async fn cleanup_announcements(
        &self,
        lifecycle: &RepositoryLifecycle,
        database: &SharedDatabase,
    ) -> usize {
        let candidates: Vec<_> = self
            .announcement_purgatory
            .iter()
            .filter(|e| e.expires_at <= Instant::now())
            .map(|e| (e.key().clone(), e.event.id, e.expires_at))
            .collect();
        let mut removed = 0;
        for ((owner, identifier), id, deadline) in candidates {
            let _lifecycle = lifecycle
                .write_repository(&owner.to_hex(), &identifier)
                .await;
            let Ok(_activity) = self
                .announcement_activity_lock(&identifier)
                .try_write_owned()
            else {
                continue;
            };
            if self.identifier_sync_in_progress(&identifier) {
                continue;
            }
            // Check the entire coordinate, not just the pending event ID: an
            // older served announcement also owns this repository directory.
            let admitted = match database
                .query(
                    Filter::new()
                        .kind(Kind::GitRepoAnnouncement)
                        .author(owner)
                        .identifier(identifier.clone()),
                )
                .await
            {
                Ok(events) => events,
                Err(error) => {
                    tracing::warn!(%owner, %identifier, %error,
                        "Cannot check announcement admission; deferring expiry");
                    continue;
                }
            };
            let key = (owner, identifier.clone());
            let dashmap::mapref::entry::Entry::Occupied(mut occupied) =
                self.announcement_purgatory.entry(key)
            else {
                continue;
            };
            let entry = occupied.get_mut();
            if entry.event.id != id
                || entry.expires_at != deadline
                || entry.expires_at > Instant::now()
            {
                continue;
            }
            if admitted.iter().any(|stored| {
                !crate::nostr::events::compare_replacement_events(stored, &entry.event).is_lt()
            }) {
                // This candidate was already promoted or superseded. Do not
                // poison the expired-event cache with a committed event ID.
                occupied.remove();
                removed += 1;
                tracing::info!(%owner, %identifier, %id,
                    "Removed stale announcement purgatory entry; repository remains admitted");
                continue;
            }
            let admitted = !admitted.is_empty();
            if !admitted {
                match std::fs::remove_dir_all(&entry.repo_path) {
                    Ok(()) => {
                        tracing::info!(path = %entry.repo_path.display(), %owner, %identifier,
                        "Deleted unadmitted repository during announcement soft expiry")
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        tracing::warn!(path = %entry.repo_path.display(), %owner, %identifier, %error,
                            "Failed to delete expired repository; will retry");
                        continue;
                    }
                }
            } else {
                tracing::info!(path = %entry.repo_path.display(), %owner, %identifier, admitted,
                    "Preserved repository during announcement soft expiry");
            }
            if entry.soft_expired {
                self.mark_expired(id);
                occupied.remove();
                removed += 1;
                tracing::info!(%owner, %identifier, "Announcement fully expired from purgatory");
                continue;
            }
            entry.soft_expired = true;
            entry.expires_at = Instant::now() + SOFT_EXPIRY_EXTENDED;
        }
        // Activity guards own the locks. Do not retain one lock per historical
        // (including rejected) identifier forever.
        self.announcement_activity
            .retain(|_, lock| lock.strong_count() > 0);
        removed
    }
}

#[cfg(test)]
mod tests;

//! Durable, bounded retry journal for events whose admission can outlive a save.
//!
//! This is separate from the periodic purgatory checkpoint: an intent must be
//! on disk before Git promotion starts. Deadlines are never refreshed by retries.
use anyhow::{bail, Context, Result};
use nostr_sdk::prelude::{Event, EventId};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    io::Write,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

#[derive(Clone)]
pub struct PendingSaves {
    root: PathBuf,
    active: Arc<Mutex<HashMap<EventId, usize>>>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct PendingSave {
    version: u8,
    pub event: Event,
    pub expires_at: SystemTime,
    pub next_attempt: SystemTime,
    pub attempts: u32,
    #[serde(default)]
    pub save_failed: bool,
}

/// Prevent expiry from racing an admission or a purgatory promotion. Nested
/// admissions are allowed; an exclusive expiry reservation rejects new work.
pub struct PendingSaveGuard {
    active: Arc<Mutex<HashMap<EventId, usize>>>,
    id: EventId,
}
impl Drop for PendingSaveGuard {
    fn drop(&mut self) {
        let mut active = self.active.lock().expect("pending saves lock poisoned");
        let count = active
            .get_mut(&self.id)
            .expect("pending admission registered");
        if *count == usize::MAX || *count == 1 {
            active.remove(&self.id);
        } else {
            *count -= 1;
        }
    }
}

impl PendingSaves {
    pub fn new(git_data_path: PathBuf) -> Self {
        Self {
            root: git_data_path.join(".grasp/pending-saves"),
            active: Arc::default(),
        }
    }

    fn path(&self, id: EventId) -> PathBuf {
        self.root.join(format!("{id}.json"))
    }

    /// Persist before side effects, while serializing file updates with expiry.
    pub fn begin(&self, event: &Event) -> Result<PendingSaveGuard> {
        self.enter(event, true)
    }

    pub fn lease(&self, event: &Event) -> Result<PendingSaveGuard> {
        self.enter(event, false)
    }

    fn enter(&self, event: &Event, durable: bool) -> Result<PendingSaveGuard> {
        let mut active = self.active.lock().expect("pending saves lock poisoned");
        if active.get(&event.id) == Some(&usize::MAX) {
            bail!("pending event is being expired");
        }
        let now = SystemTime::now();
        match self.read(event.id)? {
            Some(record) if record.expires_at <= now => {
                bail!("pending event save deadline expired")
            }
            Some(_) => {}
            None if durable => self.write(&PendingSave {
                version: 1,
                event: event.clone(),
                expires_at: now + super::DEFAULT_EXPIRY,
                next_attempt: now + Duration::from_secs(1),
                attempts: 0,
                save_failed: false,
            })?,
            None => {}
        }
        *active.entry(event.id).or_default() += 1;
        Ok(PendingSaveGuard {
            active: self.active.clone(),
            id: event.id,
        })
    }

    pub(crate) fn reserve_expiry(&self, id: EventId) -> Option<PendingSaveGuard> {
        let mut active = self.active.lock().expect("pending saves lock poisoned");
        if active.contains_key(&id) {
            return None;
        }
        active.insert(id, usize::MAX);
        Some(PendingSaveGuard {
            active: self.active.clone(),
            id,
        })
    }

    pub fn finish(&self, id: EventId) -> Result<()> {
        let _lock = self.active.lock().expect("pending saves lock poisoned");
        match fs::remove_file(self.path(id)) {
            Ok(()) => fs::File::open(&self.root)?.sync_all()?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }

    pub(crate) fn abandon(&self, id: EventId) -> Result<()> {
        let _lock = self.active.lock().expect("pending saves lock poisoned");
        if let Some(mut record) = self.read(id)? {
            record.expires_at = SystemTime::now();
            self.write(&record)?;
        }
        Ok(())
    }

    pub fn failed(&self, event: &Event) -> Result<()> {
        self.reschedule(event, true)
    }

    pub(crate) fn defer(&self, event: &Event) -> Result<()> {
        self.reschedule(event, false)
    }

    fn reschedule(&self, event: &Event, save_failed: bool) -> Result<()> {
        // Callers normally already hold an admission guard. Ordinary comments
        // may first reach this journal after a failed database write.
        let guard = self.begin(event)?;
        let _lock = self.active.lock().expect("pending saves lock poisoned");
        let mut record = self.read(event.id)?.context("pending save disappeared")?;
        record.save_failed |= save_failed;
        record.attempts = record.attempts.saturating_add(1);
        record.next_attempt = SystemTime::now() + retry_delay(record.attempts);
        self.write(&record)?;
        drop(_lock);
        drop(guard);
        Ok(())
    }

    pub(crate) fn read(&self, id: EventId) -> Result<Option<PendingSave>> {
        let bytes = match fs::read(self.path(id)) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let record: PendingSave = serde_json::from_slice(&bytes)?;
        if record.version != 1 || record.event.id != id {
            bail!("invalid pending-save record");
        }
        record
            .event
            .verify()
            .context("invalid pending-save payload")?;
        Ok(Some(record))
    }

    fn write(&self, record: &PendingSave) -> Result<()> {
        fs::create_dir_all(&self.root)?;
        let mut file = tempfile::NamedTempFile::new_in(&self.root)?;
        serde_json::to_writer(&mut file, record)?;
        file.flush()?;
        file.as_file().sync_all()?;
        file.persist(self.path(record.event.id))?;
        fs::File::open(&self.root)?.sync_all()?;
        Ok(())
    }

    pub(crate) fn restored_events(&self) -> Result<Vec<Event>> {
        let audit = PendingSaveAudit::load(
            self.root
                .parent()
                .and_then(|p| p.parent())
                .context("pending-save root")?,
        )?;
        let mut events = Vec::new();
        for (path, record) in audit.records {
            anyhow::ensure!(
                path == self.path(record.event.id),
                "pending-save key mismatch"
            );
            record
                .event
                .verify()
                .context("invalid pending-save payload; run event-integrity-check offline")?;
            events.push(record.event);
        }
        Ok(events)
    }

    pub(crate) fn due(&self, now: SystemTime) -> Result<Vec<PendingSave>> {
        let entries = match fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut due = Vec::new();
        for entry in entries {
            let path = entry?.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let Some(id) = path
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| EventId::from_hex(s).ok())
            else {
                continue;
            };
            if self
                .active
                .lock()
                .expect("pending saves lock poisoned")
                .contains_key(&id)
            {
                continue;
            }
            if let Some(record) = self.read(id)? {
                if record.next_attempt <= now || record.expires_at <= now {
                    due.push(record);
                }
            }
            if due.len() == 128 {
                break;
            }
        }
        Ok(due)
    }
}

fn retry_delay(attempt: u32) -> Duration {
    Duration::from_secs(1u64 << attempt.saturating_sub(1).min(6)).min(Duration::from_secs(60))
}

/// Offline integrity inspection parses every record before any database purge.
/// Invalid payloads are removed by their actual file paths, never by their tags.
pub(crate) struct PendingSaveAudit {
    records: Vec<(PathBuf, PendingSave)>,
    invalid: Vec<PathBuf>,
}
impl PendingSaveAudit {
    pub(crate) fn load(git: &std::path::Path) -> Result<Self> {
        let root = git.join(".grasp/pending-saves");
        let mut records = Vec::new();
        if root.exists() {
            for entry in fs::read_dir(root)? {
                let path = entry?.path();
                if path.extension().and_then(|s| s.to_str()) != Some("json") {
                    continue;
                }
                let record: PendingSave = serde_json::from_slice(&fs::read(&path)?)?;
                if record.version != 1 {
                    bail!("unsupported pending-save version in {}", path.display());
                }
                records.push((path, record));
            }
        }
        Ok(Self {
            records,
            invalid: Vec::new(),
        })
    }

    pub(crate) fn inspect(
        &mut self,
        output: &mut dyn Write,
    ) -> Result<crate::nostr::lifecycle::event_integrity::ScanStats> {
        let mut stats = crate::nostr::lifecycle::event_integrity::ScanStats::default();
        for (path, record) in &self.records {
            if !crate::nostr::lifecycle::event_integrity::inspect_event(
                &record.event,
                "pending-saves",
                &mut stats,
                output,
            )? {
                self.invalid.push(path.clone());
            }
        }
        Ok(stats)
    }

    pub(crate) fn purge(&self) -> Result<()> {
        for path in &self.invalid {
            fs::remove_file(path)?;
            fs::File::open(path.parent().context("pending-save parent")?)?.sync_all()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nostr_sdk::prelude::{EventBuilder, FinalizeEvent, Keys, Kind};

    #[test]
    fn durable_retry_preserves_deadline_and_excludes_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let queue = PendingSaves::new(dir.path().into());
        let event = EventBuilder::new(Kind::TextNote, "pending")
            .finalize(&Keys::generate())
            .unwrap();
        let guard = queue.begin(&event).unwrap();
        let deadline = queue.read(event.id).unwrap().unwrap().expires_at;
        assert!(queue.reserve_expiry(event.id).is_none());
        for _ in 0..10 {
            queue.failed(&event).unwrap();
        }
        drop(guard);
        let restored = PendingSaves::new(dir.path().into());
        let record = restored.read(event.id).unwrap().unwrap();
        assert_eq!(record.expires_at, deadline);
        assert_eq!(record.attempts, 10);
        assert_eq!(retry_delay(record.attempts), Duration::from_secs(60));
        let expiry = restored.reserve_expiry(event.id).unwrap();
        assert!(restored.begin(&event).is_err());
        restored.finish(event.id).unwrap();
        drop(expiry);
        assert!(restored.read(event.id).unwrap().is_none());
    }

    #[test]
    fn expired_intent_cannot_be_refreshed_and_corrupt_payload_is_not_replayed() {
        let dir = tempfile::tempdir().unwrap();
        let queue = PendingSaves::new(dir.path().into());
        let event = EventBuilder::new(Kind::TextNote, "pending")
            .finalize(&Keys::generate())
            .unwrap();
        drop(queue.begin(&event).unwrap());
        let mut record = queue.read(event.id).unwrap().unwrap();
        record.expires_at = SystemTime::UNIX_EPOCH;
        queue.write(&record).unwrap();
        assert!(queue.begin(&event).is_err());
        assert_eq!(queue.due(SystemTime::now()).unwrap().len(), 1);
        record.event.content = "forged".into();
        queue.write(&record).unwrap();
        assert!(queue.read(event.id).is_err());
        let mut audit = PendingSaveAudit::load(dir.path()).unwrap();
        let stats = audit.inspect(&mut Vec::new()).unwrap();
        assert_eq!((stats.checked, stats.invalid), (1, 1));
        audit.purge().unwrap();
        assert!(queue.read(event.id).unwrap().is_none());
    }
}

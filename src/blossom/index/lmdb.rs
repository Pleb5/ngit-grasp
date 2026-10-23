//! The LMDB backend, through `heed` directly.
//!
//! One writer thread drains whatever is queued, up to 256 operations, into
//! one write transaction and replies after the commit, so a caller's
//! `await` returns only once its change is durable while bursts share one
//! fsync. Each operation runs in a nested transaction, so one failing
//! operation is aborted alone without undoing the rest of the batch. Reads
//! use their own read transactions on the blocking pool.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::JoinHandle;

use async_trait::async_trait;
use heed::types::Bytes;
use heed::{Database, Env, EnvOpenOptions, RoTxn, RwTxn};
use tokio::sync::oneshot;

use super::{BlobIndex, Erased, ReadFn, ReadTxn, Rows, Table, WriteFn, WriteTxn};

/// Directory under `relay_data_path`.
pub const INDEX_DIR: &str = "blossom-index";
const MAP_SIZE: usize = 64 * 1024 * 1024 * 1024;
const MAX_DBS: u32 = 16;
const MAX_BATCH: usize = 256;

type Db = Database<Bytes, Bytes>;

struct Inner {
    env: Env,
    dbs: BTreeMap<Table, Db>,
}

enum Job {
    Write(WriteFn, oneshot::Sender<anyhow::Result<Erased>>),
    Flush(oneshot::Sender<()>),
}

pub struct LmdbIndex {
    inner: Arc<Inner>,
    sender: Option<mpsc::Sender<Job>>,
    writer: Option<JoinHandle<()>>,
    path: PathBuf,
    _temporary: Option<tempfile::TempDir>,
}

impl std::fmt::Debug for LmdbIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LmdbIndex")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

struct ReadView<'t> {
    txn: &'t RoTxn<'t>,
    dbs: &'t BTreeMap<Table, Db>,
}

struct WriteView<'t, 'p> {
    txn: &'t mut RwTxn<'p>,
    dbs: &'t BTreeMap<Table, Db>,
}

fn get(txn: &RoTxn, db: &Db, key: &[u8]) -> anyhow::Result<Option<Vec<u8>>> {
    Ok(db.get(txn, key)?.map(<[u8]>::to_vec))
}

fn range(
    txn: &RoTxn,
    db: &Db,
    start: &[u8],
    end: Option<&[u8]>,
    limit: usize,
) -> anyhow::Result<Rows> {
    if end.is_some_and(|end| end <= start) {
        return Ok(Vec::new());
    }
    let upper = match end {
        Some(end) => Bound::Excluded(end),
        None => Bound::Unbounded,
    };
    // LMDB rejects zero-length keys, so an empty start is no lower bound.
    let lower = if start.is_empty() {
        Bound::Unbounded
    } else {
        Bound::Included(start)
    };
    let bounds: (Bound<&[u8]>, Bound<&[u8]>) = (lower, upper);
    let mut rows = Vec::new();
    for entry in db.range(txn, &bounds)? {
        if rows.len() >= limit {
            break;
        }
        let (key, value) = entry?;
        rows.push((key.to_vec(), value.to_vec()));
    }
    Ok(rows)
}

impl ReadTxn for ReadView<'_> {
    fn get(&self, table: Table, key: &[u8]) -> anyhow::Result<Option<Vec<u8>>> {
        get(self.txn, &self.dbs[&table], key)
    }

    fn range(
        &self,
        table: Table,
        start: &[u8],
        end: Option<&[u8]>,
        limit: usize,
    ) -> anyhow::Result<Rows> {
        range(self.txn, &self.dbs[&table], start, end, limit)
    }
}

impl ReadTxn for WriteView<'_, '_> {
    fn get(&self, table: Table, key: &[u8]) -> anyhow::Result<Option<Vec<u8>>> {
        get(self.txn, &self.dbs[&table], key)
    }

    fn range(
        &self,
        table: Table,
        start: &[u8],
        end: Option<&[u8]>,
        limit: usize,
    ) -> anyhow::Result<Rows> {
        range(self.txn, &self.dbs[&table], start, end, limit)
    }
}

impl WriteTxn for WriteView<'_, '_> {
    fn put(&mut self, table: Table, key: &[u8], value: &[u8]) -> anyhow::Result<()> {
        self.dbs[&table].put(self.txn, key, value)?;
        Ok(())
    }

    fn delete(&mut self, table: Table, key: &[u8]) -> anyhow::Result<bool> {
        Ok(self.dbs[&table].delete(self.txn, key)?)
    }
}

impl LmdbIndex {
    /// Open the index at `<relay_data_path>/blossom-index`.
    pub fn open_lmdb(relay_data_path: &Path) -> anyhow::Result<Self> {
        Self::open(&relay_data_path.join(INDEX_DIR))
    }

    /// Open the index in `path`, creating it if needed.
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(path).map_err(|error| {
            anyhow::anyhow!(
                "Failed to create Blossom index directory {}: {error}",
                path.display()
            )
        })?;
        // SAFETY: the directory is private to this index and opened once per
        // process; heed returns the existing environment for a repeated open
        // with the same options.
        let env = unsafe {
            EnvOpenOptions::new()
                .map_size(MAP_SIZE)
                .max_dbs(MAX_DBS)
                .open(path)
        }
        .map_err(|error| {
            anyhow::anyhow!(
                "Failed to open Blossom index at {}: {error}",
                path.display()
            )
        })?;
        let mut wtxn = env.write_txn()?;
        let mut dbs = BTreeMap::new();
        for table in Table::ALL {
            let db: Db = env.create_database(&mut wtxn, Some(table.name()))?;
            dbs.insert(table, db);
        }
        wtxn.commit()?;
        let inner = Arc::new(Inner { env, dbs });
        let (sender, receiver) = mpsc::channel();
        let writer_inner = inner.clone();
        let writer = std::thread::Builder::new()
            .name("blossom-index-writer".into())
            .spawn(move || writer_loop(writer_inner, receiver))?;
        Ok(Self {
            inner,
            sender: Some(sender),
            writer: Some(writer),
            path: path.to_path_buf(),
            _temporary: None,
        })
    }

    /// An index in a fresh temporary directory, removed on drop.
    pub fn open_temporary() -> anyhow::Result<Self> {
        let directory = tempfile::tempdir()?;
        let mut index = Self::open(directory.path())?;
        index._temporary = Some(directory);
        Ok(index)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn send(&self, job: Job) -> anyhow::Result<()> {
        self.sender
            .as_ref()
            .expect("sender lives until drop")
            .send(job)
            .map_err(|_| anyhow::anyhow!("Blossom index writer has stopped"))
    }
}

impl Drop for LmdbIndex {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

fn writer_loop(inner: Arc<Inner>, receiver: mpsc::Receiver<Job>) {
    while let Ok(first) = receiver.recv() {
        let mut jobs = vec![first];
        while jobs.len() < MAX_BATCH {
            match receiver.try_recv() {
                Ok(job) => jobs.push(job),
                Err(_) => break,
            }
        }
        run_batch(&inner, jobs);
    }
}

fn run_batch(inner: &Inner, jobs: Vec<Job>) {
    let mut results: Vec<(
        oneshot::Sender<anyhow::Result<Erased>>,
        anyhow::Result<Erased>,
    )> = Vec::new();
    let mut flushes = Vec::new();
    let mut parent = match inner.env.write_txn() {
        Ok(txn) => txn,
        Err(error) => {
            for job in jobs {
                match job {
                    Job::Write(_, reply) => {
                        let _ =
                            reply.send(Err(anyhow::anyhow!("Blossom index write failed: {error}")));
                    }
                    Job::Flush(reply) => {
                        let _ = reply.send(());
                    }
                }
            }
            return;
        }
    };
    for job in jobs {
        match job {
            Job::Write(mut op, reply) => {
                let result = match inner.env.nested_write_txn(&mut parent) {
                    Ok(mut child) => {
                        let result = op(&mut WriteView {
                            txn: &mut child,
                            dbs: &inner.dbs,
                        });
                        match result {
                            Ok(value) => child.commit().map(|()| value).map_err(Into::into),
                            Err(error) => {
                                child.abort();
                                Err(error)
                            }
                        }
                    }
                    Err(error) => Err(error.into()),
                };
                results.push((reply, result));
            }
            Job::Flush(reply) => flushes.push(reply),
        }
    }
    match parent.commit() {
        Ok(()) => {
            for (reply, result) in results {
                let _ = reply.send(result);
            }
        }
        Err(error) => {
            tracing::error!(%error, "Blossom index commit failed");
            for (reply, _) in results {
                let _ = reply.send(Err(anyhow::anyhow!("Blossom index commit failed: {error}")));
            }
        }
    }
    for reply in flushes {
        let _ = reply.send(());
    }
}

#[async_trait]
impl BlobIndex for LmdbIndex {
    async fn write(&self, op: WriteFn) -> anyhow::Result<Erased> {
        let (reply, receive) = oneshot::channel();
        self.send(Job::Write(op, reply))?;
        receive
            .await
            .map_err(|_| anyhow::anyhow!("Blossom index writer dropped the reply"))?
    }

    async fn read(&self, op: ReadFn) -> anyhow::Result<Erased> {
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let txn = inner.env.read_txn()?;
            op(&ReadView {
                txn: &txn,
                dbs: &inner.dbs,
            })
        })
        .await?
    }

    async fn flush(&self) -> anyhow::Result<()> {
        let (reply, receive) = oneshot::channel();
        self.send(Job::Flush(reply))?;
        receive
            .await
            .map_err(|_| anyhow::anyhow!("Blossom index writer dropped the reply"))
    }
}

#[cfg(test)]
mod tests {
    use nostr_sdk::prelude::{EventId, Keys, Timestamp};

    use super::super::tests::reference;
    use super::super::{invariants, meta, Index, IndexPolicy};
    use super::*;
    use crate::blossom::types::{AuthorRole, Ownership, Pool, ReferenceState, Sha256, WorkOrigin};

    #[tokio::test(flavor = "multi_thread")]
    async fn index_suite_on_lmdb() {
        super::super::tests::suite(|| Arc::new(LmdbIndex::open_temporary().unwrap())).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failed_operation_does_not_undo_its_batch() {
        let index = Arc::new(LmdbIndex::open_temporary().unwrap());
        let ok = index.write(Box::new(|txn| {
            txn.put(Table::Meta, b"kept", b"1")?;
            Ok(Box::new(()))
        }));
        let failing = index.write(Box::new(|txn| {
            txn.put(Table::Meta, b"undone", b"1")?;
            anyhow::bail!("injected")
        }));
        let (ok, failing) = tokio::join!(ok, failing);
        ok.unwrap();
        assert!(failing.is_err());
        let rows = index
            .read(Box::new(|txn| {
                Ok(Box::new(txn.range(Table::Meta, b"", None, 10)?))
            }))
            .await
            .unwrap();
        let rows = *rows.downcast::<Rows>().unwrap();
        assert_eq!(rows, vec![(b"kept".to_vec(), b"1".to_vec())]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn lmdb_restart_preserves_rows_cursors_and_pools() {
        let directory = tempfile::tempdir().unwrap();
        let author = Keys::generate().public_key();
        let sha = Sha256([5; 32]);
        let event = EventId::from_byte_array([6; 32]);
        let now = Timestamp::from(1_000_000);
        {
            let index = Index::new(
                Arc::new(LmdbIndex::open_lmdb(directory.path()).unwrap()),
                IndexPolicy::default(),
            );
            index
                .record(
                    vec![reference(
                        sha,
                        event,
                        author,
                        AuthorRole::Maintainer,
                        "other",
                        ReferenceState::Served,
                        1_000_000,
                    )],
                    now,
                    WorkOrigin::Live,
                )
                .await
                .unwrap();
            index
                .set_ownership(sha, Ownership::Owned { since: now }, Some(42), now)
                .await
                .unwrap();
            index
                .put_meta(meta::BACKFILL, serde_json::json!({"started_at": 7}))
                .await
                .unwrap();
            index.flush().await.unwrap();
        }
        assert!(directory.path().join(INDEX_DIR).join("data.mdb").exists());
        let index = Index::new(
            Arc::new(LmdbIndex::open_lmdb(directory.path()).unwrap()),
            IndexPolicy::default(),
        );
        let blob = index.blob(sha).await.unwrap().unwrap();
        assert_eq!(blob.charged, Some((Pool::Member, 42)));
        assert_eq!(index.refs(sha).await.unwrap().len(), 1);
        assert_eq!(index.pool_usage(Pool::Member).await.unwrap().bytes, 42);
        assert_eq!(
            index
                .meta::<serde_json::Value>(meta::BACKFILL)
                .await
                .unwrap(),
            Some(serde_json::json!({"started_at": 7}))
        );
        invariants::check(&index, now).await;
    }
}

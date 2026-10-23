//! The in-memory backend: the same ten tables as ordered maps behind one
//! mutex. Not persisted, matching `Tombstones::in_memory()`: the memory
//! relay backend loses its main database on restart, so persisted
//! references would point at nothing.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::Mutex;

use async_trait::async_trait;

use super::{BlobIndex, Erased, ReadFn, ReadTxn, Rows, Table, WriteFn, WriteTxn};

type Map = BTreeMap<Vec<u8>, Vec<u8>>;

#[derive(Debug, Default)]
struct Tables {
    tables: BTreeMap<Table, Map>,
}

impl Tables {
    fn map(&self, table: Table) -> Option<&Map> {
        self.tables.get(&table)
    }
}

fn range_of(map: Option<&Map>, start: &[u8], end: Option<&[u8]>, limit: usize) -> Rows {
    let Some(map) = map else {
        return Vec::new();
    };
    let upper = match end {
        Some(end) => Bound::Excluded(end.to_vec()),
        None => Bound::Unbounded,
    };
    if end.is_some_and(|end| end <= start) {
        return Vec::new();
    }
    map.range((Bound::Included(start.to_vec()), upper))
        .take(limit)
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

impl ReadTxn for Tables {
    fn get(&self, table: Table, key: &[u8]) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(self.map(table).and_then(|map| map.get(key).cloned()))
    }

    fn range(
        &self,
        table: Table,
        start: &[u8],
        end: Option<&[u8]>,
        limit: usize,
    ) -> anyhow::Result<Rows> {
        Ok(range_of(self.map(table), start, end, limit))
    }
}

/// A write transaction with an undo log, so a failed operation leaves the
/// tables exactly as they were.
struct MemoryTxn<'a> {
    tables: &'a mut Tables,
    undo: Vec<(Table, Vec<u8>, Option<Vec<u8>>)>,
}

impl MemoryTxn<'_> {
    fn rollback(mut self) {
        while let Some((table, key, previous)) = self.undo.pop() {
            let map = self.tables.tables.entry(table).or_default();
            match previous {
                Some(value) => map.insert(key, value),
                None => map.remove(&key),
            };
        }
    }
}

impl ReadTxn for MemoryTxn<'_> {
    fn get(&self, table: Table, key: &[u8]) -> anyhow::Result<Option<Vec<u8>>> {
        self.tables.get(table, key)
    }

    fn range(
        &self,
        table: Table,
        start: &[u8],
        end: Option<&[u8]>,
        limit: usize,
    ) -> anyhow::Result<Rows> {
        self.tables.range(table, start, end, limit)
    }
}

impl WriteTxn for MemoryTxn<'_> {
    fn put(&mut self, table: Table, key: &[u8], value: &[u8]) -> anyhow::Result<()> {
        let previous = self
            .tables
            .tables
            .entry(table)
            .or_default()
            .insert(key.to_vec(), value.to_vec());
        self.undo.push((table, key.to_vec(), previous));
        Ok(())
    }

    fn delete(&mut self, table: Table, key: &[u8]) -> anyhow::Result<bool> {
        let previous = self.tables.tables.entry(table).or_default().remove(key);
        let existed = previous.is_some();
        if existed {
            self.undo.push((table, key.to_vec(), previous));
        }
        Ok(existed)
    }
}

#[derive(Debug, Default)]
pub struct MemoryIndex {
    tables: Mutex<Tables>,
}

impl MemoryIndex {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl BlobIndex for MemoryIndex {
    async fn write(&self, mut op: WriteFn) -> anyhow::Result<Erased> {
        let mut tables = self.tables.lock().expect("memory index lock");
        let mut txn = MemoryTxn {
            tables: &mut tables,
            undo: Vec::new(),
        };
        match op(&mut txn) {
            Ok(value) => Ok(value),
            Err(error) => {
                txn.rollback();
                Err(error)
            }
        }
    }

    async fn read(&self, op: ReadFn) -> anyhow::Result<Erased> {
        let tables = self.tables.lock().expect("memory index lock");
        op(&*tables)
    }

    async fn flush(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[tokio::test]
    async fn failed_write_rolls_back() {
        let index = MemoryIndex::new();
        index
            .write(Box::new(|txn| {
                txn.put(Table::Meta, b"a", b"1")?;
                Ok(Box::new(()))
            }))
            .await
            .unwrap();
        let result = index
            .write(Box::new(|txn| {
                txn.put(Table::Meta, b"a", b"2")?;
                txn.put(Table::Meta, b"b", b"3")?;
                txn.delete(Table::Meta, b"a")?;
                anyhow::bail!("injected")
            }))
            .await;
        assert!(result.is_err());
        let rows = index
            .read(Box::new(|txn| {
                Ok(Box::new(txn.range(Table::Meta, b"", None, 10)?))
            }))
            .await
            .unwrap();
        let rows = *rows.downcast::<Rows>().unwrap();
        assert_eq!(rows, vec![(b"a".to_vec(), b"1".to_vec())]);
    }

    #[tokio::test]
    async fn index_suite_on_memory() {
        super::super::tests::suite(|| Arc::new(MemoryIndex::new())).await;
    }
}

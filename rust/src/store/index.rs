//! Immutable source records, reverse edges and schema lookups.
use super::codec::Dictionary;
use super::{Group, Row, Selection};
use crate::identifiers::IdentifierPool;
use crate::{Result, invalid};
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use std::path::Path;

pub(super) const RECORDS: TableDefinition<u32, &[u8]> = TableDefinition::new("records");
const NAMES: TableDefinition<u32, &str> = TableDefinition::new("identifiers");
const LABELS: TableDefinition<u32, &str> = TableDefinition::new("labels");
const INCOMING: TableDefinition<(u32, u32), ()> = TableDefinition::new("incoming");
pub(super) const SCHEMAS: TableDefinition<(u32, u32), ()> = TableDefinition::new("schemata");
const META: TableDefinition<&str, u32> = TableDefinition::new("entity_metadata");
const VERSION: u32 = 3;

pub struct EntityIndex {
    pub(super) db: Database,
    sealed: bool,
    pub(super) dict: Dictionary,
}

impl EntityIndex {
    pub fn create(path: &Path) -> Result<Self> {
        std::fs::File::create_new(path)?;
        let db = Database::builder().set_cache_size(16 << 20).create(path)?;
        Ok(Self {
            db,
            sealed: false,
            dict: Dictionary::default(),
        })
    }

    pub fn open(path: &Path, pool: &mut IdentifierPool) -> Result<Self> {
        let db = Database::builder().set_cache_size(16 << 20).open(path)?;
        let tx = db.begin_read()?;
        let meta = tx.open_table(META)?;
        if meta.get("version")?.map(|v| v.value()) != Some(VERSION) {
            return Err(invalid("incompatible entity index, rebuild it").into());
        }
        tx.open_table(RECORDS)?;
        tx.open_table(INCOMING)?;
        tx.open_table(SCHEMAS)?;
        let mut dict = Dictionary::default();
        for entry in tx.open_table(NAMES)?.iter()? {
            let (id, name) = entry?;
            if dict.intern(pool, name.value())? != id.value() {
                return Err(invalid("invalid identifier dictionary").into());
            }
        }
        for entry in tx.open_table(LABELS)?.iter()? {
            let (id, name) = entry?;
            if dict.labels.intern(name.value()).map_err(invalid)?.index() != id.value() as usize {
                return Err(invalid("invalid label dictionary").into());
            }
        }
        Ok(Self {
            db,
            sealed: true,
            dict,
        })
    }

    fn require_build(&self) -> Result<()> {
        if self.sealed {
            return Err(invalid("entity index is immutable").into());
        }
        Ok(())
    }

    pub fn add_batch(
        &mut self,
        pool: &mut IdentifierPool,
        records: &[(String, Vec<Row>)],
    ) -> Result<()> {
        self.require_build()?;
        let mut tx = self.db.begin_write()?;
        // Only the final transaction publishes a readable index. Its durable
        // commit also persists all prior batches.
        tx.set_durability(redb::Durability::None)?;
        {
            let mut table = tx.open_table(RECORDS)?;
            let mut incoming = tx.open_table(INCOMING)?;
            let mut schemas = tx.open_table(SCHEMAS)?;
            for (id, rows) in records {
                let source = self.dict.intern(pool, id)?;
                let (payload, kinds, targets) = self.dict.encode(pool, rows)?;
                if table.insert(source, payload.as_slice())?.is_some() {
                    return Err(invalid(&format!("duplicate source ID {id}")).into());
                }
                for target in targets {
                    incoming.insert((target, source), ())?;
                }
                for kind in kinds {
                    schemas.insert((kind, source), ())?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn finalize(&mut self, pool: &IdentifierPool) -> Result<()> {
        self.require_build()?;
        let tx = self.db.begin_write()?;
        tx.open_table(RECORDS)?;
        tx.open_table(INCOMING)?;
        tx.open_table(SCHEMAS)?;
        {
            let mut names = tx.open_table(NAMES)?;
            for i in 0..self.dict.shared.len() {
                names.insert(i as u32, self.dict.name(pool, i as u32)?)?;
            }
            let mut labels = tx.open_table(LABELS)?;
            for i in 0..self.dict.labels.len() {
                labels.insert(i as u32, self.dict.labels.resolve(i).unwrap())?;
            }
        }
        tx.open_table(META)?.insert("version", VERSION)?;
        tx.commit()?;
        self.sealed = true;
        Ok(())
    }

    pub(super) fn readable(&self) -> Result<()> {
        if !self.sealed {
            return Err(invalid("unfinished entity index").into());
        }
        Ok(())
    }

    pub fn get_many(&self, pool: &IdentifierPool, ids: &[String]) -> Result<Vec<Option<Vec<Row>>>> {
        self.readable()?;
        let tx = self.db.begin_read()?;
        let table = tx.open_table(RECORDS)?;
        ids.iter()
            .map(|id| {
                let Some(key) = self.dict.lookup(pool, id) else {
                    return Ok(None);
                };
                table
                    .get(key)?
                    .map(|v| self.dict.decode(pool, v.value(), None, &mut 0))
                    .transpose()
            })
            .collect()
    }

    pub fn scope(&self, datasets: &[String]) -> Vec<u8> {
        let mut visible = vec![0; self.dict.labels.len()];
        for name in datasets {
            if let Some(code) = self.dict.labels.lookup(name) {
                visible[code.index()] = 1;
            }
        }
        visible
    }

    /// The caller supplies canonical keys and consumes a prefix of the request.
    /// Finish the current cluster even if its records exceed the batch budget.
    pub fn read_clusters(
        &self,
        pool: &IdentifierPool,
        ids: &[String],
        selection: &Selection<'_>,
    ) -> Result<(Vec<Group>, usize)> {
        self.readable()?;
        let tx = self.db.begin_read()?;
        let table = tx.open_table(RECORDS)?;
        let mut groups = Vec::with_capacity(ids.len());
        let mut bytes = 0;
        let mut discarded = 0;
        for key in ids {
            let mut group = Vec::new();
            if let Some(first) = pool.lookup(key) {
                for member in selection.clusters.members_or_self(first) {
                    let Some(local) = self.dict.local_id(member) else {
                        continue;
                    };
                    if let Some(data) = table.get(local)? {
                        bytes += data.value().len();
                        let rows = self.dict.decode(
                            pool,
                            data.value(),
                            Some(selection),
                            &mut discarded,
                        )?;
                        group.push((self.dict.name(pool, local)?.to_owned(), rows));
                    }
                }
                group.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            }
            groups.push(group);
            if bytes >= 4 << 20 {
                break;
            }
        }
        Ok((groups, discarded))
    }

    /// A page can span multiple raw targets in a single transaction.
    pub fn owners(
        &self,
        pool: &IdentifierPool,
        targets: &[String],
        mut pos: usize,
        mut start: u32,
    ) -> Result<(usize, u32, Vec<String>)> {
        self.readable()?;
        let tx = self.db.begin_read()?;
        let table = tx.open_table(INCOMING)?;
        let mut rows = Vec::new();
        while pos < targets.len() {
            if let Some(key) = self.dict.lookup(pool, &targets[pos]) {
                for entry in table.range((key, start)..=(key, u32::MAX))? {
                    let id = entry?.0.value().1;
                    rows.push(self.dict.name(pool, id)?.to_owned());
                    if rows.len() == 512 {
                        return Ok((pos, id + 1, rows));
                    }
                }
            }
            start = 0;
            pos += 1;
        }
        Ok((pos, 0, rows))
    }

    /// Keyset pagination bounds read transactions even for very popular targets.
    pub fn page(
        &self,
        pool: &IdentifierPool,
        start: u32,
        limit: usize,
        schema: Option<&str>,
        target: Option<&str>,
    ) -> Result<Vec<(u32, String)>> {
        self.readable()?;
        let tx = self.db.begin_read()?;
        let mut rows = Vec::new();
        let mut push = |id| -> Result<()> {
            rows.push((id, self.dict.name(pool, id)?.to_owned()));
            Ok(())
        };
        if schema.is_none() && target.is_none() {
            for entry in tx.open_table(RECORDS)?.range(start..)?.take(limit) {
                push(entry?.0.value())?;
            }
        } else {
            let (table, key) = match (schema, target) {
                (Some(s), None) => (
                    SCHEMAS,
                    self.dict.labels.lookup(s).map(|id| id.index() as u32),
                ),
                (None, Some(t)) => (INCOMING, self.dict.lookup(pool, t)),
                _ => return Err(invalid("choose schema or target").into()),
            };
            if let Some(key) = key {
                for entry in tx
                    .open_table(table)?
                    .range((key, start)..=(key, u32::MAX))?
                    .take(limit)
                {
                    push(entry?.0.value().1)?;
                }
            }
        }
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_previous_codec_before_reading_records() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("v2.redb");
        let db = Database::create(&path)?;
        let tx = db.begin_write()?;
        tx.open_table(META)?.insert("version", 2)?;
        tx.commit()?;
        drop(db);
        let result = EntityIndex::open(&path, &mut IdentifierPool::default());
        assert_eq!(
            result.err().unwrap().to_string(),
            "incompatible entity index, rebuild it"
        );
        Ok(())
    }

    #[test]
    fn immutable_index_remaps_identifiers_on_reopen() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("entities.redb");
        let mut pool = IdentifierPool::default();
        let mut index = EntityIndex::create(&path)?;
        let rows: Vec<Row> = vec![(
            "parent".into(),
            "Company".into(),
            "org".into(),
            "source".into(),
            None,
            Some("".into()),
            Some("2025".into()),
            true,
            "0123456789abcdef0123456789abcdef01234567".into(),
            None,
            Some("test".into()),
            true,
        )];
        let batch = [("child".into(), rows.clone())];
        index.add_batch(&mut pool, &batch)?;
        assert!(index.get_many(&pool, &["child".into()]).is_err());
        assert!(index.add_batch(&mut pool, &batch).is_err());
        index.finalize(&pool)?;
        assert!(index.add_batch(&mut pool, &batch).is_err());
        drop(index);

        let mut fresh = IdentifierPool::default();
        fresh.intern("org").map_err(invalid)?;
        let index = EntityIndex::open(&path, &mut fresh)?;
        assert_eq!(
            index.get_many(&fresh, &["org".into(), "child".into()])?,
            vec![None, Some(rows)]
        );
        let owners = vec![(0, "child".to_owned())];
        assert_eq!(index.page(&fresh, 0, 1, None, Some("org"))?, owners);
        assert_eq!(index.page(&fresh, 0, 1, Some("Company"), None)?, owners);
        assert!(index.page(&fresh, 1, 1, None, Some("org"))?.is_empty());
        Ok(())
    }
}

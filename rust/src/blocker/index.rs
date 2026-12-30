//! Stage batches and pack the frozen posting lists and forward vectors.
use super::ranking::{Weight, category};
use super::terms::terms;
use super::{Entity, Fields, Key};
use crate::{Result, invalid};
use redb::{
    Database, MultimapTableDefinition, ReadableDatabase, ReadableMultimapTable, ReadableTable,
    ReadableTableMetadata, TableDefinition,
};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use tempfile::TempDir;

type Counters = HashMap<&'static str, u64>;

pub(super) const IDS: TableDefinition<&str, u32> = TableDefinition::new("ids");
pub(super) const DOCS: TableDefinition<u32, (&str, u32, f64)> = TableDefinition::new("docs");
pub(super) const FORWARD: TableDefinition<u32, &[u8]> = TableDefinition::new("forward");
pub(super) const POSTINGS: TableDefinition<u32, &[u8]> = TableDefinition::new("postings");
pub(super) const TERMS: TableDefinition<u64, u32> = TableDefinition::new("terms");
const INVERT: MultimapTableDefinition<u32, u32> = MultimapTableDefinition::new("invert");
// The staging database lives only for the build.
const STAGE_CACHE: usize = 64 << 20;

pub(super) fn unpack(data: &[u8]) -> impl Iterator<Item = u32> + '_ {
    data.as_chunks::<4>()
        .0
        .iter()
        .copied()
        .map(u32::from_le_bytes)
}
fn pack(ids: impl Iterator<Item = u32>) -> Vec<u8> {
    ids.flat_map(u32::to_le_bytes).collect()
}

struct Stage {
    db: Database,
    _dir: TempDir,
}

pub struct BlockerIndex {
    pub(super) db: Database,
    stage: Option<Stage>,
    pub(super) weights: Vec<Weight>,
    pub(super) schemas: HashMap<String, u32>,
    fields: Fields,
    pub(super) compatible: HashSet<(u32, u32)>,
    pub(super) stats: Counters,
}

impl BlockerIndex {
    fn new(db: Database) -> Self {
        Self {
            db,
            stage: None,
            weights: vec![],
            schemas: HashMap::new(),
            fields: Fields::new(),
            compatible: HashSet::new(),
            stats: Counters::new(),
        }
    }
    /// `cache` is the index's page cache in bytes, for the build and the
    /// searches that follow it.
    pub fn create(path: &Path, compat: &[Key], fields: Fields, cache: usize) -> Result<Self> {
        std::fs::File::create_new(path)?;
        let db = Database::builder().set_cache_size(cache).create(path)?;
        let mut index = Self::new(db);
        let dir = tempfile::tempdir_in(path.parent().unwrap_or(Path::new(".")))?;
        let db = Database::builder()
            .set_cache_size(STAGE_CACHE)
            .create(dir.path().join("stage.redb"))?;
        let tx = db.begin_write()?;
        tx.open_table(IDS)?;
        tx.open_table(TERMS)?;
        tx.open_table(DOCS)?;
        tx.open_table(FORWARD)?;
        tx.open_multimap_table(INVERT)?;
        tx.commit()?;
        for (a, b) in compat {
            for s in [a, b] {
                let next = u32::try_from(index.schemas.len())?;
                index.schemas.entry(s.clone()).or_insert(next);
            }
            index
                .compatible
                .insert((index.schemas[a], index.schemas[b]));
        }
        index.fields = fields;
        index.stage = Some(Stage { db, _dir: dir });
        Ok(index)
    }
    /// Derive an entity's distinct terms, in term order.
    pub(super) fn terms(&self, schema: &str, values: &[Key]) -> Vec<u64> {
        let mut out = Vec::new();
        if let Some(fields) = self.fields.get(schema) {
            for (prop, value) in values {
                if let Some(&kind) = fields.get(prop) {
                    terms(kind, value, &mut out);
                }
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }
    pub fn add_batch(&mut self, rows: &[Entity]) -> Result<()> {
        let stage = self
            .stage
            .as_ref()
            .ok_or_else(|| invalid("index already finalized"))?;
        let tx = stage.db.begin_write()?;
        {
            let mut ids = tx.open_table(IDS)?;
            let mut vocab = tx.open_table(TERMS)?;
            let mut docs = tx.open_table(DOCS)?;
            let mut forward = tx.open_table(FORWARD)?;
            let mut postings = tx.open_multimap_table(INVERT)?;
            let mut term_count = vocab.len()?;
            for (next, (id, schema, keys)) in (ids.len()?..).zip(rows) {
                let sid = *self
                    .schemas
                    .get(schema)
                    .ok_or_else(|| invalid("unknown schema"))?;
                let doc = u32::try_from(next)?;
                if ids.insert(id.as_str(), doc)?.is_some() {
                    return Err(invalid("duplicate entity ID").into());
                }
                docs.insert(doc, (id.as_str(), sid, 0.0))?;
                let mut terms = BTreeSet::new();
                for key in self.terms(schema, keys) {
                    let found = vocab.get(key)?.map(|x| x.value());
                    let term = match found {
                        Some(t) => t,
                        None => {
                            let t = u32::try_from(term_count)?;
                            term_count += 1;
                            vocab.insert(key, t)?;
                            t
                        }
                    };
                    terms.insert(term);
                }
                for &term in &terms {
                    postings.insert(term, doc)?;
                }
                forward.insert(doc, pack(terms.into_iter()).as_slice())?;
            }
        }
        tx.commit()?;
        Ok(())
    }
    pub fn finalize(&mut self) -> Result<()> {
        let stage = self
            .stage
            .as_ref()
            .ok_or_else(|| invalid("index already finalized"))?;
        let read = stage.db.begin_read()?;
        let docs = read.open_table(DOCS)?;
        let terms = read.open_table(TERMS)?;
        let postings = read.open_multimap_table(INVERT)?;
        let forward = read.open_table(FORWARD)?;
        let n = docs.len()?;
        let mut weights = vec![Weight::default(); terms.len()? as usize];
        let tx = self.db.begin_write()?;
        {
            let mut vocab = tx.open_table(TERMS)?;
            let mut lists = tx.open_table(POSTINGS)?;
            let mut entity = tx.open_table(DOCS)?;
            let mut lookup = tx.open_table(IDS)?;
            let mut vectors = tx.open_table(FORWARD)?;
            // Assign final IDs in term order, independently of input order.
            for (rank, entry) in terms.iter()?.enumerate() {
                let (key, old) = entry?;
                let term = u32::try_from(rank)?;
                let rows = postings.get(old.value())?;
                let df = u32::try_from(rows.len())?;
                let idf = (n as f64 / df as f64).ln();
                weights[old.value() as usize] = Weight {
                    df,
                    idf,
                    rank: term,
                    category: category(key.value()),
                };
                vocab.insert(key.value(), term)?;
                let mut bytes = Vec::with_capacity(df as usize * 4);
                for doc in rows {
                    bytes.extend(doc?.value().to_le_bytes());
                }
                lists.insert(term, bytes.as_slice())?;
            }
            for entry in docs.iter()? {
                let (doc, value) = entry?;
                let (id, sid, _) = value.value();
                let doc = doc.value();
                let raw = forward
                    .get(doc)?
                    .ok_or_else(|| invalid("missing staged record"))?;
                let mut v: Vec<_> = unpack(raw.value()).map(|i| weights[i as usize]).collect();
                v.sort_unstable_by_key(|w| w.rank);
                let mass = v.iter().map(|w| w.idf).sum::<f64>();
                entity.insert(doc, (id, sid, mass))?;
                lookup.insert(id, doc)?;
                vectors.insert(doc, pack(v.into_iter().map(|w| w.rank)).as_slice())?;
            }
        }
        let counts = [
            ("entities", n),
            ("terms", terms.len()?),
            ("postings", postings.len()?),
        ];
        tx.commit()?;
        weights.sort_unstable_by_key(|w| w.rank);
        self.stats.extend(counts);
        self.weights = weights;
        drop(read);
        self.stage = None;
        Ok(())
    }

    pub fn stats(&self) -> Result<Counters> {
        if self.stage.is_some() {
            return Err(invalid("index not finalized").into());
        }
        Ok(self.stats.clone())
    }

    pub fn ids(&self, start: u32, count: usize) -> Result<Vec<String>> {
        let tx = self.db.begin_read()?;
        let docs = tx.open_table(DOCS)?;
        docs.range(start..)?
            .take(count)
            .map(|item| Ok(item?.1.value().0.to_owned()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_existing_or_unfinished_index() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("bad.redb");
        let index = BlockerIndex::create(&path, &[], Fields::new(), STAGE_CACHE)?;
        assert!(BlockerIndex::create(&path, &[], Fields::new(), STAGE_CACHE).is_err());
        assert!(index.stats().is_err());
        Ok(())
    }
}

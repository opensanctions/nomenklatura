//! Build the frozen posting lists and forward vectors by external sort, so
//! that memory stays within a fixed buffer whatever the size of the scope.
use super::ranking::{Weight, evidence};
use super::runs::Sorter;
use super::terms::terms;
use super::{Counters, Entity, Fields, Key};
use crate::{Result, invalid};
use redb::{Database, ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub(super) const IDS: TableDefinition<&str, u32> = TableDefinition::new("ids");
/// Entity ID, schema, flags, the summed idf of the document's terms and the
/// evidence the document would share with a copy of itself.
pub(super) type Doc = (&'static str, u32, u8, f64, f64);
pub(super) const DOCS: TableDefinition<u32, Doc> = TableDefinition::new("docs");
/// The entity ID is a Wikidata item.
pub(super) const QID: u8 = 1;
/// The entity's schema is one that suggested pairs must involve.
pub(super) const IN_RANGE: u8 = 2;
/// The entity consists of external statements only.
pub(super) const EXTERNAL: u8 = 4;
/// A document's terms in term order, each with its document frequency.
pub(super) const FORWARD: TableDefinition<u32, &[u8]> = TableDefinition::new("forward");
/// The documents that carry a term, in document order.
pub(super) const POSTINGS: TableDefinition<u64, &[u8]> = TableDefinition::new("postings");

/// Postings read per query unless the index is created with another budget.
pub const DEFAULT_POSTING_BUDGET: usize = 150;

/// Memory held by the sort of postings during a build.
const SORT_BUFFER: usize = 64 << 20;

pub(super) fn unpack(data: &[u8]) -> impl Iterator<Item = u32> + '_ {
    data.as_chunks::<4>()
        .0
        .iter()
        .copied()
        .map(u32::from_le_bytes)
}

/// Read a forward vector as (term, document frequency) entries.
pub(super) fn vector(data: &[u8]) -> impl Iterator<Item = (u64, u32)> + '_ {
    data.as_chunks::<12>().0.iter().map(|entry| {
        let (term, df) = entry.split_at(8);
        (
            u64::from_le_bytes(term.try_into().unwrap()),
            u32::from_le_bytes(df.try_into().unwrap()),
        )
    })
}

pub struct BlockerIndex {
    pub(super) db: Database,
    /// Postings as (term, document), until the index is finalized.
    stage: Option<Sorter<(u64, u32)>>,
    buffer: usize,
    pub(super) scratch: PathBuf,
    pub(super) schemas: HashMap<String, u32>,
    fields: Fields,
    pub(super) compatible: HashSet<(u32, u32)>,
    /// Schemas of which a pair needs at least one; any pair if not given.
    range: Option<HashSet<u32>>,
    /// Postings a query may read, rarest terms first: a term whose list
    /// does not fit in what is left ends the search. For the queue of
    /// pairs, the longest list whose entities are paired up.
    pub(super) budget: usize,
    pub(super) entities: u64,
    pub(super) stats: Counters,
}

impl BlockerIndex {
    /// Start an index at `path`, which must not exist. `compat` lists the
    /// schema pairs that may match and `fields` selects the properties read.
    /// With a `range`, cross-referencing only pairs entities of which at
    /// least one has a schema in it. `budget` is the number of postings
    /// each search may read and the longest list the queue of pairs is
    /// made from, the main lever on cost and recall.
    /// `cache` is the index's page cache in bytes, for the build and the
    /// searches that follow it.
    pub fn create(
        path: &Path,
        compat: &[Key],
        fields: Fields,
        cache: usize,
        range: Option<&[String]>,
        budget: Option<usize>,
    ) -> Result<Self> {
        let budget = budget.unwrap_or(DEFAULT_POSTING_BUDGET);
        if budget < 1 {
            return Err(invalid("posting budget must be at least 1").into());
        }
        let mut index = Self::with_buffer(path, compat, fields, cache, SORT_BUFFER)?;
        index.budget = budget;
        index.range = range.map(|names| {
            let known = names.iter().filter_map(|s| index.schemas.get(s));
            known.copied().collect()
        });
        Ok(index)
    }

    fn with_buffer(
        path: &Path,
        compat: &[Key],
        fields: Fields,
        cache: usize,
        buffer: usize,
    ) -> Result<Self> {
        std::fs::File::create_new(path)?;
        let db = Database::builder().set_cache_size(cache).create(path)?;
        let tx = db.begin_write()?;
        tx.open_table(IDS)?;
        tx.open_table(DOCS)?;
        tx.open_table(FORWARD)?;
        tx.open_table(POSTINGS)?;
        tx.commit()?;
        let mut schemas = HashMap::new();
        let mut compatible = HashSet::new();
        for (a, b) in compat {
            for s in [a, b] {
                let next = u32::try_from(schemas.len())?;
                schemas.entry(s.clone()).or_insert(next);
            }
            compatible.insert((schemas[a], schemas[b]));
        }
        let scratch = path.parent().unwrap_or(Path::new(".")).to_owned();
        Ok(Self {
            db,
            stage: Some(Sorter::new(&scratch, buffer)),
            buffer,
            scratch,
            schemas,
            fields,
            compatible,
            range: None,
            budget: DEFAULT_POSTING_BUDGET,
            entities: 0,
            stats: Counters::new(),
        })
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

    /// Add entities under new IDs. A batch that fails leaves nothing behind.
    pub fn add_batch(&mut self, rows: &[Entity]) -> Result<()> {
        if self.stage.is_none() {
            return Err(invalid("index already finalized").into());
        }
        let mut postings = Vec::new();
        let tx = self.db.begin_write()?;
        {
            let mut ids = tx.open_table(IDS)?;
            let mut docs = tx.open_table(DOCS)?;
            for (next, (id, schema, values, external)) in (ids.len()?..).zip(rows) {
                let sid = *self
                    .schemas
                    .get(schema)
                    .ok_or_else(|| invalid("unknown schema"))?;
                let doc = u32::try_from(next)?;
                if ids.insert(id.as_str(), doc)?.is_some() {
                    return Err(invalid("duplicate entity ID").into());
                }
                let mut flags = 0;
                if is_qid(id) {
                    flags |= QID;
                }
                if self.range.as_ref().is_none_or(|range| range.contains(&sid)) {
                    flags |= IN_RANGE;
                }
                if *external {
                    flags |= EXTERNAL;
                }
                docs.insert(doc, (id.as_str(), sid, flags, 0.0, 0.0))?;
                postings.extend(self.terms(schema, values).into_iter().map(|t| (t, doc)));
            }
        }
        tx.commit()?;
        let stage = self.stage.as_mut().unwrap();
        for posting in postings {
            stage.push(posting)?;
        }
        Ok(())
    }

    /// Freeze the index. Posting lists are written in term order, then the
    /// same postings are sorted back by document to write each forward
    /// vector with the document frequencies the scores need.
    pub fn finalize(&mut self) -> Result<()> {
        let stage = self
            .stage
            .take()
            .ok_or_else(|| invalid("index already finalized"))?;
        let mut by_doc: Sorter<(u32, u64, u32)> = Sorter::new(&self.scratch, self.buffer);
        let (mut terms, mut postings) = (0u64, 0u64);
        let tx = self.db.begin_write()?;
        let n = tx.open_table(DOCS)?.len()?;
        {
            let mut lists = tx.open_table(POSTINGS)?;
            let mut list: Vec<u32> = Vec::new();
            let mut bytes = Vec::new();
            let mut merged = stage.merge()?.peekable();
            while let Some(posting) = merged.next() {
                let (term, doc) = posting?;
                list.push(doc);
                if matches!(merged.peek(), Some(Ok((next, _))) if *next == term) {
                    continue;
                }
                let df = u32::try_from(list.len())?;
                bytes.clear();
                bytes.extend(list.iter().flat_map(|doc| doc.to_le_bytes()));
                lists.insert(term, bytes.as_slice())?;
                for doc in list.drain(..) {
                    by_doc.push((doc, term, df))?;
                }
                terms += 1;
                postings += u64::from(df);
            }
        }
        {
            let mut docs = tx.open_table(DOCS)?;
            let mut forward = tx.open_table(FORWARD)?;
            let mut bytes = Vec::new();
            let mut mass = 0.0;
            let mut weights = Vec::new();
            let mut merged = by_doc.merge()?.peekable();
            while let Some(entry) = merged.next() {
                let (doc, term, df) = entry?;
                bytes.extend(term.to_le_bytes());
                bytes.extend(df.to_le_bytes());
                let weight = Weight::new(n, term, df);
                mass += weight.idf;
                weights.push(weight);
                if matches!(merged.peek(), Some(Ok((next, _, _))) if *next == doc) {
                    continue;
                }
                forward.insert(doc, bytes.as_slice())?;
                let (id, sid, flags) = {
                    let row = docs.get(doc)?.ok_or_else(|| invalid("missing entity"))?;
                    let (id, sid, flags, ..) = row.value();
                    (id.to_owned(), sid, flags)
                };
                let own = evidence(&mut weights);
                docs.insert(doc, (id.as_str(), sid, flags, mass, own))?;
                bytes.clear();
                weights.clear();
                mass = 0.0;
            }
        }
        tx.commit()?;
        self.entities = n;
        self.stats
            .extend([("entities", n), ("terms", terms), ("postings", postings)]);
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

/// Tell a Wikidata item by its ID, as `rigour.ids.wikidata.is_qid` does.
fn is_qid(id: &str) -> bool {
    id.strip_prefix('Q')
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// How much a shared term says: less the more documents carry it.
pub(super) fn idf(entities: u64, df: u32) -> f64 {
    (entities as f64 / f64::from(df)).ln()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocker::Kind;

    #[test]
    fn reject_existing_or_unfinished_index() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("bad.redb");
        let index = BlockerIndex::create(&path, &[], Fields::new(), 64 << 20, None, None)?;
        assert!(BlockerIndex::create(&path, &[], Fields::new(), 64 << 20, None, None).is_err());
        assert!(index.stats().is_err());
        Ok(())
    }

    type Tables = (
        Vec<(String, u32)>,
        Vec<(u32, String, u32, u8, u64, u64)>,
        Vec<(u32, Vec<u8>)>,
        Vec<(u64, Vec<u8>)>,
    );

    fn tables(index: &BlockerIndex) -> Result<Tables> {
        let tx = index.db.begin_read()?;
        let mut ids = Vec::new();
        for row in tx.open_table(IDS)?.iter()? {
            let (key, doc) = row?;
            ids.push((key.value().to_owned(), doc.value()));
        }
        let mut docs = Vec::new();
        for row in tx.open_table(DOCS)?.iter()? {
            let (doc, value) = row?;
            let (id, schema, flags, mass, own) = value.value();
            let (mass, own) = (mass.to_bits(), own.to_bits());
            docs.push((doc.value(), id.to_owned(), schema, flags, mass, own));
        }
        let mut forward = Vec::new();
        for row in tx.open_table(FORWARD)?.iter()? {
            let (doc, value) = row?;
            forward.push((doc.value(), value.value().to_vec()));
        }
        let mut postings = Vec::new();
        for row in tx.open_table(POSTINGS)?.iter()? {
            let (term, value) = row?;
            postings.push((term.value(), value.value().to_vec()));
        }
        Ok((ids, docs, forward, postings))
    }

    #[test]
    fn index_does_not_depend_on_the_sort_buffer_or_the_batch_size() -> Result<()> {
        let given = ["anna", "boris", "chen", "dalia", "emeka", "farid", "greta"];
        let family = ["novak", "okafor", "petrov", "quispe", "rossi"];
        let rows: Vec<Entity> = (0..300usize)
            .map(|i| {
                let name = format!("{} {}", given[i % 7], family[(i / 7) % 5]);
                let born = format!("19{:02}-01-{:02}", i % 60, 1 + i % 28);
                let values = vec![("name".into(), name), ("born".into(), born)];
                (format!("e{i:03}"), "Person".into(), values, false)
            })
            .collect();
        let props = [
            ("name".to_owned(), Kind::Name),
            ("born".to_owned(), Kind::Date),
        ];
        let fields = Fields::from([("Person".to_owned(), props.into())]);
        let compat = [("Person".to_owned(), "Person".to_owned())];
        let dir = tempfile::tempdir()?;
        let mut built = Vec::new();
        for (n, (buffer, batch)) in [
            (SORT_BUFFER, 300),
            (16 * 50, 300),
            (16 * 50, 7),
            (16 * 300, 1),
        ]
        .into_iter()
        .enumerate()
        {
            let path = dir.path().join(format!("{n}.redb"));
            let mut index =
                BlockerIndex::with_buffer(&path, &compat, fields.clone(), 64 << 20, buffer)?;
            for batch in rows.chunks(batch) {
                index.add_batch(batch)?;
            }
            index.finalize()?;
            assert_eq!(index.stats()?["entities"], 300);
            assert!(index.stats()?["postings"] > 2000);
            built.push(tables(&index)?);
        }
        assert!(built.iter().all(|tables| *tables == built[0]));
        // Nothing but the index is left on disk.
        assert_eq!(std::fs::read_dir(dir.path())?.count(), 4);
        Ok(())
    }
}

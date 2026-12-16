//! Frozen rare-first retrieval. The build database is discarded on completion.
use redb::{
    Database, MultimapTableDefinition, ReadableDatabase, ReadableMultimapTable, ReadableTable,
    ReadableTableMetadata, TableDefinition,
};
use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{Error, ErrorKind};
use std::path::Path;
use tempfile::TempDir;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub type Key = (String, String);
pub type Entity = (String, String, Vec<Key>);
pub type Matches = Vec<(String, f64)>;
type Counters = HashMap<&'static str, u64>;

const IDS: TableDefinition<&str, u32> = TableDefinition::new("ids");
const POSTING_BUDGET: usize = 100;
const MAX_NEIGHBOURS: usize = 50;
const DOCS: TableDefinition<u32, (&str, u32, f64)> = TableDefinition::new("docs");
const FORWARD: TableDefinition<u32, &[u8]> = TableDefinition::new("forward");
const POSTINGS: TableDefinition<u32, &[u8]> = TableDefinition::new("postings");
const TERMS: TableDefinition<(&str, &str), u32> = TableDefinition::new("terms");
const INVERT: MultimapTableDefinition<u32, u32> = MultimapTableDefinition::new("invert");

fn invalid(msg: &str) -> Error {
    Error::new(ErrorKind::InvalidData, msg)
}
fn unpack(data: &[u8]) -> impl Iterator<Item = u32> + '_ {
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

/// Discount repeated evidence within each category and lightly normalize
/// for record length. Only the ER matcher produces a confidence score.
fn score(common: f64, product: f64, hits: &mut [Weight]) -> f64 {
    hits.sort_unstable_by(|a, b| b.idf.total_cmp(&a.idf));
    let mut counts = [0_u32; 8];
    let mut evidence = 0.0;
    for hit in hits {
        let count = &mut counts[hit.category as usize];
        *count += 1;
        evidence += hit.idf / f64::from(*count);
    }
    let cosine = common / product.sqrt();
    (evidence * cosine.sqrt().sqrt() * 1e12).round() / 1e12
}

fn category(field: &str) -> u8 {
    match field {
        "name" | "np" | "sy" => 0,
        "identifier" => 1,
        "date" => 2,
        "address" => 3,
        "country" => 4,
        "phone" => 5,
        "email" => 6,
        _ => 7, // generic words
    }
}

#[derive(Default, Clone, Copy)]
struct Weight {
    category: u8,
    df: u32,
    idf: f64,
    rank: u32,
}

pub struct BlockerIndex {
    db: Database,
    stage: Option<Stage>,
    weights: Vec<Weight>,
    schemas: HashMap<String, u32>,
    compatible: HashSet<(u32, u32)>,
    stats: Counters,
}

impl BlockerIndex {
    fn new(db: Database) -> Self {
        Self {
            db,
            stage: None,
            weights: vec![],
            schemas: HashMap::new(),
            compatible: HashSet::new(),
            stats: Counters::new(),
        }
    }
    pub fn create(path: &Path, compat: &[Key]) -> Result<Self> {
        std::fs::File::create_new(path)?;
        let mut builder = Database::builder();
        builder.set_cache_size(64 << 20);
        let mut index = Self::new(builder.create(path)?);
        let dir = tempfile::tempdir_in(path.parent().unwrap_or(Path::new(".")))?;
        let db = builder.create(dir.path().join("stage.redb"))?;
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
        index.stage = Some(Stage { db, _dir: dir });
        Ok(index)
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
                for (field, token) in keys {
                    let key = (token.as_str(), field.as_str());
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
            // Assign final IDs in lexical token order, independently of input order.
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
                    category: category(key.value().1),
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
    /// Keep only the best unordered pairs across both directed shortlists.
    /// The intersection and both masses use lexical term order, so reciprocal
    /// hits have the same score. Once evicted, a pair cannot re-enter the top K.
    pub fn top_pairs(&mut self, max_pairs: usize) -> Result<Vec<(String, String, f64)>> {
        if max_pairs == 0 {
            return Ok(vec![]);
        }
        let count = self.stats()?["entities"];
        let mut best = BTreeSet::new();
        for start in (0..count).step_by(512) {
            let queries: Vec<Entity> = self
                .ids(u32::try_from(start)?, 512)?
                .into_iter()
                .map(|id| (id, String::new(), vec![]))
                .collect();
            let lists = self.search(&queries, true)?;
            for ((source, _, _), matches) in queries.into_iter().zip(lists) {
                for (target, score) in matches {
                    // Nonnegative finite scores sort in the same order as their bits.
                    let rank = Reverse(score.to_bits());
                    let (left, right) = if source > target {
                        (&source, &target)
                    } else {
                        (&target, &source)
                    };
                    if best.len() == max_pairs
                        && best
                            .last()
                            .is_some_and(|(r, a, b)| (rank, left, right) >= (*r, a, b))
                    {
                        continue;
                    }
                    best.insert((rank, left.clone(), right.clone()));
                    if best.len() > max_pairs {
                        best.pop_last();
                    }
                }
            }
        }
        Ok(best
            .into_iter()
            .map(|(Reverse(bits), a, b)| (a, b, f64::from_bits(bits)))
            .collect())
    }

    pub fn search_batch(&mut self, subjects: &[Entity]) -> Result<Vec<Matches>> {
        self.search(subjects, false)
    }

    fn search(&mut self, queries: &[Entity], internal: bool) -> Result<Vec<Matches>> {
        let tx = self.db.begin_read()?;
        let vocab = tx.open_table(TERMS)?;
        let docs = tx.open_table(DOCS)?;
        let postings = tx.open_table(POSTINGS)?;
        let forward = tx.open_table(FORWARD)?;
        let ids = tx.open_table(IDS)?;
        let mut output = Vec::with_capacity(queries.len());
        let mut reads = 0;
        let mut lookups = 0;
        let mut hits = Vec::new();
        for (id, schema, keys) in queries {
            let mut terms = Vec::new();
            let sid = if internal {
                let doc = ids
                    .get(id.as_str())?
                    .ok_or_else(|| invalid("unknown entity"))?
                    .value();
                terms.extend(unpack(
                    forward
                        .get(doc)?
                        .ok_or_else(|| invalid("missing vector"))?
                        .value(),
                ));
                docs.get(doc)?
                    .ok_or_else(|| invalid("missing entity"))?
                    .value()
                    .1
            } else {
                for (field, token) in keys {
                    if let Some(value) = vocab.get((token.as_str(), field.as_str()))? {
                        terms.push(value.value());
                    }
                }
                terms.sort_unstable();
                terms.dedup();
                *self
                    .schemas
                    .get(schema)
                    .ok_or_else(|| invalid("unknown schema"))?
            };
            let mass = terms
                .iter()
                .map(|&i| self.weights[i as usize].idf)
                .sum::<f64>();
            let mut results = vec![];
            if mass > 0.0 {
                let mut order = terms.clone();
                order.sort_unstable_by_key(|&i| (self.weights[i as usize].df, i));
                let mut left = POSTING_BUDGET;
                let mut candidates = HashSet::new();
                for term in order {
                    let df = self.weights[term as usize].df as usize;
                    if df > left {
                        break;
                    }
                    left -= df;
                    reads += df as u64;
                    let raw = postings
                        .get(term)?
                        .ok_or_else(|| invalid("missing postings"))?;
                    candidates.extend(unpack(raw.value()));
                }
                for doc in candidates {
                    let data = docs.get(doc)?.ok_or_else(|| invalid("missing entity"))?;
                    let (target, other, norm) = data.value();
                    if target == id || !self.compatible.contains(&(sid, other)) || norm == 0.0 {
                        continue;
                    }
                    lookups += 1;
                    let vector = forward.get(doc)?.ok_or_else(|| invalid("missing vector"))?;
                    hits.clear();
                    let mut common = 0.0;
                    let mut query = terms.iter().copied().peekable();
                    for t in unpack(vector.value()) {
                        while query.peek().is_some_and(|&q| q < t) {
                            query.next();
                        }
                        if query.peek() == Some(&t) {
                            let weight = self.weights[t as usize];
                            common += weight.idf;
                            hits.push(weight);
                            query.next();
                        }
                        if query.peek().is_none() {
                            break;
                        }
                    }
                    let score = score(common, mass * norm, &mut hits);
                    results.push((target.to_owned(), score));
                }
                results.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
                results.truncate(MAX_NEIGHBOURS);
            }
            output.push(results);
        }
        *self.stats.entry("reads").or_default() += reads;
        *self.stats.entry("lookups").or_default() += lookups;
        *self.stats.entry("queries").or_default() += queries.len() as u64;
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn row(id: &str, terms: &[&str]) -> Entity {
        (
            id.into(),
            "Person".into(),
            terms.iter().map(|t| ("np".into(), t.to_string())).collect(),
        )
    }

    #[test]
    fn bounded_lists_score_unopened_terms() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.redb");
        let mut index = BlockerIndex::create(&path, &[("Person".into(), "Person".into())])?;
        index.add_batch(&[row("z", &["rare", "rare", "common"]), row("a", &["rare"])])?;
        // A failed batch must not leave the first row behind.
        assert!(
            index
                .add_batch(&[row("b", &["common"]), row("a", &[])])
                .is_err()
        );
        let background: Vec<_> = (0..99)
            .map(|i| row(&format!("b{i}"), &["common"]))
            .collect();
        index.add_batch(&background)?;
        index.finalize()?;
        assert_eq!(index.stats()?["postings"], 102);
        assert!(index.add_batch(&[]).is_err());
        let matches = index.search_batch(&[row("m", &["common", "rare", "absent"])])?;
        assert_eq!(matches[0][0].0, "z");
        assert_eq!(matches[0][1].0, "a");
        assert!(matches[0][1].1 < matches[0][0].1);
        assert_eq!(index.stats()?["reads"], 2);
        assert_eq!(index.stats()?["lookups"], 2);
        Ok(())
    }

    #[test]
    fn reject_existing_or_unfinished_index() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("bad.redb");
        let index = BlockerIndex::create(&path, &[])?;
        assert!(BlockerIndex::create(&path, &[]).is_err());
        assert!(index.stats().is_err());
        Ok(())
    }
}

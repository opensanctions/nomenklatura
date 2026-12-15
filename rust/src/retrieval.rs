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
const SCHEMA: TableDefinition<&str, u32> = TableDefinition::new("schema");
const COMPAT: TableDefinition<(u32, u32), u8> = TableDefinition::new("compat");
const VOCAB: TableDefinition<(&str, &str), (u32, u32, f64)> = TableDefinition::new("vocab");
const META: TableDefinition<&str, u64> = TableDefinition::new("meta");
const DOCS: TableDefinition<u32, (&str, u32, f64)> = TableDefinition::new("docs");
const FORWARD: TableDefinition<u32, &[u8]> = TableDefinition::new("forward");
const POSTINGS: TableDefinition<u32, &[u8]> = TableDefinition::new("postings");
const TERMS: TableDefinition<(&str, &str), u32> = TableDefinition::new("terms");
const INVERT: MultimapTableDefinition<u32, u32> = MultimapTableDefinition::new("invert");
const VERSION: u64 = 1;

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

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Ranking {
    Cosine,
    Idf,
    Saturated,
    Normalized,
}

impl Ranking {
    pub fn parse(name: &str) -> Result<Self> {
        match name {
            "cosine" => Ok(Self::Cosine),
            "idf" => Ok(Self::Idf),
            "saturated" => Ok(Self::Saturated),
            "normalized" => Ok(Self::Normalized),
            _ => Err(invalid("unknown blocker ranking").into()),
        }
    }

    fn score(self, common: f64, product: f64, hits: &mut [Weight]) -> f64 {
        let cosine = common / product.sqrt();
        let value = match self {
            Self::Cosine => cosine,
            Self::Idf => common,
            Self::Saturated | Self::Normalized => {
                // Global descending order also visits each category in IDF order.
                hits.sort_unstable_by(|a, b| b.idf.total_cmp(&a.idf));
                let mut counts = [0_u32; 8];
                let mut evidence = 0.0;
                for hit in hits {
                    let count = &mut counts[hit.category as usize];
                    *count += 1;
                    evidence += hit.idf / f64::from(*count);
                }
                if self == Self::Normalized {
                    evidence * cosine.sqrt().sqrt()
                } else {
                    evidence
                }
            }
        };
        (value * 1e12).round() / 1e12
    }
}

// Derived from the vocabulary on both build and reopen, without a format change.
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
    memory: Option<Vec<Vec<u8>>>,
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
            memory: None,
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
            let mut vocab = tx.open_table(VOCAB)?;
            let mut lists = tx.open_table(POSTINGS)?;
            let mut entity = tx.open_table(DOCS)?;
            let mut lookup = tx.open_table(IDS)?;
            let mut vectors = tx.open_table(FORWARD)?;
            let mut schema = tx.open_table(SCHEMA)?;
            let mut compat = tx.open_table(COMPAT)?;
            for (name, &i) in &self.schemas {
                schema.insert(name.as_str(), i)?;
            }
            for &pair in &self.compatible {
                compat.insert(pair, 1)?;
            }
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
                vocab.insert(key.value(), (term, df, idf))?;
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
            let mut meta = tx.open_table(META)?;
            meta.insert("version", VERSION)?;
            meta.insert("entities", n)?;
            meta.insert("terms", terms.len()?)?;
            meta.insert("postings", postings.len()?)?;
        }
        tx.commit()?;
        weights.sort_unstable_by_key(|w| w.rank);
        self.weights = weights;
        drop(read);
        self.stage = None;
        Ok(())
    }

    pub fn open(path: &Path, cache_mb: usize, memory: bool) -> Result<Self> {
        let mut builder = Database::builder();
        builder.set_cache_size(
            cache_mb
                .checked_mul(1 << 20)
                .ok_or_else(|| invalid("cache overflow"))?,
        );
        let db = builder.open(path)?;
        let tx = db.begin_read()?;
        let meta = tx.open_table(META)?;
        if meta.get("version")?.map(|v| v.value()) != Some(VERSION) {
            return Err(invalid("incompatible index").into());
        }
        let mut idx = Self::new(db);
        for item in tx.open_table(SCHEMA)?.iter()? {
            let (s, i) = item?;
            idx.schemas.insert(s.value().to_owned(), i.value());
        }
        for item in tx.open_table(COMPAT)?.iter()? {
            idx.compatible.insert(item?.0.value());
        }
        for item in tx.open_table(VOCAB)?.iter()? {
            let (key, value) = item?;
            let (rank, df, idf) = value.value();
            if rank as usize != idx.weights.len() {
                return Err(invalid("bad vocabulary").into());
            }
            idx.weights.push(Weight {
                rank,
                df,
                idf,
                category: category(key.value().1),
            });
        }
        if memory {
            let mut vectors = Vec::new();
            for entry in tx.open_table(FORWARD)?.iter()? {
                vectors.push(entry?.1.value().to_vec());
            }
            idx.memory = Some(vectors);
        }
        Ok(idx)
    }

    pub fn stats(&self) -> Result<Counters> {
        let mut result = self.stats.clone();
        let tx = self.db.begin_read()?;
        let meta = tx.open_table(META)?;
        for k in ["entities", "terms", "postings"] {
            result.insert(
                k,
                meta.get(k)?
                    .ok_or_else(|| invalid("missing metadata"))?
                    .value(),
            );
        }
        Ok(result)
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
    pub fn top_pairs(
        &mut self,
        max_pairs: usize,
        budget: usize,
        limit: usize,
        ranking: Ranking,
    ) -> Result<Vec<(String, String, f64)>> {
        if max_pairs == 0 || budget == 0 || limit == 0 {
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
            let lists = self.search(&queries, true, budget, limit, ranking)?;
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

    pub fn search(
        &mut self,
        queries: &[Entity],
        internal: bool,
        budget: usize,
        limit: usize,
        ranking: Ranking,
    ) -> Result<Vec<Matches>> {
        let tx = self.db.begin_read()?;
        let vocab = tx.open_table(VOCAB)?;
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
                        terms.push(value.value().0);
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
            if mass > 0.0 && limit > 0 {
                let mut order = terms.clone();
                order.sort_unstable_by_key(|&i| (self.weights[i as usize].df, i));
                let mut left = budget;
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
                    let disk;
                    let raw = if let Some(v) = &self.memory {
                        v[doc as usize].as_slice()
                    } else {
                        disk = forward.get(doc)?.ok_or_else(|| invalid("missing vector"))?;
                        disk.value()
                    };
                    hits.clear();
                    let mut common = 0.0;
                    let mut query = terms.iter().copied().peekable();
                    for t in unpack(raw) {
                        while query.peek().is_some_and(|&q| q < t) {
                            query.next();
                        }
                        if query.peek() == Some(&t) {
                            let weight = self.weights[t as usize];
                            common += weight.idf;
                            if matches!(ranking, Ranking::Saturated | Ranking::Normalized) {
                                hits.push(weight);
                            }
                            query.next();
                        }
                        if query.peek().is_none() {
                            break;
                        }
                    }
                    let score = ranking.score(common, mass * norm, &mut hits);
                    results.push((target.to_owned(), score));
                }
                results.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
                results.truncate(limit);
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
        index.add_batch(&[
            row("b", &["common"]),
            row("c", &["common"]),
            row("d", &["other"]),
        ])?;
        index.finalize()?;
        assert_eq!(index.stats()?["postings"], 6);
        assert!(index.add_batch(&[]).is_err());
        drop(index);
        for in_memory in [false, true] {
            let mut reader = BlockerIndex::open(&path, 64, in_memory)?;
            let q = row("m", &["common", "rare", "absent"]);
            assert!(
                reader.search(std::slice::from_ref(&q), false, 1, 50, Ranking::Cosine)?[0]
                    .is_empty()
            );
            let matches = reader.search(&[q], false, 2, 50, Ranking::Cosine)?;
            assert_eq!(matches[0][0], ("z".to_owned(), 1.0));
            assert_eq!(matches[0][1].0, "a");
            assert!(matches[0][1].1 < 1.0);
            assert_eq!(reader.stats()?["reads"], 2);
            assert_eq!(reader.stats()?["lookups"], 2);
        }
        Ok(())
    }

    #[test]
    fn reject_interrupted_and_incompatible_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("bad.redb");
        let index = BlockerIndex::create(&path, &[])?;
        assert!(BlockerIndex::create(&path, &[]).is_err());
        drop(index);
        assert!(BlockerIndex::open(&path, 64, false).is_err());
        let db = Database::open(&path)?;
        let tx = db.begin_write()?;
        tx.open_table(META)?.insert("version", VERSION + 1)?;
        tx.commit()?;
        drop(db);
        assert!(BlockerIndex::open(&path, 64, false).is_err());
        Ok(())
    }
}

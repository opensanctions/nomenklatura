//! Rare-first candidate retrieval and bounded selection of unordered pairs.
use super::index::{DOCS, FORWARD, IDS, POSTINGS, TERMS, unpack};
use super::ranking::score;
use super::{BlockerIndex, Entity, Matches};
use crate::{Result, invalid};
use redb::{ReadableDatabase, ReadableTable};
use std::cmp::Reverse;
use std::collections::{BTreeSet, HashSet};

const POSTING_BUDGET: usize = 100;
const MAX_NEIGHBOURS: usize = 50;

impl BlockerIndex {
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
                for term in self.terms(schema, keys) {
                    if let Some(value) = vocab.get(term)? {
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
    use crate::blocker::{Fields, Kind};

    fn row(id: &str, codes: &[&str]) -> Entity {
        (
            id.into(),
            "Person".into(),
            codes
                .iter()
                .map(|c| ("code".into(), c.to_string()))
                .collect(),
        )
    }

    fn fields() -> Fields {
        let props = [("code".to_owned(), Kind::Identifier)];
        Fields::from([("Person".to_owned(), props.into())])
    }

    #[test]
    fn bounded_lists_score_unopened_terms() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("test.redb");
        let mut index = BlockerIndex::create(
            &path,
            &[("Person".into(), "Person".into())],
            fields(),
            64 << 20,
        )?;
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
}

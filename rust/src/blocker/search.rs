//! Rare-first candidate retrieval and bounded selection of unordered pairs.
use super::index::{DOCS, FORWARD, IDS, POSTINGS, idf, unpack, vector};
use super::ranking::{Weight, category, score};
use super::{BlockerIndex, Entity, Matches};
use crate::{Result, invalid};
use redb::{ReadableDatabase, ReadableTable};
use std::cmp::Reverse;
use std::collections::{BTreeSet, HashSet};

const MAX_NEIGHBOURS: usize = 50;

impl BlockerIndex {
    /// Keep only the best unordered pairs across both directed shortlists.
    /// The intersection and both masses use term order, so reciprocal
    /// hits have the same score. Once evicted, a pair cannot re-enter the top K.
    pub fn top_pairs(&mut self, max_pairs: usize) -> Result<Vec<(String, String, f64)>> {
        if max_pairs == 0 {
            return Ok(vec![]);
        }
        self.stats()?;
        let count = self.entities;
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
        let docs = tx.open_table(DOCS)?;
        let postings = tx.open_table(POSTINGS)?;
        let forward = tx.open_table(FORWARD)?;
        let ids = tx.open_table(IDS)?;
        let mut output = Vec::with_capacity(queries.len());
        let mut reads = 0;
        let mut lookups = 0;
        let mut hits = Vec::new();
        for (id, schema, keys) in queries {
            let weigh = |term: u64, df: u32| {
                let weight = Weight {
                    category: category(term),
                    df,
                    idf: idf(self.entities, df),
                };
                (term, weight)
            };
            let mut terms: Vec<(u64, Weight)> = Vec::new();
            let sid = if internal {
                let doc = ids
                    .get(id.as_str())?
                    .ok_or_else(|| invalid("unknown entity"))?
                    .value();
                // A document without terms has no vector.
                if let Some(raw) = forward.get(doc)? {
                    terms.extend(vector(raw.value()).map(|(term, df)| weigh(term, df)));
                }
                docs.get(doc)?
                    .ok_or_else(|| invalid("missing entity"))?
                    .value()
                    .1
            } else {
                // A query is not in the index, so the length of each
                // posting list stands in for the stored frequency.
                for term in self.terms(schema, keys) {
                    if let Some(list) = postings.get(term)? {
                        terms.push(weigh(term, u32::try_from(list.value().len() / 4)?));
                    }
                }
                *self
                    .schemas
                    .get(schema)
                    .ok_or_else(|| invalid("unknown schema"))?
            };
            let mass = terms.iter().map(|(_, w)| w.idf).sum::<f64>();
            let mut results = vec![];
            if mass > 0.0 {
                let mut order: Vec<(u32, u64)> = terms.iter().map(|(t, w)| (w.df, *t)).collect();
                order.sort_unstable();
                let mut left = self.budget;
                let mut candidates = HashSet::new();
                for (df, term) in order {
                    let df = df as usize;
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
                    let other = forward.get(doc)?.ok_or_else(|| invalid("missing vector"))?;
                    hits.clear();
                    let mut common = 0.0;
                    let mut query = terms.iter().copied().peekable();
                    for (t, _) in vector(other.value()) {
                        while query.peek().is_some_and(|&(q, _)| q < t) {
                            query.next();
                        }
                        if let Some((_, weight)) = query.next_if(|&(q, _)| q == t) {
                            common += weight.idf;
                            hits.push(weight);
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
        let compat = [("Person".to_owned(), "Person".to_owned())];
        // "rare" has 2 postings and "common" 21: (budget, postings read, found).
        for (budget, reads, found) in [(2, 2, 2), (22, 2, 2), (23, 23, 22), (1, 0, 0)] {
            let path = dir.path().join(format!("{budget}.redb"));
            let mut index = BlockerIndex::create(&path, &compat, fields(), 64 << 20, Some(budget))?;
            index.add_batch(&[row("z", &["rare", "rare", "common"]), row("a", &["rare"])])?;
            // A failed batch must not leave the first row behind.
            let failing = [row("b", &["common"]), row("a", &[])];
            assert!(index.add_batch(&failing).is_err());
            let background: Vec<_> = (0..20)
                .map(|i| row(&format!("b{i}"), &["common"]))
                .collect();
            index.add_batch(&background)?;
            index.finalize()?;
            assert_eq!(index.stats()?["postings"], 23);
            assert!(index.add_batch(&[]).is_err());
            let query = row("m", &["common", "rare", "absent"]);
            let matches = &index.search_batch(&[query])?[0];
            assert_eq!(matches.len(), found, "budget {budget}");
            assert_eq!(index.stats()?["reads"], reads, "budget {budget}");
            assert_eq!(index.stats()?["lookups"], found as u64);
            if found > 0 {
                assert_eq!(matches[0].0, "z");
                assert_eq!(matches[1].0, "a");
                assert!(matches[1].1 < matches[0].1);
            }
        }
        let path = dir.path().join("none.redb");
        assert!(BlockerIndex::create(&path, &compat, fields(), 64 << 20, Some(0)).is_err());
        Ok(())
    }
}

//! Rare-first retrieval of a shortlist of candidates for one entity.
use super::index::{DOCS, Doc, FORWARD, POSTINGS, unpack, vector};
use super::ranking::{Weight, score};
use super::{BlockerIndex, Entity, Matches};
use crate::{Result, invalid};
use redb::{ReadOnlyTable, ReadableDatabase, ReadableTable};
use std::collections::HashSet;

/// The most candidates a search returns for one subject, unless it is told
/// otherwise.
pub const DEFAULT_MAX_CANDIDATES: usize = 50;

struct Tables {
    docs: ReadOnlyTable<u32, Doc>,
    forward: ReadOnlyTable<u32, &'static [u8]>,
    postings: ReadOnlyTable<u64, &'static [u8]>,
}

impl Tables {
    fn id(&self, doc: u32) -> Result<String> {
        let row = self.docs.get(doc)?;
        let row = row.ok_or_else(|| invalid("missing entity"))?;
        Ok(row.value().0.to_owned())
    }
}

#[derive(Default)]
struct Work {
    reads: u64,
    lookups: u64,
    queries: u64,
}

/// Keep the `limit` best-scored items. Items that tie across the cut are
/// told apart by `key`, so the choice does not depend on the order in which
/// entities were added.
fn cut<T: Copy + Ord, K: Ord>(
    items: &mut Vec<(f64, T)>,
    limit: usize,
    mut key: impl FnMut(T) -> Result<K>,
) -> Result<()> {
    items.sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    items.dedup();
    if items.len() <= limit {
        return Ok(());
    }
    let edge = items[limit].0;
    let start = items.partition_point(|item| item.0 > edge);
    let end = items.partition_point(|item| item.0 >= edge);
    let mut tied = Vec::with_capacity(end - start);
    for &(_, item) in &items[start..end] {
        tied.push((key(item)?, item));
    }
    tied.sort_unstable();
    items.truncate(start);
    items.extend(
        tied.iter()
            .take(limit - start)
            .map(|(_, item)| (edge, *item)),
    );
    Ok(())
}

impl BlockerIndex {
    /// Shortlist the indexed entities that share rare terms with each
    /// subject, which need not be in the index itself. `limit` is the most
    /// candidates returned for one subject.
    pub fn search_batch(
        &mut self,
        subjects: &[Entity],
        limit: Option<usize>,
    ) -> Result<Vec<Matches>> {
        let limit = limit.unwrap_or(DEFAULT_MAX_CANDIDATES);
        if limit < 1 {
            return Err(invalid("max candidates must be at least 1").into());
        }
        self.stats()?;
        let tables = self.tables()?;
        let mut work = Work::default();
        let mut output = Vec::with_capacity(subjects.len());
        for (id, schema, values, _) in subjects {
            let sid = *self
                .schemas
                .get(schema)
                .ok_or_else(|| invalid("unknown schema"))?;
            // A subject is not in the index, so the length of each posting
            // list stands in for the stored document frequency.
            let mut terms = Vec::new();
            for term in self.terms(schema, values) {
                if let Some(list) = tables.postings.get(term)? {
                    terms.push(self.weigh(term, u32::try_from(list.value().len() / 4)?));
                }
            }
            let found = self.neighbours(&tables, &mut work, id, sid, &terms, limit)?;
            let mut matches = Vec::with_capacity(found.len());
            for (score, doc) in found {
                matches.push((tables.id(doc)?, score));
            }
            matches.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            output.push(matches);
        }
        self.count(work);
        Ok(output)
    }

    fn tables(&self) -> Result<Tables> {
        let tx = self.db.begin_read()?;
        Ok(Tables {
            docs: tx.open_table(DOCS)?,
            forward: tx.open_table(FORWARD)?,
            postings: tx.open_table(POSTINGS)?,
        })
    }

    fn weigh(&self, term: u64, df: u32) -> (u64, Weight) {
        (term, Weight::new(self.entities, term, df))
    }

    fn count(&mut self, work: Work) {
        *self.stats.entry("reads").or_default() += work.reads;
        *self.stats.entry("lookups").or_default() += work.lookups;
        *self.stats.entry("queries").or_default() += work.queries;
    }

    /// Find and score the entities reachable from a query's rarest terms,
    /// given in term order.
    fn neighbours(
        &self,
        tables: &Tables,
        work: &mut Work,
        id: &str,
        schema: u32,
        terms: &[(u64, Weight)],
        limit: usize,
    ) -> Result<Vec<(f64, u32)>> {
        work.queries += 1;
        let mut results = vec![];
        let mass = terms.iter().map(|(_, w)| w.idf).sum::<f64>();
        if mass <= 0.0 {
            return Ok(results);
        }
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
            work.reads += df as u64;
            let raw = tables.postings.get(term)?;
            let raw = raw.ok_or_else(|| invalid("missing postings"))?;
            candidates.extend(unpack(raw.value()));
        }
        let mut hits = Vec::new();
        for doc in candidates {
            let row = tables.docs.get(doc)?;
            let row = row.ok_or_else(|| invalid("missing entity"))?;
            let (target, other, _, norm, _) = row.value();
            if target == id || !self.compatible.contains(&(schema, other)) || norm == 0.0 {
                continue;
            }
            work.lookups += 1;
            let theirs = tables.forward.get(doc)?;
            let theirs = theirs.ok_or_else(|| invalid("missing vector"))?;
            hits.clear();
            let mut common = 0.0;
            let mut query = terms.iter().copied().peekable();
            for (t, _) in vector(theirs.value()) {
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
            results.push((score(common, mass * norm, &mut hits), doc));
        }
        cut(&mut results, limit, |doc| tables.id(doc))?;
        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocker::{Fields, Kind};

    fn row(id: &str, schema: &str, codes: &[&str]) -> Entity {
        let values = codes.iter().map(|c| ("code".into(), c.to_string()));
        (id.into(), schema.into(), values.collect(), false)
    }

    #[test]
    fn bounded_lists_score_unopened_terms() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let props = [("code".to_owned(), Kind::Identifier)];
        let fields = Fields::from([("Person".to_owned(), props.into())]);
        let compat = [("Person".to_owned(), "Person".to_owned())];
        // "rare" has 2 postings and "common" 21: (budget, postings read, found).
        for (budget, reads, found) in [(2, 2, 2), (22, 2, 2), (23, 23, 22), (1, 0, 0)] {
            let path = dir.path().join(format!("{budget}.redb"));
            let mut index =
                BlockerIndex::create(&path, &compat, fields.clone(), 64 << 20, None, Some(budget))?;
            index.add_batch(&[
                row("z", "Person", &["rare", "rare", "common"]),
                row("a", "Person", &["rare"]),
            ])?;
            // A failed batch must not leave the first row behind.
            let failing = [row("b", "Person", &["common"]), row("a", "Person", &[])];
            assert!(index.add_batch(&failing).is_err());
            let background: Vec<_> = (0..20)
                .map(|i| row(&format!("b{i}"), "Person", &["common"]))
                .collect();
            index.add_batch(&background)?;
            index.finalize()?;
            assert_eq!(index.stats()?["postings"], 23);
            assert!(index.add_batch(&[]).is_err());
            let query = row("m", "Person", &["common", "rare", "absent"]);
            let matches = &index.search_batch(std::slice::from_ref(&query), None)?[0];
            assert_eq!(matches.len(), found, "budget {budget}");
            assert_eq!(index.stats()?["reads"], reads, "budget {budget}");
            assert_eq!(index.stats()?["lookups"], found as u64);
            if found > 0 {
                assert_eq!(matches[0].0, "z");
                assert_eq!(matches[1].0, "a");
                assert!(matches[1].1 < matches[0].1);
                let best = &index.search_batch(std::slice::from_ref(&query), Some(1))?[0];
                assert_eq!(best[..], matches[..1]);
            }
            assert!(index.search_batch(&[query], Some(0)).is_err());
        }
        let path = dir.path().join("none.redb");
        assert!(BlockerIndex::create(&path, &compat, fields, 64 << 20, None, Some(0)).is_err());
        Ok(())
    }
}

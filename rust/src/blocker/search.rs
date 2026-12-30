//! Rare-first candidate retrieval and bounded selection of unordered pairs.
use super::index::{DOCS, Doc, FORWARD, IN_RANGE, POSTINGS, QID, unpack, vector};
use super::ranking::{Weight, queue_score, score};
use super::{BlockerIndex, Entity, Matches};
use crate::linker::{Decision, Judgements};
use crate::store::Selection;
use crate::xref::Pair;
use crate::{Result, invalid};
use redb::{ReadOnlyTable, ReadableDatabase, ReadableTable};
use std::collections::HashSet;

const MAX_NEIGHBOURS: usize = 50;
/// Pairs collected beyond twice the wanted number before the worst are dropped.
const QUEUE_SLACK: usize = 1024;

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

    fn own(&self, doc: u32) -> Result<f64> {
        let row = self.docs.get(doc)?;
        let row = row.ok_or_else(|| invalid("missing entity"))?;
        Ok(row.value().4)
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
    /// Select the best unordered pairs of the index for cross-referencing.
    ///
    /// A pair that could not be suggested never takes a place, neither in
    /// an entity's shortlist nor in the result: a pair outside the range
    /// given at creation, a pair the linker has already merged or judged
    /// and, with `skip_qids`, a pair of two Wikidata items. Shortlists are
    /// chosen by the same score as for a search, but the pairs are ordered
    /// by `queue_score`, which is what they are returned with. Reciprocal
    /// hits have the same score, since the intersection and both masses are
    /// summed in term order.
    pub fn top_pairs(
        &mut self,
        max_pairs: usize,
        selection: &Selection<'_>,
        decisions: &Judgements,
        skip_qids: bool,
    ) -> Result<Vec<Pair>> {
        self.stats()?;
        if max_pairs == 0 {
            return Ok(vec![]);
        }
        let tables = self.tables()?;
        let mut work = Work::default();
        let pair_ids = |(a, b): (u32, u32)| -> Result<(String, String)> {
            let (a, b) = (tables.id(a)?, tables.id(b)?);
            Ok(if a > b { (a, b) } else { (b, a) })
        };
        let mut best: Vec<(f64, (u32, u32))> = Vec::new();
        // Once the queue has been full, nothing scoring below its worst
        // pair can enter it again.
        let mut floor = f64::NEG_INFINITY;
        let mut terms = Vec::new();
        for doc in 0..u32::try_from(self.entities)? {
            let row = tables.docs.get(doc)?;
            let row = row.ok_or_else(|| invalid("missing entity"))?;
            let (id, schema, flags, _, own) = row.value();
            terms.clear();
            // An entity without terms has no vector.
            if let Some(raw) = tables.forward.get(doc)? {
                terms.extend(vector(raw.value()).map(|(term, df)| self.weigh(term, df)));
            }
            let canonical = selection.canonical(id);
            let admit = |other: &str, theirs: u8| {
                if (skip_qids && flags & theirs & QID != 0) || (flags | theirs) & IN_RANGE == 0 {
                    return false;
                }
                let other = selection.canonical(other);
                let (pool, clusters) = (selection.pool, selection.clusters);
                decisions.get(pool, clusters, canonical, other, false, true) == Decision::Unknown
            };
            let found = self.neighbours(&tables, &mut work, id, schema, &terms, admit)?;
            for (score, other) in found {
                let score = queue_score(score, (own, tables.own(other)?));
                if score >= floor {
                    best.push((score, (doc.min(other), doc.max(other))));
                }
            }
            if best.len() >= 2 * max_pairs + QUEUE_SLACK {
                cut(&mut best, max_pairs, pair_ids)?;
                floor = best.last().map_or(floor, |worst| worst.0);
            }
        }
        cut(&mut best, max_pairs, pair_ids)?;
        let mut pairs = Vec::with_capacity(best.len());
        for (score, pair) in best {
            let (left, right) = pair_ids(pair)?;
            pairs.push((left, right, score));
        }
        pairs.sort_unstable_by(|a, b| {
            b.2.total_cmp(&a.2)
                .then_with(|| (&a.0, &a.1).cmp(&(&b.0, &b.1)))
        });
        self.count(work);
        Ok(pairs)
    }

    /// Shortlist the indexed entities that share rare terms with each
    /// subject, which need not be in the index itself.
    pub fn search_batch(&mut self, subjects: &[Entity]) -> Result<Vec<Matches>> {
        self.stats()?;
        let tables = self.tables()?;
        let mut work = Work::default();
        let mut output = Vec::with_capacity(subjects.len());
        for (id, schema, values) in subjects {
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
            let found = self.neighbours(&tables, &mut work, id, sid, &terms, |_, _| true)?;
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
    /// given in term order. `admit` sees the ID and flags of each candidate
    /// before it is scored or can take one of the query's places.
    fn neighbours(
        &self,
        tables: &Tables,
        work: &mut Work,
        id: &str,
        schema: u32,
        terms: &[(u64, Weight)],
        mut admit: impl FnMut(&str, u8) -> bool,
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
            let (target, other, flags, norm, _) = row.value();
            if target == id
                || !self.compatible.contains(&(schema, other))
                || norm == 0.0
                || !admit(target, flags)
            {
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
        cut(&mut results, MAX_NEIGHBOURS, |doc| tables.id(doc))?;
        Ok(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocker::{Fields, Kind};
    use crate::identifiers::IdentifierPool;
    use crate::linker::Clusters;

    fn row(id: &str, schema: &str, codes: &[&str]) -> Entity {
        let values = codes.iter().map(|c| ("code".into(), c.to_string()));
        (id.into(), schema.into(), values.collect())
    }

    /// Persons and companies that match their own kind, with one term per code.
    fn index(dir: &tempfile::TempDir, rows: &[Entity], range: Option<&[&str]>) -> BlockerIndex {
        let kinds = |_| -> std::collections::HashMap<_, _> {
            [("code".to_owned(), Kind::Identifier)].into()
        };
        let schemas = ["Person", "Company"].map(str::to_owned);
        let fields = Fields::from(schemas.clone().map(|s| (s.clone(), kinds(s))));
        let compat = schemas.map(|s| (s.clone(), s));
        let range: Option<Vec<String>> = range.map(|r| r.iter().map(|s| s.to_string()).collect());
        let path = dir
            .path()
            .join(format!("{}.redb", dir.path().read_dir().unwrap().count()));
        let mut index =
            BlockerIndex::create(&path, &compat, fields, 64 << 20, range.as_deref(), None).unwrap();
        index.add_batch(rows).unwrap();
        index.finalize().unwrap();
        index
    }

    type Decided<'a> = &'a [(&'a str, &'a str, Decision)];

    /// The queue of an index under the given decisions, as ID pairs.
    fn queue(
        index: &mut BlockerIndex,
        decided: Decided<'_>,
        skip_qids: bool,
    ) -> Vec<(String, String)> {
        let mut pool = IdentifierPool::default();
        let mut clusters = Clusters::default();
        let mut decisions = Judgements::default();
        for &(a, b, decision) in decided {
            decisions
                .apply(&mut pool, &mut clusters, (a, 1), (b, 1), decision)
                .unwrap();
        }
        let selection = Selection {
            pool: &pool,
            clusters: &clusters,
            live: true,
            datasets: None,
            external: true,
        };
        let pairs = index
            .top_pairs(10_000, &selection, &decisions, skip_qids)
            .unwrap();
        pairs.into_iter().map(|(a, b, _)| (a, b)).collect()
    }

    fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
        expected
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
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
        assert!(BlockerIndex::create(&path, &compat, fields, 64 << 20, None, Some(0)).is_err());
        Ok(())
    }

    #[test]
    fn queue_leaves_out_pairs_of_two_wikidata_items_on_request() {
        let dir = tempfile::tempdir().unwrap();
        let rows = [
            row("Q1", "Person", &["one"]),
            row("Q22", "Person", &["one", "two"]),
            row("Q-3", "Person", &["two"]),
            row("other", "Person", &["three"]),
        ];
        for (skip_qids, expected) in [
            (true, pairs(&[("Q22", "Q-3")])),
            (false, pairs(&[("Q22", "Q-3"), ("Q22", "Q1")])),
        ] {
            let mut index = index(&dir, &rows, None);
            assert_eq!(queue(&mut index, &[], skip_qids), expected);
            let found = index
                .search_batch(&[row("Q5", "Person", &["one"])])
                .unwrap();
            assert_eq!(found[0].len(), 2);
        }
    }

    #[test]
    fn queue_leaves_out_pairs_with_no_side_in_the_range() {
        let dir = tempfile::tempdir().unwrap();
        let rows = [
            row("a", "Person", &["one"]),
            row("b", "Person", &["one"]),
            row("c", "Company", &["two"]),
            row("d", "Company", &["two"]),
        ];
        let cases: [(Option<&[&str]>, _); 4] = [
            (None, pairs(&[("b", "a"), ("d", "c")])),
            (Some(&["Company"]), pairs(&[("d", "c")])),
            (
                Some(&["Person", "Company"]),
                pairs(&[("b", "a"), ("d", "c")]),
            ),
            (Some(&[]), pairs(&[])),
        ];
        for (range, expected) in cases {
            let mut index = index(&dir, &rows, range);
            assert_eq!(queue(&mut index, &[], false), expected, "{range:?}");
        }
    }

    #[test]
    fn queue_leaves_out_pairs_the_linker_has_decided() {
        let dir = tempfile::tempdir().unwrap();
        let rows = [
            row("a", "Person", &["one"]),
            row("b", "Person", &["one"]),
            row("c", "Person", &["one"]),
            row("d", "Person", &["two"]),
        ];
        let all = pairs(&[("b", "a"), ("c", "a"), ("c", "b")]);
        let cases: [(Decided<'_>, _); 5] = [
            (&[], all.clone()),
            (&[("a", "d", Decision::Negative)], all),
            (
                &[("a", "b", Decision::Negative)],
                pairs(&[("c", "a"), ("c", "b")]),
            ),
            (
                &[("b", "a", Decision::Unsure)],
                pairs(&[("c", "a"), ("c", "b")]),
            ),
            (
                &[("a", "b", Decision::Positive)],
                pairs(&[("c", "a"), ("c", "b")]),
            ),
        ];
        for (decided, expected) in cases {
            let mut index = index(&dir, &rows, None);
            assert_eq!(queue(&mut index, decided, false), expected, "{decided:?}");
        }
    }

    #[test]
    fn left_out_pairs_take_no_place_in_a_shortlist() {
        let dir = tempfile::tempdir().unwrap();
        // More ties than a shortlist holds, all ahead of "y" and "z" by ID.
        let crowd: Vec<String> = (0..MAX_NEIGHBOURS + 10)
            .map(|i| format!("a{i:02}"))
            .collect();
        let mut rows: Vec<Entity> = crowd.iter().map(|id| row(id, "Person", &["one"])).collect();
        rows.push(row("y", "Person", &["one"]));
        rows.push(row("z", "Person", &["one"]));
        rows.push(row("other", "Person", &["two"]));
        let late = ("z".to_owned(), "y".to_owned());
        let mut open = index(&dir, &rows, None);
        assert!(!queue(&mut open, &[], false).contains(&late));
        let mut decided = Vec::new();
        for id in &crowd {
            decided.push((id.as_str(), "y", Decision::Negative));
            decided.push((id.as_str(), "z", Decision::Negative));
        }
        let mut judged = index(&dir, &rows, None);
        assert!(queue(&mut judged, &decided, false).contains(&late));
    }
}

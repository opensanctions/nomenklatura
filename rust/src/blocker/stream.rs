//! Generate the cross-referencing queue one posting list at a time: every
//! pair of entities in a short list is written out, the records are sorted
//! on disk so that a pair's shared terms meet, and the scored pairs are
//! sorted again by rank. Nothing is looked up per entity, and the queue is
//! read back from disk as it is consumed, so its length costs disk only.
//! Memory is one sort buffer, 40 bytes per entity, four bytes per posting
//! of a list too long to pair up, and the judged pairs of clusters.
use super::index::{DOCS, EXTERNAL, FORWARD, IDS, IN_RANGE, POSTINGS, QID, idf, unpack, vector};
use super::ranking::{Weight, category, queue_score, score};
use super::runs::{Merge, Sorter};
use super::{BlockerIndex, Counters};
use crate::linker::Judgements;
use crate::store::Selection;
use crate::xref::Pair;
use crate::{Result, invalid};
use redb::{ReadableDatabase, ReadableTable};
use std::collections::VecDeque;
use std::time::Instant;

/// The longest posting list a record can describe: a list's length shares
/// sixteen bits with the two that tell its kind of term.
pub const LONGEST_LIST: usize = (1 << KIND_BITS) - 1;
const KIND_BITS: u32 = 14;
/// Pairs resolved to entity IDs per read of the index.
const BATCH: usize = 1024;
/// An entity the linker has never seen.
const UNLINKED: u32 = u32::MAX;

/// What the queue needs to know of an entity, held in the order of entity
/// IDs so that no choice depends on the order entities were added in.
#[derive(Clone, Copy, Default)]
struct Entry {
    mass: f64,
    own: f64,
    /// The representative of the entity's cluster in the linker.
    cluster: u32,
    doc: u32,
    schema: u16,
    flags: u8,
}

/// The cross-referencing queue, best pairs first, read from disk as it is
/// consumed. It owns the index it was made from.
pub struct PairStream {
    index: BlockerIndex,
    /// Inverted score bits, then the pair as places in ID order, larger first.
    ranked: Merge<(u64, u32, u32)>,
    docs: Vec<u32>,
    /// Pairs each entity may appear in, and how many it has so far.
    limit: Option<u16>,
    taken: Vec<u16>,
    ready: VecDeque<Pair>,
    pub stats: Counters,
}

impl BlockerIndex {
    /// Turn the index into its queue of unordered pairs, best first.
    ///
    /// A pair is reached if its entities share a term that at most as many
    /// entities carry as the index's posting budget. It is scored on every
    /// term it shares, as a search scores it, and returned with its
    /// `queue_score`. A pair that could not be suggested is not written
    /// out at all: one of schemas that cannot match, one of two external
    /// entities, one outside the range given at creation and, with
    /// `skip_qids`, one of two Wikidata items. A pair the linker has
    /// already merged or judged is dropped before it is ranked.
    ///
    /// With `neighbours`, a pair is passed over once either of its entities
    /// has been returned in that many pairs. `memory` is the size in bytes
    /// of the buffer that pairs are sorted in.
    pub fn pair_stream(
        self,
        selection: &Selection<'_>,
        decisions: &Judgements,
        skip_qids: bool,
        neighbours: Option<u16>,
        memory: usize,
    ) -> Result<PairStream> {
        self.stats()?;
        if self.budget > LONGEST_LIST {
            return Err(invalid("posting budget too large for a pair stream").into());
        }
        let started = Instant::now();
        let n = usize::try_from(self.entities)?;
        let tx = self.db.begin_read()?;
        let mut places = vec![0u32; n];
        for (place, row) in tx.open_table(IDS)?.iter()?.enumerate() {
            places[row?.1.value() as usize] = u32::try_from(place)?;
        }
        let mut entries = vec![Entry::default(); n];
        for row in tx.open_table(DOCS)?.iter()? {
            let (doc, value) = row?;
            let (id, schema, flags, mass, own) = value.value();
            let node = selection.pool.lookup(id);
            let cluster = node.map(|node| selection.clusters.representative(node));
            entries[places[doc.value() as usize] as usize] = Entry {
                mass,
                own,
                cluster: cluster.map_or(UNLINKED, |node| node.0),
                doc: doc.value(),
                schema: u16::try_from(schema)?,
                flags,
            };
        }
        let schemas = self.schemas.len();
        let mut compatible = vec![false; schemas * schemas];
        for &(a, b) in &self.compatible {
            compatible[a as usize * schemas + b as usize] = true;
            compatible[b as usize * schemas + a as usize] = true;
        }
        let possible = |a: &Entry, b: &Entry| {
            a.mass > 0.0
                && b.mass > 0.0
                && compatible[a.schema as usize * schemas + b.schema as usize]
                && (a.flags | b.flags) & IN_RANGE != 0
                && a.flags & b.flags & EXTERNAL == 0
                && !(skip_qids && a.flags & b.flags & QID != 0)
        };
        let prepared = started.elapsed();

        // One record per pair of each short list: the pair, then the kind
        // and length of the list, which is all the score needs of a term.
        let mut shared: Sorter<(u32, u32, u16)> = Sorter::new(&self.scratch, memory);
        let mut records = 0u64;
        let mut list = Vec::new();
        // The terms of lists over the budget, in term order.
        let mut long: Vec<(u64, Weight)> = Vec::new();
        for row in tx.open_table(POSTINGS)?.iter()? {
            let (term, raw) = row?;
            let df = raw.value().len() / 4;
            if df > self.budget {
                long.push((
                    term.value(),
                    Weight::new(self.entities, term.value(), df as u32),
                ));
            }
            if df < 2 || df > self.budget {
                continue;
            }
            list.clear();
            list.extend(unpack(raw.value()).map(|doc| places[doc as usize]));
            list.sort_unstable();
            let term = u16::from(category(term.value())) << KIND_BITS | df as u16;
            for (i, &a) in list.iter().enumerate() {
                for &b in &list[i + 1..] {
                    if possible(&entries[a as usize], &entries[b as usize]) {
                        shared.push((a, b, term))?;
                        records += 1;
                    }
                }
            }
        }
        // Each document's terms of long lists, as their places in `long`,
        // from `starts[doc]` up to where the next document starts.
        let mut starts: Vec<u32> = Vec::with_capacity(n + 1);
        let mut carried: Vec<u32> = Vec::new();
        for row in tx.open_table(FORWARD)?.iter()? {
            let (doc, raw) = row?;
            starts.resize(doc.value() as usize + 1, u32::try_from(carried.len())?);
            for (term, df) in vector(raw.value()) {
                if df as usize > self.budget {
                    let at = long.binary_search_by_key(&term, |entry| entry.0);
                    carried.push(at.map_err(|_| invalid("missing postings"))? as u32);
                }
            }
        }
        starts.resize(n + 1, u32::try_from(carried.len())?);
        let carried_by = |doc: u32| {
            let doc = doc as usize;
            &carried[starts[doc] as usize..starts[doc + 1] as usize]
        };
        drop(tx);
        drop(places);
        let emitted = started.elapsed();

        let idfs: Vec<f64> = (0..=self.budget)
            .map(|df| idf(self.entities, df.max(1) as u32))
            .collect();
        let judged = decisions.between(selection.clusters);
        let mut ranked: Sorter<(u64, u32, u32)> = Sorter::new(&self.scratch, memory);
        let (mut pairs, mut kept) = (0u64, 0u64);
        let mut hits = Vec::new();
        let mut merged = shared.merge()?.peekable();
        let sorted = started.elapsed();
        while let Some(record) = merged.next() {
            let (a, b, term) = record?;
            let df = u32::from(term) & LONGEST_LIST as u32;
            hits.push(Weight {
                category: (term >> KIND_BITS) as u8,
                df,
                idf: idfs[df as usize],
            });
            if matches!(merged.peek(), Some(Ok((x, y, _))) if (*x, *y) == (a, b)) {
                continue;
            }
            pairs += 1;
            let (left, right) = (&entries[a as usize], &entries[b as usize]);
            let clusters = (left.cluster, right.cluster);
            let decided = left.cluster != UNLINKED
                && right.cluster != UNLINKED
                && (left.cluster == right.cluster
                    || judged.contains(&(clusters.0.min(clusters.1), clusters.0.max(clusters.1))));
            if !decided {
                let mut theirs = carried_by(right.doc).iter().peekable();
                for term in carried_by(left.doc) {
                    while theirs.next_if(|other| *other < term).is_some() {}
                    if theirs.next_if_eq(&term).is_some() {
                        hits.push(long[*term as usize].1);
                    }
                }
                let common = hits.iter().map(|hit| hit.idf).sum();
                let score = score(common, left.mass * right.mass, &mut hits);
                let score = queue_score(score, (left.own, right.own));
                ranked.push((!score.to_bits(), b, a))?;
                kept += 1;
            }
            hits.clear();
        }
        drop(merged);
        let scored = started.elapsed();
        let ranked = ranked.merge()?;
        let millis = |d: std::time::Duration| d.as_millis() as u64;
        let mut stats = self.stats.clone();
        stats.extend([
            ("stream_records", records),
            ("stream_pairs", pairs),
            ("stream_kept", kept),
            ("stream_long_postings", carried.len() as u64),
            ("stream_prepare_ms", millis(prepared)),
            ("stream_emit_ms", millis(emitted - prepared)),
            ("stream_sort_ms", millis(sorted - emitted)),
            ("stream_score_ms", millis(scored - sorted)),
            ("stream_rank_ms", millis(started.elapsed() - scored)),
        ]);
        Ok(PairStream {
            index: self,
            ranked,
            docs: entries.iter().map(|entry| entry.doc).collect(),
            limit: neighbours,
            taken: vec![0; if neighbours.is_some() { n } else { 0 }],
            ready: VecDeque::new(),
            stats,
        })
    }
}

impl PairStream {
    /// Resolve the next pairs to entity IDs, the larger ID first.
    fn fill(&mut self) -> Result<()> {
        let docs = self.index.db.begin_read()?.open_table(DOCS)?;
        let id = |place: u32| -> Result<String> {
            let row = docs.get(self.docs[place as usize])?;
            Ok(row
                .ok_or_else(|| invalid("missing entity"))?
                .value()
                .0
                .to_owned())
        };
        while self.ready.len() < BATCH {
            let Some(record) = self.ranked.next() else {
                break;
            };
            let (score, left, right) = record?;
            if let Some(limit) = self.limit {
                let (a, b) = (left as usize, right as usize);
                if self.taken[a] >= limit || self.taken[b] >= limit {
                    continue;
                }
                self.taken[a] += 1;
                self.taken[b] += 1;
            }
            self.ready
                .push_back((id(left)?, id(right)?, f64::from_bits(!score)));
        }
        Ok(())
    }
}

impl Iterator for PairStream {
    type Item = Result<Pair>;
    fn next(&mut self) -> Option<Result<Pair>> {
        if self.ready.is_empty()
            && let Err(error) = self.fill()
        {
            return Some(Err(error));
        }
        self.ready.pop_front().map(Ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocker::{Entity, Fields, Kind};
    use crate::identifiers::IdentifierPool;
    use crate::linker::{Clusters, Decision};
    use std::collections::HashMap;

    type Decided<'a> = &'a [(&'a str, &'a str, Decision)];
    type Found<'a> = Vec<(&'a str, &'a str)>;

    fn row(id: &str, schema: &str, codes: &[&str]) -> Entity {
        let values = codes.iter().map(|c| ("code".into(), c.to_string()));
        (id.into(), schema.into(), values.collect(), false)
    }

    /// Persons and companies that match their own kind, read as names,
    /// birth dates and codes.
    fn index(
        dir: &tempfile::TempDir,
        rows: &[Entity],
        range: Option<&[&str]>,
        budget: usize,
    ) -> BlockerIndex {
        let props = [
            ("name".to_owned(), Kind::Name),
            ("born".to_owned(), Kind::Date),
            ("code".to_owned(), Kind::Identifier),
        ];
        let schemas = ["Person", "Company"].map(str::to_owned);
        let fields = Fields::from(schemas.clone().map(|s| (s, props.clone().into())));
        let compat = schemas.map(|s| (s.clone(), s));
        let range: Option<Vec<String>> = range.map(|r| r.iter().map(|s| s.to_string()).collect());
        let path = dir
            .path()
            .join(format!("{}.redb", dir.path().read_dir().unwrap().count()));
        let mut index = BlockerIndex::create(
            &path,
            &compat,
            fields,
            64 << 20,
            range.as_deref(),
            Some(budget),
        )
        .unwrap();
        index.add_batch(rows).unwrap();
        index.finalize().unwrap();
        index
    }

    struct Options<'a> {
        decided: Decided<'a>,
        skip_qids: bool,
        neighbours: Option<u16>,
        memory: usize,
    }

    impl Default for Options<'_> {
        fn default() -> Self {
            Self {
                decided: &[],
                skip_qids: false,
                neighbours: None,
                memory: 1 << 20,
            }
        }
    }

    /// The whole queue of an index under the given decisions.
    fn stream(index: BlockerIndex, options: Options<'_>) -> Vec<Pair> {
        let mut pool = IdentifierPool::default();
        let mut clusters = Clusters::default();
        let mut decisions = Judgements::default();
        for &(a, b, decision) in options.decided {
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
        let stream = index
            .pair_stream(
                &selection,
                &decisions,
                options.skip_qids,
                options.neighbours,
                options.memory,
            )
            .unwrap();
        stream.collect::<Result<_>>().unwrap()
    }

    fn ids(pairs: &[Pair]) -> Vec<(&str, &str)> {
        pairs
            .iter()
            .map(|(a, b, _)| (a.as_str(), b.as_str()))
            .collect()
    }

    fn people() -> Vec<Entity> {
        let given = ["anna", "boris", "chen", "dalia", "emeka", "farid", "greta"];
        let family = ["novak", "okafor", "petrov", "quispe", "rossi"];
        (0..60usize)
            .map(|i| {
                let name = format!("{} {}", given[i % 7], family[(i / 3) % 5]);
                let born = format!("19{:02}-01-{:02}", i % 20, 1 + i % 4);
                let values = vec![("name".into(), name), ("born".into(), born)];
                let id = if i % 3 == 0 {
                    format!("Q{i}")
                } else {
                    format!("e{i:02}")
                };
                let schema = if i % 4 == 0 { "Company" } else { "Person" };
                (id, schema.into(), values, false)
            })
            .collect()
    }

    #[test]
    fn stream_holds_what_a_search_finds_at_the_score_of_the_search() {
        let dir = tempfile::tempdir().unwrap();
        let rows = people();
        for budget in [10_000, 40, 9] {
            let mut index = index(&dir, &rows, None, budget);
            let mut own = HashMap::new();
            let docs = index.db.begin_read().unwrap().open_table(DOCS).unwrap();
            for row in docs.iter().unwrap() {
                let row = row.unwrap().1;
                own.insert(row.value().0.to_owned(), row.value().4);
            }
            drop(docs);
            let searched = index.search_batch(&rows).unwrap();
            let stream = stream(index, Options::default());
            let mut found = 0;
            for ((id, ..), matches) in rows.iter().zip(searched) {
                for (other, score) in matches {
                    let expected = queue_score(score, (own[id], own[&other]));
                    let pair = (id.max(&other), id.min(&other));
                    let hit = stream.iter().find(|p| (&p.0, &p.1) == pair);
                    let hit = hit.unwrap_or_else(|| panic!("{pair:?} at budget {budget}"));
                    assert!((hit.2 - expected).abs() < 1e-9, "{hit:?} {expected}");
                    found += 1;
                }
            }
            assert!(found > 0, "budget {budget}");
        }
    }

    #[test]
    fn stream_order_depends_on_scores_and_ids_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut rows = people();
        let expected = stream(index(&dir, &rows, None, 10_000), Options::default());
        assert!(expected.windows(2).all(|w| {
            let ((a, b, score), (c, d, next)) = (&w[0], &w[1]);
            a > b && (score > next || (score == next && (a, b) < (c, d)))
        }));
        rows.reverse();
        for memory in [1 << 20, 64] {
            let index = index(&dir, &rows, None, 10_000);
            let options = Options {
                memory,
                ..Options::default()
            };
            assert_eq!(stream(index, options), expected);
        }
    }

    #[test]
    fn stream_reaches_pairs_by_lists_within_the_budget_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut rows = vec![
            row("a", "Person", &["rare", "common"]),
            row("b", "Person", &["rare", "common"]),
        ];
        rows.extend((0..3).map(|i| row(&format!("c{i}"), "Person", &["common"])));
        rows.push(row("z", "Person", &["other"]));
        let short = stream(index(&dir, &rows, None, 4), Options::default());
        let long = stream(index(&dir, &rows, None, 5), Options::default());
        assert_eq!(ids(&short), [("b", "a")]);
        assert_eq!(long.len(), 10);
        assert_eq!(long[0], short[0]);
    }

    #[test]
    fn stream_passes_over_pairs_of_entities_that_reached_their_limit() {
        let dir = tempfile::tempdir().unwrap();
        let rows = people();
        let all = stream(index(&dir, &rows, None, 10_000), Options::default());
        for limit in [1, 3] {
            let mut taken: HashMap<String, u16> = HashMap::new();
            let mut expected = all.clone();
            expected.retain(|(a, b, _)| {
                let free = [a, b]
                    .iter()
                    .all(|id| taken.get(*id).is_none_or(|n| *n < limit));
                if free {
                    *taken.entry(a.clone()).or_default() += 1;
                    *taken.entry(b.clone()).or_default() += 1;
                }
                free
            });
            assert!(expected.len() < all.len());
            let options = Options {
                neighbours: Some(limit),
                ..Options::default()
            };
            let limited = stream(index(&dir, &rows, None, 10_000), options);
            assert_eq!(limited, expected, "{limit}");
        }
    }

    #[test]
    fn stream_leaves_out_pairs_of_two_wikidata_items_on_request() {
        let dir = tempfile::tempdir().unwrap();
        let rows = [
            row("Q1", "Person", &["one"]),
            row("Q22", "Person", &["one", "two"]),
            row("Q-3", "Person", &["two"]),
            row("other", "Person", &["three"]),
        ];
        for (skip_qids, expected) in [
            (true, vec![("Q22", "Q-3")]),
            (false, vec![("Q22", "Q-3"), ("Q22", "Q1")]),
        ] {
            let options = Options {
                skip_qids,
                ..Options::default()
            };
            let found = stream(index(&dir, &rows, None, 150), options);
            assert_eq!(ids(&found), expected);
        }
    }

    #[test]
    fn stream_leaves_out_pairs_of_two_external_entities() {
        let dir = tempfile::tempdir().unwrap();
        let mut rows = [
            row("a", "Person", &["one"]),
            row("b", "Person", &["one"]),
            row("c", "Person", &["one"]),
            row("d", "Person", &["two"]),
        ];
        let all = vec![("b", "a"), ("c", "a"), ("c", "b")];
        for (external, expected) in [
            (vec![], all.clone()),
            (vec![0], all),
            (vec![0, 1], vec![("c", "a"), ("c", "b")]),
            (vec![0, 1, 2], vec![]),
        ] {
            for (at, row) in rows.iter_mut().enumerate() {
                row.3 = external.contains(&at);
            }
            let found = stream(index(&dir, &rows, None, 150), Options::default());
            assert_eq!(ids(&found), expected, "{external:?}");
        }
    }

    #[test]
    fn stream_leaves_out_pairs_with_no_side_in_the_range() {
        let dir = tempfile::tempdir().unwrap();
        let rows = [
            row("a", "Person", &["one"]),
            row("b", "Person", &["one"]),
            row("c", "Company", &["two"]),
            row("d", "Company", &["two"]),
        ];
        let cases: [(Option<&[&str]>, Found<'_>); 4] = [
            (None, vec![("b", "a"), ("d", "c")]),
            (Some(&["Company"]), vec![("d", "c")]),
            (Some(&["Person", "Company"]), vec![("b", "a"), ("d", "c")]),
            (Some(&[]), vec![]),
        ];
        for (range, expected) in cases {
            let found = stream(index(&dir, &rows, range, 150), Options::default());
            assert_eq!(ids(&found), expected, "{range:?}");
        }
    }

    #[test]
    fn stream_leaves_out_pairs_the_linker_has_decided() {
        let dir = tempfile::tempdir().unwrap();
        let rows = [
            row("a", "Person", &["one"]),
            row("b", "Person", &["one"]),
            row("c", "Person", &["one"]),
            row("d", "Person", &["two"]),
        ];
        let all = vec![("b", "a"), ("c", "a"), ("c", "b")];
        let rest = vec![("c", "a"), ("c", "b")];
        let cases: [(Decided<'_>, _); 5] = [
            (&[], all.clone()),
            (&[("a", "d", Decision::Negative)], all),
            (&[("a", "b", Decision::Negative)], rest.clone()),
            (&[("b", "a", Decision::Unsure)], rest.clone()),
            (&[("a", "b", Decision::Positive)], rest),
        ];
        for (decided, expected) in cases {
            let options = Options {
                decided,
                ..Options::default()
            };
            let found = stream(index(&dir, &rows, None, 150), options);
            assert_eq!(ids(&found), expected, "{decided:?}");
        }
    }
}

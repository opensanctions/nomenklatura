//! Resolve frozen pairs at consumption time so the next pair sees each judgement.
#[cfg(feature = "python")]
pub(crate) mod python;

use crate::Result;
use crate::linker::{Decision, Judgements};
use crate::store::{EntityIndex, Group, Selection};

pub type Pair = (String, String, f64);
pub type ResolvedPair = (String, Group, String, Group, f64);

pub struct PairQueue {
    pairs: std::vec::IntoIter<Pair>,
    consumed: usize,
}

impl Iterator for PairQueue {
    type Item = Pair;
    fn next(&mut self) -> Option<Pair> {
        let pair = self.pairs.next()?;
        self.consumed += 1;
        Some(pair)
    }
}

impl PairQueue {
    pub fn new(pairs: Vec<Pair>) -> Self {
        Self {
            pairs: pairs.into_iter(),
            consumed: 0,
        }
    }

    pub fn consumed(&self) -> usize {
        self.consumed
    }

    pub fn read_pair(
        &mut self,
        db: &EntityIndex,
        selection: &Selection<'_>,
        decisions: &Judgements,
    ) -> Result<Option<ResolvedPair>> {
        for (a, b, score) in self.by_ref() {
            let a = selection.canonical(&a);
            let b = selection.canonical(&b);
            // Identifier format policy belongs to the consumer.
            let decision = decisions.get(selection.pool, selection.clusters, a, b, false, true);
            if decision != Decision::Unknown {
                continue;
            }
            let ids = [a.to_owned(), b.to_owned()];
            let mut groups = db.read_clusters(&ids, selection)?.into_iter();
            let [left, right] = ids;
            return Ok(Some((
                left,
                groups.next().unwrap(),
                right,
                groups.next().unwrap(),
                score,
            )));
        }
        Ok(None)
    }
}

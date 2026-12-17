//! Resolve frozen pairs at consumption time so the next pair sees each judgement.
#[cfg(feature = "python")]
pub(crate) mod python;

use crate::Result;
use crate::identifiers::IdentifierPool;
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
        names: &IdentifierPool,
        selection: &Selection<'_>,
        decisions: &Judgements,
    ) -> Result<Option<ResolvedPair>> {
        for (a, b, score) in self.by_ref() {
            let a = selection.canonical(names, &a);
            let b = selection.canonical(names, &b);
            // Identifier format policy belongs to the consumer.
            let decision = decisions.get(names, selection.clusters, a, b, false, true);
            if decision != Decision::Unknown {
                continue;
            }
            let ids = [a.to_owned(), b.to_owned()];
            let (mut groups, _) = db.read_clusters(names, &ids, selection)?;
            // Large clusters may consume the entire read budget alone.
            if groups.len() == 1 {
                groups.extend(db.read_clusters(names, &ids[1..], selection)?.0);
            }
            let [left, right] = ids;
            let mut groups = groups.into_iter();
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

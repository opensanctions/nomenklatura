//! Resolve frozen pairs at consumption time so the next pair sees each judgement.
#[cfg(feature = "python")]
pub(crate) mod python;

use crate::Result;
use crate::linker::{Decision, Judgements};
use crate::store::{EntityIndex, Group, Selection};
use std::collections::HashMap;

pub type Pair = (String, String, f64);
pub type ResolvedPair = (String, Group, String, Group, f64);

pub struct PairQueue {
    pairs: Box<dyn Iterator<Item = Result<Pair>> + Send + Sync>,
    consumed: usize,
    /// What producing the queue took, if its source keeps count.
    pub stats: HashMap<&'static str, u64>,
}

impl PairQueue {
    pub fn new(pairs: Vec<Pair>) -> Self {
        Self::lazy(pairs.into_iter().map(Ok), HashMap::new())
    }

    /// Read pairs from a source as they are consumed.
    pub fn lazy(
        pairs: impl Iterator<Item = Result<Pair>> + Send + Sync + 'static,
        stats: HashMap<&'static str, u64>,
    ) -> Self {
        Self {
            pairs: Box::new(pairs),
            consumed: 0,
            stats,
        }
    }

    pub fn next_pair(&mut self) -> Result<Option<Pair>> {
        let pair = self.pairs.next().transpose()?;
        self.consumed += usize::from(pair.is_some());
        Ok(pair)
    }

    pub fn consumed(&self) -> usize {
        self.consumed
    }

    /// Release the source of the pairs; none are returned afterwards.
    pub fn close(&mut self) {
        self.pairs = Box::new(std::iter::empty());
    }

    pub fn read_pair(
        &mut self,
        db: &EntityIndex,
        selection: &Selection<'_>,
        decisions: &Judgements,
    ) -> Result<Option<ResolvedPair>> {
        while let Some((a, b, score)) = self.next_pair()? {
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

use super::index::idf;
use super::terms::KIND_SHIFT;

/// Discount repeated evidence within each category and lightly normalize
/// for record length. Only the ER matcher produces a confidence score.
pub(super) fn score(common: f64, product: f64, hits: &mut [Weight]) -> f64 {
    let cosine = common / product.sqrt();
    (evidence(hits) * cosine.sqrt().sqrt() * 1e12).round() / 1e12
}

/// What a set of shared terms says in total, each further term of a
/// category counting for less. Over all of an entity's terms this is the
/// most any pair with that entity can score.
pub(super) fn evidence(hits: &mut [Weight]) -> f64 {
    hits.sort_unstable_by(|a, b| b.idf.total_cmp(&a.idf));
    let mut counts = [0_u32; 8];
    let mut evidence = 0.0;
    for hit in hits {
        let count = &mut counts[hit.category as usize];
        *count += 1;
        evidence += hit.idf / f64::from(*count);
    }
    evidence
}

/// Shared evidence at which a pair in full agreement reaches half the top
/// of the cross-referencing queue.
const QUEUE_DAMPING: f64 = 10.0;

/// Rank a pair for the cross-referencing queue by how much of what its two
/// entities could share they do share, so that records with many terms do
/// not crowd out short ones. `score` is the pair's shortlist score and
/// `own` the evidence of each entity against itself. Agreement on little
/// is damped, or pairs of one common word would lead the queue.
pub(super) fn queue_score(score: f64, own: (f64, f64)) -> f64 {
    let most = (own.0 * own.1).sqrt();
    if score <= 0.0 || most <= 0.0 {
        return 0.0;
    }
    let relative = score / most;
    (relative * score / (score + QUEUE_DAMPING) * 1e12).round() / 1e12
}

/// Terms from one kind of value are one category of evidence.
pub(super) fn category(term: u64) -> u8 {
    (term >> KIND_SHIFT) as u8
}

#[derive(Default, Clone, Copy)]
pub(super) struct Weight {
    pub(super) category: u8,
    pub(super) df: u32,
    pub(super) idf: f64,
}

impl Weight {
    pub(super) fn new(entities: u64, term: u64, df: u32) -> Self {
        Self {
            category: category(term),
            df,
            idf: idf(entities, df),
        }
    }
}

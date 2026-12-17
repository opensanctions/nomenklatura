/// Discount repeated evidence within each category and lightly normalize
/// for record length. Only the ER matcher produces a confidence score.
pub(super) fn score(common: f64, product: f64, hits: &mut [Weight]) -> f64 {
    hits.sort_unstable_by(|a, b| b.idf.total_cmp(&a.idf));
    let mut counts = [0_u32; 8];
    let mut evidence = 0.0;
    for hit in hits {
        let count = &mut counts[hit.category as usize];
        *count += 1;
        evidence += hit.idf / f64::from(*count);
    }
    let cosine = common / product.sqrt();
    (evidence * cosine.sqrt().sqrt() * 1e12).round() / 1e12
}

pub(super) fn category(field: &str) -> u8 {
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
pub(super) struct Weight {
    pub(super) category: u8,
    pub(super) df: u32,
    pub(super) idf: f64,
    pub(super) rank: u32,
}

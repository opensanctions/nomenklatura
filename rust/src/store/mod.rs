//! Immutable source records. Persistent ordinals are translated to the current
//! linker's pool on open. Neither canonical IDs nor resolved edges go on disk.

mod codec;
mod index;
mod projection;
#[cfg(feature = "python")]
pub(crate) mod python;

pub use codec::Row;
pub use index::EntityIndex;
pub use projection::{Projected, Projection};

use crate::identifiers::IdentifierPool;
use crate::linker::Clusters;

pub type Group = Vec<(String, Vec<Row>)>;

pub struct Selection<'a> {
    pub clusters: &'a Clusters,
    pub live: bool,
    pub datasets: Option<&'a [u8]>,
    pub external: bool,
}

impl Selection<'_> {
    pub(crate) fn canonical<'a>(&self, pool: &'a IdentifierPool, key: &'a str) -> &'a str {
        if self.live {
            self.clusters.live_canonical(pool, key)
        } else {
            self.clusters.canonical(pool, key)
        }
        .unwrap_or(key)
    }
}

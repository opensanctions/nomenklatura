//! Temporary retrieval index shared by internal xref and local enrichment.
mod index;
#[cfg(feature = "python")]
pub(crate) mod python;
mod ranking;
mod search;

pub use index::BlockerIndex;

pub type Key = (String, String);
pub type Entity = (String, String, Vec<Key>);
pub type Matches = Vec<(String, f64)>;

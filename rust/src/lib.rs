//! Native data structures for entity resolution and graph traversal.
pub mod blocker;
pub mod identifiers;
pub mod linker;
pub mod store;
pub mod xref;

#[cfg(feature = "python")]
mod python;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn invalid(msg: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, msg)
}

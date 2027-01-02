//! Runtime-neutral core of CPAN Overlay.
//!
//! Everything here is synchronous and free of transport/runtime types so
//! the same semantics run on Fastly Compute, Viceroy and (later) a native
//! server. Runtime adapters fetch bytes and hand them in; the core decides
//! what the overlay means.

pub mod archive;
pub mod catalog;
pub mod checksums;
pub mod configure;
pub mod distname;
pub mod home;
pub mod index;
pub mod manifest;
pub mod metacpan;
pub mod modules;
pub mod mount;
pub mod publish;
pub mod published;
pub mod publisher;
pub mod redirect;
pub mod release;
pub mod requirement;
pub mod resolve;
pub mod route;
pub mod version;

pub use catalog::Catalog;
pub use index::{Change, DistributionStatus, Index, Merged, decode_index, merge};
pub use manifest::Manifest;
pub use modules::Modules;
pub use mount::Prefix;
pub use published::{CatalogMode, Lookup, Source, Stored, load_catalog, lookup};
pub use route::{Route, origin_url, route};

/// Crate version, used in generated headers.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid manifest:\n  {}", .0.join("\n  "))]
    Manifest(Vec<String>),
    #[error("invalid catalog:\n  {}", .0.join("\n  "))]
    Catalog(Vec<String>),
    #[error("cannot apply overlay to upstream index:\n  {}", .0.join("\n  "))]
    Merge(Vec<String>),
    #[error("invalid upstream index: {0}")]
    Index(String),
}

/// Hex-encoded SHA-256, used for ETags and cache identities.
pub fn sha256_hex(data: &[u8]) -> String {
    use sha2::Digest;
    hex(&sha2::Sha256::digest(data))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

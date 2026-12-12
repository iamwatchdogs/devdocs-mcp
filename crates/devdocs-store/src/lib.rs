//! SQLite storage, schema, and migrations for devdocs.
//!
//! The store is the only crate that touches SQLite
//! (docs/implementation/05 §Concurrency model). It wraps a
//! `Mutex<Connection>`; async callers reach it through
//! `tokio::task::spawn_blocking` and release the guard before every await.

#[cfg(feature = "embeddings")]
mod embeddings;
mod error;
mod fschecks;
mod hash;
mod license;
mod list;
mod migrate;
#[cfg(feature = "embeddings")]
pub mod ort_runtime;
mod publish;
mod quarantine;
mod query;
mod search;
mod session;
mod spill;
mod store;
mod sync;

#[cfg(feature = "embeddings")]
pub use embeddings::QuantizedVector;
pub use error::StoreError;
pub use hash::{canonical_body, content_hash, fast_hash, raw_content_hash};
pub use migrate::{
    AppliedMigration, MIGRATION_COUNT, MigrateOptions, migrate, migrate_with_options,
};
#[cfg(feature = "embeddings")]
pub use ort_runtime::init_ort_environment;
pub use publish::{GenerationGuard, NewChunk, Symbol};
pub use quarantine::{QuarantineRow, QuarantineState};
pub use query::build_match_query;
pub use search::{FtsScope, Hit, SymbolMatch, SymbolScope};
pub use session::SessionClaim;
pub use spill::FusionSpill;
pub use store::{Store, StoreOptions};
pub use sync::SyncMetadata;

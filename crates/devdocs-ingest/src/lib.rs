//! Source adapters, normalization, and symbol extraction for devdocs.
//!
//! The fetch guard is the only network code in the tool
//! (docs/implementation/09 §Fetch guard invariants).

pub mod chrome;
#[cfg(feature = "embeddings")]
mod embeddings;
pub mod error;
pub mod events;
pub mod filter;
pub mod fixture;
pub mod git;
pub mod guard;
pub mod license;
pub mod llms_txt;
pub mod pipeline;
pub mod record;
pub mod relations;
pub mod resolver;

pub mod segment;
pub mod symbols;
pub mod text;

pub use chrome::{ChromeReport, PageDocument, strip_chrome};
pub use error::IngestError;
pub use events::IngestEvents;
pub use filter::{FilterReport, run as run_injection_filter};
pub use fixture::{FixtureSet, RecordedResponse};
pub use guard::{FetchGuard, GuardError};
pub use license::{
    LicenseGrant, gate_fetch, pending_review_refusal, refused_status, registry_name,
};
pub use llms_txt::{LlmsLink, LlmsSection, LlmsTxtIndex, parse_llms_txt};
pub use pipeline::{GitPin, IngestJob, IngestOutcome, TOTAL_INGEST_CAP};
pub use record::Recorder;
pub use segment::{PreparedChunk, Segmenter, contextual_header};
pub use symbols::{ExtractedSymbol, extract, grammar_for};
pub use text::strip_ansi;

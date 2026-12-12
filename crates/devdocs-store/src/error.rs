//! Store error type.

use std::path::PathBuf;

use devdocs_model::LicenseStatus;

/// Everything that can fail inside the store.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// The supplied embeddings or their identity are invalid.
    #[cfg(feature = "embeddings")]
    #[error("invalid embeddings: {0}")]
    InvalidEmbeddings(&'static str),

    /// A source does not grant permission to produce embeddings.
    #[cfg(feature = "embeddings")]
    #[error("license status {status} does not allow embeddings")]
    EmbeddingsNotApproved {
        /// The refusing status.
        status: LicenseStatus,
    },

    /// A session search exceeded its temporary storage allowance.
    #[error("session search exceeded temporary storage; narrow the query")]
    SearchSpillFull,

    /// The database kept changing during a session search.
    #[error("database changed during search; retry the query")]
    SnapshotChanged,

    /// A source generation changed while a sync was in progress.
    #[error("source changed during sync; retry the sync")]
    SyncGenerationChanged,

    /// A SQLite call failed.
    #[error("sqlite call failed: {0}")]
    Sql(#[from] rusqlite::Error),

    /// A filesystem call during open failed.
    #[error("filesystem check for {path}: {source}")]
    Io {
        /// The path the failing call inspected.
        path: PathBuf,
        /// The underlying OS error.
        source: std::io::Error,
    },

    /// Migration `version` failed; the transaction rolled back, so
    /// `user_version` still names the previous schema.
    #[error("migration {version} failed and rolled back: {source}")]
    Migration {
        /// Version of the migration that failed.
        version: u32,
        /// The underlying SQLite error.
        source: rusqlite::Error,
    },

    /// A pending migration is marked destructive and the runner ran without
    /// `--force` (docs/implementation/06 §Migrations).
    #[error("migration {version} is destructive; rerun with --force to apply it")]
    MigrationRequiresForce {
        /// The version that needs the flag.
        version: u32,
    },

    /// The database path sits on a network filesystem, where SQLite locking
    /// is unreliable (docs/implementation/09 §Local storage controls).
    #[error("database path is on a network filesystem: {path}")]
    NetworkFsPath {
        /// The refused path.
        path: PathBuf,
    },

    /// The database path is a symlink that resolves to a file the current
    /// user does not own (docs/implementation/09 §Local storage controls).
    #[error("database path is a symlink into another user's territory: {path}")]
    ForeignSymlink {
        /// The refused path.
        path: PathBuf,
    },

    /// The connection could not switch to WAL journal mode; readback got
    /// `mode` instead.
    #[error("journal_mode readback was {mode}, not wal")]
    WalUnavailable {
        /// The journal mode the connection reported after the switch.
        mode: String,
    },

    /// The license gate refused a publish because the source sits below the
    /// index approval stage (docs/implementation/09 §License gate).
    #[error("license status {status} does not allow indexing")]
    LicenseNotApproved {
        /// The refusing status.
        status: LicenseStatus,
    },

    /// The configured expiry about to seed the library has already passed
    /// and the library records no date the publish could defer to: the
    /// seed would stamp the lapsed date and the next read would sweep the
    /// row to `expired` while the sync reported success
    /// (docs/implementation/07 §Atomic publish, point 2).
    #[error("configured expiry {date} has already passed")]
    ConfiguredExpiryPassed {
        /// The configured date that already passed.
        date: String,
    },

    /// The license state machine refused the requested transition
    /// (docs/implementation/07 §License gate). The stored state is
    /// unchanged and no audit line was written.
    #[error("illegal license transition {from} → {to}")]
    InvalidTransition {
        /// The state the transition started from.
        from: LicenseStatus,
        /// The state the transition asked for.
        to: LicenseStatus,
    },

    /// `denied → pending_review` requires a non-empty note for the audit
    /// line (docs/implementation/07 §License gate).
    #[error("re-opening a denied source requires a non-empty note")]
    MissingNote,

    /// No source row carries the library name.
    #[error("no indexed source for library {library:?}")]
    UnknownLibrary {
        /// The library name that matched nothing.
        library: String,
    },

    /// No chunk row carries the chunk id
    /// (docs/implementation/07 §Injection filter).
    #[error("no chunk row for chunk {chunk_id}")]
    UnknownChunk {
        /// The chunk id that matched nothing.
        chunk_id: i64,
    },

    /// The chunk row exists but carries no quarantine or review flag, so
    /// there is nothing to release
    /// (docs/implementation/07 §Injection filter).
    #[error("chunk {chunk_id} carries no quarantine or review flag")]
    ChunkNotFlagged {
        /// The chunk id that holds no flags.
        chunk_id: i64,
    },

    /// A chunk in a publish batch could not be serialized for storage.
    #[error("chunk serialization failed: {0}")]
    InvalidChunk(#[from] serde_json::Error),

    /// The fetched-at instant could not be formatted as RFC 3339.
    #[error("timestamp formatting failed: {0}")]
    Timestamp(#[from] time::error::Format),

    /// A stored timestamp was invalid.
    #[error("stored timestamp is invalid: {0}")]
    TimestampParse(#[from] time::error::Parse),

    /// The store mutex was poisoned by a panic in an earlier operation.
    #[error("store mutex poisoned by an earlier panic")]
    LockPoisoned,

    /// The ONNX Runtime embeddings backend could not be initialized.
    #[error("embeddings runtime initialization failed: {detail}")]
    EmbeddingsRuntime {
        /// Diagnostic detail describing the runtime failure.
        detail: String,
    },
}

impl StoreError {
    /// Builds a [`StoreError::EmbeddingsRuntime`] error with the given detail.
    #[must_use]
    pub fn embeddings_runtime(detail: impl Into<String>) -> Self {
        Self::EmbeddingsRuntime {
            detail: detail.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::StoreError;

    #[test]
    fn embeddings_runtime_formats_detail() {
        let err = StoreError::embeddings_runtime("missing library");
        assert!(matches!(err, StoreError::EmbeddingsRuntime { .. }));
        assert_eq!(
            err.to_string(),
            "embeddings runtime initialization failed: missing library"
        );
    }
}

//! Atomic generation publish.
//!
//! Contract: docs/implementation/07 §Atomic publish. Terminal license
//! refusals commit withdrawal. Other failures roll back the generation.

use rusqlite::OptionalExtension;
use rusqlite::TransactionBehavior;
use rusqlite::params;
use time::format_description::well_known::Rfc3339;

use crate::error::StoreError;
use crate::store::Store;

/// One chunk queued for publish.
#[derive(Debug, Clone, PartialEq)]
pub struct NewChunk {
    /// Breadcrumb of section titles.
    pub section_path: Vec<String>,
    /// Every symbol declared in the chunk, stored in the `symbols` table
    /// for the exact-symbol lookup ladder (docs/implementation/06
    /// §Metadata mapping). Duplicates collapse on the `(symbol, chunk_id)`
    /// primary key.
    pub symbols: Vec<Symbol>,
    /// The exact symbol this chunk documents, stored in `chunks.symbol`:
    /// the declared symbol whose name the section header names, else the
    /// first declared one.
    pub symbol: Option<Symbol>,
    /// Body with the contextual header prepended.
    pub text: String,
    /// Token count of `text`.
    pub token_count: u32,
    /// SHA-256 of the canonical body without the contextual header
    /// (docs/implementation/06 §Hashing policy); the caller strips the
    /// header before hashing.
    pub content_hash: [u8; 32],
    /// Position of the chunk inside its source, zero-based.
    pub ordinal: u32,
    /// The linked-page URL the chunk's body came from; `None` for chunks
    /// without one (docs/implementation/07 §llms.txt adapter).
    pub page_url: Option<String>,
    /// Whether the injection filter quarantined the chunk: a quarantined
    /// chunk is stored but excluded from every serving read until an
    /// operator releases it (docs/implementation/07 §Injection filter).
    pub quarantined: bool,
    /// Whether the filter flagged the chunk for operator review. A
    /// review flag alone does not block the serve; the chunk shows up in
    /// `quarantine list` (docs/implementation/07 §Injection filter).
    pub review_flagged: bool,
    /// The filter rules that fired on the chunk, comma-joined into
    /// `chunks.rule_names` on write; empty for a clean chunk.
    pub rule_names: Vec<String>,
    /// Whether a rule annotated the chunk's code with a caution that is
    /// content-derived and survives a release
    /// (docs/implementation/07 §Injection filter).
    pub code_caution: bool,
    /// The extractor that produced the chunk text, recorded at ingest
    /// (docs/implementation/07 §Segmentation algorithm); stored in
    /// `chunks.extractor`.
    pub extractor: String,
}

/// A documented symbol and its kind, stored in `chunks.symbol` and
/// `symbols.kind` together.
#[derive(Debug, Clone, PartialEq)]
pub struct Symbol {
    /// The exact symbol, e.g. `use_router`.
    pub name: String,
    /// The `symbols.kind` value, e.g. `function`.
    pub kind: String,
}

/// Required source generation when committing a publish.
#[derive(Clone, Copy)]
pub enum GenerationGuard {
    /// Allow replacement of any generation.
    Any,
    /// Require the observed generation, or absence for a new source.
    Exact(Option<i64>),
}

fn check_generation(
    tx: &rusqlite::Transaction<'_>,
    src: &devdocs_model::SourceRecord,
    guard: GenerationGuard,
) -> Result<(), StoreError> {
    if let GenerationGuard::Exact(expected) = guard {
        let actual = if let Some(id) = crate::sync::source_id(tx, src)? {
            Some(tx.query_row(
                "SELECT generation FROM sources WHERE source_id = ?1",
                [id],
                |row| row.get::<_, i64>(0),
            )?)
        } else {
            None
        };
        if actual != expected {
            return Err(StoreError::SyncGenerationChanged);
        }
    }
    Ok(())
}

impl Store {
    /// Replaces one source's chunk set atomically.
    ///
    /// The source row is upserted by its unique key, the old chunk set is
    /// removed, the new chunks and symbols are inserted with the FTS
    /// triggers firing, and the source flips to `active` — all inside one
    /// transaction. The license gate refuses sources below the index
    /// approval stage before any write happens.
    ///
    /// A terminal license state (`denied`, `expired`, `revoked`) additionally
    /// withdraws a previously indexed source: the stored status and the
    /// `active` flip land before the gate error returns, so the source leaves
    /// search results at this enforcement point and not only at retrieve-time
    /// filtering (docs/implementation/09 §License gate enforcement points).
    ///
    /// Inside the publish transaction the STORED license state of the library
    /// is re-read, so a state that turned terminal while the caller's record
    /// was in flight (an operator deny racing a re-sync) cannot be
    /// overwritten or reactivated: the rows deactivate inside the committed
    /// transaction and the same typed refusal returns. A stored `pending_review`
    /// refuses too, with no writes at all: the operator's reopen decision
    /// stands, and so does a stored below-index state on the published row
    /// itself — a stale record must not lift an operator's lower-tier grant.
    /// The stored status always survives a republish: once the row exists
    /// the store is authoritative (docs/implementation/06 §License-gate
    /// state), so a stale record can neither promote nor demote it; a new
    /// version row (no stored target) lands at the library's current
    /// least-privileged stored state, read inside the publish transaction,
    /// instead of the record's gate-time snapshot — the floor lands only
    /// when it allows indexing, and a floor below the index stage refuses.
    pub fn publish_generation(
        &self,
        src: &devdocs_model::SourceRecord,
        chunks: &[NewChunk],
    ) -> Result<(), StoreError> {
        self.publish_generation_reporting_license(src, chunks)
            .map(|_| ())
    }

    /// Publishes a generation and returns the target row's committed license state.
    ///
    /// # Errors
    /// Returns the same errors as [`Self::publish_generation`].
    pub fn publish_generation_reporting_license(
        &self,
        src: &devdocs_model::SourceRecord,
        chunks: &[NewChunk],
    ) -> Result<devdocs_model::LicenseStatus, StoreError> {
        self.publish_generation_inner(src, chunks, None, GenerationGuard::Any, None)
    }

    /// Publishes content and its sync metadata in one transaction.
    pub fn publish_generation_with_sync(
        &self,
        src: &devdocs_model::SourceRecord,
        chunks: &[NewChunk],
        metadata: &crate::SyncMetadata,
    ) -> Result<(), StoreError> {
        self.publish_generation_inner(src, chunks, Some(metadata), GenerationGuard::Any, None)
            .map(|_| ())
    }

    /// Publishes only if the source generation has not changed since fetch began.
    pub fn publish_generation_with_sync_checked(
        &self,
        src: &devdocs_model::SourceRecord,
        chunks: &[NewChunk],
        metadata: &crate::SyncMetadata,
        expected_generation: Option<i64>,
    ) -> Result<(), StoreError> {
        self.publish_generation_inner(
            src,
            chunks,
            Some(metadata),
            GenerationGuard::Exact(expected_generation),
            None,
        )
        .map(|_| ())
    }

    /// Publishes a generation with refresh metadata and returns its committed license.
    pub fn publish_synced_generation(
        &self,
        src: &devdocs_model::SourceRecord,
        chunks: &[NewChunk],
        metadata: &crate::SyncMetadata,
        guard: GenerationGuard,
    ) -> Result<devdocs_model::LicenseStatus, StoreError> {
        self.publish_generation_inner(src, chunks, Some(metadata), guard, None)
    }

    /// Replaces a source's chunks and embeddings in one transaction.
    #[cfg(feature = "embeddings")]
    pub fn publish_generation_with_embeddings(
        &self,
        src: &devdocs_model::SourceRecord,
        chunks: &[NewChunk],
        vectors: &[crate::QuantizedVector],
        model: &str,
    ) -> Result<(), StoreError> {
        self.publish_generation_with_embeddings_reporting_license(src, chunks, vectors, model)
            .map(|_| ())
    }

    /// Publishes chunks and vectors, returning the committed target license state.
    ///
    /// # Errors
    /// Returns the same errors as [`Self::publish_generation_with_embeddings`].
    #[cfg(feature = "embeddings")]
    pub fn publish_generation_with_embeddings_reporting_license(
        &self,
        src: &devdocs_model::SourceRecord,
        chunks: &[NewChunk],
        vectors: &[crate::QuantizedVector],
        model: &str,
    ) -> Result<devdocs_model::LicenseStatus, StoreError> {
        self.publish_embeddings_with_sync(src, chunks, vectors, model, None)
    }

    /// Publishes vectors and optional refresh metadata in the same generation.
    #[cfg(feature = "embeddings")]
    pub fn publish_embeddings_with_sync(
        &self,
        src: &devdocs_model::SourceRecord,
        chunks: &[NewChunk],
        vectors: &[crate::QuantizedVector],
        model: &str,
        sync: Option<(&crate::SyncMetadata, GenerationGuard)>,
    ) -> Result<devdocs_model::LicenseStatus, StoreError> {
        if model.trim().is_empty()
            || vectors.len() != chunks.len()
            || vectors.iter().any(|vector| vector.dims != vectors[0].dims)
        {
            return Err(StoreError::InvalidEmbeddings(
                "model, count, or dimensions invalid",
            ));
        }
        let (metadata, guard) = sync.map_or((None, GenerationGuard::Any), |(metadata, guard)| {
            (Some(metadata), guard)
        });
        self.publish_generation_inner(src, chunks, metadata, guard, Some((vectors, model)))
    }

    /// Reads license states before embedding. If a state is terminal, it
    /// atomically deactivates every source for the library before returning.
    /// Nonterminal states do not change the store.
    ///
    /// # Errors
    /// Returns a store error if the state cannot be read or withdrawn.
    #[cfg(feature = "embeddings")]
    pub fn embedding_license_states(
        &self,
        library: &str,
    ) -> Result<Vec<devdocs_model::LicenseStatus>, StoreError> {
        let mut conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let stored = crate::license::read_license_states(&tx, library)?;
        if deactivate_terminal(&tx, library, &stored)?.is_some() {
            tx.commit().map_err(StoreError::Sql)?;
        }
        Ok(stored)
    }

    fn publish_generation_inner(
        &self,
        src: &devdocs_model::SourceRecord,
        chunks: &[NewChunk],
        metadata: Option<&crate::SyncMetadata>,
        expected_generation: GenerationGuard,
        #[cfg(feature = "embeddings")] embeddings: Option<(&[crate::QuantizedVector], &str)>,
        #[cfg(not(feature = "embeddings"))] _embeddings: Option<()>,
    ) -> Result<devdocs_model::LicenseStatus, StoreError> {
        #[cfg(feature = "embeddings")]
        if embeddings.is_some() {
            self.sweep_expired(&devdocs_model::now_rfc3339())?;
        }
        if !src.license_status.allows_index() {
            if matches!(
                src.license_status,
                devdocs_model::LicenseStatus::Denied
                    | devdocs_model::LicenseStatus::Expired
                    | devdocs_model::LicenseStatus::Revoked
            ) {
                self.withdraw_source(src)?;
            }
            return Err(StoreError::LicenseNotApproved {
                status: src.license_status,
            });
        }

        let mut conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        // TOCTOU recheck: the caller-supplied record is stale when any of
        // the library's rows carries a terminal stored state after the
        // fetch gate read it. The withdrawal lands inside this committed
        // transaction, so the refusal cannot roll it back.
        let stored = crate::license::read_license_states(&tx, &src.library)?;
        if let Some(terminal) = deactivate_terminal(&tx, &src.library, &stored)? {
            tx.commit().map_err(StoreError::Sql)?;
            return Err(StoreError::LicenseNotApproved { status: terminal });
        }

        if crate::license::withdraw_expired_library(&tx, &src.library)? {
            tx.commit()?;
            #[cfg(feature = "embeddings")]
            if embeddings.is_some() {
                return Err(StoreError::EmbeddingsNotApproved {
                    status: devdocs_model::LicenseStatus::Expired,
                });
            }
            return Err(StoreError::LicenseNotApproved {
                status: devdocs_model::LicenseStatus::Expired,
            });
        }

        check_generation(&tx, src, expected_generation)?;

        // A stored `pending_review` is the operator's reopen decision: the
        // refusal writes nothing (dropping `tx` rolls back), so the stale
        // record can neither overwrite the state nor reactivate the rows.
        if stored.contains(&devdocs_model::LicenseStatus::PendingReview) {
            return Err(StoreError::LicenseNotApproved {
                status: devdocs_model::LicenseStatus::PendingReview,
            });
        }

        // A stale record must not lift an operator's below-index grant on
        // the upsert target row itself, and a new version row lands at the
        // library's current approval floor
        // (docs/implementation/07 §Atomic publish, point 2).
        let record = gated_record(&tx, src, &stored)?;
        #[cfg(feature = "embeddings")]
        if embeddings.is_some() {
            let status = devdocs_model::LicenseStatus::least_privileged(
                stored
                    .iter()
                    .copied()
                    .chain(std::iter::once(record.license_status)),
            )
            .unwrap_or(record.license_status);
            if status.rank() < devdocs_model::LicenseStatus::ApprovedEmbed.rank() {
                return Err(StoreError::EmbeddingsNotApproved { status });
            }
        }
        publish_inside(&tx, &record, chunks, metadata)?;
        #[cfg(feature = "embeddings")]
        if let Some((vectors, model)) = embeddings {
            write_embeddings(&tx, &record, chunks, vectors, model)?;
        }
        tx.commit().map_err(StoreError::Sql)?;
        Ok(record.license_status)
    }

    /// Records the terminal license state and deactivates every source
    /// published from `origin_url`, whatever its library or version. The
    /// add path calls this when the gate refuses a previously indexed
    /// source: the refusal fires before any publish, so the publish-time
    /// withdrawal cannot run. A source that was never published matches no
    /// row. One transaction: every matched row flips to `status` and
    /// `active = 0`, and each row whose status actually changes appends one
    /// `auto:withdraw` audit line (docs/implementation/07 §License gate).
    /// Returns the number of rows withdrawn — every match, changed or not.
    ///
    /// # Errors
    /// [`StoreError::LockPoisoned`] or [`StoreError::Sql`] on failures.
    pub fn withdraw_source_by_origin_url(
        &self,
        origin_url: &str,
        status: devdocs_model::LicenseStatus,
    ) -> Result<usize, StoreError> {
        let mut conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows = select_withdrawal_rows(&tx, "WHERE origin_url = ?1", params![origin_url])?;
        let withdrawn = withdraw_rows(&tx, &rows, status)?;
        tx.commit().map_err(StoreError::Sql)?;
        Ok(withdrawn)
    }

    /// Records the terminal license state and deactivates the matching
    /// source row. A source that was never published matches no row. One
    /// transaction: the row flips to the terminal state and `active = 0`,
    /// and it appends one `auto:withdraw` audit line only when its status
    /// actually changes (docs/implementation/07 §License gate).
    ///
    /// # Errors
    /// [`StoreError::LockPoisoned`] or [`StoreError::Sql`] on failures.
    fn withdraw_source(&self, src: &devdocs_model::SourceRecord) -> Result<(), StoreError> {
        let mut conn = self.conn.lock().map_err(|_| StoreError::LockPoisoned)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows = select_withdrawal_rows(
            &tx,
            "WHERE library = ?1 COLLATE NOCASE AND version = ?2 AND kind = ?3 \
             AND origin_url = ?4",
            params![
                src.library,
                src.version,
                src.kind.as_str(),
                src.origin_url.as_str(),
            ],
        )?;
        withdraw_rows(&tx, &rows, src.license_status)?;
        tx.commit().map_err(StoreError::Sql)?;
        Ok(())
    }
}

fn deactivate_terminal(
    tx: &rusqlite::Transaction<'_>,
    library: &str,
    stored: &[devdocs_model::LicenseStatus],
) -> Result<Option<devdocs_model::LicenseStatus>, StoreError> {
    let terminal = stored.iter().copied().find(|state| state.is_terminal());
    if terminal.is_some() {
        deactivate_library(tx, library)?;
    }
    Ok(terminal)
}

fn deactivate_library(tx: &rusqlite::Transaction<'_>, library: &str) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE sources SET active = 0 WHERE library = ?1 COLLATE NOCASE",
        params![library],
    )?;
    Ok(())
}

/// Loads the rows a withdrawal matches: `(source_id, library,
/// license_status)` per row, selected with the given `WHERE` clause.
fn select_withdrawal_rows(
    tx: &rusqlite::Transaction<'_>,
    where_clause: &str,
    where_params: impl rusqlite::Params,
) -> Result<Vec<(i64, String, String)>, StoreError> {
    let mut statement = tx
        .prepare(&format!(
            "SELECT source_id, library, license_status FROM sources {where_clause}"
        ))
        .map_err(StoreError::Sql)?;
    let rows = statement
        .query_map(where_params, |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .map_err(StoreError::Sql)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(StoreError::Sql)?;
    Ok(rows)
}

/// Flips the loaded rows to `status` and `active = 0`, appending one
/// `auto:withdraw` audit line per row whose stored status actually
/// changes — a row already in `status` deactivates silently
/// (docs/implementation/07 §License gate). Returns the number of rows
/// withdrawn: every loaded row, changed or not.
fn withdraw_rows(
    tx: &rusqlite::Transaction<'_>,
    rows: &[(i64, String, String)],
    status: devdocs_model::LicenseStatus,
) -> Result<usize, StoreError> {
    for (source_id, library, from) in rows {
        tx.execute(
            "UPDATE sources SET license_status = ?1, active = 0 WHERE source_id = ?2",
            params![status.as_str(), source_id],
        )
        .map_err(StoreError::Sql)?;
        if from.as_str() != status.as_str() {
            crate::license::append_audit(
                tx,
                library,
                from,
                status.as_str(),
                crate::license::AUTO_WITHDRAW_OPERATOR,
                None,
            )?;
        }
    }
    Ok(rows.len())
}

/// The row-scoped TOCTOU decisions, run after the library-wide rechecks:
/// a stored below-index state on the upsert target row — keyed exactly
/// like the publish upsert — refuses (a stale record must not lift an
/// operator's lower-tier grant), and a target row that does not exist yet
/// floors the record at the library's least-privileged stored state, so a
/// mid-fetch operator advance cannot be stranded by the record's gate-time
/// snapshot (docs/implementation/07 §Atomic publish, point 2) — and the
/// floor lands only when it allows indexing: a floor below the index stage
/// refuses, since the store must not flip a source to `active` below
/// `approved_index` (docs/implementation/09 §License gate enforcement
/// points, point 2). The
/// record's status lands only on a new row: an existing target row keeps
/// its stored status (the upsert's DO-UPDATE never touches
/// `license_status`), and a fresh library (no stored states) leaves a new
/// row at the record's status.
fn gated_record(
    tx: &rusqlite::Transaction<'_>,
    src: &devdocs_model::SourceRecord,
    stored: &[devdocs_model::LicenseStatus],
) -> Result<devdocs_model::SourceRecord, StoreError> {
    let target_row_status = stored_target_row_status(tx, src)?;
    if let Some(status) = target_row_status
        .filter(|state| state.rank() < devdocs_model::LicenseStatus::ApprovedIndex.rank())
    {
        return Err(StoreError::LicenseNotApproved { status });
    }
    let mut record = src.clone();
    if let Some(status) = target_row_status {
        record.license_status = status;
    } else if let Some(floor) =
        devdocs_model::LicenseStatus::least_privileged(stored.iter().copied())
    {
        if floor.rank() < devdocs_model::LicenseStatus::ApprovedIndex.rank() {
            return Err(StoreError::LicenseNotApproved { status: floor });
        }
        record.license_status = floor;
    }
    Ok(record)
}

/// The row-scoped TOCTOU check: reads the upsert target row's stored
/// license state — keyed exactly like the publish upsert — at any rank;
/// `None` when the row does not exist yet. The below-index refusal derives
/// from it, and a `None` target lets the publish land a new version row at
/// the library's current approval floor instead of the stale gate-time
/// snapshot the record carries
/// (docs/implementation/07 §Atomic publish, point 2).
fn stored_target_row_status(
    tx: &rusqlite::Transaction<'_>,
    src: &devdocs_model::SourceRecord,
) -> Result<Option<devdocs_model::LicenseStatus>, StoreError> {
    let raw: Option<String> = tx
        .query_row(
            "SELECT license_status FROM sources \
             WHERE library = ?1 AND version = ?2 AND kind = ?3 \
             AND origin_url = ?4",
            params![
                src.library,
                src.version,
                src.kind.as_str(),
                src.origin_url.as_str(),
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(StoreError::Sql)?;
    Ok(raw.and_then(|raw| devdocs_model::LicenseStatus::parse(&raw)))
}

/// The publish-side seed recheck: a configured expiry that has already
/// passed refuses when the library records no date at all — the seed
/// (`?9`) lands exactly when `MAX(license_expires_at)` over the library is
/// NULL, so with any row dated the config date is inert and legal re-syncs
/// keep working (docs/implementation/07 §Atomic publish, point 2).
pub(crate) fn refuse_passed_configured_seed(
    tx: &rusqlite::Transaction<'_>,
    src: &devdocs_model::SourceRecord,
) -> Result<(), StoreError> {
    if let Some(seed) = src.license_expires_at.as_ref() {
        let max: Option<String> = tx
            .query_row(
                "SELECT MAX(license_expires_at) FROM sources \
                 WHERE library = ?1 COLLATE NOCASE",
                params![src.library],
                |row| row.get(0),
            )
            .map_err(StoreError::Sql)?;
        let today = time::OffsetDateTime::now_utc().date().to_string();
        if max.is_none() && seed.as_str() <= today.as_str() {
            return Err(StoreError::ConfiguredExpiryPassed { date: seed.clone() });
        }
    }
    Ok(())
}

/// Runs the whole publish sequence inside `tx`. A new version row inherits
/// the library's latest stored `license_expires_at`, a fresh library takes
/// the configured expiry, and an operator-stamped date never clobbers
/// (docs/implementation/07 §Atomic publish).
fn publish_inside(
    tx: &rusqlite::Transaction<'_>,
    src: &devdocs_model::SourceRecord,
    chunks: &[NewChunk],
    metadata: Option<&crate::SyncMetadata>,
) -> Result<(), StoreError> {
    refuse_passed_configured_seed(tx, src)?;
    let source_id: i64 = tx
        .query_row(
            "INSERT INTO sources(library, version, kind, origin_url, commit_sha, license, \
             license_status, fetched_at, license_expires_at, active) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, \
             COALESCE((SELECT MAX(license_expires_at) FROM sources \
             WHERE library = ?1 COLLATE NOCASE), ?9), 0) \
             ON CONFLICT(library, version, kind, origin_url) DO UPDATE SET \
             commit_sha = excluded.commit_sha, license = excluded.license, \
             fetched_at = excluded.fetched_at, generation = generation + 1, \
             license_expires_at = COALESCE(license_expires_at, excluded.license_expires_at), \
             active = 0 \
             RETURNING source_id",
            params![
                src.library,
                src.version,
                src.kind.as_str(),
                src.origin_url.as_str(),
                src.commit_sha,
                src.license,
                src.license_status.as_str(),
                rfc3339_utc(src.fetched_at)?,
                src.license_expires_at,
            ],
            |row| row.get(0),
        )
        .map_err(StoreError::Sql)?;

    // Deactivate the old generation: the chunk delete fires the FTS delete
    // trigger, and symbols plus session_trajectory cascade.
    tx.execute(
        "DELETE FROM chunks WHERE source_id = ?1",
        params![source_id],
    )
    .map_err(StoreError::Sql)?;

    insert_chunks(tx, source_id, chunks)?;
    if let Some(metadata) = metadata {
        crate::sync::write_metadata(tx, source_id, metadata)?;
    } else {
        tx.execute("DELETE FROM sync_state WHERE source_id = ?1", [source_id])?;
    }

    tx.execute(
        "UPDATE sources SET active = 1 WHERE source_id = ?1",
        params![source_id],
    )
    .map_err(StoreError::Sql)?;
    Ok(())
}

/// Inserts the new chunk set and their symbol rows.
fn insert_chunks(
    tx: &rusqlite::Transaction<'_>,
    source_id: i64,
    chunks: &[NewChunk],
) -> Result<(), StoreError> {
    let mut insert = tx
        .prepare(
            "INSERT INTO chunks(source_id, content_hash, section_path, symbol, text, \
             token_count, ordinal, page_url, quarantined, review_flagged, rule_names, \
             code_caution, extractor) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        )
        .map_err(StoreError::Sql)?;
    for chunk in chunks {
        let section_path = serde_json::to_string(&chunk.section_path)?;
        let rule_names = if chunk.rule_names.is_empty() {
            None
        } else {
            Some(chunk.rule_names.join(","))
        };
        insert
            .execute(params![
                source_id,
                &chunk.content_hash[..],
                section_path,
                chunk.symbol.as_ref().map(|sym| sym.name.as_str()),
                chunk.text,
                i64::from(chunk.token_count),
                i64::from(chunk.ordinal),
                chunk.page_url.as_deref(),
                i64::from(chunk.quarantined),
                i64::from(chunk.review_flagged),
                rule_names,
                i64::from(chunk.code_caution),
                chunk.extractor,
            ])
            .map_err(StoreError::Sql)?;
        let chunk_id = tx.last_insert_rowid();
        // `OR IGNORE` on the (symbol, chunk_id) primary key keeps a repeat
        // insert of the same generation a no-op.
        for sym in &chunk.symbols {
            tx.execute(
                "INSERT OR IGNORE INTO symbols(symbol, chunk_id, kind) VALUES (?1, ?2, ?3)",
                params![sym.name, chunk_id, sym.kind],
            )
            .map_err(StoreError::Sql)?;
        }
    }
    Ok(())
}

/// Formats a fetched-at instant as RFC 3339 UTC.
fn rfc3339_utc(instant: time::OffsetDateTime) -> Result<String, StoreError> {
    instant
        .replace_offset(time::UtcOffset::UTC)
        .format(&Rfc3339)
        .map_err(StoreError::Timestamp)
}

#[cfg(feature = "embeddings")]
fn write_embeddings(
    tx: &rusqlite::Transaction<'_>,
    src: &devdocs_model::SourceRecord,
    chunks: &[NewChunk],
    vectors: &[crate::QuantizedVector],
    model: &str,
) -> Result<(), StoreError> {
    let Some(first) = vectors.first() else {
        return Ok(());
    };
    let dims = i64::try_from(first.dims)
        .map_err(|_| StoreError::InvalidEmbeddings("dimension overflow"))?;
    let identity = format!("binary-sign-le-f32-v1:{model}:{dims}");
    let remaining: i64 = tx.query_row("SELECT count(*) FROM chunks_vec", [], |row| row.get(0))?;
    let previous: Option<String> = tx
        .query_row(
            "SELECT value FROM meta WHERE key = 'embedding_generation'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if remaining > 0 && previous.as_deref() != Some(identity.as_str()) {
        return Err(StoreError::InvalidEmbeddings(
            "model or format does not match existing vectors",
        ));
    }
    for (key, value) in [
        ("embedding_generation", identity),
        ("embedding_model", model.to_owned()),
        ("embedding_dimensions", dims.to_string()),
    ] {
        tx.execute("INSERT INTO meta(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value", params![key, value])?;
    }
    let source_id: i64 = tx.query_row(
        "SELECT source_id FROM sources WHERE library = ?1 AND version = ?2 AND kind = ?3 AND origin_url = ?4",
        params![src.library, src.version, src.kind.as_str(), src.origin_url.as_str()], |row| row.get(0)
    )?;
    for (chunk, vector) in chunks.iter().zip(vectors) {
        let id: i64 = tx.query_row(
            "SELECT chunk_id FROM chunks WHERE source_id = ?1 AND ordinal = ?2",
            params![source_id, i64::from(chunk.ordinal)],
            |row| row.get(0),
        )?;
        tx.execute(
            "INSERT INTO chunks_vec(chunk_id, vec, dims) VALUES (?1, ?2, ?3)",
            params![id, vector.bytes, dims],
        )?;
    }
    Ok(())
}

-- Migration 0006: the extractor identity on chunks.
--
-- Source of truth: docs/implementation/06 §Schema, docs/implementation/07
-- §Segmentation algorithm. Applied migrations never change: a schema change is
-- a new migration file (docs/implementation/06 §Migrations).
--
-- Records the extractor that produced the chunk text. Non-destructive: the
-- default backfills legacy rows.

ALTER TABLE chunks ADD COLUMN extractor TEXT NOT NULL DEFAULT 'segment';

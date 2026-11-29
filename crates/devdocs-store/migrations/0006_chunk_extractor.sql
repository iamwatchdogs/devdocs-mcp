-- Migration 0006: the extractor identity on chunks.
--
-- Source of truth: docs/implementation/06 §Schema, docs/implementation/07
-- §Segmentation algorithm. Applied migrations never change: a schema change is
-- a new migration file (docs/implementation/06 §Migrations).
--
-- Records the extractor that produced the chunk text, recorded at ingest
-- (docs/implementation/07 §Segmentation algorithm). Non-destructive: existing
-- chunks carry the default and stay served. The default backfills legacy
-- rows truthfully — every ingest path shipped so far segments through the
-- one shared segmenter, so 'segment' is the true extractor of every
-- existing row.

ALTER TABLE chunks ADD COLUMN extractor TEXT NOT NULL DEFAULT 'segment';

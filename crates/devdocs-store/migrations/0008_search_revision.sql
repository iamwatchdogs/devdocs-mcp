-- Track changes that can affect ranked search without counting session claims.
CREATE TABLE search_revision (revision INTEGER NOT NULL);
INSERT INTO search_revision(revision) VALUES (0);
CREATE TRIGGER search_revision_sources_insert AFTER INSERT ON sources BEGIN UPDATE search_revision SET revision = revision + 1; END;
CREATE TRIGGER search_revision_sources_update AFTER UPDATE ON sources BEGIN UPDATE search_revision SET revision = revision + 1; END;
CREATE TRIGGER search_revision_sources_delete AFTER DELETE ON sources BEGIN UPDATE search_revision SET revision = revision + 1; END;
CREATE TRIGGER search_revision_chunks_insert AFTER INSERT ON chunks BEGIN UPDATE search_revision SET revision = revision + 1; END;
CREATE TRIGGER search_revision_chunks_update AFTER UPDATE ON chunks BEGIN UPDATE search_revision SET revision = revision + 1; END;
CREATE TRIGGER search_revision_chunks_delete AFTER DELETE ON chunks BEGIN UPDATE search_revision SET revision = revision + 1; END;
CREATE TRIGGER search_revision_symbols_insert AFTER INSERT ON symbols BEGIN UPDATE search_revision SET revision = revision + 1; END;
CREATE TRIGGER search_revision_symbols_update AFTER UPDATE ON symbols BEGIN UPDATE search_revision SET revision = revision + 1; END;
CREATE TRIGGER search_revision_symbols_delete AFTER DELETE ON symbols BEGIN UPDATE search_revision SET revision = revision + 1; END;

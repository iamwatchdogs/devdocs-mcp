-- Keep only the root validator; source_id identifies the exact requested URL.
PRAGMA secure_delete = ON;
DELETE FROM sync_etags
WHERE NOT EXISTS (SELECT 1 FROM sources s
                  WHERE s.source_id = sync_etags.source_id
                    AND s.origin_url = sync_etags.url);
UPDATE sync_etags SET url = 'root';
CREATE TRIGGER sync_etags_root_insert BEFORE INSERT ON sync_etags
WHEN NEW.url <> 'root'
BEGIN
  SELECT RAISE(ABORT, 'sync ETag key must be root');
END;
CREATE TRIGGER sync_etags_root_update BEFORE UPDATE OF url ON sync_etags
WHEN NEW.url <> 'root'
BEGIN
  SELECT RAISE(ABORT, 'sync ETag key must be root');
END;

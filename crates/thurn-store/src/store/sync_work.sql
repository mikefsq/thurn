CREATE INDEX IF NOT EXISTS messages_dirty_flags ON messages(folder_id) WHERE flags != synced_flags;
CREATE INDEX IF NOT EXISTS messages_dirty_keywords ON messages(folder_id) WHERE keywords != synced_keywords;
CREATE INDEX IF NOT EXISTS messages_missing_bodies ON messages(folder_id, received DESC, uid, size)
    WHERE body_state = 0;

CREATE INDEX IF NOT EXISTS messages_partial_bodies ON messages(folder_id, received DESC, uid, size)
    WHERE body_state = 3;
CREATE TRIGGER IF NOT EXISTS jmap_partial_received AFTER UPDATE OF body_state ON messages
WHEN OLD.body_state = 3 AND NEW.body_state != 3 BEGIN
    DELETE FROM jmap_body_retries WHERE message = NEW.id;
END;

-- Both Bogofilter passes look for recent local mail across all folders.
-- Explicit feedback also applies to old mail, by full or partial digest.
CREATE INDEX IF NOT EXISTS messages_local_received ON messages(received DESC, folder_id, flags)
    WHERE body_state IN (1, 3);
CREATE INDEX IF NOT EXISTS messages_by_partial_sha ON messages(partial_sha256)
    WHERE partial_sha256 IS NOT NULL;

CREATE TABLE IF NOT EXISTS pending_checks (
    message INTEGER PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
    date INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS pending_checks_by_date ON pending_checks(date DESC, message DESC);

-- Maildir imports can already have a body when inserted. Server sync usually adds it later.
CREATE TRIGGER IF NOT EXISTS pending_checks_insert AFTER INSERT ON messages
WHEN NEW.body_state IN (1, 3) BEGIN
    INSERT INTO pending_checks SELECT NEW.id, NEW.date
        WHERE NOT EXISTS (SELECT 1 FROM checks WHERE message = NEW.id)
        ON CONFLICT(message) DO UPDATE SET date = excluded.date;
END;

CREATE TRIGGER IF NOT EXISTS pending_checks_change AFTER UPDATE OF body_state, date ON messages
WHEN NEW.body_state != OLD.body_state OR NEW.date != OLD.date BEGIN
    DELETE FROM pending_checks WHERE message = NEW.id;
    INSERT INTO pending_checks SELECT NEW.id, NEW.date
        WHERE NEW.body_state IN (1, 3) AND NOT EXISTS (SELECT 1 FROM checks WHERE message = NEW.id);
END;

CREATE TRIGGER IF NOT EXISTS pending_checks_done AFTER INSERT ON checks BEGIN
    DELETE FROM pending_checks WHERE message = NEW.message;
END;

-- A changed spam or malware verdict invalidates the saved report.
CREATE TRIGGER IF NOT EXISTS pending_checks_invalidate AFTER DELETE ON checks BEGIN
    INSERT INTO pending_checks SELECT id, date FROM messages
        WHERE id = OLD.message AND body_state IN (1, 3)
        ON CONFLICT(message) DO UPDATE SET date = excluded.date;
END;

-- Rebuildable correspondent index. Mail and address books remain authoritative.
CREATE TABLE IF NOT EXISTS contact_state (
    id INTEGER PRIMARY KEY CHECK(id=1), seq INTEGER NOT NULL DEFAULT -1,
    folders TEXT NOT NULL DEFAULT '[]', signature TEXT NOT NULL DEFAULT '',
    directory_dirty INTEGER NOT NULL DEFAULT 1, directory_read INTEGER NOT NULL DEFAULT 0
);
INSERT OR IGNORE INTO contact_state(id) VALUES(1);
CREATE TABLE IF NOT EXISTS contact_senders (
    key TEXT PRIMARY KEY, name TEXT NOT NULL, email TEXT NOT NULL, n INTEGER NOT NULL, last INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS contact_recipients (
    message INTEGER NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    slot INTEGER NOT NULL, key TEXT NOT NULL, email TEXT NOT NULL, name TEXT, date INTEGER NOT NULL,
    PRIMARY KEY(message,slot)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS contact_recipients_by_address ON contact_recipients(key,date DESC,message DESC,slot);
CREATE TABLE IF NOT EXISTS contact_directory (
    key TEXT PRIMARY KEY, name TEXT, email TEXT NOT NULL, members TEXT NOT NULL DEFAULT '[]'
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS contact_people (
    key TEXT PRIMARY KEY, name TEXT, name_key TEXT NOT NULL, email TEXT NOT NULL, email_key TEXT NOT NULL,
    sent INTEGER NOT NULL, received INTEGER NOT NULL, last INTEGER NOT NULL, last_sent INTEGER NOT NULL,
    in_book INTEGER NOT NULL, members TEXT NOT NULL, is_self INTEGER NOT NULL,
    site TEXT NOT NULL, score_base REAL NOT NULL
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS contact_people_by_name ON contact_people(name_key) WHERE is_self=0 AND (sent>0 OR in_book=1);
CREATE INDEX IF NOT EXISTS contact_people_by_site ON contact_people(site) WHERE is_self=0 AND (sent>0 OR in_book=1 OR received>=5);
CREATE TABLE IF NOT EXISTS contact_tokens (
    token TEXT NOT NULL, person TEXT NOT NULL REFERENCES contact_people(key) ON DELETE CASCADE,
    PRIMARY KEY(token,person)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS contact_tokens_by_person ON contact_tokens(person);
CREATE TABLE IF NOT EXISTS contact_sites (site TEXT PRIMARY KEY, skeleton TEXT NOT NULL) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS contact_sites_by_skeleton ON contact_sites(skeleton);
CREATE TABLE IF NOT EXISTS contact_site_parts (
    part TEXT NOT NULL, site TEXT NOT NULL REFERENCES contact_sites(site) ON DELETE CASCADE,
    PRIMARY KEY(part,site)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS contact_parts_by_site ON contact_site_parts(site);
CREATE TABLE IF NOT EXISTS contact_dirty (key TEXT PRIMARY KEY) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS contact_recipient_removed AFTER DELETE ON contact_recipients BEGIN
    INSERT OR IGNORE INTO contact_dirty VALUES(old.key);
END;
CREATE TRIGGER IF NOT EXISTS contact_recipient_added AFTER INSERT ON contact_recipients BEGIN
    INSERT OR IGNORE INTO contact_dirty VALUES(new.key);
END;
CREATE TRIGGER IF NOT EXISTS contact_cards_added AFTER INSERT ON cards BEGIN UPDATE contact_state SET directory_dirty=1; END;
CREATE TRIGGER IF NOT EXISTS contact_cards_changed AFTER UPDATE ON cards BEGIN UPDATE contact_state SET directory_dirty=1; END;
CREATE TRIGGER IF NOT EXISTS contact_cards_removed AFTER DELETE ON cards BEGIN UPDATE contact_state SET directory_dirty=1; END;
CREATE TRIGGER IF NOT EXISTS contact_books_added AFTER INSERT ON books BEGIN UPDATE contact_state SET directory_dirty=1; END;
CREATE TRIGGER IF NOT EXISTS contact_books_changed AFTER UPDATE ON books BEGIN UPDATE contact_state SET directory_dirty=1; END;
CREATE TRIGGER IF NOT EXISTS contact_books_removed AFTER DELETE ON books BEGIN UPDATE contact_state SET directory_dirty=1; END;

use super::Store;

impl Store {
    /// Only background sync workers call this after ten idle seconds. Keep
    /// cache limits, prepared statements, schemas and browsing connections
    /// unchanged; SQLite releases clean, unpinned pages on this connection.
    pub(crate) fn release_idle_memory(&mut self) {
        if !self.db.is_autocommit() {
            return;
        }
        if let Err(error) = self.db.release_memory() {
            log::debug!("idle SQLite cache release: {error:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Paths;

    fn status(store: &Store, op: i32) -> i32 {
        let (mut current, mut high) = (0, 0);
        // The connection is alive and exclusively used by this test.
        let result = unsafe {
            rusqlite::ffi::sqlite3_db_status(store.db.handle(), op, &mut current, &mut high, 0)
        };
        assert_eq!(result, rusqlite::ffi::SQLITE_OK);
        current
    }

    #[test]
    fn idle_release_preserves_queries_statements_limits_and_transactions() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths {
            config_file: dir.path().join("config.toml"),
            data_dir: dir.path().join("data"),
        };
        let mut store = Store::open(&paths)?;
        store.db.execute_batch(
            "CREATE TABLE cache_fixture (id INTEGER PRIMARY KEY, data BLOB);
            WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<2000)
            INSERT INTO cache_fixture SELECT x, zeroblob(2048) FROM n;",
        )?;
        let read = |s: &Store| -> rusqlite::Result<i64> {
            s.db.prepare_cached("SELECT sum(length(data)) FROM cache_fixture")?
                .query_row([], |r| r.get(0))
        };
        let expected = read(&store)?;
        let limit: i64 = store
            .db
            .pragma_query_value(None, "cache_size", |r| r.get(0))?;
        let before = status(&store, rusqlite::ffi::SQLITE_DBSTATUS_CACHE_USED);
        let statements = status(&store, rusqlite::ffi::SQLITE_DBSTATUS_STMT_USED);
        store.release_idle_memory();
        assert!(status(&store, rusqlite::ffi::SQLITE_DBSTATUS_CACHE_USED) < before / 4);
        assert_eq!(
            status(&store, rusqlite::ffi::SQLITE_DBSTATUS_STMT_USED),
            statements
        );
        assert_eq!(
            store
                .db
                .pragma_query_value(None, "cache_size", |r| r.get::<_, i64>(0))?,
            limit
        );
        assert_eq!(read(&store)?, expected);
        store
            .db
            .execute_batch("BEGIN; DELETE FROM cache_fixture WHERE id=1;")?;
        store.release_idle_memory();
        assert!(!store.db.is_autocommit());
        assert_eq!(read(&store)?, expected - 2048);
        store.db.execute_batch("ROLLBACK")?;
        assert_eq!(read(&store)?, expected);
        Ok(())
    }
}

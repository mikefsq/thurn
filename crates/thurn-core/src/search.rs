//! Search queries, with the tests that need the store.
pub use thurn_base::search::*;

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;

    #[test]
    fn search_input_is_bound() -> Result<()> {
        let (_dir, ctx, store, folder, _, _) = crate::sync::maildir_tests::fixture();
        let header = crate::store::parse_header(1, b"Subject: marker\r\n\r\n", None, 19, 0);
        store.insert_headers(folder, &[header])?;
        let conn = rusqlite::Connection::open(ctx.paths.db())?;
        let snapshot = || conn.query_row(
            "SELECT (SELECT COUNT(*) FROM messages), group_concat(sql) FROM sqlite_schema", [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        );
        let before = snapshot()?;
        assert_eq!(before.0, 1);
        for input in ["'; DROP TABLE messages; --", "\" OR 1=1 --", "%", "_"] {
            let (sql, params) = parse(input)?.sql("SELECT m.id", None, true);
            assert!(!params.is_empty());
            assert_eq!(conn.prepare(&sql)?.parameter_count(), params.len());
            assert!(store.search(input, None, 10)?.is_empty());
            assert_eq!(snapshot()?, before);
        }
        Ok(())
    }

    #[test]
    fn server_scope_is_resolved_before_contacting_accounts() -> Result<()> {
        let (_dir, ctx, ..) = crate::sync::maildir_tests::fixture();
        let mut cfg: crate::config::Config = toml::from_str("")?;
        let mut a = ctx.acct;
        a.display_name = Some("Work mail".into());
        let mut b = a.clone();
        b.name = "b".into();
        b.display_name = None;
        cfg.accounts = vec![a, b];
        let targets = |cfg: &crate::config::Config, input: &str| {
            parse(&cfg.resolve_search(input)).unwrap().server_accounts(cfg)
                .map(|a| a.name.clone()).collect::<Vec<_>>()
        };
        assert_eq!(targets(&cfg, "report"), ["a", "b"]);
        assert_eq!(targets(&cfg, "account:\"Work mail\" report"), ["a"]);
        assert_eq!(targets(&cfg, "account:b report"), ["b"]);
        for input in ["account:a account:b report", "account:unknown report", "account: report", "is:read"] {
            assert!(targets(&cfg, input).is_empty(), "{input}");
        }
        cfg.accounts[1].mail_enabled = false;
        assert!(targets(&cfg, "report account:b").is_empty());
        Ok(())
    }
}

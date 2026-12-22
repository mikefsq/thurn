//! Search queries.
//! Relative mail age uses sync windows (m or mo means 30 days). Durations use m for minutes.
//!
//! ```text
//! budget report            match every word and allow prefix matches on the last
//! "quarterly report"       phrase
//! from:bob  to:carol       match part of a sender or recipient name or address
//! from-address:alice@example.org  match a whole sender address, ignoring case
//! subject:invoice          substring of the subject
//! filename:pdf             substring of an attachment name
//! body:widgets             word in the message text only
//! flag:blue  match a flagged message by color
//! is:unread is:read is:flagged is:answered is:draft is:suspicious is:dangerous
//! is:vip                      sender is in the local VIP list
//! is:new-sender               first message from that sender (message checks)
//! is:spam is:virus           (local filters, if installed)
//! has:attachment
//! in:INBOX  in:proofs      folder (full name, last part, or role: inbox, sent…)
//! account:work
//! after:2026-01-01 before:2026-06 on:2026-05-04  local dates
//! newer:30d older:1y
//! larger:5M smaller:100K
//! ```

use crate::config::{parse_size, parse_window, Window};
use anyhow::{Result, bail};
use jiff::{Timestamp, ToSpan, civil::Date, tz::TimeZone};

/// Parsed filters and full-text expressions for SQL generation.
#[derive(Debug, Default, PartialEq)]
pub struct Query {
    /// Each word or phrase can match a different field of one message.
    pub words: Vec<String>,
    /// FTS5 expression for the substring index.
    pub substrings: Option<String>,
    /// Extra SQL conditions with their parameters (m = messages, f = folders).
    pub conditions: Vec<(String, Vec<String>)>,
    /// The plain words and phrases, for asking a server to search too.
    pub text: Vec<String>,
    /// Account terms are conjunctive, just like their SQL predicates.
    accounts: Vec<String>,
    needs_content: bool,
}

fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// Resolve both ends at local midnight. A civil day can be 23 or 25 hours.
fn date(s: &str, zone: &TimeZone, end: bool) -> Result<i64> {
    let parts: Vec<_> = s.split('-').collect();
    let (y, m, d, period) = match parts.as_slice() {
        [y] => (y.parse()?, 1, 1, 1.year()),
        [y, m] => (y.parse()?, m.parse()?, 1, 1.month()),
        [y, m, d] => (y.parse()?, m.parse()?, d.parse()?, 1.day()),
        _ => bail!("bad date {s:?} (use YYYY, YYYY-MM or YYYY-MM-DD)"),
    };
    let day = Date::new(y, m, d).map_err(|_| anyhow::anyhow!("bad date {s:?}"))?;
    let day = if end { day.checked_add(period)? } else { day };
    Ok(zone.to_timestamp(day.at(0, 0, 0, 0))?.as_second())
}

fn ago(s: &str) -> Result<i64> {
    match parse_window(s)? {
        Window::Days(d) => Ok(Timestamp::now().as_second() - d as i64 * 86400),
        _ => bail!("use a duration like 30d, 6m, 1y"),
    }
}

/// Byte ranges of editable terms, including the quotes in subject:"a b".
pub fn term_ranges(q: &str) -> impl Iterator<Item = std::ops::Range<usize>> + '_ {
    let mut start = 0;
    let mut quoted = false;
    q.char_indices().chain([(q.len(), ' ')]).filter_map(move |(i, c)| {
        if c == '"' { quoted = !quoted; }
        if i == q.len() || (!quoted && c.is_whitespace()) {
            let term = start..i;
            start = i + c.len_utf8();
            if !term.is_empty() { return Some(term); }
        }
        None
    })
}

pub(crate) fn tokens(q: &str) -> Vec<String> {
    term_ranges(q).map(|r| q[r].to_string()).collect()
}

/// Only a complete scope operator overrides the folder selected in Mail.
pub fn explicit_scope(q: &str) -> bool {
    term_ranges(q).any(|r| q[r].split_once(':').is_some_and(|(key, value)| {
        (key.eq_ignore_ascii_case("in") || key.eq_ignore_ascii_case("account"))
            && !value.trim_matches('"').is_empty()
    }))
}

/// Identify searches that require downloaded bodies or attachment metadata.
pub fn needs_body(q: &str) -> bool {
    parse(q).is_ok_and(|q| q.needs_content || !q.text.is_empty())
}

pub fn parse(q: &str) -> Result<Query> {
    parse_in(q, &TimeZone::system())
}

fn parse_in(q: &str, zone: &TimeZone) -> Result<Query> {
    let mut words: Vec<String> = vec![];
    let mut subs: Vec<String> = vec![];
    let mut q_out = Query::default();
    let toks = tokens(q);
    let last_plain = toks.iter().rposition(|t| !t.contains(':') && !t.starts_with('"'));
    for (i, tok) in toks.iter().enumerate() {
        let (key, val) = match tok.split_once(':') {
            Some((k, v)) if !k.is_empty() && !k.starts_with('"') => (Some(k.to_ascii_lowercase()), v.trim_matches('"').to_string()),
            _ => (None, tok.trim_matches('"').to_string()),
        };
        if key.as_deref() == Some("account") {
            // An incomplete explicit account must never broaden a remote search.
            q_out.accounts.push(val.clone());
        }
        if val.is_empty() {
            continue;
        }
        q_out.needs_content |= matches!(key.as_deref(), Some("body" | "filename" | "has"));
        let cond = |sql: &str, params: Vec<String>| (sql.to_string(), params);
        match key.as_deref() {
            None => {
                let phrase = tok.starts_with('"');
                let star = if !phrase && Some(i) == last_plain { "*" } else { "" };
                words.push(format!("{}{star}", quote(&val)));
                q_out.text.push(val);
            }
            Some(k @ ("from" | "to" | "subject" | "filename")) => {
                let col = match k {
                    "from" => "sender",
                    "to" => "recipients",
                    "filename" => "attachments",
                    _ => "subject",
                };
                if val.chars().count() >= 3 {
                    subs.push(format!("{col}:{}", quote(&val)));
                } else {
                    words.push(format!("{col}:{}*", quote(&val)));
                }
            }
            Some("from-address") => q_out.conditions.push(cond("m.sender_addr = ? COLLATE NOCASE", vec![val])),
            Some("body") => words.push(format!("body:{}", quote(&val))),
            Some("flag") => {
                let color = crate::store::FlagColor::ALL.into_iter()
                    .find(|c| c.name().eq_ignore_ascii_case(&val))
                    .ok_or_else(|| anyhow::anyhow!("unknown flag color: {val}"))?;
                q_out.conditions.push(cond("m.flags & 4 != 0", vec![]));
                q_out.conditions.push((format!("{} = ?", crate::store::FLAG_COLOR_SQL), vec![color.name().into()]));
            }
            Some("is") => q_out.conditions.push(match val.to_ascii_lowercase().as_str() {
                "unread" | "new" => cond("m.flags & 1 = 0", vec![]),
                "read" | "seen" => cond("m.flags & 1 != 0", vec![]),
                "vip" => cond("m.sender_addr COLLATE NOCASE IN (SELECT address FROM vip_senders)", vec![]),
                "flagged" | "starred" => cond("m.flags & 4 != 0", vec![]),
                "answered" | "replied" => cond("m.flags & 2 != 0", vec![]),
                "draft" => cond("m.flags & 16 != 0", vec![]),
                // message checks (checks.rs): 2 suspicious, 3 dangerous
                "suspicious" => cond("EXISTS (SELECT 1 FROM checks c WHERE c.message = m.id AND c.level >= 2)", vec![]),
                "dangerous" => cond("EXISTS (SELECT 1 FROM checks c WHERE c.message = m.id AND c.level >= 3)", vec![]),
                "new-sender" => cond("EXISTS (SELECT 1 FROM checks c WHERE c.message = m.id AND c.new_sender)", vec![]),
                "spam" => cond("EXISTS (SELECT 1 FROM filters x WHERE x.message = m.id AND x.spam = 'S')", vec![]),
                "virus" => cond("(SELECT CASE WHEN s.digest IS NULL THEN x.virus ELSE s.signature END FROM (SELECT 1) LEFT JOIN filters x ON x.message=m.id LEFT JOIN malware_scans s ON s.digest=m.sha256) IS NOT NULL", vec![]),
                other => bail!("unknown is:{other} (unread, read, vip, flagged, answered, draft, suspicious, dangerous, new-sender, spam, virus)"),
            }),
            Some("has") => match val.to_ascii_lowercase().as_str() {
                "attachment" | "attachments" => {
                    q_out.conditions.push(cond("EXISTS (SELECT 1 FROM attachments a WHERE a.message = m.id)", vec![]))
                }
                other => bail!("unknown has:{other} (attachment)"),
            },
            Some("in") => q_out.conditions.push(cond(
                "(lower(f.name) = lower(?) OR substr(lower(f.name), -length(?) - 1) = '/' || lower(?) OR f.special = lower(?))",
                vec![val.clone(), val.clone(), val.clone(), val],
            )),
            Some("account") => q_out.conditions.push(cond("f.account = ?", vec![val])),
            // Stored tag searches use server keywords resolved from configured names.
            Some("tag") => q_out.conditions.push(cond("instr(' ' || lower(m.keywords) || ' ', ' ' || lower(?) || ' ') > 0", vec![val])),
            Some(k @ ("after" | "before" | "on")) => {
                if k != "before" {
                    q_out.conditions.push(cond("m.date >= ?", vec![date(&val, zone, false)?.to_string()]));
                }
                if k != "after" {
                    q_out.conditions.push(cond("m.date < ?", vec![date(&val, zone, k == "on")?.to_string()]));
                }
            }
            Some("newer") => q_out.conditions.push(cond("m.date >= ?", vec![ago(&val)?.to_string()])),
            Some("older") => q_out.conditions.push(cond("m.date < ?", vec![ago(&val)?.to_string()])),
            Some("larger") => q_out.conditions.push(cond("m.size > ?", vec![parse_size(&val)?.to_string()])),
            Some("smaller") => q_out.conditions.push(cond("m.size < ?", vec![parse_size(&val)?.to_string()])),
            Some(other) => {
                // Treat unknown prefixes as ordinary text so URLs and times remain searchable.
                let _ = other;
                words.push(quote(tok));
                q_out.text.push(tok.clone());
            }
        }
    }
    q_out.words = words;
    q_out.substrings = (!subs.is_empty()).then(|| subs.join(" AND "));
    Ok(q_out)
}

impl Query {
    /// Pass a query parsed after Config::resolve_search. Filter before sending
    /// any search terms, including when no enabled account matches the scope.
    pub fn server_accounts<'a>(&'a self, cfg: &'a crate::config::Config) -> impl Iterator<Item = &'a crate::config::Account> {
        cfg.mail_accounts().filter(|a| !self.text.is_empty() && self.accounts.iter().all(|name| name == &a.name))
    }

    pub(crate) fn accept_server_text(&mut self) {
        // Only unqualified FTS terms are also in text. The server has not
        // checked body:, short header prefixes or attachment names.
        self.words.retain(|word| !word.starts_with('"'));
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty() && self.substrings.is_none() && self.conditions.is_empty()
    }

    /// SQL selecting matching message ids (and their columns) newest first.
    pub fn sql(&self, select: &str, ids: Option<usize>, split_bodies: bool) -> (String, Vec<String>) {
        let (mut sql, params) = self.matching_sql(select, ids, split_bodies);
        sql.push_str(" ORDER BY m.date DESC");
        (sql, params)
    }

    pub(crate) fn matching_sql(&self, select: &str, ids: Option<usize>, split_bodies: bool) -> (String, Vec<String>) {
        let mut sql = format!("{select} FROM messages m JOIN folders f ON f.id = m.folder_id WHERE 1 = 1");
        let mut params = vec![];
        if !split_bodies && !self.words.is_empty() {
            sql.push_str(" AND m.id IN (SELECT rowid FROM fts WHERE fts MATCH ?)");
            params.push(self.words.join(" AND "));
        } else {
            // Intersect by message, not by FTS row. A phrase stays intact, but
            // different words can match the subject and the body respectively.
            for word in &self.words {
                sql.push_str(" AND m.id IN (SELECT rowid FROM fts WHERE fts MATCH ?");
                params.push(word.clone());
                if word.starts_with('"') || word.starts_with("body:") {
                    sql.push_str(" UNION ALL SELECT rowid FROM fts_body WHERE fts_body MATCH ?");
                    params.push(word.clone());
                }
                sql.push(')');
            }
        }
        if let Some(s) = &self.substrings {
            sql.push_str(" AND m.id IN (SELECT rowid FROM fts_sub WHERE fts_sub MATCH ?)");
            params.push(s.clone());
        }
        for (c, p) in &self.conditions {
            sql.push_str(" AND ");
            sql.push_str(c);
            params.extend(p.iter().cloned());
        }
        if let Some(n) = ids {
            sql.push_str(&format!(" AND m.id IN ({})", vec!["?"; n].join(",")));
        }
        (sql, params)
    }
}

/// Ask the server to search message text (for bodies that aren't local).
/// Returns local message ids; their headers are always local.
pub async fn server(acct: &crate::config::Account, paths: &crate::Paths, words: &[String]) -> Result<Vec<i64>> {
    use crate::store::Store;
    if words.is_empty() {
        return Ok(vec![]);
    }
    let store = Store::open(paths)?;
    let mut out = vec![];
    if acct.is_jmap() || acct.receives_graph() {
        let ids = if acct.receives_graph() { crate::graph_inbox::search(acct, paths, words).await? } else { crate::jmap::search_text(acct, paths, words).await? };
        for rid in ids {
            for (fid, uid) in store.rows_for_rid(&acct.name, &rid)? {
                out.extend(store.ids_for_uids(fid, &[uid])?);
            }
        }
    } else {
        let folders: Vec<(i64, String)> = store
            .folders()?
            .into_iter()
            .filter(|f| f.account == acct.name && f.selectable)
            .map(|f| (f.id, f.name))
            .collect();
        let mut link = crate::sync::Link::connect(acct, paths).await?;
        for (fid, name) in folders {
            let uids = link.search_text(&name, words).await?;
            out.extend(store.ids_for_uids(fid, &uids)?);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn which_searches_need_the_text() {
        for q in ["invoice", "12:30", "https://example.org", "from:a body:paid", "\"quarterly report\"", "has:attachment", "filename:pdf", "subject:x total"] {
            assert!(needs_body(q), "{q}");
        }
        for q in ["from:github.com", "subject:\"[thurn]\" to:me", "is:unread tag:work", "from:a larger:1M"] {
            assert!(!needs_body(q), "{q}");
        }
    }

    #[test]
    fn date_filters_use_local_days() {
        let zone = TimeZone::fixed(jiff::tz::offset(-8));
        let q = parse_in("on:2026-12-17", &zone).unwrap();
        assert_eq!(q, parse_in("after:2026-12-17 before:2026-12-18", &zone).unwrap());
        let start = "2026-12-17T08:00:00Z".parse::<Timestamp>().unwrap().as_second();
        let end = "2026-12-18T08:00:00Z".parse::<Timestamp>().unwrap().as_second();
        assert_eq!(q.conditions, [
            ("m.date >= ?".into(), vec![start.to_string()]),
            ("m.date < ?".into(), vec![end.to_string()]),
        ]);
    }

    #[test]
    fn date_filters_cross_dst_and_period_boundaries() -> Result<()> {
        let zone = TimeZone::posix("PST8PDT,M3.2.0,M11.1.0")?;
        for (day, hours) in [("2026-03-08", 23), ("2026-11-01", 25)] {
            let q = parse_in(&format!("on:{day}"), &zone)?;
            let bound = |i: usize| q.conditions[i].1[0].parse::<i64>().unwrap();
            assert_eq!(bound(1) - bound(0), hours * 3600);
        }
        for (period, next) in [("2026", "2027"), ("2026-12", "2027-01"), ("2024-02", "2024-03-01")] {
            assert_eq!(parse_in(&format!("on:{period}"), &zone)?,
                       parse_in(&format!("after:{period} before:{next}"), &zone)?);
        }
        Ok(())
    }

    #[test]
    fn editing_terms_and_folder_scope() {
        assert_eq!(tokens("  from:José\t subject:\"team meeting"), ["from:José", "subject:\"team meeting"]);
        assert!(!explicit_scope(r#"subject:"logged in: work" account: in:"""#));
        assert!(explicit_scope(r#"test IN:"My Folder""#));
        assert!(explicit_scope("ACCOUNT:work"));
    }

    #[test]
    fn parses() {
        let q = parse("budget \"quarterly report\" from:alice is:unread has:attachment filename:pdf in:inbox after:2026-01 larger:1M re").unwrap();
        assert_eq!(q.words, ["\"budget\"", "\"quarterly report\"", "\"re\"*"]);
        assert_eq!(q.substrings.as_deref(), Some("sender:\"alice\" AND attachments:\"pdf\""));
        assert_eq!(parse("to:jo").unwrap().words, ["recipients:\"jo\"*"]);
        assert_eq!(q.text, ["budget", "quarterly report", "re"]);
        assert_eq!(q.conditions.len(), 5);
        assert!(parse("is:bogus").is_err());
        assert!(parse("after:2026-13").is_err());
        assert_eq!(parse("meeting 10:30").unwrap().words, ["\"meeting\"*", "\"10:30\""]);
        assert_eq!(date("2026-12", &TimeZone::UTC, true).unwrap(), date("2027-01", &TimeZone::UTC, false).unwrap());
    }
}

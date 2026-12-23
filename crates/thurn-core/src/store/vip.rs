//! Profile-local address preferences. A VIP never bypasses message checks.
use super::{Store, header_backfill};
use crate::config::{Account, Config};
use anyhow::{Result, ensure};
use rusqlite::params;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Vip {
    pub id: i64,
    pub address: String,
    pub unread: i64,
}

#[derive(Default)]
pub struct VipAlerts {
    pub messages: Vec<(i64, String, String)>,
    /// Newly indexed messages whose authentication headers are still arriving.
    pub pending: Vec<i64>,
}

impl Store {
    pub fn set_vip(&self, address: &str, on: bool) -> Result<()> {
        let address = address.trim();
        let tx = self.db.unchecked_transaction()?;
        let changed = if on {
            ensure!(crate::config::valid_mailbox(address) && !address.contains('"'), "Enter one email address.");
            tx.execute("INSERT OR IGNORE INTO vip_senders(address) VALUES(?1)", [address])?
        } else {
            tx.execute("DELETE FROM vip_senders WHERE address=?1", [address])?
        };
        if changed != 0 {
            // Invalidate cached row decorations once per folder, even for prolific senders.
            tx.execute("INSERT INTO folder_revisions(folder,revision)
                SELECT DISTINCT folder_id,1 FROM messages WHERE sender_addr=?1 COLLATE NOCASE
                ON CONFLICT(folder) DO UPDATE SET revision=revision+1", [address])?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn is_vip(&self, address: &str) -> Result<bool> {
        Ok(self.db.query_row("SELECT EXISTS(SELECT 1 FROM vip_senders WHERE address=?1)", [address], |r| r.get(0))?)
    }

    pub fn vips(&self, folders: &[i64]) -> Result<Vec<Vip>> {
        let mut stmt = self.db.prepare(
            "SELECT v.id, v.address, CASE WHEN ?1='[]' THEN 0 ELSE (SELECT count(*) FROM messages m
                WHERE m.sender_addr=v.address COLLATE NOCASE AND m.flags & 1=0
                AND m.folder_id IN (SELECT value FROM json_each(?1))) END
             FROM vip_senders v ORDER BY v.address")?;
        Ok(stmt.query_map([serde_json::to_string(folders)?], |r| {
            Ok(Vip { id: r.get(0)?, address: r.get(1)?, unread: r.get(2)? })
        })?.collect::<rusqlite::Result<_>>()?)
    }

    /// Filter before applying the alert limit. Only inspect bounded local headers,
    /// without fetching bodies, marking messages read or trusting display names.
    pub fn vip_alerts(&self, cfg: &Config, arrivals: std::ops::RangeInclusive<i64>,
        launched: i64, synced: &[i64], pending: &[i64],
        allow: impl Fn(&mail_parser::Message, &Account, &str) -> bool) -> Result<VipAlerts>
    {
        let since = jiff::Timestamp::now().as_second() - 86_400;
        let mut stmt = self.db.prepare(
            "SELECT f.account, f.dir, m.file, m.id, m.sender, m.subject, v.address
             FROM messages m JOIN folders f ON f.id=m.folder_id JOIN vip_senders v ON v.address=m.sender_addr
             WHERE (m.id BETWEEN ?1 AND ?2 OR m.id IN (SELECT value FROM json_each(?3)))
             AND f.special='inbox' AND m.flags & 1=0
             AND coalesce(nullif(m.received,0),m.date) >= CASE WHEN f.id IN (SELECT value FROM json_each(?4))
                 THEN ?5 ELSE max(?5,?6) END ORDER BY m.id DESC")?;
        let mut rows = stmt.query(params![arrivals.start(), arrivals.end(), serde_json::to_string(pending)?,
            serde_json::to_string(synced)?, since, launched])?;
        let mut alerts = VipAlerts::default();
        while let Some(row) = rows.next()? {
            let account: String = row.get(0)?;
            let Some(acct) = cfg.mail_accounts().find(|a| a.name == account) else { continue };
            let id = row.get(3)?;
            if matches!(row.get_ref(2)?, rusqlite::types::ValueRef::Null) {
                alerts.pending.push(id);
                continue;
            }
            let (path, _) = self.message_path(row)?;
            let Ok(Some(raw)) = header_backfill::read_header(&path) else { continue };
            let Some(msg) = mail_parser::MessageParser::default().parse_headers(raw.as_slice()) else { continue };
            let address: String = row.get(6)?;
            if allow(&msg, acct, &address) {
                alerts.messages.push((id, row.get(4)?, row.get(5)?));
                if alerts.messages.len() == 51 { break; }
            }
        }
        Ok(alerts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{parse_header, test_util::followup_store, SEEN};

    #[test]
    fn vip_membership_is_exact_and_decoration_expires() -> Result<()> {
        let (_dir, s, inbox) = followup_store()?;
        let archive = s.upsert_folder("b", "Archive", None, Some("archive"), true)?;
        let insert = |folder, uid, address: &str, flags| {
            let raw = format!("From: Alice <{address}>\r\nSubject: Test\r\n\r\n");
            s.insert_headers(folder, &[parse_header(uid, raw.as_bytes(), Some(1), 50, flags)])
        };
        insert(inbox, 1, "alice@example.org", 0)?;
        insert(inbox, 2, "alice@example.org.evil", 0)?;
        insert(archive, 1, "Alice@example.org", 0)?;
        insert(archive, 2, "alice@example.org", SEEN)?;
        let revision = s.folder_revision(&[inbox])?;
        assert!(s.set_vip("Alice", true).is_err());
        s.set_vip(" Alice@example.org ", true)?;
        s.set_vip("alice@example.org", true)?;
        assert!(s.folder_revision(&[inbox])? > revision);
        let vips = s.vips(&[inbox, archive])?;
        assert_eq!(vips.len(), 1);
        assert_eq!(vips[0].unread, 2);
        assert_eq!(s.vips(&[inbox])?[0].unread, 1);
        assert_eq!(s.list(&[inbox])?.iter().filter(|r| r.vip).count(), 1);
        assert_eq!(s.search("is:vip", Some(&[inbox, archive]), 10)?.len(), 3);
        assert_eq!(s.search(r#"from-address:"Alice@example.org" is:vip is:unread"#, Some(&[archive]), 10)?.len(), 1);
        s.set_vip("ALICE@example.org", false)?;
        assert!(s.vips(&[])?.is_empty());
        assert!(!s.list(&[inbox])?.iter().any(|r| r.vip));
        Ok(())
    }

    #[test]
    fn vip_alerts_check_headers_before_notifying() -> Result<()> {
        let (_dir, s, inbox) = followup_store()?;
        let mut cfg: Config = toml::from_str(r#"
            [[account]]
            name="a"
            [[account.identity]]
            address="me@example.org"
            [account.imap]
            host="imap.gmail.com"
            user="me"
            [account.auth]
            method="password"
            password="unused"
        "#)?;
        let now = jiff::Timestamp::now().as_second();
        s.set_vip("alice@example.org", true)?;
        let pass = "Authentication-Results: mx.google.com; dmarc=pass header.from=example.org\r\n";
        let fail = "Authentication-Results: mx.google.com; dmarc=fail header.from=example.org\r\n";
        let add = |uid, sender: &str, checks: &str, flags| -> Result<String> {
            let raw = format!("{checks}From: Alice <{sender}>\r\nSubject: {uid}\r\n\r\nHello");
            s.insert_headers(inbox, &[parse_header(uid, raw.as_bytes(), Some(now), raw.len() as u32, flags)])?;
            if uid != 7 { s.store_body(inbox, uid, raw.as_bytes())?; }
            Ok(raw)
        };
        let alice = "alice@example.org";
        add(1, alice, pass, 0)?;
        add(2, alice, fail, 0)?;
        add(3, alice, &format!("{pass}{fail}"), 0)?;
        add(4, alice, "", 0)?;
        add(5, "other@example.org", pass, 0)?;
        add(6, alice, pass, SEEN)?;
        let later = add(7, alice, pass, 0)?;
        let max = s.max_message_id()?;
        let alerts = crate::checks::vip_alerts(&s, &cfg, 1..=max, now, &[], &[])?;
        assert_eq!(alerts.messages.iter().map(|r| r.2.as_str()).collect::<Vec<_>>(), ["4","1"]);
        assert_eq!(alerts.pending, [max]);
        cfg.view.vip_verified = true;
        let strict = crate::checks::vip_alerts(&s, &cfg, 1..=max, now, &[], &[])?;
        assert_eq!(strict.messages.len(), 1);
        assert_eq!(strict.messages[0].2, "1");
        s.store_body(inbox, 7, later.as_bytes())?;
        let retry = crate::checks::vip_alerts(&s, &cfg, max+1..=max, now, &[], &strict.pending)?;
        assert_eq!(retry.messages[0].2, "7");
        assert!(retry.pending.is_empty());
        assert!(crate::checks::vip_alerts(&s, &cfg, 1..=max, now+10, &[], &[])?.messages.is_empty());
        Ok(())
    }
}

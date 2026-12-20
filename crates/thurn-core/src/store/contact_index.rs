//! Durable, incrementally maintained history; queries return only their results.
use super::*;
use crate::compose::{Addr, parse_addrs};
use crate::config::Config;
use crate::contacts::{Contact, Directory};
use std::collections::BTreeSet;

pub(super) const SCHEMA: &str = include_str!("contact_index.sql");
const COLUMNS: &str = "p.name,p.email,p.sent,p.received,p.last,p.last_sent,p.in_book,p.members,
    (p.in_book=0 AND p.last_sent<=coalesce((SELECT at FROM forgotten WHERE address=p.email COLLATE NOCASE),-9223372036854775808))";
const OFFERED: &str = "p.is_self=0 AND (p.in_book=1 OR (p.sent>0 AND p.last_sent>coalesce((SELECT at FROM forgotten WHERE address=p.email COLLATE NOCASE),-9223372036854775808)))";
const ORDER: &str = "p.score_base/(1.0+max(?1-p.last,0)/31536000.0) DESC,p.key";

fn read(r: &rusqlite::Row<'_>) -> rusqlite::Result<Contact> {
    let members: String = r.get(7)?;
    let members: Vec<(Option<String>, String)> = serde_json::from_str(&members).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, Box::new(e))
    })?;
    Ok(Contact {
        name: r.get(0)?,
        email: r.get(1)?,
        sent: r.get(2)?,
        received: r.get(3)?,
        last: r.get(4)?,
        last_sent: r.get(5)?,
        in_book: r.get(6)?,
        members: members
            .into_iter()
            .map(|(name, email)| Addr { name, email })
            .collect(),
        forgotten: r.get(8)?,
    })
}

pub(crate) fn prefix_end(s: &str) -> Option<String> {
    let mut chars: Vec<char> = s.chars().collect();
    while let Some(c) = chars.pop() {
        let mut n = c as u32 + 1;
        if n == 0xd800 {
            n = 0xe000;
        }
        if let Some(next) = char::from_u32(n) {
            chars.push(next);
            return Some(chars.into_iter().collect());
        }
    }
    None
}

fn tokens(c: &Contact) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for s in [Some(c.email.as_str()), c.name.as_deref()]
        .into_iter()
        .flatten()
    {
        let s = s.to_lowercase();
        if !s.is_empty() {
            out.insert(s.clone());
        }
        out.extend(
            s.split(|c: char| c.is_whitespace() || "._-@<>\"',".contains(c))
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        );
    }
    out
}

/// Symmetric deletion candidates cover one insertion/deletion/substitution or
/// adjacent transposition. The original checker still verifies every candidate.
pub(crate) fn site_parts(label: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::from([label.to_owned()]);
    for (i, c) in label.char_indices() {
        out.insert(format!("{}{}", &label[..i], &label[i + c.len_utf8()..]));
    }
    out
}

impl Store {
    pub fn contact_index_ready(&self) -> Result<bool> {
        Ok(self
            .db
            .query_row("SELECT seq>=0 FROM contact_state WHERE id=1", [], |r| {
                r.get(0)
            })?)
    }

    /// Publish one atomic index generation. No process retains all contacts.
    pub(crate) fn refresh_contacts(&self, cfg: &Config, force_directory: bool) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.db,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let (previous,old_folders,old_signature,dirty,read_at):(i64,String,String,bool,i64)=tx.query_row(
            "SELECT seq,folders,signature,directory_dirty,directory_read FROM contact_state WHERE id=1",[],
            |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)))?;
        let now = jiff::Timestamp::now().as_second();
        let seq = self.change_seq()?;
        let folders: Vec<i64> = tx
            .prepare("SELECT id FROM folders WHERE special='sent' ORDER BY id")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let folders = serde_json::to_string(&folders)?;
        let identities: Vec<_> = cfg
            .accounts
            .iter()
            .flat_map(|a| a.identities.iter().map(|i| i.address.as_str()))
            .collect();
        let books: Vec<_> = crate::addressbook::accounts(cfg)
            .into_iter()
            .map(|a| a.name.clone())
            .collect();
        let signature = serde_json::to_string(&(identities, books))?;
        let reset: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM changes WHERE seq>?1 AND kind='history')",
            [previous],
            |r| r.get(0),
        )?;
        let full = reset
            || previous < 0
            || previous > seq
            || (previous != seq && !super::changes_cover(&tx, previous)?);
        let directory = force_directory
            || dirty
            || signature != old_signature
            || now - read_at >= 3600
            || previous < 0;
        if previous == seq && !directory && folders == old_folders {
            tx.commit()?;
            return Ok(());
        }
        if full {
            tx.execute_batch("INSERT OR IGNORE INTO contact_dirty SELECT key FROM contact_senders;
                DELETE FROM contact_senders;
                INSERT INTO contact_senders SELECT lower(sender_addr),max(sender),sender_addr,count(*),max(date)
                    FROM messages WHERE sender_addr!='' GROUP BY lower(sender_addr);
                INSERT OR IGNORE INTO contact_dirty SELECT key FROM contact_senders;")?;
        } else if seq != previous {
            tx.execute("INSERT OR IGNORE INTO contact_dirty SELECT old_sender FROM changes WHERE seq>?1 AND old_sender IS NOT NULL",[previous])?;
            tx.execute("INSERT OR IGNORE INTO contact_dirty SELECT lower(m.sender_addr) FROM changes c JOIN messages m ON m.id=c.message
                WHERE c.seq>?1 AND c.kind IN ('position','layout','thread','history') AND m.sender_addr!=''",[previous])?;
            // Iterate a stable key set; refreshing sender aggregates does not
            // mutate it. These lookups use messages_sender_history.
            let mut keys = tx.prepare("SELECT key FROM contact_dirty")?;
            let mut rows = keys.query([])?;
            while let Some(row) = rows.next()? {
                let key: String = row.get(0)?;
                tx.execute("DELETE FROM contact_senders WHERE key=?1", [&key])?;
                tx.execute("INSERT INTO contact_senders SELECT ?1,max(sender),sender_addr,count(*),max(date)
                    FROM messages WHERE sender_addr!='' AND lower(sender_addr)=?1 HAVING count(*)>0",[&key])?;
            }
        }
        if full || folders != old_folders {
            tx.execute("DELETE FROM contact_recipients", [])?;
            let mut q=tx.prepare("SELECT m.id,m.recipients,m.date FROM messages m JOIN folders f ON f.id=m.folder_id WHERE f.special='sent' AND m.recipients!=''")?;
            let mut rows = q.query([])?;
            while let Some(r) = rows.next()? {
                self.index_recipients(r.get(0)?, r.get::<_, String>(1)?.as_str(), r.get(2)?)?;
            }
        } else if seq != previous {
            // Materialize only changed message IDs on disk; deletions have
            // already dirtied their old recipients via the FK trigger.
            tx.execute_batch("CREATE TEMP TABLE IF NOT EXISTS contact_messages(id INTEGER PRIMARY KEY); DELETE FROM contact_messages;")?;
            tx.execute("INSERT OR IGNORE INTO contact_messages SELECT message FROM changes WHERE seq>?1 AND kind IN ('position','layout','thread','history')",[previous])?;
            let mut q = tx.prepare("SELECT id FROM contact_messages")?;
            let mut rows = q.query([])?;
            while let Some(r) = rows.next()? {
                let id: i64 = r.get(0)?;
                tx.execute("DELETE FROM contact_recipients WHERE message=?1", [id])?;
                let source:Option<(String,i64)>=tx.query_row("SELECT m.recipients,m.date FROM messages m JOIN folders f ON f.id=m.folder_id WHERE m.id=?1 AND f.special='sent'",[id],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
                if let Some((raw, date)) = source {
                    self.index_recipients(id, &raw, date)?;
                }
            }
            tx.execute("DELETE FROM contact_messages", [])?;
        }
        if directory {
            tx.execute_batch("INSERT OR IGNORE INTO contact_dirty SELECT key FROM contact_directory; DELETE FROM contact_directory;")?;
            let data = Directory::read(self, cfg)?;
            for a in data.people {
                let key = a.email.trim().to_ascii_lowercase();
                tx.execute("INSERT INTO contact_directory(key,name,email) VALUES(?1,?2,?3)
                    ON CONFLICT(key) DO UPDATE SET name=coalesce(excluded.name,contact_directory.name)",params![key,a.name,a.email])?;
            }
            for (i, c) in data.groups.into_iter().enumerate() {
                let members: Vec<_> = c.members.into_iter().map(|a| (a.name, a.email)).collect();
                tx.execute(
                    "INSERT INTO contact_directory(key,name,email,members) VALUES(?1,?2,'',?3)",
                    params![
                        format!("#group:{i}"),
                        c.name,
                        serde_json::to_string(&members)?
                    ],
                )?;
            }
            tx.execute(
                "INSERT OR IGNORE INTO contact_dirty SELECT key FROM contact_directory",
                [],
            )?;
            if signature != old_signature {
                tx.execute(
                    "INSERT OR IGNORE INTO contact_dirty SELECT key FROM contact_people",
                    [],
                )?;
            }
        }
        tx.execute_batch("CREATE TEMP TABLE IF NOT EXISTS contact_changed_sites(site TEXT PRIMARY KEY) WITHOUT ROWID; DELETE FROM contact_changed_sites;")?;
        loop {
            let keys: Vec<String> = tx
                .prepare("SELECT key FROM contact_dirty LIMIT 256")?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            if keys.is_empty() {
                break;
            }
            for key in keys {
                self.index_person(cfg, &key, now)?;
                tx.execute("DELETE FROM contact_dirty WHERE key=?1", [key])?;
            }
        }
        self.index_sites()?;
        tx.execute("UPDATE contact_state SET seq=?1,folders=?2,signature=?3,directory_dirty=0,directory_read=?4 WHERE id=1",
            params![seq,folders,signature,if directory {now}else{read_at}])?;
        tx.commit()?;
        self.db.release_memory()?;
        Ok(())
    }

    fn index_recipients(&self, id: i64, raw: &str, date: i64) -> Result<()> {
        let mut q=self.db.prepare_cached("INSERT INTO contact_recipients(message,slot,key,email,name,date) VALUES(?1,?2,?3,?4,?5,?6)")?;
        for (slot, a) in parse_addrs(raw).into_iter().enumerate() {
            let name = a.name.filter(|n| !n.trim().is_empty() && !n.contains('@'));
            q.execute(params![
                id,
                slot as i64,
                a.email.trim().to_ascii_lowercase(),
                a.email,
                name,
                date
            ])?;
        }
        Ok(())
    }

    fn index_person(&self, cfg: &Config, key: &str, now: i64) -> Result<()> {
        self.db.execute("INSERT OR IGNORE INTO contact_changed_sites SELECT site FROM contact_people WHERE key=?1 AND site!=''",[key])?;
        let sender: Option<(String, String, u32, i64)> = self
            .db
            .prepare_cached("SELECT name,email,n,last FROM contact_senders WHERE key=?1")?
            .query_row([key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .optional()?;
        let (sent, last_sent): (u32, i64) = self
            .db
            .prepare_cached(
                "SELECT count(*),coalesce(max(date),0) FROM contact_recipients WHERE key=?1",
            )?
            .query_row([key], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let directory: Option<(Option<String>, String, String)> = self
            .db
            .prepare_cached("SELECT name,email,members FROM contact_directory WHERE key=?1")?
            .query_row([key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        if sender.is_none() && sent == 0 && directory.is_none() {
            self.db
                .execute("DELETE FROM contact_people WHERE key=?1", [key])?;
            return Ok(());
        }
        let mut c = Contact {
            name: None,
            email: key.into(),
            sent,
            received: 0,
            last: last_sent,
            last_sent,
            in_book: directory.is_some(),
            members: vec![],
            forgotten: false,
        };
        if let Some((name, email, n, last)) = sender {
            c.name = (!name.trim().is_empty() && !name.contains('@')).then_some(name);
            c.email = email.trim().to_owned();
            c.received = n;
            c.last = c.last.max(last);
        } else if sent > 0 {
            c.email=self.db.prepare_cached("SELECT email FROM contact_recipients WHERE key=?1 ORDER BY date DESC,message DESC,slot LIMIT 1")?.query_row([key],|r|r.get(0))?;
        }
        if c.name.is_none() && sent > 0 {
            c.name=self.db.prepare_cached("SELECT name FROM contact_recipients WHERE key=?1 AND name IS NOT NULL ORDER BY date DESC,message DESC,slot LIMIT 1")?.query_row([key],|r|r.get(0)).optional()?;
        }
        let mut members = "[]".to_owned();
        if let Some((name, email, raw)) = directory {
            if name.is_some() {
                c.name = name;
            }
            if c.received == 0 && sent == 0 {
                c.email = email;
            }
            members = raw;
            if c.email.is_empty() {
                c.last = now;
            }
        }
        if !c.email.is_empty() && !c.email.contains('@') {
            self.db
                .execute("DELETE FROM contact_people WHERE key=?1", [key])?;
            return Ok(());
        }
        let own = !c.email.is_empty() && cfg.accounts.iter().any(|a| a.is_me(&c.email));
        let site = c
            .email
            .rsplit_once('@')
            .map(|(_, d)| crate::checks::site(d))
            .unwrap_or_default();
        self.db.execute("INSERT INTO contact_people(key,name,name_key,email,email_key,sent,received,last,last_sent,in_book,members,is_self,site,score_base)
            VALUES(?1,?2,?3,?4,?14,?5,?6,?7,?8,?9,?10,?11,?12,?13)
            ON CONFLICT(key) DO UPDATE SET name=excluded.name,name_key=excluded.name_key,email=excluded.email,email_key=excluded.email_key,sent=excluded.sent,
            received=excluded.received,last=excluded.last,last_sent=excluded.last_sent,in_book=excluded.in_book,members=excluded.members,
            is_self=excluded.is_self,site=excluded.site,score_base=excluded.score_base",
            params![key,c.name,c.name.as_deref().unwrap_or("").trim().to_lowercase(),c.email,c.sent,c.received,c.last,c.last_sent,c.in_book,members,own,site,c.score_base(),c.email.to_lowercase()])?;
        self.db
            .execute("DELETE FROM contact_tokens WHERE person=?1", [key])?;
        if !own && (c.sent > 0 || c.in_book) {
            let mut q = self.db.prepare_cached(
                "INSERT OR IGNORE INTO contact_tokens(token,person) VALUES(?1,?2)",
            )?;
            for token in tokens(&c) {
                q.execute(params![token, key])?;
            }
        }
        if !site.is_empty() {
            self.db.execute(
                "INSERT OR IGNORE INTO contact_changed_sites VALUES(?1)",
                [site],
            )?;
        }
        Ok(())
    }

    fn index_sites(&self) -> Result<()> {
        let mut q = self.db.prepare("SELECT site FROM contact_changed_sites")?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let site: String = r.get(0)?;
            let known:bool=self.db.prepare_cached("SELECT EXISTS(SELECT 1 FROM contact_people WHERE site=?1 AND is_self=0 AND (sent>0 OR in_book=1 OR received>=5))")?.query_row([&site],|r|r.get(0))?;
            if !known {
                self.db
                    .execute("DELETE FROM contact_sites WHERE site=?1", [site])?;
                continue;
            }
            let label = site.split('.').next().unwrap_or("");
            if self.db.execute(
                "INSERT OR IGNORE INTO contact_sites VALUES(?1,?2)",
                params![site, crate::checks::skeleton(label)],
            )? == 0
            {
                continue;
            }
            let mut insert = self
                .db
                .prepare_cached("INSERT OR IGNORE INTO contact_site_parts VALUES(?1,?2)")?;
            for part in site_parts(label) {
                insert.execute(params![part, site])?;
            }
        }
        self.db.execute("DELETE FROM contact_changed_sites", [])?;
        Ok(())
    }

    /// Small, message-specific input to the existing sender checker. In particular,
    /// a common display name needs only its highest-ranked address and a same-site
    /// witness, not every matching contact.
    pub(crate) fn sender_history(
        &self,
        name: Option<&str>,
        from: &str,
        reply: Option<&str>,
    ) -> Result<crate::checks::History> {
        // Several small lookups must see the same published generation.
        let _snapshot = if self.db.is_autocommit() { Some(self.db.unchecked_transaction()?) } else { None };
        let mut h = crate::checks::History::default();
        let from = from.to_ascii_lowercase();
        let domain = idna::domain_to_unicode(from.rsplit_once('@').map_or("", |(_, d)| d)).0;
        let site = crate::checks::site(&domain);
        for address in std::iter::once(from.clone()).chain(reply.map(str::to_ascii_lowercase)) {
            let known:bool=self.db.prepare_cached("SELECT EXISTS(SELECT 1 FROM contact_people WHERE key=?1 AND is_self=0 AND (sent>0 OR in_book=1))")?
                .query_row([&address],|r|r.get(0))?;
            if known {
                h.written.insert(address);
            }
        }
        if let Some(name) = name {
            let name = name.trim().to_lowercase();
            let sql = format!(
                "SELECT email FROM contact_people p WHERE name_key=?2 AND email!='' AND is_self=0 AND (sent>0 OR in_book=1) ORDER BY {ORDER} LIMIT 1"
            );
            let first: Option<String> = self
                .db
                .prepare_cached(&sql)?
                .query_row(params![jiff::Timestamp::now().as_second(), name], |r| {
                    r.get(0)
                })
                .optional()?;
            if let Some(first) = first {
                let mut addresses = vec![first.to_ascii_lowercase()];
                let same:Option<String>=self.db.prepare_cached("SELECT email FROM contact_people INDEXED BY contact_people_by_name WHERE name_key=?1 AND site=?2 AND email!='' AND is_self=0 AND (sent>0 OR in_book=1) LIMIT 1")?
                    .query_row(params![name,site],|r|r.get(0)).optional()?;
                if let Some(same) = same {
                    addresses.push(same.to_ascii_lowercase());
                }
                h.names.insert(name, addresses);
            }
        }
        let mut exact = self
            .db
            .prepare_cached("SELECT site FROM contact_sites WHERE site=?1")?;
        // Include real-site membership and known-site prefixes of an impostor domain.
        for candidate in std::iter::once(site.as_str())
            .chain(domain.match_indices('.').map(|(i, _)| &domain[..i]))
        {
            if let Some(s) = exact
                .query_row([candidate], |r| r.get::<_, String>(0))
                .optional()?
            {
                h.sites.insert(s);
            }
        }
        let label = site.split('.').next().unwrap_or("");
        let mut sk = self
            .db
            .prepare_cached("SELECT site FROM contact_sites WHERE skeleton=?1")?;
        for s in sk.query_map([crate::checks::skeleton(label)], |r| r.get::<_, String>(0))? {
            h.sites.insert(s?);
        }
        let mut parts = self
            .db
            .prepare_cached("SELECT site FROM contact_site_parts WHERE part=?1")?;
        for part in site_parts(label) {
            for s in parts.query_map([part], |r| r.get::<_, String>(0))? {
                h.sites.insert(s?);
            }
        }
        Ok(h)
    }

    pub fn suggest_contacts(&self, typed: &str, limit: usize) -> Result<Vec<Contact>> {
        let q = typed.trim().to_lowercase();
        if q.chars().count() < 2 || limit == 0 {
            return Ok(vec![]);
        }
        let end = prefix_end(&q);
        let upper = if end.is_some() {
            "token<?3"
        } else {
            "?3 IS NULL"
        };
        let sql = format!(
            "SELECT {COLUMNS} FROM contact_people p WHERE p.key IN
            (SELECT person FROM contact_tokens WHERE token>=?2 AND ({upper})) AND {OFFERED}
            ORDER BY {ORDER} LIMIT ?4"
        );
        Ok(self
            .db
            .prepare_cached(&sql)?
            .query_map(
                params![jiff::Timestamp::now().as_second(), q, end, limit as i64],
                read,
            )?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn collected_contacts(&self, query: &str, limit: usize) -> Result<Vec<Contact>> {
        let q = query.to_lowercase();
        let sql=format!("SELECT {COLUMNS} FROM contact_people p WHERE {OFFERED} AND p.in_book=0
            AND (?2='' OR instr(p.email_key,?2)>0 OR instr(p.name_key,?2)>0) ORDER BY {ORDER} LIMIT ?3");
        Ok(self
            .db
            .prepare_cached(&sql)?
            .query_map(
                params![jiff::Timestamp::now().as_second(), q, limit as i64],
                read,
            )?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn all_contacts(&self) -> Result<Vec<Contact>> {
        let sql =
            format!("SELECT {COLUMNS} FROM contact_people p WHERE p.is_self=0 ORDER BY {ORDER}");
        Ok(self
            .db
            .prepare_cached(&sql)?
            .query_map([jiff::Timestamp::now().as_second()], read)?
            .collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
#[path = "contact_index_tests.rs"]
mod tests;

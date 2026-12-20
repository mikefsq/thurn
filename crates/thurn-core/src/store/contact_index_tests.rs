use super::*;
use crate::{Paths, store::parse_header};

fn fixture() -> Result<(Store, tempfile::TempDir, Config)> {
    let dir = tempfile::tempdir()?;
    let paths = Paths {
        config_file: dir.path().join("config.toml"),
        data_dir: dir.path().join("data"),
    };
    std::fs::write(&paths.config_file, "")?;
    Ok((
        Store::open(&paths)?,
        dir,
        Config::existing(&paths.config_file)?,
    ))
}

fn header(uid: u32, to: &str, date: i64) -> super::super::Header {
    let raw = format!("From: Sender Name <Sender@Example.org>\r\nTo: {to}\r\n\r\n");
    parse_header(uid, raw.as_bytes(), Some(date), 200, 0)
}

fn matches_rebuild(store: &Store, cfg: &Config) -> Result<()> {
    store.refresh_contacts(cfg, false)?;
    let incremental = store.all_contacts()?;
    store.db.execute("UPDATE contact_state SET seq=-1", [])?;
    store.refresh_contacts(cfg, false)?;
    assert_eq!(incremental, store.all_contacts()?);
    Ok(())
}

#[test]
fn incremental_edits_moves_deletions_and_pruned_changes() -> Result<()> {
    let (store, _dir, cfg) = fixture()?;
    let inbox = store.upsert_folder("a", "Inbox", None, Some("inbox"), true)?;
    let sent = store.upsert_folder("a", "Sent", None, Some("sent"), true)?;
    store.insert_headers(inbox, &[header(1, "First <first@example.org>", 100)])?;
    store.refresh_contacts(&cfg, false)?;
    assert!(store.suggest_contacts("first", 8)?.is_empty());
    store.insert_headers(
        sent,
        &[
            header(2, "MixedRecipient@Example.org", 100),
            header(3, "Mélanie <MixedRecipient@Example.org>", 200),
        ],
    )?;
    matches_rebuild(&store, &cfg)?;
    let c = store.suggest_contacts("mé", 8)?.remove(0);
    assert_eq!(
        (c.name.as_deref(), c.email.as_str(), c.sent),
        (Some("Mélanie"), "MixedRecipient@Example.org", 2)
    );
    store.db.execute(
        "UPDATE messages SET recipients='Other <other@example.org>' WHERE uid=3",
        [],
    )?;
    matches_rebuild(&store, &cfg)?;
    assert_eq!(store.suggest_contacts("mixed", 8)?[0].name, None);
    store
        .db
        .execute("UPDATE messages SET folder_id=?1 WHERE uid=1", [sent])?;
    matches_rebuild(&store, &cfg)?;
    assert_eq!(store.suggest_contacts("first", 8)?.len(), 1);
    store.db.execute(
        "UPDATE messages SET sender_addr='changed@example.net',date=date+100 WHERE uid=3",
        [],
    )?;
    matches_rebuild(&store, &cfg)?;
    store.db.execute("DELETE FROM messages WHERE uid=3", [])?;
    matches_rebuild(&store, &cfg)?;
    assert!(store.suggest_contacts("other", 8)?.is_empty());
    store.db.execute("UPDATE messages SET date=date+100", [])?;
    store.prune_changes(1)?;
    matches_rebuild(&store, &cfg)?;
    store
        .db
        .execute("UPDATE folders SET special=NULL WHERE id=?1", [sent])?;
    matches_rebuild(&store, &cfg)?;
    assert!(store.suggest_contacts("mixed", 8)?.is_empty());
    store
        .db
        .execute("UPDATE folders SET special='sent' WHERE id=?1", [sent])?;
    matches_rebuild(&store, &cfg)?;
    store
        .db
        .execute("DELETE FROM folders WHERE id=?1", [sent])?;
    matches_rebuild(&store, &cfg)?;
    assert!(store.all_contacts()?.is_empty());
    Ok(())
}

#[test]
fn forgotten_recipients_saved_contacts_and_literal_prefixes() -> Result<()> {
    let (store, _dir, cfg) = fixture()?;
    let sent = store.upsert_folder("a", "Sent", None, Some("sent"), true)?;
    let inbox = store.upsert_folder("a", "Inbox", None, Some("inbox"), true)?;
    let now = jiff::Timestamp::now().as_second();
    store.insert_headers(
        sent,
        &[header(
            1,
            "Old Name <Mixed@Example.org>, Wild <a%b@example.org>, Under <a_b@example.org>",
            now - 100,
        )],
    )?;
    store.refresh_contacts(&cfg, false)?;
    assert!(store.suggest_contacts("m", 8)?.is_empty());
    assert_eq!(store.suggest_contacts("a%", 8)?[0].email, "a%b@example.org");
    assert_eq!(store.suggest_contacts("a_", 8)?[0].email, "a_b@example.org");
    store.forget_addresses(&["MIXED@example.org".into()])?;
    assert!(store.suggest_contacts("mixed", 8)?.is_empty());
    assert!(
        store
            .sender_history(Some("Old Name"), "mixed@example.org", None)?
            .written
            .contains("mixed@example.org")
    );
    let mut incoming = header(1, "mixed@example.org", now + 10);
    incoming.sender_addr = "mixed@example.org".into();
    store.insert_headers(inbox, &[incoming])?;
    store.refresh_contacts(&cfg, false)?;
    assert!(
        store.suggest_contacts("mixed", 8)?.is_empty(),
        "incoming mail must not revive a removed recipient"
    );
    let book = store.upsert_book(crate::config::LOCAL_PIM, "local:test", "People")?;
    store.put_card(book,"mixed.vcf","1","BEGIN:VCARD\r\nVERSION:3.0\r\nUID:mixed\r\nFN:Élodie Saved\r\nEMAIL:Mixed@Example.org\r\nEND:VCARD\r\n")?;
    store.refresh_contacts(&cfg, false)?;
    assert_eq!(
        store.suggest_contacts("élo", 8)?[0].name.as_deref(),
        Some("Élodie Saved")
    );
    assert!(
        store.collected_contacts("mixed", 8)?.is_empty(),
        "saved contacts are separate"
    );
    store.delete_card(book, "mixed.vcf")?;
    store.refresh_contacts(&cfg, false)?;
    assert!(store.suggest_contacts("mixed", 8)?.is_empty());
    store.insert_headers(sent, &[header(2, "Mixed@Example.org", now + 20)])?;
    store.refresh_contacts(&cfg, false)?;
    assert_eq!(store.collected_contacts("mixed", 8)?.len(), 1);
    Ok(())
}

#[test]
fn indexed_sender_checks_match_full_history() -> Result<()> {
    let (store, _dir, cfg) = fixture()?;
    let sent = store.upsert_folder("a", "Sent", None, Some("sent"), true)?;
    store.insert_headers(sent,&[header(1,"Alice <alice@northfield.example>, Team <team@workplace.example>, Reply <known@gmail.com>",100)])?;
    store.refresh_contacts(&cfg, false)?;
    let full = crate::checks::History::from_contacts(&store.all_contacts()?);
    for (name, from, reply) in [
        ("Alice", "new@stranger.example", None),
        ("Alice", "other@northfield.example", None),
        ("Alice", "alice@northfield.example", None),
        ("Team", "x@wokrplace.example", None),
        ("Team", "x@workp1ace.example", None),
        ("Team", "x@workplace.example.evil.org", None),
        ("Team", "x@workplace.example", Some("known@gmail.com")),
        ("Team", "x@workplace.example", Some("unknown@gmail.com")),
    ] {
        let raw = format!(
            "From: {name} <{from}>\r\n{}\r\n",
            reply
                .map(|r| format!("Reply-To: {r}\r\n"))
                .unwrap_or_default()
        );
        let relevant = store.sender_history(Some(name), from, reply)?;
        let seen = || crate::checks::Seen {
            address: Some(0),
            domain: Some(0),
        };
        let expected = crate::checks::check(
            raw.as_bytes(),
            &crate::checks::Trust::Unknown,
            &full,
            seen(),
        );
        let actual = crate::checks::check(
            raw.as_bytes(),
            &crate::checks::Trust::Unknown,
            &relevant,
            seen(),
        );
        assert_eq!(actual, expected, "{raw}");
    }
    Ok(())
}

#[test]
fn queries_use_prefix_and_relationship_indexes() -> Result<()> {
    let (store, _dir, _cfg) = fixture()?;
    for (sql, needle) in [
        (
            "SELECT person FROM contact_tokens WHERE token>='al' AND token<'am'",
            "token>? AND token<?",
        ),
        (
            "SELECT name FROM contact_recipients WHERE key='a' ORDER BY date DESC,message DESC,slot LIMIT 1",
            "contact_recipients_by_address",
        ),
        (
            "SELECT site FROM contact_sites WHERE skeleton='a'",
            "contact_sites_by_skeleton",
        ),
        (
            "SELECT email FROM contact_people WHERE name_key='alice' AND is_self=0 AND (sent>0 OR in_book=1)",
            "contact_people_by_name",
        ),
    ] {
        let plan: Vec<String> = store
            .db
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?
            .query_map([], |r| r.get(3))?
            .collect::<rusqlite::Result<_>>()?;
        assert!(plan.iter().any(|s| s.contains(needle)), "{plan:?}");
    }
    Ok(())
}

#[test]
fn groups_aliases_restart_and_bounded_old_contact_search() -> Result<()> {
    let (store, dir, cfg) = fixture()?;
    let sent = store.upsert_folder("a", "Sent", None, Some("sent"), true)?;
    let headers: Vec<_> = (1..=30)
        .map(|i| {
            header(
                i,
                &format!("Person {i:02} <person{i:02}@example.org>"),
                i as i64 * 100,
            )
        })
        .collect();
    store.insert_headers(sent, &headers)?;
    let book = store.upsert_book(crate::config::LOCAL_PIM, "local:test", "People")?;
    store.put_card(book,"person.vcf","1","BEGIN:VCARD\r\nVERSION:4.0\r\nUID:person\r\nFN:Élodie\r\nEMAIL:Élodie@Example.org\r\nEND:VCARD\r\n")?;
    store.put_card(book,"group.vcf","1","BEGIN:VCARD\r\nVERSION:4.0\r\nUID:group\r\nFN:Study Group\r\nKIND:group\r\nMEMBER:urn:uuid:person\r\nEND:VCARD\r\n")?;
    store.refresh_contacts(&cfg, false)?;
    let group = store.suggest_contacts("study", 8)?;
    assert_eq!(group.len(), 1);
    assert!(store.sender_history(Some("Study Group"), "other@example.org", None)?.names.is_empty());
    assert_eq!(group[0].members[0].email, "Élodie@Example.org");
    assert!(group[0].insert_text().contains("Élodie@Example.org"));
    assert_eq!(store.suggest_contacts("person", 8)?.len(), 8);
    assert_eq!(store.collected_contacts("", 10)?.len(), 10);
    assert_eq!(
        store.collected_contacts("person01", 10)?[0].email,
        "person01@example.org",
        "old contacts remain searchable outside the initial page"
    );
    let paths = Paths {
        config_file: dir.path().join("config.toml"),
        data_dir: dir.path().join("data"),
    };
    drop(store);
    let reader = Store::open_reader(&paths)?;
    assert!(reader.contact_index_ready()?);
    assert_eq!(reader.suggest_contacts("élo", 8)?.len(), 1);
    drop(reader);
    std::fs::write(
        &paths.config_file,
        r#"[[account]]
name = "a"
identity = [{address = "person*@example.org"}]
imap = {host = "localhost", user = "test"}
auth = {method = "password", password_cmd = "false"}
"#,
    )?;
    let cfg = Config::existing(&paths.config_file)?;
    let store = Store::open(&paths)?;
    store.refresh_contacts(&cfg, false)?;
    assert!(store.suggest_contacts("person", 8)?.is_empty());
    assert!(
        store
            .sender_history(Some("Person 01"), "person01@example.org", None)?
            .written
            .is_empty()
    );
    store.delete_card(book, "group.vcf")?;
    store.refresh_contacts(&cfg, false)?;
    assert!(store.suggest_contacts("study", 8)?.is_empty());
    Ok(())
}

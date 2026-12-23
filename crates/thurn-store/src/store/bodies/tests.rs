use crate::store::{*, test_util::*};

#[test]
fn cached_body_reads_for_account_with_slash() -> Result<()> {
    let (mut s, dir) = temp_store("slash-read");
    let inbox = s.upsert_folder("older/account", "INBOX", Some("/"), None, true)?;
    let raw = msg(1, "legacy");
    add(&mut s, inbox, 1, &raw, SEEN);
    let id = s.ids_for_uids(inbox, &[1])?[0];
    assert_eq!(s.read_cached_body(id, false, None)?.unwrap().0, raw);
    drop(s);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn duplicates_hard_link_for_account_with_slash() -> Result<()> {
    let (mut s, dir) = temp_store("slash-dedup");
    let inbox = s.upsert_folder("a/b", "INBOX", Some("/"), None, true)?;
    let archive = s.upsert_folder("a/b", "Archive", Some("/"), None, true)?;
    let raw = msg(1, "legacy");
    add(&mut s, inbox, 1, &raw, SEEN);
    add(&mut s, archive, 9, &raw, SEEN);
    let original = s.file_path(s.ids_for_uids(inbox, &[1])?[0])?.unwrap();
    let copy = s.file_path(s.ids_for_uids(archive, &[9])?[0])?.unwrap();
    assert_ne!(original, copy);
    assert_eq!(filesystem::file_id(&original)?, filesystem::file_id(&copy)?);
    drop(s);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn duplicates_are_hard_linked() {
    let (mut s, dir) = temp_store("dedup");
    let a = s.upsert_folder("a", "INBOX", Some("/"), None, true).unwrap();
    let b = s.upsert_folder("a", "Archive", Some("/"), None, true).unwrap();
    let raw = msg(1, "same");
    add(&mut s, a, 1, &raw, SEEN);
    add(&mut s, b, 9, &raw, SEEN);
    let p = std::fs::read_dir(dir.join("mail/a/Archive/cur")).unwrap().next().unwrap().unwrap().path();
    let original = std::fs::read_dir(dir.join("mail/a/INBOX/cur")).unwrap().next().unwrap().unwrap().path();
    assert_eq!(filesystem::file_id(&p).unwrap(), filesystem::file_id(&original).unwrap());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn download_counts_match_lists() -> Result<()> {
    let (_dir, store, f) = followup_store()?;
    let headers: Vec<_> = (1..=5).map(|n| parse_header(n, &msg(n, "sample"), Some(n.into()), n*10, 0)).collect();
    store.insert_headers(f, &headers)?;
    store.db.execute("UPDATE messages SET body_state=uid-1 WHERE uid<=4", [])?;
    for partial in [false, true] {
        let due = store.downloads_due(f, None, 100, 10, partial)?;
        assert_eq!(store.body_count(f, None, 100, partial)?, due.len());
        let mut items = due.iter().map(|&(uid,_,size)| (uid,size)).collect::<Vec<_>>();
        items.sort();
        assert_eq!(items, if partial { vec![(4,40)] } else { vec![(1,10),(5,50)] });
        store.defer_body(f, items[0].0)?;
        assert_eq!(store.body_count(f, None, 100, partial)?, due.len());
        assert_eq!(store.downloads_due(f, None, 100, 10, partial)?.len(), due.len()-1);
    }
    Ok(())
}

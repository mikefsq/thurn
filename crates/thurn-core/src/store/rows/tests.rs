use crate::store::{*, test_util::*};

#[test]
fn search_and_rules_match_literal_tags_and_folder_names() -> Result<()> {
    let (_dir, mut s, f) = followup_store()?;
    let other = s.upsert_folder("a", "Parent/QA1Team", Some("/"), None, true)?;
    let exact = s.upsert_folder("a", "Parent/QA_Team", Some("/"), None, true)?;
    for (folder, key) in [(other, "followXup"), (exact, "follow_up"), (f, "follow%up")] {
        add(&mut s, folder, 1, &msg(folder as u32, "hello"), 0);
        s.set_keyword(s.max_message_id()?, key, true)?;
    }
    let ids = s.list(&[f, other, exact])?.into_iter().map(|r| r.id).collect::<Vec<_>>();
    for (q, expected) in [("tag:FOLLOW_up", exact), ("tag:follow%up", f), ("in:qa_team", exact)] {
        let rows = s.search(q, None, 10)?;
        assert_eq!(rows.len(), 1, "{q}");
        assert_eq!(rows[0].folder_id, expected);
        assert_eq!(s.matching(q, &ids)?, [rows[0].id]);
    }
    Ok(())
}

#[test]
fn remote_hits_still_require_field_matches() -> Result<()> {
    let (_dir, mut s, f) = followup_store()?;
    for (uid, title) in [(1, "HR team"), (2, "Sales")] {
        let raw = format!("Subject: {title}\r\nContent-Type: multipart/mixed; boundary=x\r\n\r\n\
            --x\r\nContent-Type: text/plain\r\n\r\ncontent{uid}\r\n\
            --x\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=a{uid}.pdf\r\n\r\nfile\r\n--x--\r\n");
        add(&mut s, f, uid, raw.as_bytes(), 0);
    }
    let ids = s.list(&[f])?.into_iter().map(|r| r.id).collect::<Vec<_>>();
    for q in ["invoice subject:HR", "invoice subject:team", "invoice body:content1",
              "invoice filename:a1", "invoice filename:a1.pdf"] {
        let hits = s.search_in(q, None, Some(&ids), 10)?;
        assert_eq!(hits.len(), 1, "{q}");
        assert_eq!(hits[0].subject, "HR team");
    }
    Ok(())
}

#[test]
fn list_date_prefers_header_but_not_forged_future() {
    let day = 86_400;
    assert_eq!(list_date(Some(1000), Some(5 * day)), 1000);  // Preserve sender dates when importing old mail.
    assert_eq!(list_date(None, Some(5 * day)), 5 * day);
    assert_eq!(list_date(Some(9 * day), Some(5 * day)), 5 * day);
    assert_eq!(list_date(Some(5 * day + 3600), Some(5 * day)), 5 * day + 3600);  // Allow modest clock skew between sender and server.
    assert_eq!(list_date(None, None), 0);
}

#[test]
fn list_search_and_row_agree() -> Result<()> {
    let (_dir, mut store, f) = followup_store()?;
    add(&mut store, f, 1, &msg(1, "sample"), FLAGGED);
    let rows = store.list(&[f])?;
    assert_eq!(rows, store.search("sample", Some(&[f]), 5)?);
    assert_eq!(store.row(rows[0].id)?.as_ref(), rows.first());
    Ok(())
}

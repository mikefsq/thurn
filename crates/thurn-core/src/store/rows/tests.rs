use crate::store::{*, test_util::*};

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

use super::keep_delegated;

#[test]
fn failed_delegate_discovery_keeps_cached_delegated_calendars() {
    let row = |id, account: &str, url: &str, delegated| crate::store::CalendarRow {
        id, account: account.into(), url: url.into(), name: String::new(), color: String::new(), ctag: String::new(),
        token: String::new(), readonly: false, delegated, details: Default::default(), visible: true, sync_enabled: true, components: String::new() };
    let cached = [row(1, "a", "/mine/", false), row(2, "a", "/alice/", true), row(3, "a", "/shared/", true),
                  row(4, "b", "/bob/", true), row(5, "a", "/gone/", false)];
    let mut found = vec![
        thurn_dav::Collection { url: "/mine/".into(), ..Default::default() },
        thurn_dav::Collection { url: "/shared/".into(), ..Default::default() },
    ];
    assert_eq!(keep_delegated(&cached, "a", &mut found), [2]);
    assert!(!found[0].delegated && found[1].delegated);
}

#[test]
fn privileges_apply_to_the_right_collection_and_survive_rediscovery() -> anyhow::Result<()> {
    let (_dir, ctx, store, ..) = crate::sync::maildir_tests::fixture();
    let mut col = thurn_dav::Collection { url: "https://example.org/home/work/".into(),
        writable: true, ..Default::default() };
    col.discovery.owned = Some(true);
    col.discovery.direct_child = true;
    col.discovery.parent.names = Some(vec!["bind".into()]);
    col.discovery.privileges.names = Some(vec!["read".into(), "unbind".into(), "write-properties".into(), "read-acl".into()]);
    let save = |col: &thurn_dav::Collection| store.discover_calendar("test", &super::dav_calendar(&ctx.acct, col), "").map(|v| v.0);
    let cached = || super::calendars(&store).unwrap().pop().unwrap();
    let id = save(&col)?;
    store.set_calendar_visible(id, false)?;
    let c = cached();
    assert!(c.can_rename() && c.can_remove() && !c.can_edit() && !c.can_add() && !c.can_delete());
    assert_eq!(c.details.rights.read_acl, Some(true));
    assert_eq!(c.details.rights.share, Some(false));
    assert_eq!(c.details.rights.create_calendar, Some(true));

    col.discovery.parent.names = Some(vec!["unbind".into()]);
    col.discovery.privileges.names = Some(vec!["read".into()]);
    assert_eq!(save(&col)?, id);
    let c = cached();
    assert!(c.can_delete() && !c.can_remove() && c.sync_enabled && !c.visible);
    col.discovery.privileges.names = None;
    for status in [None, Some(404), Some(403)] {
        col.discovery.privileges.status = status;
        save(&col)?;
        let c = cached();
        assert_eq!(c.details.privilege_status, status);
        assert_eq!(c.details.rights.edit, None);
        assert_eq!(c.can_edit(), status != Some(403));
    }
    col.discovery.privileges = thurn_dav::Privileges { names: Some(vec![]), status: None };
    save(&col)?;
    assert_eq!(cached().details.rights.edit, Some(false));
    col.discovery.privileges.names = Some(vec!["all".into()]);
    col.delegated = true;
    col.discovery.proxy_readonly = true;
    save(&col)?;
    let c = cached();
    assert!(!c.can_add() && !c.can_edit() && !c.can_delete() && !c.can_remove() && !c.can_rename());
    Ok(())
}

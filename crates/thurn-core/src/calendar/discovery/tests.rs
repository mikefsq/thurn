use super::keep_delegated;

#[test]
fn failed_delegate_discovery_keeps_cached_delegated_calendars() {
    let row = |id, account: &str, url: &str, delegated| crate::store::CalendarRow {
        id, account: account.into(), url: url.into(), name: String::new(), color: String::new(), ctag: String::new(),
        token: String::new(), readonly: false, delegated, components: String::new() };
    let cached = [row(1, "a", "/mine/", false), row(2, "a", "/alice/", true), row(3, "a", "/shared/", true),
                  row(4, "b", "/bob/", true), row(5, "a", "/gone/", false)];
    let mut found = vec![
        thurn_dav::Collection { url: "/mine/".into(), ..Default::default() },
        thurn_dav::Collection { url: "/shared/".into(), ..Default::default() },
    ];
    assert_eq!(keep_delegated(&cached, "a", &mut found), [2]);
    assert!(!found[0].delegated && found[1].delegated);
}

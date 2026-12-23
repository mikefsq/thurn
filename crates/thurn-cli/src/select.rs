//! Select only from the collections the caller has authorized.
use anyhow::{Result, bail};
use thurn_app::config::Config;
use thurn_pim::{addressbook::Book, calendar::Calendar};

fn one<T>(cfg: &Config, items: impl IntoIterator<Item=T>, key: &str, kind: &str,
    fields: fn(&T) -> (&str, &str, &str)) -> Result<T> {
    let mut best = 0;
    let mut found = Vec::new();
    for item in items {
        let (account, name, url) = fields(&item);
        let label = format!("{}/{name}", cfg.account_label(account));
        let rank = if url == key { 3 }
            else if label.eq_ignore_ascii_case(key) || format!("{account}/{name}").eq_ignore_ascii_case(key) { 2 }
            else if name.eq_ignore_ascii_case(key) { 1 } else { continue };
        if rank > best { best = rank; found.clear(); }
        if rank == best { found.push((item, label)); }
    }
    match found.len() {
        0 => bail!("no {kind} {key:?}"),
        1 => Ok(found.pop().unwrap().0),
        _ => bail!("Multiple {kind}s match {key:?}. Use a URL or one of {}", found.into_iter().map(|(_, s)| s).collect::<Vec<_>>().join(", ")),
    }
}

pub(crate) fn one_calendar(cfg: &Config, items: impl IntoIterator<Item=Calendar>, key: &str) -> Result<Calendar> {
    one(cfg, items, key, "calendar", |c| (&c.account, &c.name, &c.url))
}

pub(crate) fn one_book(cfg: &Config, items: impl IntoIterator<Item=Book>, key: &str) -> Result<Book> {
    one(cfg, items, key, "address book", |c| (&c.account, &c.name, &c.url))
}

#[test]
fn prefer_url_then_account_and_report_ambiguous_names() {
    let cfg: Config = toml::from_str("").unwrap();
    let books = || ["home", "work"].map(|a| Book { account: a.into(), name: "People".into(), url: format!("/{a}"), id: 1 });
    assert_eq!(one_book(&cfg, books(), "WORK/people").unwrap().account, "work");
    let err = one_book(&cfg, books(), "people").unwrap_err().to_string();
    assert!(err.contains("home/People") && err.contains("work/People"));
    let mut both = books();
    both[0].url = "work/People".into();
    assert_eq!(one_book(&cfg, both, "work/People").unwrap().account, "home");
}

//! In-process sync counters. Never retain URLs, credentials or item names.
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
};

#[derive(Default)]
struct Stats {
    requests: u64,
    reused: u64,
    checked: u64,
    last_delta: Option<jiff::Timestamp>,
}

type ByService = HashMap<&'static str, Stats>;
static STATS: LazyLock<Mutex<HashMap<String, ByService>>> = LazyLock::new(Default::default);

pub fn record(
    account: &str,
    service: &'static str,
    requests: u64,
    reused: u64,
    checked: u64,
    incremental: bool,
) {
    if account.is_empty() {
        return;
    }
    let mut all = STATS.lock().unwrap();
    let services = all.entry(account.into()).or_default();
    let s = services.entry(service).or_default();
    s.requests += requests;
    s.reused += reused;
    s.checked += checked;
    if incremental {
        s.last_delta = Some(jiff::Timestamp::now());
    }
}

pub fn summary(account: &str, service: &str) -> Option<String> {
    let all = STATS.lock().unwrap();
    let s = all.get(account)?.get(service)?;
    let unit = match service {
        "IMAP" => "folder reads",
        "Graph" => "operations",
        "Google" => "Google requests",
        _ => "requests",
    };
    let mut out = format!("This session · {} {unit}", s.requests);
    if s.checked > 0 {
        let items = match service {
            "IMAP" => "UID inventories skipped",
            "Graph" => "metadata reused",
            _ => "listings reused",
        };
        out.push_str(&format!(" · {}/{} {items}", s.reused, s.checked));
    }
    if let Some(ts) = s.last_delta {
        out.push_str(&format!(
            " · Last incremental sync {}",
            ts.strftime("%H:%M:%S UTC")
        ));
    }
    Some(out)
}

#[test]
fn scoped_to_account_and_service() {
    record("fixture-stats", "Graph", 4, 9, 10, true);
    let s = summary("fixture-stats", "Graph").unwrap();
    assert!(s.contains("4 operations") && s.contains("9/10") && s.contains("Last incremental"));
    assert!(summary("fixture-stats", "IMAP").is_none());
    assert!(summary("other-stats", "Graph").is_none());
}

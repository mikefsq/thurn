//! Compare Exchange recurrence times with locally expanded series. Run `cargo run -p thurn-core
//! --example graph_dst_probe -- ACCOUNT`. Exit 1 on a mismatch, 2 when no series spans a DST
//! change, and 0 when the comparison passes with DST coverage. Output omits subjects and
//! attendees.
use std::collections::BTreeSet;

use jiff::{SignedDuration, Timestamp, civil::DateTime};
use thurn_core::calendar::{self, Object, Tz};
use thurn_core::config::Config;
use thurn_core::graph_calendar::series_root;
use thurn_core::graph::client::{base, Graph};
use thurn_core::Paths;

fn utc(v: &serde_json::Value) -> Option<i64> {
    let t = v["dateTime"].as_str()?;
    let n = DateTime::strptime("%Y-%m-%dT%H:%M:%S", t.split('.').next()?).ok()?;
    if v["timeZone"].as_str() != Some("UTC") {
        return None;
    }
    Some(jiff::tz::TimeZone::UTC.to_timestamp(n).ok()?.as_second())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let name = std::env::args().nth(1).expect("account name");
    let paths = Paths::discover()?;
    let cfg = Config::load(&paths.config_file)?;
    let acct = cfg.accounts.iter().find(|a| a.name == name).expect("account");
    let g = Graph::new(thurn_core::oauth::graph_token(acct, &paths).await?)?;
    let b = base();
    let now = Timestamp::now();
    let (lo, hi) = (now - SignedDuration::from_hours(24 * 366), now + SignedDuration::from_hours(24 * 3 * 366));
    let fmt = |t: Timestamp| t.strftime("%Y-%m-%dT%H:%M:%SZ").to_string();
    let (mut series, mut bad, mut covered) = (0, 0, 0);
    for c in g.pages(format!("{b}/me/calendars?$top=100")).await? {
        let url = format!("{b}/me/calendars/{}", c["id"].as_str().unwrap_or(""));
        let events = g.pages(format!("{url}/events?$top=100")).await?;
        let view = g.pages(format!("{url}/calendarView?startDateTime={}&endDateTime={}&$top=500&$select={}", fmt(lo), fmt(hi), thurn_core::graph_calendar::VIEW_SELECT)).await?;
        for e in events.iter().filter(|e| e["type"] == "seriesMaster") {
            series += 1;
            let id = e["id"].as_str().unwrap_or("");
            // Exchange omits cancelled occurrences from its calendar view.
            let graph: BTreeSet<i64> = view.iter().filter(|x| x["seriesMasterId"] == id).filter_map(|x| utc(&x["start"])).collect();
            let root = series_root(e, &view, lo, hi);
            let obj = Object { task_key: None, graph: Default::default(), id: 0, calendar: 0, url: String::new(), etag: String::new(), ical: root.clone() };
            let ours: BTreeSet<i64> = calendar::occurrences(std::slice::from_ref(&obj), Tz::UTC.display(lo), Tz::UTC.display(hi))
                .iter()
                .filter(|o| o.start > Tz::UTC.display(lo))
                .map(|o| o.start.instant.as_second())
                .collect();
            let missing: Vec<_> = graph.difference(&ours).collect();
            let extra: Vec<_> = ours.difference(&graph).collect();
            let master = root.children_named("VEVENT").find(|v| v.get("RECURRENCE-ID").is_none());
            let dtstart = master.and_then(|m| m.get("DTSTART")).map(|p| format!("{:?} {}", p.params, p.value)).unwrap_or_default();
            let exdates = master.map(|m| m.props.iter().filter(|p| p.name == "EXDATE").count()).unwrap_or(0);
            let show = |v: &[&i64]| v.iter().take(4).map(|t| Timestamp::from_second(**t).unwrap().strftime("%Y-%m-%d %H:%MZ").to_string()).collect::<Vec<_>>().join(", ");
            if !missing.is_empty() || !extra.is_empty() { bad += 1; }
            // Check ordinary occurrences on both sides of a UTC offset change.
            let zone = calendar::zone(e["originalStartTimeZone"].as_str().unwrap_or(""));
            let offsets: BTreeSet<i32> = if e["isAllDay"] == true || zone.is_local() {
                BTreeSet::new()
            } else {
                view.iter()
                    .filter(|x| x["seriesMasterId"] == id && x["type"] == "occurrence")
                    .filter_map(|x| utc(&x["start"]))
                    .filter_map(|t| Timestamp::from_second(t).ok())
                    .map(|t| zone.rules().to_offset(t).seconds())
                    .collect()
            };
            let spans_dst = offsets.len() > 1;
            if spans_dst { covered += 1; }
            for t in &missing {
                for x in view.iter().filter(|x| x["seriesMasterId"] == id && utc(&x["start"]) == Some(**t)) {
                    println!("    missing: type {} originalStart {} start {} {} cancelled {}", x["type"], x["originalStart"], x["start"]["dateTime"], x["start"]["timeZone"], x["isCancelled"]);
                }
            }
            if !missing.is_empty() {
                for v in root.children_named("VEVENT").filter(|v| v.get("RECURRENCE-ID").is_some()).take(3) {
                    println!("    stored override: RECURRENCE-ID {} DTSTART {:?} {}", v.text("RECURRENCE-ID"), v.get("DTSTART").map(|p| &p.params), v.get("DTSTART").map(|p| p.value.as_str()).unwrap_or(""));
                }
            }
            println!(
                "series {series}: start {} {} (originalStartTimeZone {}), rule {}\n  stored DTSTART {dtstart}; EXDATEs added {exdates}\n  Graph {} times, thurn {} times; only in Graph {} [{}]; only in thurn {} [{}]; ordinary occurrences across a DST change: {}",
                e["start"]["dateTime"].as_str().unwrap_or(""),
                e["start"]["timeZone"].as_str().unwrap_or(""),
                e["originalStartTimeZone"].as_str().unwrap_or(""),
                master.map(|m| m.text("RRULE")).unwrap_or_default(),
                graph.len(), ours.len(), missing.len(), show(&missing), extra.len(), show(&extra), if spans_dst { "yes" } else { "no" },
            );
        }
    }
    println!("\n{series} series, {bad} with differences, {covered} with ordinary occurrences across a DST change");
    if bad > 0 {
        println!("RESULT: MISMATCH ({bad} of {series} series differ)");
        std::process::exit(1);
    }
    if covered == 0 {
        println!("RESULT: INCONCLUSIVE (no differences, but the mailbox lacks suitable data: no timed recurring series with ordinary occurrences on both sides of a DST change of its zone)");
        std::process::exit(2);
    }
    println!("RESULT: MATCH ({series} series agree; {covered} cover a DST change)");
    Ok(())
}

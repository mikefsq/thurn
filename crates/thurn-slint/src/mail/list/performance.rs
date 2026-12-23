//! Repeatable offline workloads. Run with scripts/test-performance.sh.
//! Times are observations, never limits for the CPU of the host.
use super::{area, load, state, view};
use crate::{Gui, mail::folders, testing::Session, ui::mail::MainWindow};
use slint::ComponentHandle;
use std::time::{Duration, Instant};
use thurn_app::mailbox::{View, unified};
use thurn_mail::sync::Event;
use thurn_store::store::{self, Store};

/// Messages in each of the two inboxes.
pub const N: u32 = 175_000;

pub fn pump(s: &Session, ms: u64) {
    let start = Instant::now();
    s.wait(|| start.elapsed() >= Duration::from_millis(ms));
}

pub fn report(stage: &str, mut times: Vec<Duration>) {
    times.sort_unstable();
    eprintln!("perf {stage} samples={} median_ms={:.1} p95_ms={:.1}", times.len(),
        (times[(times.len() - 1) / 2] + times[times.len() / 2]).as_secs_f64() * 500.,
        times[(times.len() * 95).div_ceil(100) - 1].as_secs_f64() * 1000.);
}

pub fn rss() -> u64 {
    std::fs::read_to_string("/proc/self/status").unwrap().lines()
        .find_map(|l| l.strip_prefix("VmRSS:")?.split_whitespace().next()?.parse().ok()).unwrap()
}

pub fn seed(db: &Store, folder: i64) -> anyhow::Result<()> {
    for start in (1..=N).step_by(5000) {
        let headers: Vec<_> = (start..=N.min(start + 4999)).map(|uid| {
            let raw = b"From: Example <sender@example.org>\r\nTo: reader@example.com\r\n\r\n";
            let mut h = store::parse_header(uid, raw, Some(1_700_000_000 + i64::from(uid)), 700, store::SEEN);
            h.message_id = Some(format!("{folder}-{uid}@example.org"));
            let root = if uid % 10 == 0 { uid - 1 } else { uid };
            if uid != root { h.refs = format!("{folder}-{root}@example.org"); }
            h.subject = format!("{} report {root}", if root % 1000 == 1 { "Milestone" } else { "Daily" });
            h
        }).collect();
        db.insert_headers(folder, &headers)?;
    }
    // Several pages have local bodies, all other rows only headers.
    for uid in N - 299..=N { db.store_body(folder, uid, b"Subject: Daily report\r\n\r\nA locally cached message excerpt.")?; }
    // Sender checks of a fresh mailbox would write into the measurement.
    for (id, _, _) in db.unchecked(300)? { db.save_checks(id, &Default::default())?; }
    assert!(db.unchecked(1)?.is_empty());
    Ok(())
}

pub fn ready(g: &Gui, count: usize) -> bool {
    !state(g).load.loading() && !load::opening(g) && view::rows(g).borrow().total() == count
}

fn unified(g: &Gui) {
    g.view.set(View::Unified(unified::INBOX));
    super::reload_rows(g);
}

#[test]
#[ignore = "large mailbox, run by scripts/test-performance.sh"]
fn large_mailbox() -> anyhow::Result<()> {
    let n = N as usize;
    let s = Session::seeded("", seed)?;
    let (g, w) = (&s.gui, s.window::<MainWindow>());
    let wait = |count| s.wait(|| ready(g, count));
    wait(2 * n);
    g.run("reading-pane", "hidden");
    pump(&s, 300);
    assert!(g.threaded.get() && view::rows(g).borrow().is_paged());
    eprintln!("perf unified count={} rss_kib={}", 2 * n, rss());
    let search = |text: &str| {
        w.global::<area::Folders>().set_text(text.into());
        super::reload_rows(g);
    };
    let (mut searches, mut switches) = (vec![], vec![]);
    for _ in 0..5 {
        let start = Instant::now();
        search("subject:milestone");
        wait(350);
        searches.push(start.elapsed());
        for f in [s.first, s.second] {
            let start = Instant::now();
            assert!(folders::select_folder(g, f));
            wait(175);
            switches.push(start.elapsed());
            assert_eq!(folders::query(g), "subject:milestone");
            assert_eq!(view::rows(g).borrow_mut().line(0).unwrap().row.folder_id, f);
        }
        unified(g);
        wait(350);
        search("");
        wait(2 * n);
    }
    report("search", searches);
    report("filtered_folder_change", switches);
    let excerpts = || state(g).view.excerpts.borrow().len();
    for (style, lines) in [("columns", "0"), ("multiline", "0"), ("multiline", "1"), ("multiline", "5")] {
        g.run("message-list", style);
        if style == "multiline" { g.run("preview-lines", lines); }
        view::scroll_to(g, 0.);
        state(g).view.excerpts.borrow_mut().clear();
        pump(&s, 300);
        let seq = s.db.change_seq()?;
        let written = || std::fs::metadata(g.paths.db().with_extension("db-wal")).and_then(|m| m.modified());
        let before = written()?;
        // Each frame draws the whole window with the software renderer.
        let frames = (1..=90).map(|i| {
            let start = Instant::now();
            view::scroll_to(g, f64::from(i) * 2.);
            s.settle();
            w.window().take_snapshot().expect("frame");
            start.elapsed()
        }).collect();
        pump(&s, 160);
        report(&format!("scroll_{style}_{lines}"), frames);
        eprintln!("perf {style} lines={lines} excerpts={} rss_kib={} wal_changed={}", excerpts(), rss(), written()? != before);
        assert_eq!(s.db.change_seq()?, seq, "scrolling changed the store");
        if lines == "0" { assert_eq!(excerpts(), 0); } else {
            let first = view::visible(g).start;
            let row = view::rows(g).borrow_mut().line(first).unwrap().row.id;
            s.wait(|| state(g).view.excerpts.borrow().get(&row).is_some_and(|t| t.contains("locally cached")));
        }
        assert_eq!(super::selected_count(g), 0);
    }
    // A reply selected in an open conversation stays put when other mail arrives.
    let ids = s.db.ids_for_uids(s.first, &[N - 201, N - 200])?;
    let folded = view::rows(g).borrow().len();
    super::go_to(g, ids[0]);
    if view::rows(g).borrow().len() == folded { super::go_to(g, ids[1]); }
    let len = view::rows(g).borrow().len();
    assert!(len > folded);
    let child = super::selected_ids(g)[0];
    pump(&s, 350);
    assert_eq!(super::thread_of(g, child).len(), 2);
    let at = || (view::rows(g).borrow().selected.first().unwrap(), view::top(g));
    let (pos, top) = at();
    s.db.insert_headers(s.first, &[store::parse_header(N + 1, b"From: new@example.com\r\nSubject: New mail\r\n\r\nHello", Some(1_800_000_000), 64, 0)])?;
    g.engine.tx.send(Event::Changed(s.first))?;
    g.engine.tx.send(Event::Folders)?;
    wait(2 * n + 1);
    pump(&s, 350);
    let after = at();
    eprintln!("perf arrival before={top} after={}", after.1);
    assert_eq!((super::selected_ids(g), view::rows(g).borrow().len(), after.0), (vec![child], len + 1, pos + 1));
    assert!((after.1 - top - 1.).abs() < 0.1);
    let flags = store::SEEN | store::FLAGGED;
    s.db.merge_flags(s.first, &[(N - 201, flags), (N - 200, flags)], store::IdentityKind::Imap)?;
    g.engine.tx.send(Event::Changed(s.first))?;
    s.wait(|| super::selected_row(g).is_some_and(|m| m.flags & store::FLAGGED != 0));
    pump(&s, 300);
    let flagged = at();
    assert_eq!((super::selected_ids(g), view::rows(g).borrow().len(), flagged.0), (vec![child], len + 1, pos + 1));
    assert!((flagged.1 - after.1).abs() < 0.1);
    Ok(())
}

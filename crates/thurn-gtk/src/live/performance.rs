//! Repeatable offline workloads for GTK, run by hand. scripts/test-performance.sh measures the Slint app.
//! Timings are observations, never gates on the host's CPU or compositor.
use super::*;
use crate::live::tests::{seeded_mailboxes, test_mailboxes, wait};
use thurn_mail::sync::Event;

fn pump(ms: u64) {
    let start = Instant::now();
    wait(|| start.elapsed() >= Duration::from_millis(ms));
}

fn report(stage: &str, mut times: Vec<Duration>) {
    times.sort_unstable();
    eprintln!(
        "perf {stage} samples={} median_ms={:.1} p95_ms={:.1}",
        times.len(),
        (times[(times.len() - 1) / 2] + times[times.len() / 2]).as_secs_f64() * 500.,
        times[(times.len() * 95).div_ceil(100) - 1].as_secs_f64() * 1000.
    );
}

fn rss() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|l| {
            l.strip_prefix("VmRSS:")?
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        })
        .unwrap()
}

fn seed(db: &Store, folder: i64, n: u32) -> anyhow::Result<()> {
    for start in (1..=n).step_by(5000) {
        let mut headers = Vec::new();
        for uid in start..=n.min(start + 4999) {
            let mut h = store::parse_header(
                uid,
                b"From: Example <sender@example.org>\r\nTo: reader@example.com\r\n\r\n",
                Some(1700000000 + uid as i64),
                700,
                store::SEEN,
            );
            h.message_id = Some(format!("{folder}-{uid}@example.org"));
            let root = if uid % 10 == 0 { uid - 1 } else { uid };
            if uid != root {
                h.refs = format!("{folder}-{root}@example.org");
            }
            h.subject = format!(
                "{} report {root}",
                if root % 1000 == 1 {
                    "Milestone"
                } else {
                    "Daily"
                }
            );
            headers.push(h);
        }
        db.insert_headers(folder, &headers)?;
    }
    // A full viewport and several pages of local bodies, then remote-only headers.
    for uid in n - 299..=n {
        db.store_body(
            folder,
            uid,
            b"Subject: Daily report\r\n\r\nA locally cached message excerpt.",
        )?;
    }
    // Model a settled mailbox. Otherwise the startup sender checks write
    // 600 results five seconds into the scrolling measurement.
    for (id, _, _) in db.unchecked(300)? {
        db.save_checks(id, &Default::default())?;
    }
    assert!(db.unchecked(1)?.is_empty());
    Ok(())
}

#[test]
#[ignore = "creates a disposable mailbox for allocation profiling"]
fn allocation_fixture() -> anyhow::Result<()> {
    let (_app, g, db, first, _) = seeded_mailboxes(|db, f| seed(db, f, 175000))?;
    wait(|| g.rows.load.borrow().is_none() && g.list.total() == 350000);
    let raw = format!(
        "Subject: Allocation profile\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<h1>Report</h1>{}",
        "<p>Agenda and <b>meeting notes</b> for the team.</p>".repeat(120)
    );
    db.store_body(first, 175000, raw.as_bytes())?;
    let id = db.ids_for_uids(first, &[175000])?[0];
    std::fs::write(
        g.paths.config_file.with_file_name("allocation-fixture"),
        id.to_string(),
    )?;
    Ok(())
}

#[cfg(all(target_os = "linux", feature = "blitz"))]
#[test]
#[ignore = "heaptrack on an isolated copy of allocation_fixture"]
fn allocation_snapshot() -> anyhow::Result<()> {
    let paths = Paths::discover()?;
    let id = std::fs::read_to_string(paths.config_file.with_file_name("allocation-fixture"))?
        .parse::<i64>()?;
    let cfg = Config::existing(&paths.config_file)?;
    anyhow::ensure!(
        cfg.accounts.len() == 2
            && cfg.accounts.iter().all(|a| a
                .imap
                .as_ref()
                .is_some_and(|i| i.host == "127.0.0.1" && i.port == Some(1))),
        "use only the synthetic fixture"
    );
    gtk::init()?;
    let app = gtk::Application::builder()
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE)?;
    crate::build(&app, None, None, None, None)?;
    let g = GUI.with(|g| g.borrow().clone()).unwrap();
    g.network.set_online(false);
    let start = Instant::now();
    while g.rows.load.borrow().is_some() || g.list.total() != 350000 {
        anyhow::ensure!(
            start.elapsed() < Duration::from_secs(120),
            "profile startup timed out"
        );
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(2));
    }
    let scenario = std::env::var("THURN_ALLOCATION_SCENARIO").unwrap_or_else(|_| "html".into());
    if scenario == "list" {
        gio::prelude::ActionGroupExt::activate_action(
            &g.window,
            "reading-pane",
            Some(&"hidden".to_variant()),
        );
    } else {
        anyhow::ensure!(scenario == "html", "unknown allocation scenario");
        g.list.go_to(id);
        wait(|| {
            g.shown.get().is_some_and(|(row, _)| row == id)
                && !g.preview.holding_content()
                && g.preview.stack.visible_child_name().as_deref() == Some("html")
                && g.html.frame_ready()
        });
    }
    // Let background checks, painting and the normal idle trims settle.
    // Keep GUI owners alive until recording stops: the final outstanding
    // allocations describe the live window, not shutdown leftovers.
    for _ in 0..3 {
        pump(5000);
    }
    eprintln!(
        "allocation snapshot scenario={scenario} pid={} rss_kib={}",
        std::process::id(),
        rss()
    );
    std::fs::write(
        paths.config_file.with_file_name("allocation-smaps.txt"),
        std::fs::read("/proc/self/smaps_rollup")?,
    )?;
    // SAFETY: heaptrack's documented C stop entry point takes no arguments.
    // It is resolved only in this explicitly invoked profiling test.
    unsafe {
        let stop = libc::dlsym(libc::RTLD_DEFAULT, c"heaptrack_stop".as_ptr());
        anyhow::ensure!(!stop.is_null(), "run this test under heaptrack");
        let stop: unsafe extern "C" fn() = std::mem::transmute(stop);
        stop();
    }
    Ok(())
}

#[test]
#[ignore = "isolated large mailbox performance workload"]
fn large_mailbox() -> anyhow::Result<()> {
    let n = 175000;
    let (_app, g, db, first, second) = seeded_mailboxes(|db, f| seed(db, f, n))?;
    let ready = |count| {
        g.rows.load.borrow().is_none() && !g.rows.opening_visible.get() && g.list.total() == count
    };
    let start = Instant::now();
    while !ready(350000) {
        assert!(
            start.elapsed() < Duration::from_secs(120),
            "could not open unified mailbox"
        );
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(2));
    }
    let action = |name, value: &str| {
        gio::prelude::ActionGroupExt::activate_action(&g.window, name, Some(&value.to_variant()))
    };
    action("reading-pane", "hidden");
    pump(300);
    assert!(g.threaded.get() && g.list.is_paged());
    eprintln!("perf unified count=350000 rss_kib={}", rss());
    let mut searches = vec![];
    let mut switches = vec![];
    for _ in 0..5 {
        let start = Instant::now();
        g.search.set_text("subject:milestone");
        g.search.emit_by_name::<()>("search-changed", &[]);
        wait(|| ready(350));
        searches.push(start.elapsed());
        for f in [first, second] {
            let start = Instant::now();
            assert!(g.folders.select_folder(f));
            wait(|| ready(175));
            assert_eq!(g.query(), "subject:milestone");
            assert_eq!(g.list.row_at(0).unwrap().folder_id, f);
            switches.push(start.elapsed());
        }
        g.folders.select_key(&[]);
        wait(|| ready(350));
        g.search.set_text("");
        wait(|| ready(350000));
    }
    report("search", searches);
    report("filtered_folder_change", switches);
    let scroll = g.list.view.vadjustment().unwrap();
    for (style, lines) in [
        ("columns", "0"),
        ("multiline", "0"),
        ("multiline", "1"),
        ("multiline", "5"),
    ] {
        action("message-list", style);
        if style == "multiline" {
            action("preview-lines", lines);
        }
        scroll.set_value(0.);
        pump(300);
        let reads = g.list.snippet_reads();
        let seq = db.change_seq()?;
        let wal_time =
            || std::fs::metadata(g.paths.db().with_extension("db-wal")).and_then(|m| m.modified());
        let before = wal_time()?;
        let mut frames = vec![];
        let pitch = scroll.upper() / f64::from(g.list.len());
        for i in 1..=90 {
            let start = Instant::now();
            let tick = Rc::new(Cell::new(false));
            let flag = tick.clone();
            g.list.view.add_tick_callback(move |_, _| {
                flag.set(true);
                glib::ControlFlow::Break
            });
            scroll.set_value(f64::from(i) * pitch * 2.);
            wait(|| tick.get());
            frames.push(start.elapsed());
        }
        pump(160);
        report(&format!("scroll_{style}_{lines}"), frames);
        let delta = g.list.snippet_reads() - reads;
        eprintln!(
            "perf {style} lines={lines} snippet_queries={delta} rss_kib={} wal_changed={}",
            rss(),
            wal_time()? != before
        );
        assert_eq!(db.change_seq()?, seq);
        if lines == "0" {
            assert_eq!(delta, 0);
        } else {
            assert!(delta > 0);
            let row = g.list.row_at(181).unwrap();
            wait(|| {
                g.list
                    .excerpt(row.id)
                    .is_some_and(|(_, text)| text.contains("locally cached"))
            });
        }
        assert!(g.shown.get().is_none());
    }
    // A child selected in an expanded conversation must survive an unrelated arrival.
    let ids = db.ids_for_uids(first, &[n - 201, n - 200])?;
    let collapsed = g.list.len();
    g.list.go_to(ids[0]);
    if g.list.len() == collapsed {
        g.list.go_to(ids[1]);
    }
    assert!(g.list.len() > collapsed);
    let child = g.list.selected().unwrap().id;
    pump(350);
    let pos = g.list.first_selected_pos().unwrap();
    let rows = g.list.len();
    let offset = scroll.value();
    assert_eq!(g.list.thread_of(child).len(), 2);
    let raw = b"From: new@example.com\r\nSubject: New mail\r\n\r\nHello";
    db.insert_headers(
        first,
        &[store::parse_header(n + 1, raw, Some(1800000000), 64, 0)],
    )?;
    g.engine.tx.send(Event::Changed(first))?;
    g.engine.tx.send(Event::Folders)?;
    wait(|| ready(350001));
    pump(350);
    assert_eq!(g.list.selected().unwrap().id, child);
    assert_eq!(g.list.len(), rows + 1);
    assert_eq!(g.list.first_selected_pos(), Some(pos + 1));
    eprintln!(
        "perf arrival before={offset} after={} pitch={}",
        scroll.value(),
        scroll.upper() / f64::from(g.list.len())
    );
    let pitch = scroll.upper() / f64::from(g.list.len());
    assert!((scroll.value() - offset - pitch).abs() <= 2.);
    let anchored = scroll.value();
    let flags = store::SEEN | store::FLAGGED;
    db.merge_flags(
        first,
        &[(n - 201, flags), (n - 200, flags)],
        store::IdentityKind::Imap,
    )?;
    g.engine.tx.send(Event::Changed(first))?;
    wait(|| {
        g.list
            .selected()
            .is_some_and(|m| m.flags & store::FLAGGED != 0)
    });
    pump(300);
    assert_eq!(g.list.selected().unwrap().id, child);
    assert_eq!(g.list.len(), rows + 1);
    assert_eq!(g.list.first_selected_pos(), Some(pos + 1));
    assert!((scroll.value() - anchored).abs() <= 2.);
    Ok(())
}

#[test]
#[ignore = "isolated GTK with a release renderer"]
fn reader_and_windows() -> anyhow::Result<()> {
    let (_app, g, db, first, _) = test_mailboxes()?;
    wait(|| g.rows.load.borrow().is_none() && g.list.total() == 400);
    for uid in 101..=120 {
        let raw = format!(
            "Subject: Test\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<h1>Report {uid}</h1>{}",
            "<p>Agenda and <b>meeting notes</b> for the team.</p>".repeat(120)
        );
        db.store_body(first, uid, raw.as_bytes())?;
    }
    g.reload_rows();
    wait(|| g.rows.load.borrow().is_none());
    let ready = |id| {
        g.shown.get().is_some_and(|(row, _)| row == id)
            && !g.preview.holding_content()
            && g.preview.stack.visible_child_name().as_deref() == Some("html")
            && g.html.frame_ready()
    };
    let mut latency = vec![];
    for id in 101..=110 {
        let start = Instant::now();
        g.list.go_to(id);
        wait(|| ready(id));
        latency.push(start.elapsed());
    }
    report("html", latency);
    let start = Instant::now();
    for id in 111..=120 {
        g.list.go_to(id);
        pump(15);
    }
    wait(|| ready(120));
    eprintln!(
        "perf rapid_switch_10 elapsed_ms={} rss_kib={}",
        start.elapsed().as_millis(),
        rss()
    );
    g.html.kill_worker();
    wait(|| g.preview.stack.visible_child_name().as_deref() == Some("text"));
    let text = g.preview.text.buffer();
    assert!(
        text.text(&text.start_iter(), &text.end_iter(), false)
            .contains("Report 120")
    );
    g.list.go_to(101);
    wait(|| ready(101));
    let cycles = std::env::var("THURN_SOAK_CYCLES").map_or(Ok(10), |n| n.parse::<u32>())?;
    anyhow::ensure!(cycles > 0, "At least one cycle is required");
    let mut baseline = None;
    for i in 1..=cycles {
        let uid = 101 + i % 20;
        g.list.go_to(i64::from(uid));
        wait(|| ready(i64::from(uid)));
        let flagged = ((i - 1) / 20).is_multiple_of(2);
        let flags = store::SEEN | if flagged { store::FLAGGED } else { 0 };
        db.merge_flags(first, &[(uid, flags)], store::IdentityKind::Imap)?;
        g.engine.tx.send(Event::Changed(first))?;
        wait(|| {
            g.list.selected().is_some_and(|r| {
                r.id == i64::from(uid) && (r.flags & store::FLAGGED != 0) == flagged
            })
        });
        let preview_worker = g.html.worker_pid();
        msgwin::MessageWindow::open(&g, db.row(i64::from(uid))?.unwrap());
        let reader = g
            .windows
            .messages
            .borrow()
            .last()
            .unwrap()
            .upgrade()
            .unwrap();
        wait(|| reader.pane().html.frame_ready());
        let worker = reader.pane().html.worker_pid();
        g.open_mailto("mailto:");
        let compose = g.send_queue.composers.borrow().last().unwrap().clone();
        let cal = g.calendar_window();
        let people = g.address_book();
        pump(120);
        let refs = (
            Rc::downgrade(&reader),
            Rc::downgrade(&compose),
            Rc::downgrade(&cal),
            Rc::downgrade(&people),
        );
        let windows = (
            reader.window.downgrade(),
            compose.window().downgrade(),
            cal.window.downgrade(),
            people.window.downgrade(),
        );
        reader.window.close();
        compose.window().close();
        cal.window.close();
        people.window.close();
        drop((reader, compose, cal, people));
        pump(250);
        let alive = || {
            [
                refs.0.strong_count(),
                refs.1.strong_count(),
                refs.2.strong_count(),
                refs.3.strong_count(),
            ]
        };
        let open = || {
            [
                windows.0.upgrade().is_some(),
                windows.1.upgrade().is_some(),
                windows.2.upgrade().is_some(),
                windows.3.upgrade().is_some(),
            ]
        };
        wait(|| alive() == [0; 4] && open() == [false; 4]);
        wait(|| !std::path::Path::new(&format!("/proc/{worker}")).exists());
        wait(|| ready(i64::from(uid)));
        let fds = std::fs::read_dir("/proc/self/fd")?.count();
        if i == 10 {
            baseline = Some(fds);
        }
        if let Some(base) = baseline {
            assert!(
                fds <= base + 12,
                "descriptor growth at cycle {i}: {base} to {fds}"
            );
        }
        eprintln!(
            "perf cycle={i} rss_kib={} fds={fds} preview_pid={preview_worker} closed_pid={worker} owners={:?} windows={:?}",
            rss(),
            alive(),
            open()
        );
    }
    if cycles >= 100 {
        // Browsing can retain temporary allocations until the engine has
        // observed ten seconds of inactivity. Keep the main loop running.
        for _ in 0..12 {
            pump(1000);
        }
        eprintln!(
            "perf idle_after_cycles={cycles} rss_kib={} fds={}",
            rss(),
            std::fs::read_dir("/proc/self/fd")?.count()
        );
    }
    Ok(())
}

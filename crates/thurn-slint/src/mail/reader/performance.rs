//! Repeatable offline workloads. Run with scripts/test-performance.sh.
use super::main;
use crate::{mail::{list::{self, performance::{self, pump, report, rss}}, message_window}, testing::Session};
use std::{rc::Rc, time::Instant};
use thurn_mail::sync::Event;
use thurn_store::store::{self, Store};

fn page(db: &Store, folder: i64, uid: u32) -> anyhow::Result<i64> {
    db.store_body(folder, uid, format!("Subject: Test\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<h1>Report {uid}</h1>{}",
        "<p>Agenda and <b>meeting notes</b> for the team.</p>".repeat(120)).as_bytes())?;
    Ok(db.ids_for_uids(folder, &[uid])?[0])
}

fn ready(s: &Session, id: i64) -> bool {
    main(&s.gui).is_some_and(|p| p.ready() && p.page_ready() && p.id() == Some(id))
}

fn open(s: &Session, id: i64) {
    list::go_to(&s.gui, id);
    s.wait(|| ready(s, id));
}

fn descriptors() -> usize { std::fs::read_dir("/proc/self/fd").unwrap().count() }

/// Optional allocation diagnostics, kept outside the timed workload.
fn memory_snapshot(stage: &str) -> anyhow::Result<()> {
    let Some(dir) = std::env::var_os("THURN_SOAK_PROFILE") else { return Ok(()) };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir)?;
    for name in ["smaps", "smaps_rollup", "status"] {
        std::fs::copy(format!("/proc/self/{name}"), dir.join(format!("{stage}.{name}")))?;
    }
    #[cfg(target_env = "gnu")]
    {
        // SAFETY: mallinfo2 reads allocator statistics without pointer arguments.
        let m = unsafe { libc::mallinfo2() };
        let data = serde_json::json!({"arena": m.arena, "allocated": m.uordblks,
            "free": m.fordblks, "mmap": m.hblkhd, "rss_kib": rss()});
        std::fs::write(dir.join(format!("{stage}.json")), serde_json::to_vec_pretty(&data)?)?;
        eprintln!("perf memory {stage} {data}");
    }
    Ok(())
}

#[test]
#[ignore = "requires THURN_TEST_BLITZ_BIN, run by scripts/test-performance.sh"]
fn reader_and_windows() -> anyhow::Result<()> {
    let s = Session::new(200)?;
    let g = &s.gui;
    s.wait(|| performance::ready(g, 400));
    let ids = (101..=120).map(|uid| page(&s.db, s.first, uid)).collect::<anyhow::Result<Vec<_>>>()?;
    list::reload_rows(g);
    s.wait(|| performance::ready(g, 400));
    report("html", ids[..10].iter().map(|id| { let start = Instant::now(); open(&s, *id); start.elapsed() }).collect());
    let start = Instant::now();
    for id in &ids[10..] {
        list::go_to(g, *id);
        pump(&s, 15);
    }
    s.wait(|| ready(&s, ids[19]));
    eprintln!("perf rapid_switch_10 elapsed_ms={} rss_kib={}", start.elapsed().as_millis(), rss());
    let pane = main(g).unwrap();
    pane.kill_worker();
    s.wait(|| !pane.ui.get_page());
    assert!(pane.ui.get_text().contains("Report 120"));
    open(&s, ids[0]);
    let cycles = std::env::var("THURN_SOAK_CYCLES").map_or(Ok(10), |n| n.parse::<usize>())?;
    anyhow::ensure!(cycles > 0, "At least one cycle is required");
    let mut baseline = None;
    memory_snapshot("before_cycles")?;
    for i in 1..=cycles {
        let id = ids[i % 20];
        open(&s, id);
        let flagged = ((i - 1) / 20).is_multiple_of(2);
        let flags = store::SEEN | if flagged { store::FLAGGED } else { 0 };
        s.db.merge_flags(s.first, &[(101 + (i % 20) as u32, flags)], store::IdentityKind::Imap)?;
        g.engine.tx.send(Event::Changed(s.first))?;
        s.wait(|| list::selected_row(g).is_some_and(|r| r.id == id && (r.flags & store::FLAGGED != 0) == flagged));
        message_window::open_related(g, s.db.row(id)?.unwrap());
        let reader = message_window::panes(g).pop().unwrap();
        s.wait(|| reader.page_ready());
        let worker = reader.worker_pid();
        g.open_mailto("mailto:");
        crate::calendar::show(g);
        crate::contacts::show(g);
        pump(&s, 120);
        let home = g.main_frame().unwrap();
        let extra: Vec<_> = g.frames.all().into_iter().filter(|f| !Rc::ptr_eq(f, &home)).collect();
        assert_eq!(extra.len(), 4);
        let owners: Vec<_> = extra.iter().map(Rc::downgrade).collect();
        let reader = { let weak = Rc::downgrade(&reader); drop(reader); weak };
        // As the title bar button does. A composer leaves its list only then.
        for frame in extra { frame.ask_close(); }
        pump(&s, 250);
        s.wait(|| reader.strong_count() == 0 && owners.iter().all(|f| f.strong_count() == 0));
        s.wait(|| !std::path::Path::new(&format!("/proc/{worker}")).exists());
        s.wait(|| ready(&s, id));
        let fds = descriptors();
        if i == 10 { baseline = Some(fds); }
        if let Some(base) = baseline { assert!(fds <= base + 12, "descriptor growth at cycle {i}: {base} to {fds}"); }
        eprintln!("perf cycle={i} rss_kib={} fds={fds} preview_pid={} closed_pid={worker}", rss(), pane.worker_pid());
        if i == 10 || i == cycles { memory_snapshot(&format!("cycle_{i}"))?; }
    }
    if cycles >= 100 {
        // Observe memory after the normal ten-second quiet period.
        pump(&s, 12_000);
        eprintln!("perf idle_after_cycles={cycles} rss_kib={} fds={}", rss(), descriptors());
    }
    memory_snapshot("after_idle")?;
    if std::env::var_os("THURN_SOAK_PROFILE").is_some() {
        #[cfg(target_env = "gnu")]
        // SAFETY: releases free allocator pages; no live allocations are changed.
        unsafe { libc::malloc_trim(0); }
        memory_snapshot("after_explicit_trim")?;
        // Stop optional Heaptrack recording before live UI owners are destroyed.
        // SAFETY: heaptrack exports this no-argument C function; it is absent in clean runs.
        unsafe {
            let stop = libc::dlsym(libc::RTLD_DEFAULT, c"heaptrack_stop".as_ptr());
            if !stop.is_null() { std::mem::transmute::<*mut libc::c_void, unsafe extern "C" fn()>(stop)(); }
        }
    }
    Ok(())
}

#[test]
#[ignore = "run alone under heaptrack, with THURN_TEST_BLITZ_BIN"]
fn allocation_snapshot() -> anyhow::Result<()> {
    let s = Session::seeded("", performance::seed)?;
    let g = &s.gui;
    s.wait(|| performance::ready(g, 2 * performance::N as usize));
    let scenario = std::env::var("THURN_ALLOCATION_SCENARIO").unwrap_or_else(|_| "html".into());
    match scenario.as_str() {
        "list" => g.run("reading-pane", "hidden"),
        "html" => open(&s, page(&s.db, s.first, performance::N)?),
        _ => anyhow::bail!("unknown allocation scenario"),
    }
    // Background checks and idle trims end first. Windows stay open, so what is left is the live program.
    pump(&s, 15_000);
    eprintln!("allocation snapshot scenario={scenario} pid={} rss_kib={}", std::process::id(), rss());
    // SAFETY: heaptrack documents this C function without arguments.
    unsafe {
        let stop = libc::dlsym(libc::RTLD_DEFAULT, c"heaptrack_stop".as_ptr());
        anyhow::ensure!(!stop.is_null(), "run this test under heaptrack");
        std::mem::transmute::<*mut libc::c_void, unsafe extern "C" fn()>(stop)();
    }
    Ok(())
}

#[test]
#[ignore = "fractional-scale software scrolling, requires THURN_TEST_BLITZ_BIN"]
fn fractional_scroll() -> anyhow::Result<()> {
    use slint::{ComponentHandle, Model, platform::WindowEvent};
    use crate::ui::mail::Reader;
    let s = Session::new(2)?;
    s.wait(|| performance::ready(&s.gui, 4));
    let w = s.gui.main_window();
    let id = page(&s.db, s.first, 2)?;
    list::reload_rows(&s.gui);
    open(&s, id);
    for scale in [1., 1.25, 1.5, 1.75, 2.] {
        eprintln!("perf preparing fractional scale={scale}");
        w.window().dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: scale });
        // TestingWindow's set_size assumes scale 1. Set its physical buffer size,
        // then deliver the logical resize that a native backend would send.
        w.window().set_size(slint::PhysicalSize::new((1000. * scale) as u32, (700. * scale) as u32));
        w.window().dispatch_event(WindowEvent::Resized { size: slint::LogicalSize::new(1000., 700.) });
        let reader = w.global::<Reader>();
        reader.set_scroll_y(0.);
        s.settle();
        drop(w.window().take_snapshot().expect("layout"));
        s.wait(|| main(&s.gui).is_some_and(|p| p.page_ready()));
        // Includes 125% -> 150% -> 175%: identical worker scale, different cached pixels.
        for tile in reader.get_tiles().iter() {
            let size = tile.image.size();
            assert!((tile.width * scale - size.width as f32).abs() < 0.01);
            assert!((tile.height * scale - size.height as f32).abs() < 0.01);
        }
        s.shot(&w, &format!("fractional-{scale}"));
        let bytes = || reader.get_tiles().iter().map(|t| {
            let size = t.image.size(); u64::from(size.width) * u64::from(size.height) * 3
        }).sum::<u64>();
        let cached = bytes();
        let frames = (0..90).map(|i| {
            let start = Instant::now();
            reader.set_scroll_y(-((i % 60) as f32 * 1.5));
            s.settle();
            drop(w.window().take_snapshot().expect("scroll frame"));
            start.elapsed()
        }).collect();
        report(&format!("html_scroll_scale_{scale}"), frames);
        eprintln!("perf html_tiles scale={scale} bytes={cached} after={}", bytes());
    }
    Ok(())
}

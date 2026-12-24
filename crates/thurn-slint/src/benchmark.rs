//! Automated desktop memory fixture. Normal launches never enter this module.
use crate::{Gui, mail, ui::mail::Reader};
use slint::ComponentHandle;
use std::{cell::Cell, rc::Rc, time::{Duration, Instant}};
use thurn_app::{config::Config, runtime};
use thurn_base::Paths;

pub fn validate() -> anyhow::Result<()> {
    let home = std::env::var_os("THURN_HOME").map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute()).ok_or_else(|| anyhow::anyhow!("benchmark requires an absolute THURN_HOME"))?;
    anyhow::ensure!(home.join(".thurn-memory-fixture").is_file(), "benchmark requires a marked fixture profile");
    let cfg = Config::existing(&Paths::discover()?.config_file)?;
    anyhow::ensure!(cfg.accounts.len() == 1 && cfg.accounts[0].name == "benchmark"
        && cfg.accounts[0].imap.as_ref().is_some_and(|i| i.host == "127.0.0.1")
        && cfg.local.is_empty() && cfg.dav.is_empty() && cfg.subscriptions.is_empty(),
        "benchmark requires the isolated loopback fixture account");
    Ok(())
}

pub fn start(gui: &Rc<Gui>, failed: Rc<Cell<bool>>) {
    let weak = gui.weak();
    runtime::spawn(async move {
        let run = async {
            let home = std::path::PathBuf::from(std::env::var_os("THURN_HOME").unwrap());
            let id: i64 = std::fs::read_to_string(home.join(".thurn-memory-fixture"))?.trim().parse()?;
            let began = Instant::now();
            let mut requested = false;
            loop {
                anyhow::ensure!(began.elapsed() < Duration::from_secs(60), "benchmark message did not render");
                runtime::sleep(Duration::from_millis(50)).await;
                let gui = weak.upgrade().ok_or_else(|| anyhow::anyhow!("benchmark window closed"))?;
                if !requested && !gui.folder_state.loading.get() && !gui.folder_state.list.borrow().is_empty() {
                    mail::list::open_at(&gui, id);
                    requested = true;
                }
                let window = gui.main_window();
                let reader = window.global::<Reader>();
                if mail::selected_row(&gui).is_some_and(|r| r.id == id)
                    && mail::reader::drawn(&gui) == Some(true) && reader.get_view() == "original" && reader.get_page()
                {
                    let size = window.window().size();
                    let scale = window.window().scale_factor();
                    anyhow::ensure!(scale == 1. && size.width == 1320 && size.height == 800,
                        "benchmark expected 1320x800 at scale 1; got {}x{} at {scale}", size.width, size.height);
                    std::fs::write(home.join("render-ready.json"), serde_json::to_vec_pretty(&serde_json::json!({
                        "pid": std::process::id(), "width": size.width, "height": size.height,
                        "scale": scale, "mode": "original", "idle_seconds": 60,
                    }))?)?;
                    break;
                }
            }
            #[cfg(feature = "compose")]
            if std::env::var_os("THURN_BENCHMARK_LATENCY").is_some() {
                let gui = weak.upgrade().ok_or_else(|| anyhow::anyhow!("benchmark window closed"))?;
                latency(&gui, id).await?;
            }
            runtime::sleep(Duration::from_secs(60)).await;
            let cycles: usize = std::env::var("THURN_BENCHMARK_CYCLES").unwrap_or_else(|_| "0".into()).parse()?;
            if cycles > 0 {
                allocator(&home, "before_cycles")?;
                std::fs::write(home.join("baseline-ready"), b"ready\n")?;
                runtime::sleep(Duration::from_secs(2)).await;
                #[cfg(all(feature = "blitz", feature = "compose", feature = "calendar", feature = "contacts"))]
                {
                    let gui = weak.upgrade().ok_or_else(|| anyhow::anyhow!("benchmark window closed"))?;
                    soak(&gui, id, cycles, &home).await?;
                }
                #[cfg(not(all(feature = "blitz", feature = "compose", feature = "calendar", feature = "contacts")))]
                anyhow::bail!("window soak requires blitz, compose, calendar and contacts");
                allocator(&home, "after_cycles")?;
                std::fs::write(home.join("cycles-ready"), b"ready\n")?;
                runtime::sleep(Duration::from_secs(60)).await;
                allocator(&home, "after_idle")?;
            }
            std::fs::write(home.join("sample-ready"), b"ready\n")?;
            // End the optional allocation recording while the UI is still alive.
            // SAFETY: heaptrack exports this no-argument C function; ordinary runs have no symbol.
            unsafe {
                let stop = libc::dlsym(libc::RTLD_DEFAULT, c"heaptrack_stop".as_ptr());
                if !stop.is_null() { std::mem::transmute::<*mut libc::c_void, unsafe extern "C" fn()>(stop)(); }
            }
            runtime::sleep(Duration::from_secs(3)).await;
            anyhow::Ok(())
        }.await;
        match run {
            Ok(()) => failed.set(false),
            Err(e) => eprintln!("thurn benchmark: {e:#}"),
        }
        if let Some(gui) = weak.upgrade() { gui.run("quit", ""); }
        else { let _ = slint::quit_event_loop(); }
    });
}

fn allocator(home: &std::path::Path, stage: &str) -> anyhow::Result<()> {
    #[cfg(target_env = "gnu")]
    {
        // SAFETY: mallinfo2 reads allocator statistics without pointer arguments.
        let m = unsafe { libc::mallinfo2() };
        let value = serde_json::json!({"allocated": m.uordblks, "arena": m.arena,
            "free": m.fordblks, "mmap": m.hblkhd,
            "threads": std::fs::read_dir("/proc/self/task")?.count()});
        std::fs::write(home.join(format!("allocator-{stage}.json")), serde_json::to_vec_pretty(&value)?)?;
    }
    #[cfg(not(target_env = "gnu"))]
    let _ = (home, stage);
    Ok(())
}

#[cfg(all(feature = "blitz", feature = "compose", feature = "calendar", feature = "contacts"))]
async fn soak(gui: &Rc<Gui>, id: i64, cycles: usize, home: &std::path::Path) -> anyhow::Result<()> {
    async fn until(label: &str, ready: impl Fn() -> bool) -> anyhow::Result<()> {
        let start = Instant::now();
        while !ready() {
            anyhow::ensure!(start.elapsed() < Duration::from_secs(30), "window soak timed out: {label}");
            runtime::sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    }
    let main = gui.main_frame().ok_or_else(|| anyhow::anyhow!("main window missing"))?;
    for cycle in 1..=cycles {
        let row = gui.store.row(id)?.ok_or_else(|| anyhow::anyhow!("newsletter missing"))?;
        mail::message_window::open_related(gui, row);
        let pane = mail::message_window::panes(gui).pop().ok_or_else(|| anyhow::anyhow!("message window missing"))?;
        until("message rendering", || pane.page_ready()).await?;
        let worker = pane.worker_pid();
        let pane = { let weak = Rc::downgrade(&pane); drop(pane); weak };
        gui.open_mailto("mailto:");
        crate::calendar::show(gui);
        crate::contacts::show(gui);
        runtime::sleep(Duration::from_millis(120)).await;
        let extra: Vec<_> = gui.frames.all().into_iter().filter(|f| !Rc::ptr_eq(f, &main)).collect();
        anyhow::ensure!(extra.len() == 4, "window soak expected four extra windows, got {}", extra.len());
        let owners: Vec<_> = extra.iter().map(Rc::downgrade).collect();
        for frame in extra { frame.ask_close(); }
        until("window owners released", || pane.strong_count() == 0 && owners.iter().all(|f| f.strong_count() == 0)).await?;
        until("renderer exit", || !std::path::Path::new(&format!("/proc/{worker}")).exists()).await?;
        runtime::sleep(Duration::from_millis(250)).await;
        std::fs::write(home.join("soak-progress.json"), serde_json::to_vec(&serde_json::json!({"cycle":cycle,"cycles":cycles}))?)?;
        eprintln!("benchmark window cycle {cycle}/{cycles} complete");
    }
    let window = gui.main_window();
    let reader = window.global::<Reader>();
    anyhow::ensure!(mail::selected_row(gui).is_some_and(|r| r.id == id)
        && reader.get_view() == "original" && reader.get_page(), "newsletter must remain open in Original");
    let size = window.window().size();
    anyhow::ensure!(window.window().scale_factor() == 1. && size.width == 1320 && size.height == 800,
        "benchmark geometry changed during window soak");
    Ok(())
}

#[cfg(feature = "compose")]
async fn latency(gui: &Rc<Gui>, id: i64) -> anyhow::Result<()> {
    use crate::latency::{Kind, pending};
    use slint::Model;
    async fn dispatched(kind: Kind) -> anyhow::Result<()> {
        let start = Instant::now();
        while pending(kind) {
            anyhow::ensure!(start.elapsed() < Duration::from_secs(20), "redraw-dispatch probe timed out");
            runtime::sleep(Duration::from_millis(2)).await;
        }
        Ok(())
    }
    let main = gui.main_frame().ok_or_else(|| anyhow::anyhow!("main window missing"))?;
    for sample in 0..5 {
        // Use real selection callbacks and a different, downloaded fixture message.
        for message in [id - 1, id] {
            anyhow::ensure!(gui.store.load_body(message)?.is_some(), "latency fixture body missing");
            let row = gui.store.row(message)?.ok_or_else(|| anyhow::anyhow!("fixture row missing"))?;
            let window = gui.main_window();
            let messages = window.global::<crate::ui::mail::Messages>();
            let position = messages.get_rows().iter().position(|r| r.loaded && r.subject == row.subject)
                .ok_or_else(|| anyhow::anyhow!("fixture message must have a loaded row"))?;
            eprintln!("benchmark latency sample={sample} action=select_original");
            crate::latency::begin(Kind::Reader);
            messages.invoke_press(position as i32, false, false);
            messages.invoke_release(position as i32);
            dispatched(Kind::Reader).await?;
            anyhow::ensure!(mail::selected_row(gui).is_some_and(|r| r.id == message), "wrong fixture row selected");
            runtime::sleep(Duration::from_millis(250)).await;
        }
        eprintln!("benchmark latency sample={sample} action=clean");
        gui.main_window().global::<Reader>().invoke_view_picked("clean".into());
        dispatched(Kind::Reader).await?;
        runtime::sleep(Duration::from_millis(250)).await;
        eprintln!("benchmark latency sample={sample} action=reply");
        gui.run("reply", "");
        dispatched(Kind::Reply).await?;
        let frames: Vec<_> = gui.frames.all().into_iter().filter(|f| !Rc::ptr_eq(f, &main)).collect();
        anyhow::ensure!(frames.len() == 1, "reply must open exactly one composer");
        for frame in frames { frame.ask_close(); }
        runtime::sleep(Duration::from_millis(250)).await;
    }
    gui.main_window().global::<Reader>().invoke_view_picked("original".into());
    dispatched(Kind::Reader).await?;
    Ok(())
}

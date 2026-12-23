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
            runtime::sleep(Duration::from_secs(60)).await;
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

//! Process start: arguments, private storage, vault, recovery, App, first window, event loop.
use crate::{Gui, app_ui, system::{self, Event}, ui::dialogs::{Frame, MessageDialog, ProgressDialog}, vault};
use slint::{CloseRequestResponse, ComponentHandle};
use std::{cell::Cell, process::ExitCode, rc::Rc, sync::Arc, time::{Duration, Instant}};
use thurn_app::{App, accounts, config::Config, jobs, profile, runtime};
use thurn_base::Paths;
use thurn_mail::{filters::Filters, sync::network::Network};
use thurn_store::store::{Store, local_pim, verify};

/// What this start was asked to do.
#[derive(Default)]
struct Start {
    /// Files, links and desktop actions.
    open: Vec<String>,
    /// `--run=calendar` starts with that command, for screenshots.
    run: Vec<String>,
    finish_archive: bool,
    check_render: bool,
    benchmark_memory: bool,
    /// Alone, without the desktop: no single instance, alerts, tray or questions.
    dev: bool,
}

impl Start {
    fn parse(args: &[String]) -> Self {
        let has = |name: &str| args.iter().any(|a| a == name);
        let run: Vec<_> = args.iter().filter_map(|a| a.strip_prefix("--run=")).map(str::to_owned).collect();
        let check_render = has("--check-render");
        let benchmark_memory = has("--benchmark-memory");
        let dev = check_render || !run.is_empty();
        let wanted = |a: &&String| if a.starts_with("--") { cfg!(target_os = "linux") && system::Action::parse(a).is_some() } else { true };
        let open = if dev { Vec::new() } else { args.iter().filter(wanted).map(|a| absolute(a)).collect() };
        Self { open, run, finish_archive: has("--finish-archive"), check_render, benchmark_memory, dev }
    }
}

/// The running copy has another working directory.
fn absolute(arg: &str) -> String {
    let link = |scheme: &str| arg.get(..scheme.len()).is_some_and(|s| s.eq_ignore_ascii_case(scheme));
    if arg.starts_with("--") || link("mailto:") || link("file:") { return arg.into(); }
    std::path::absolute(arg).map_or_else(|_| arg.into(), |p| p.to_string_lossy().into_owned())
}

pub fn run() -> ExitCode {
    let args: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("{}", thurn_version::version("thurn"));
        return ExitCode::SUCCESS;
    }
    #[cfg(windows)]
    if let Some(pid) = args.first().and_then(|a| a.strip_prefix("--wait-for-exit=")?.parse().ok())
        && let Err(e) = wait_for_exit(pid)
    {
        eprintln!("Could not wait for Thurn to exit: {e}");
        return ExitCode::FAILURE;
    }
    profile::enable();
    thurn_base::configure_allocator();
    thurn_auth::secrets::use_desktop_store();
    if args.iter().any(|a| a == "--register") { return report(register()); }
    let start = Start::parse(&args);
    if start.benchmark_memory {
        #[cfg(all(target_os = "linux", feature = "mail"))]
        if let Err(e) = crate::benchmark::validate() { return report(Err::<(), _>(e)); }
        #[cfg(not(all(target_os = "linux", feature = "mail")))]
        return report(Err::<(), _>("memory benchmark requires Linux and mail"));
    }
    if start.check_render && let Err(e) = check_profile() {
        eprintln!("thurn: --check-render: {e:#}");
        return ExitCode::FAILURE;
    }
    if let Ok(paths) = Paths::discover() { let _ = thurn_app::logging::init(&paths); }
    log::info!("thurn {} started (pid {})", thurn_version::describe(), std::process::id());
    let code = main_loop(start);
    log::info!("Thurn event loop exited (pid {})", std::process::id());
    code.unwrap_or_else(|e| report(Err::<(), _>(e)))
}

fn report<E: std::fmt::Display>(result: Result<(), E>) -> ExitCode {
    let Err(e) = result else { return ExitCode::SUCCESS };
    eprintln!("thurn: {e:#}");
    log::error!("{e:#}");
    ExitCode::FAILURE
}

fn main_loop(start: Start) -> anyhow::Result<ExitCode> {
    #[cfg(all(unix, not(target_os = "macos")))]
    if !start.dev && !system::linux::claim(&start.open)? { return Ok(ExitCode::SUCCESS); }
    #[cfg(windows)]
    if !start.dev && !system::windows::claim(&start.open)? { return Ok(ExitCode::SUCCESS); }
    // Slint takes one renderer per process, before first use. SLINT_BACKEND wins over the setting.
    if std::env::var_os("SLINT_BACKEND").is_none() && !gpu_rendering() {
        slint::BackendSelector::new().backend_name("winit".into()).renderer_name("software".into()).select()?;
    }
    // Slint opens the display on first use. What follows needs that.
    slint::spawn_local(async {})?;
    slint::set_xdg_app_id(system::APP_ID)?;
    app_ui::install_runtime();
    symbol_fonts();
    #[cfg(target_os = "macos")]
    {
        if !start.dev { system::macos::init(); }
        system::macos::watch();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    system::linux::watch();
    #[cfg(windows)]
    system::windows::watch();

    // The render check must prove that it worked.
    let failed = Rc::new(Cell::new(start.check_render || start.benchmark_memory));
    if start.check_render {
        // Covers the questions before the first window, too.
        let failed = failed.clone();
        runtime::spawn(async move {
            runtime::sleep(Duration::from_secs(30)).await;
            failed.set(true);
            eprintln!("thurn: timed out waiting for the first message to render");
            let _ = slint::quit_event_loop();
        });
    }
    let result = failed.clone();
    runtime::spawn(async move {
        match open(start, &result).await {
            Ok(true) => {}
            Ok(false) => { let _ = slint::quit_event_loop(); }
            Err(e) => {
                let _ = report(Err::<(), _>(e));
                result.set(true);
                let _ = slint::quit_event_loop();
            }
        }
    });
    slint::run_event_loop_until_quit()?;
    if let Some(mut engine) = Gui::current().and_then(|g| g.engine.current.take()) { engine.stop(); }
    Gui::forget();
    Ok(if failed.get() { ExitCode::FAILURE } else { ExitCode::SUCCESS })
}

/// Missing or broken config means software. `open` reports the error.
fn gpu_rendering() -> bool {
    Paths::discover().and_then(|p| Config::read(&p.config_file)).ok().flatten().is_some_and(|c| c.view.gpu_rendering)
}

/// False when the user chose to quit.
async fn open(start: Start, failed: &Rc<Cell<bool>>) -> anyhow::Result<bool> {
    let paths = Paths::discover()?;
    #[cfg(unix)]
    if let Err(e) = thurn_store::store::privacy::prepare(&paths) {
        tell("Cannot protect Thurn’s private storage", &format!("{e:#}"), "Quit").await?;
        return Ok(false);
    }
    match vault::prepare(&paths).await {
        Ok(true) => {}
        Ok(false) => return Ok(false),
        Err(e) => {
            tell("Cannot open the credential vault", &format!("{e:#}"), "Quit").await?;
            return Ok(false);
        }
    }
    // The last refresh of an archive runs before any sync worker starts.
    let archive = if !start.finish_archive && matches!(verify::recovery_needed(&paths), Ok(false)) { None } else {
        match recover(&paths, start.finish_archive).await {
            Ok(archive) => archive,
            Err(e) => {
                log::error!("{e:#}");
                tell("Could not open Thurn", &format!("{e:#}"), "Close").await?;
                return Ok(false);
            }
        }
    };

    let cfg = Config::load_for_setup(&paths.config_file)?;
    let mut notices = thurn_app::oauth::migrate(&paths).unwrap_or_else(|e| vec![format!("Could not check saved sign-ins ({e})")]);
    if let Err(e) = thurn_mail::sharing::Accounts::migrate(&paths) {
        notices.push(format!("Could not migrate file sharing settings ({e})"));
    }
    let early = system::posted();
    let online = !early.iter().any(|e| matches!(e, Event::Online(false)));
    let gui = Gui::new(App::start(paths, cfg, Network::new(online))?)?;
    gui.start_contacts_sync();
    if !start.dev {
        system::start_primary(&gui);
        warn_plain_passwords(&gui);
    }
    probe_filters(&gui);
    gui.wake_at(Instant::now() + Duration::from_millis(100));

    let first_run = gui.cfg().accounts.is_empty() && gui.cfg().dav.is_empty() && gui.cfg().local.is_empty()
        && !local_pim::has_collections(&gui.store)?;
    if archive.is_some() || first_run { gui.show_main(); }
    system::launch(&gui, &start.open, true);
    watch_stalls();
    if let Some(result) = archive {
        let (title, detail) = match result {
            Ok(detail) => ("Account update", format!("{detail} Server data was left in place.")),
            Err(e) => ("Could not convert mail to a local archive", format!("{e:#}")),
        };
        gui.alert_in(gui.main_frame().as_ref(), title, &detail);
    }
    for notice in notices { warn(&gui, &notice); }
    for event in early { system::handle(&gui, event); }
    system::listen(&gui);
    for command in &start.run {
        let (name, target) = command.split_once(':').unwrap_or((command, ""));
        gui.run(name, target);
    }
    if start.check_render { check_render(&gui, failed.clone()); }
    #[cfg(all(target_os = "linux", feature = "mail"))]
    if start.benchmark_memory { crate::benchmark::start(&gui, failed.clone()); }
    Ok(true)
}

fn warn(gui: &Gui, text: &str) {
    gui.status(text, true);
    gui.record_activity(text, true);
}

/// Slint picks one fallback font per script, so symbols such as ⚑ or ✉ in subjects have none. Add fonts that hold them.
fn symbol_fonts() {
    use slint::fontique_012::{fontique::GenericFamily::SansSerif, shared_collection};
    let mut fonts = shared_collection();
    let symbols: Vec<_> = ["Zapf Dingbats", "Apple Symbols", "Arial Unicode MS", "Segoe UI Symbol",
        "DejaVu Sans", "Noto Sans Symbols", "Noto Sans Symbols 2", "Noto Sans Symbols2"]
        .into_iter().filter_map(|name| fonts.family_id(name)).collect();
    let all: Vec<_> = fonts.generic_families(SansSerif).chain(symbols).collect();
    fonts.set_generic_families(SansSerif, all.into_iter());
}

/// Message before the Gui exists.
async fn tell(title: &str, detail: &str, button: &str) -> anyhow::Result<()> {
    let dialog = MessageDialog::new()?;
    dialog.set_heading(title.into());
    dialog.set_detail(detail.into());
    dialog.set_buttons([slint::SharedString::from(button)].into());
    let (tx, rx) = async_channel::unbounded();
    let answer = tx.clone();
    dialog.on_answered(move |_| { let _ = answer.try_send(()); });
    let answer = tx.clone();
    dialog.global::<Frame>().on_close(move || { let _ = answer.try_send(()); });
    dialog.window().on_close_requested(move || { let _ = tx.try_send(()); CloseRequestResponse::KeepWindowShown });
    dialog.show()?;
    let _ = rx.recv().await;
    dialog.hide()?;
    Ok(())
}

/// Finish an interrupted or requested account change behind a progress window.
async fn recover(paths: &Paths, requested: bool) -> anyhow::Result<Option<anyhow::Result<String>>> {
    let dialog = ProgressDialog::new()?;
    dialog.set_heading(if requested { "Convert to Local Archive" } else { "Account recovery" }.into());
    dialog.set_status(if requested { "Finishing sync and preparing your local archive…" } else { "Finishing pending account changes…" }.into());
    dialog.window().on_close_requested(|| CloseRequestResponse::KeepWindowShown);
    dialog.show()?;
    let paths = paths.clone();
    let result = jobs::work("recovery", move || finish_archive(&paths, requested)).await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("Account update was interrupted.")));
    dialog.hide()?;
    result
}

/// The main window can report a conversion that failed before its commit.
/// After the commit, recovery must end before the engine starts.
fn finish_archive(paths: &Paths, requested: bool) -> anyhow::Result<Option<anyhow::Result<String>>> {
    if requested {
        let result = verify::Request::read(std::io::stdin().lock()).and_then(|request| accounts::convert_archive(paths, &request));
        if result.is_ok() { return Ok(Some(result)); }
        return Ok(verify::recover(paths)?.map(Ok).or(Some(result)));
    }
    Ok(verify::recover(paths)?.map(Ok))
}

fn warn_plain_passwords(gui: &Rc<Gui>) {
    let weak = gui.weak();
    runtime::spawn(async move {
        runtime::sleep(Duration::from_millis(800)).await;
        let Some(g) = weak.upgrade() else { return };
        let cfg = g.cfg();
        let plain = cfg.plain_passwords();
        if plain.is_empty() || !cfg.security.warn_plain_passwords() || !thurn_auth::secrets::enabled() { return; }
        ask_plain_passwords(&g, &plain).await;
    });
}

async fn ask_plain_passwords(g: &Rc<Gui>, plain: &[String]) {
    let keyring = jobs::work("keyring", thurn_auth::secrets::available).await.unwrap_or(false);
    let title = if plain.len() == 1 { "Unencrypted credential in config.toml" } else { "Unencrypted credentials in config.toml" };
    let detail = format!("{}\n\nAnyone with a copy of config.toml can read these credentials.{}", plain.join("\n"),
        if keyring { "" } else { " No keyring is available." });
    // The first button also answers Escape.
    let mut buttons = vec!["Later", "Don't Warn Again"];
    if keyring { buttons.push(if thurn_auth::secrets::using_vault() { "Move to Vault" } else { "Move to the Keyring" }); }
    match g.choose(g.main_frame().filter(|f| f.visible()).as_ref(), title, &detail, &buttons, keyring.then_some(2)).await {
        1 => match accounts::update(&g.paths.config_file, "", &[(vec!["security", "warn_plain_passwords"], accounts::Value::Bool(false))]) {
            Ok(cfg) => {
                Arc::make_mut(&mut g.cfg.borrow_mut()).security.warn_plain_passwords = cfg.security.warn_plain_passwords;
                g.status("no more warnings about credentials in config.toml (Settings → General → Passwords turns them back on)", false);
            }
            Err(e) => g.status(&format!("{e:#}"), true),
        },
        2 => match accounts::move_passwords_to_keyring(&g.paths.config_file) {
            Ok(moved) => {
                g.status(&format!("Stored securely: {}", moved.join(", ")), false);
                g.reload_config();
            }
            Err(e) => g.status(&format!("not moved: {e:#}"), true),
        },
        _ => {}
    }
}

/// Say so when a filter from Settings has no program behind it.
fn probe_filters(gui: &Rc<Gui>) {
    let (weak, paths, cfg) = (gui.weak(), gui.paths.clone(), gui.cfg());
    runtime::spawn(async move {
        let snapshot = cfg.clone();
        let found = jobs::work("filters", move ||
            profile::timed("scanner_probe", || Filters::detect(&snapshot, &paths).startup_notice(&snapshot))).await;
        let Ok(Some(notice)) = found else { return };
        let Some(g) = weak.upgrade().filter(|g| Arc::ptr_eq(&g.cfg(), &cfg)) else { return };
        warn(&g, &notice);
        if cfg!(all(unix, not(target_os = "macos"))) { system::notify(&g, "filter-availability", "Mail filters", &notice, None); }
    });
}

/// Timings for THURN_PROFILE=1.
fn watch_stalls() {
    let Some(start) = profile::origin() else { return };
    profile::report("window_present", start, 1);
    runtime::spawn(async {
        loop {
            let last = Instant::now();
            runtime::sleep(Duration::from_millis(16)).await;
            if last.elapsed() > Duration::from_millis(116) { profile::report("main_loop_stall", last, 1); }
        }
    });
}

#[cfg(all(unix, not(target_os = "macos")))]
fn register() -> std::io::Result<()> { system::linux::register() }

#[cfg(target_os = "macos")]
fn register() -> std::io::Result<()> {
    println!("Run scripts/install-local.py and open Thurn.app to register file types and mailto links with macOS.");
    Ok(())
}

#[cfg(windows)]
fn register() -> std::io::Result<()> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "Windows file association registration is unavailable in this build."))
}

/// The old process owns the profile until it ends. Stdin stays open for an archive request.
#[cfg(windows)]
fn wait_for_exit(pid: u32) -> std::io::Result<()> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::{ERROR_INVALID_PARAMETER, WAIT_OBJECT_0},
        System::Threading::{INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    };
    // SAFETY: returns an owned handle, or null when the process is gone or closed to us.
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if process.is_null() {
        let error = std::io::Error::last_os_error();
        return if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) { Ok(()) } else { Err(error) };
    }
    // SAFETY: only owner, and the handle stays open during the wait.
    let process = unsafe { OwnedHandle::from_raw_handle(process) };
    if unsafe { WaitForSingleObject(process.as_raw_handle(), INFINITE) } != WAIT_OBJECT_0 { return Err(std::io::Error::last_os_error()); }
    Ok(())
}

/// Package scripts make a fresh profile with one offline Maildir.
fn check_profile() -> anyhow::Result<()> {
    anyhow::ensure!(std::env::var_os("THURN_HOME").is_some_and(|p| std::path::Path::new(&p).is_absolute()),
        "set THURN_HOME to an isolated test profile");
    let paths = Paths::discover()?;
    for state in ["slint-state", "gui-state"] {
        anyhow::ensure!(!paths.data_dir.join(state).try_exists()?, "use a fresh THURN_HOME for the render check");
    }
    let cfg = Config::existing(&paths.config_file)?;
    anyhow::ensure!(cfg.local.len() == 1 && cfg.accounts.is_empty() && cfg.dav.is_empty() && cfg.subscriptions.is_empty(),
        "expected only a local test mailbox");
    anyhow::ensure!(paths.db().is_file() && Store::open_browser(&paths)?.max_message_id()? > 0, "index a test message first");
    Ok(())
}

/// Show the first message, draw the window, then quit like the menu does.
fn check_render(gui: &Rc<Gui>, failed: Rc<Cell<bool>>) {
    let weak = gui.weak();
    runtime::spawn(async move {
        loop {
            runtime::sleep(Duration::from_millis(50)).await;
            let Some(g) = weak.upgrade() else { return };
            match g.first_message_drawn() {
                None => continue,
                Some(true) => failed.set(false),
                Some(false) => eprintln!("thurn: first message failed to render"),
            }
            return g.run("quit", "");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_for_the_running_copy() {
        let parse = |args: &[&str]| Start::parse(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>());
        let start = parse(&["--finish-archive", "--calendar", "--nonsense", "MAILTO:a@example.org", "x.ics"]);
        assert!(start.finish_archive && !start.dev);
        let actions = usize::from(cfg!(target_os = "linux"));
        assert_eq!(start.open.len(), actions + 2);
        assert_eq!(start.open[actions], "MAILTO:a@example.org");
        assert!(std::path::Path::new(&start.open[actions + 1]).is_absolute());
        let shot = parse(&["--run=calendar", "x.ics"]);
        assert!(shot.dev && shot.open.is_empty() && shot.run == ["calendar"]);
        let benchmark = parse(&["--benchmark-memory"]);
        assert!(benchmark.benchmark_memory && !benchmark.dev && benchmark.run.is_empty());
        assert!(!parse(&[]).benchmark_memory);
    }

    #[test]
    fn plain_passwords_are_named_once() -> anyhow::Result<()> {
        use crate::testing::Session;
        let s = Session::new(1)?;
        let plain = s.gui.cfg().plain_passwords();
        assert!(!plain.is_empty());
        let g = s.gui.clone();
        runtime::spawn(async move { ask_plain_passwords(&g, &plain).await; });
        let dialog = s.window::<MessageDialog>();
        s.shot(&dialog, "plain-passwords");
        assert!(dialog.get_heading() == "Unencrypted credentials in config.toml" && dialog.get_detail().contains("Anyone with a copy"));
        s.click(&dialog, "Don't Warn Again");
        s.wait(|| !s.gui.cfg().security.warn_plain_passwords());
        assert!(!Config::load(&s.gui.paths.config_file)?.security.warn_plain_passwords());
        Ok(())
    }
}

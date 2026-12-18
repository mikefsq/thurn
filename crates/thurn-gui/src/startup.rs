use super::*;

impl Gui {
    /// Wait for this process to exit before starting the replacement sync engines.
    pub(super) fn restart(&self) {
        self.restart_requested.set(true);
        self.request_quit();
    }

    pub(super) fn launch_replacement(&self) -> std::io::Result<()> {
        let exe = std::env::current_exe()?;
        let pid = std::process::id();
        let request = self.archive_request.take();
        let input = match &request {
            Some(request) => std::process::Stdio::from(request.pipe()?),
            None => std::process::Stdio::null(),
        };
        #[cfg(windows)]
        let mut command = {
            let mut command = std::process::Command::new(exe);
            command.arg(format!("--wait-for-exit={pid}"));
            command
        };
        #[cfg(unix)]
        let mut command = std::process::Command::new("sh");
        #[cfg(unix)]
        command
            .arg("-c")
            .arg("while kill -0 \"$1\" 2>/dev/null; do sleep 0.2; done; shift; exec \"$0\" \"$@\"")
            .arg(&exe)
            .arg(pid.to_string());
        command.args(request.map(|_| "--finish-archive"))
            .stdin(input)
            .spawn()?;
        Ok(())
    }
}

#[cfg(target_os = "macos")]
pub(super) fn register() -> std::io::Result<()> {
    println!("Run scripts/install-local.py and open Thurn.app to register file types and mailto links with macOS.");
    Ok(())
}

#[cfg(windows)]
pub(super) fn register() -> std::io::Result<()> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported,
        "Windows file association registration is unavailable in this build."))
}

#[cfg(all(unix, not(target_os = "macos")))]
/// `thurn --register`: a desktop entry in ~/.local/share/applications,
/// so the desktop offers thurn for mail links, messages, calendars, and contacts (choose it in
/// Settings → Default Applications, or `xdg-mime default dev.thurn.Mail.desktop x-scheme-handler/mailto`).
pub(super) fn register() -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let data = glib::user_data_dir();
    let theme = data.join("icons/hicolor");
    let icons = theme.join("scalable/apps");
    std::fs::create_dir_all(&icons)?;
    let icon = icons.join("dev.thurn.Mail.svg");
    std::fs::write(&icon, include_bytes!("../../../packaging/dev.thurn.Mail.svg"))?;
    if theme.join("icon-theme.cache").is_file() {
        let _ = std::process::Command::new("gtk-update-icon-cache").args(["-f", "-t"]).arg(&theme).status();
    }

    let dir = data.join("applications");
    std::fs::create_dir_all(&dir)?;
    let file = dir.join("dev.thurn.Mail.desktop");
    let desktop = include_str!("../../../packaging/dev.thurn.Mail.desktop")
        .replace("Exec=thurn ", &format!("Exec={} ", background::desktop_exec(&exe)?));
    std::fs::write(&file, desktop)?;
    println!("Installed {}", icon.display());
    let _ = std::process::Command::new("update-desktop-database").arg(&dir).status();
    println!("Installed {}", file.display());
    println!("To use Thurn for mail links, choose it as your default email application.");
    println!("For contact files: xdg-mime default dev.thurn.Mail.desktop text/vcard");
    println!("For calendar files: xdg-mime default dev.thurn.Mail.desktop text/calendar");
    println!("For mail: xdg-mime default dev.thurn.Mail.desktop x-scheme-handler/mailto message/rfc822");
    Ok(())
}

// A failed pre-commit conversion can be reported in the normal window.
// A committed conversion must be recovered before the engine can start.
pub(super) fn finish_archive(requested: bool) -> anyhow::Result<Option<anyhow::Result<String>>> {
    use thurn_core::store::verify;
    let paths = Paths::discover()?;
    if requested {
        let result = verify::Request::read(std::io::stdin().lock())
            .and_then(|request| verify::convert(&paths, &request));
        if result.is_ok() {
            return Ok(Some(result));
        }
        return Ok(verify::recover(&paths)?.map(Ok).or(Some(result)));
    }
    Ok(verify::recover(&paths)?.map(Ok))
}

// The old instance owns the profile until shutdown. Wait before opening
// any Thurn files, keeping stdin available for an archive conversion request.
#[cfg(windows)]
pub(super) fn wait_for_exit(pid: u32) -> std::io::Result<()> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{
        Foundation::{ERROR_INVALID_PARAMETER, WAIT_OBJECT_0},
        System::Threading::{INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    };
    // SAFETY: OpenProcess returns an owned handle or null if the process
    // is already gone or inaccessible. Request only the right to wait.
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if process.is_null() {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            return Ok(());
        }
        return Err(error);
    }
    // SAFETY: this is the sole owner and the handle stays open for the wait.
    let process = unsafe { OwnedHandle::from_raw_handle(process) };
    if unsafe { WaitForSingleObject(process.as_raw_handle(), INFINITE) } != WAIT_OBJECT_0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn run() -> glib::ExitCode {
    let args: Vec<String> = std::env::args().collect();
    #[cfg(not(feature = "dev-shots"))]
    if args.iter().any(|a| a == "--screenshot" || a.starts_with("--demo")) {
        eprintln!("thurn: built without the dev-shots feature");
        return glib::ExitCode::FAILURE;
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("{}", thurn_core::build::version("thurn"));
        return glib::ExitCode::SUCCESS;
    }
    #[cfg(has_webkit)]
    if std::env::var_os("GST_REGISTRY").is_none() {
        // WebKit's bindGStreamerData mounts the registry's parent writable.
        // Its implicit path would expose the entire cache to the page process.
        // https://github.com/WebKit/WebKit/blob/main/Source/WebKit/UIProcess/Launcher/glib/BubblewrapLauncher.cpp
        let file = glib::user_cache_dir().join("gstreamer-1.0").join(format!("registry.{}.bin", std::env::consts::ARCH));
        // SAFETY: Before GTK, WebKit or worker threads start.
        unsafe { std::env::set_var("GST_REGISTRY", file) };
    }
    #[cfg(all(windows, has_html_view))]
    let _apartment = htmlview::init();
    #[cfg(windows)]
    if let Some(pid) = std::env::args().nth(1)
        .and_then(|arg| arg.strip_prefix("--wait-for-exit=")?.parse().ok())
        && let Err(error) = wait_for_exit(pid)
    {
        eprintln!("Could not wait for Thurn to exit: {error}");
        return glib::ExitCode::FAILURE;
    }
    // Reduce GTK's graphics allocations on macOS. Native WKWebView handles
    // HTML independently. Keep explicit renderer overrides for profiling.
    #[cfg(target_os = "macos")]
    if std::env::var_os("GSK_RENDERER").is_none() {
        // SAFETY: Set the process default before GTK or worker threads start.
        unsafe { std::env::set_var("GSK_RENDERER", "cairo") };
    }
    #[cfg(target_os = "macos")]
    if let Err(error) = macos::bundle_resources() {
        eprintln!("Cannot load Thurn.app resources: {error:#}");
        return glib::ExitCode::FAILURE;
    }
    profile::enable();
    thurn_core::configure_allocator();
    // Prefer shared memory because DMA-BUF can leave WebKit pages blank on NVIDIA X11 and remote
    // desktops. Set WEBKIT_DISABLE_DMABUF_RENDERER=0 to test GPU rendering.
    #[cfg(has_webkit)]
    if std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none() {
        // SAFETY: This runs before any threads start.
        unsafe { std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1") };
    }
    if args.iter().any(|a| a == "--register") {
        return match register() {
            Ok(()) => glib::ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("thurn: {e}");
                glib::ExitCode::FAILURE
            }
        };
    }
    let screenshot = args.iter().position(|a| a == "--screenshot").and_then(|i| args.get(i + 1)).map(std::path::PathBuf::from);
    let demo = args.iter().position(|a| a == "--demo-compose").and_then(|i| args.get(i + 1)).map(std::path::PathBuf::from);
    let demo_settings = args.iter().position(|a| a == "--demo-settings").and_then(|i| args.get(i + 1)).map(std::path::PathBuf::from);
    let check_render = args.iter().any(|a| a == "--check-render");
    if check_render && let Err(error) = check_profile() {
        eprintln!("thurn: --check-render: {error:#}");
        return glib::ExitCode::FAILURE;
    }
    if let Ok(paths) = Paths::discover() {
        let _ = thurn_core::logging::init(&paths);
    }
    log::info!("thurn {} started", thurn_core::build::describe());
    #[cfg(has_webkit)]
    if !html_enabled() {
        log::warn!("WebKit sandbox disabled. Showing HTML mail as text.");
        if args.iter().any(|a| a == "--compare-clean") { return glib::ExitCode::FAILURE; }
    }
    #[cfg(has_webkit)]
    if let Some(i) = args.iter().position(|a| a == "--compare-clean") {
        let (list, out) = (args.get(i + 1).cloned().unwrap_or_default(), args.get(i + 2).cloned().unwrap_or_else(|| "clean-report.txt".into()));
        let app = gtk::Application::builder().application_id("dev.thurn.Compare").flags(gio::ApplicationFlags::NON_UNIQUE).build();
        app.connect_activate(move |app| compare::run(app, list.clone().into(), out.clone().into()));
        return app.run_with_args(&args[..1]);
    }
    // Route external mail links and files to the running instance. Development profiles run
    // separately.
    let dev = check_render || screenshot.is_some() || demo.is_some() || demo_settings.is_some() || args.iter().any(|a| a.starts_with("--demo"));
    let flags = if dev { gio::ApplicationFlags::NON_UNIQUE } else { gio::ApplicationFlags::HANDLES_OPEN };
    #[cfg(target_os = "linux")]
    let flags = if dev { flags } else { flags | gio::ApplicationFlags::HANDLES_COMMAND_LINE };
    let app = gtk::Application::builder().application_id("dev.thurn.Mail").flags(flags).build();
    let launches = background::launches(&app);
    #[cfg(target_os = "macos")]
    if !dev {
        macos::init_notifications();
    }
    app.connect_startup(menus);
    let render_ok = Rc::new(Cell::new(false));
    let start = {
        let render_ok = render_ok.clone();
        let (screenshot, demo, demo_settings) = (screenshot.clone(), demo.clone(), demo_settings.clone());
        move |app: &gtk::Application, archive: Option<anyhow::Result<String>>| -> bool {
            if GUI.with(|g| g.borrow().is_some()) {
                return true;
            }
            let queued = launches.take();
            let show = queued.is_empty();
            match build_ui(app, screenshot.clone(), demo.clone(), demo_settings.clone(), archive, show) {
                Ok(()) => {
                    if let Some(gui) = GUI.with(|g| g.borrow().clone()) {
                        if check_render { check_package(&gui, render_ok.clone()); }
                        for action in queued { gui.launch(action); }
                    }
                    true
                }
                Err(e) => {
                    eprintln!("thurn: {e:#}");
                    log::error!("{e:#}");
                    app.quit();
                    false
                }
            }
        }
    };
    // Run the final refresh in the replacement process before starting any
    // sync workers. Keep the progress window responsive and queue file opens.
    let pending = Rc::new(RefCell::new(None::<Vec<gio::File>>));
    {
        let requested = args.iter().any(|a| a == "--finish-archive");
        let pending = pending.clone();
        let start = start.clone();
        app.connect_startup(move |app| {
            pending.replace(Some(Vec::new()));
            let (app, pending, start) = (app.clone(), pending.clone(), start.clone());
            let hold = app.hold();
            glib::spawn_future_local(async move {
                let _hold = hold;
                #[cfg(unix)]
                if let Err(error) = Paths::discover().and_then(|paths| thurn_core::store::privacy::prepare(&paths)) {
                    let dialog = gtk::AlertDialog::builder().message("Cannot protect Thurn’s private storage")
                        .detail(format!("{error:#}")).buttons(["Quit"]).build();
                    let _ = dialog.choose_future(gtk::Window::NONE).await;
                    return app.quit();
                }
                match vault::prepare(&app).await {
                    Ok(true) => {}
                    Ok(false) => return app.quit(),
                    Err(error) => {
                        let dialog = gtk::AlertDialog::builder().message("Cannot open the credential vault")
                            .detail(format!("{error:#}")).buttons(["Quit"]).build();
                        let _ = dialog.choose_future(gtk::Window::NONE).await;
                        return app.quit();
                    }
                }
                if !requested && matches!(Paths::discover().and_then(|paths|
                    thurn_core::store::verify::recovery_needed(&paths)), Ok(false)) {
                    let files = pending.take().unwrap_or_default();
                    if start(&app, None) && !files.is_empty() {
                        app.open(&files, "");
                    }
                    return;
                }
                let title = if requested { "Convert to Local Archive" } else { "Account recovery" };
                let window = gtk::Window::builder().application(&app).title(title)
                    .deletable(false).resizable(false).build();
                let panel = gtk::Box::new(gtk::Orientation::Horizontal, 12);
                panel.set_margin_top(20);
                panel.set_margin_bottom(20);
                panel.set_margin_start(20);
                panel.set_margin_end(20);
                panel.append(&gtk::Spinner::builder().spinning(true).build());
                let status = if requested { "Finishing sync and preparing your local archive…" }
                    else { "Finishing pending account changes…" };
                panel.append(&gtk::Label::new(Some(status)));
                window.set_child(Some(&panel));
                window.present();
                let result = gio::spawn_blocking(move || finish_archive(requested))
                    .await.unwrap_or_else(|_| Err(anyhow::anyhow!("Account update was interrupted.")));
                let result = match result {
                    Ok(result) => result,
                    Err(error) => {
                        log::error!("{error:#}");
                        gtk::AlertDialog::builder().message("Could not open Thurn")
                            .detail(format!("{error:#}")).buttons(["Close"]).build()
                            .choose(Some(&window), gio::Cancellable::NONE, move |_| app.quit());
                        return;
                    }
                };
                let files = pending.take().unwrap_or_default();
                if start(&app, result) && !files.is_empty() {
                    app.open(&files, "");
                }
                window.destroy();
            });
        });
    }
    let s2 = start.clone();
    let waiting = pending.clone();
    app.connect_activate(move |app| {
        if waiting.borrow().is_none() && s2(app, None)
            && let Some(g) = GUI.with(|g| g.borrow().clone())
        {
            g.window.present();
        }
    });
    app.connect_open(move |app, files, _| {
        if let Some(queue) = pending.borrow_mut().as_mut() {
            queue.extend_from_slice(files);
            return;
        }
        if !start(app, None) {
            return;
        }
        let Some(g) = GUI.with(|g| g.borrow().clone()) else { return };
        for f in files {
            let uri = f.uri().to_string();
            if uri.to_ascii_lowercase().starts_with("mailto:") {
                g.open_mailto(&uri);
            } else if let Some(p) = f.path() {
                let ext = p.extension().and_then(|ext| ext.to_str()).unwrap_or("").to_ascii_lowercase();
                match ext.as_str() {
                    "ics" | "vcs" | "ical" | "icalendar" => g.calendar_window().open_calendar_file(f),
                    "vcf" | "vcard" | "icard" => g.address_book().open_contact_file(f),
                    "eml" => g.open_eml(&p),
                    _ => {
                        let mime = f.query_info("standard::content-type", gio::FileQueryInfoFlags::NONE, gio::Cancellable::NONE)
                            .ok().and_then(|info| info.content_type()).unwrap_or_default();
                        if gio::content_type_is_a(&mime, "text/calendar") {
                            g.calendar_window().open_calendar_file(f);
                        } else if gio::content_type_is_a(&mime, "text/vcard") {
                            g.address_book().open_contact_file(f);
                        } else {
                            g.open_eml(&p);
                        }
                    }
                }
            }
        }
    });
    // Forward file arguments and known desktop actions to the primary instance.
    let mut pass = vec![args[0].clone()];
    if !dev {
        pass.extend(args[1..].iter().filter(|a| !a.starts_with("--")
            || background::Action::parse(a).is_some()).cloned());
    }
    #[cfg(has_webkit)]
    let _shutdown = htmlview::Shutdown;
    if check_render {
        // Cover startup prompts too, before a reader window exists.
        let app = app.downgrade();
        let success = render_ok.clone();
        glib::timeout_add_local_once(Duration::from_secs(30), move || {
            success.set(false);
            eprintln!("thurn: timed out waiting for the first message to render");
            if let Some(gui) = GUI.with(|g| g.borrow().clone()) { gui.request_quit(); }
            if let Some(app) = app.upgrade() { app.quit(); }
        });
    }
    let result = app.run_with_args(&pass);
    if check_render && !render_ok.get() { glib::ExitCode::FAILURE } else { result }
}

// Package scripts seed a fresh profile with a single offline Maildir.
fn check_profile() -> anyhow::Result<()> {
    anyhow::ensure!(std::env::var_os("THURN_HOME").is_some_and(|p| std::path::Path::new(&p).is_absolute()),
        "set THURN_HOME to an isolated test profile");
    let paths = Paths::discover()?;
    anyhow::ensure!(!paths.data_dir.join("gui-state").try_exists()?, "use a fresh THURN_HOME for the render check");
    let cfg = Config::existing(&paths.config_file)?;
    anyhow::ensure!(cfg.local.len() == 1 && cfg.accounts.is_empty() && cfg.dav.is_empty() && cfg.subscriptions.is_empty(),
        "expected only a local test mailbox");
    anyhow::ensure!(paths.db().is_file() && Store::open_browser(&paths)?.max_message_id()? > 0,
        "index a test message first");
    Ok(())
}

#[derive(Clone, Copy, Default)]
pub(super) enum RenderCheck {
    #[default]
    Off,
    Waiting,
    Loaded(i64, bool),
    Failed,
}

fn check_package(gui: &Rc<Gui>, success: Rc<Cell<bool>>) {
    #[cfg(all(has_webkit, feature = "graph-fixture"))]
    if std::env::var_os("THURN_TEST_FAIL_HTML").is_some() { gui.html.fail_test_load(); }
    gui.render_check.set(RenderCheck::Waiting);
    let weak = gui.weak.clone();
    glib::timeout_add_local(Duration::from_millis(50), move || {
        let Some(gui) = weak.upgrade() else { return glib::ControlFlow::Break };
        match gui.render_check.get() {
            RenderCheck::Waiting => {
                if gui.list.len() > 0 && !gui.list.selection.is_selected(0) {
                    gui.list.selection.select_item(0, true);
                }
                return glib::ControlFlow::Continue;
            }
            RenderCheck::Loaded(id, html) => {
                let window = &gui.window;
                let body = &gui.preview;
                let page = if html { "html" } else { "text" };
                if gui.list.row_at(0).is_some_and(|r| r.id == id)
                    && body.stack.visible_child_name().as_deref() == Some(page)
                    && (html || body.text.buffer().char_count() > 0)
                    && body.stack.is_mapped()
                {
                    let snap = gtk::Snapshot::new();
                    gtk::WidgetPaintable::new(Some(window)).snapshot(&snap, window.width().into(), window.height().into());
                    success.set(snap.to_node().zip(window.renderer()).is_some_and(|(node, renderer)|
                        renderer.render_texture(&node, None).save_to_png_bytes().len() >= 1024));
                }
                // The first paint can follow publication of the body by a frame.
                if !success.get() { return glib::ControlFlow::Continue; }
            }
            RenderCheck::Failed | RenderCheck::Off => {}
        }
        if !success.get() { eprintln!("thurn: first message failed to render"); }
        gui.request_quit();
        glib::ControlFlow::Break
    });
}

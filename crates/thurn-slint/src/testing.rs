//! Run the real Gui without a screen. Clicks and keys go through Slint, windows render to PNG.
use crate::Gui;
use futures_executor::{LocalPool, LocalSpawner};
use futures_util::task::LocalSpawnExt;
use i_slint_backend_testing::testing_backend::{TestingBackend, TestingBackendOptions};
use slint::{ComponentHandle, platform::{Key, WindowEvent}};
use std::{cell::RefCell, rc::Rc, time::{Duration, Instant}};
use thurn_app::{App, config::Config, runtime::{self, Runtime}};
use thurn_base::Paths;
use thurn_mail::sync::network::Network;
use thurn_store::store::{self, Store};

#[allow(unused_imports)]
pub use i_slint_backend_testing::{AccessibleRole, ElementHandle, ElementQuery, ElementRoot};

thread_local! {
    static POOL: RefCell<LocalPool> = RefCell::default();
    static SPAWNER: LocalSpawner = POOL.with_borrow(LocalPool::spawner);
}

pub struct Session {
    pub gui: Rc<Gui>,
    /// Second connection to the same store.
    pub db: Store,
    /// Inboxes of the offline accounts "first" and "second".
    pub first: i64,
    pub second: i64,
    pub dir: tempfile::TempDir,
}

impl Session {
    /// Two offline accounts with `count` plain messages each.
    pub fn new(count: u32) -> anyhow::Result<Self> {
        Self::seeded("", |db, folder| {
            let raw = b"From: Ann Example <ann@example.org>\r\nSubject: Test\r\n\r\nHello";
            let headers: Vec<_> = (1..=count).map(|uid| store::parse_header(uid, raw, Some(uid.into()), 50, store::SEEN)).collect();
            db.insert_headers(folder, &headers)?;
            Ok(())
        })
    }

    /// `config` is extra TOML after the two accounts. `seed` runs once per inbox.
    pub fn seeded(config: &str, seed: impl Fn(&Store, i64) -> anyhow::Result<()>) -> anyhow::Result<Self> {
        runtime::install(Runtime {
            spawn: |task| SPAWNER.with(|s| s.spawn_local(task)).unwrap(),
            sleep: crate::app_ui::sleep,
            wake: || {},
        });
        slint::platform::set_platform(Box::new(TestingBackend::new(TestingBackendOptions {
            renderer_name: Some("software".into()), ..Default::default()
        }))).map_err(|e| anyhow::anyhow!("{e}"))?;
        let dir = tempfile::tempdir()?;
        #[cfg(unix)]
        std::fs::set_permissions(dir.path(), std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        let paths = Paths { data_dir: dir.path().into(), config_file: dir.path().join("config.toml") };
        let mut text = String::from("[view]\nnotify = false\n[filters]\nspam = \"off\"\n");
        for name in ["first", "second"] {
            text.push_str(&format!("[[account]]\nname = \"{name}\"\n[[account.identity]]\naddress = \"{name}@example.org\"\n\
                [account.imap]\nhost = \"127.0.0.1\"\nport = 1\nuser = \"{name}\"\n[account.auth]\nmethod = \"password\"\npassword = \"unused\"\n"));
        }
        text.push_str(config);
        thurn_base::platform::filesystem::replace_private(&paths.config_file, text.as_bytes())?;
        let db = Store::open(&paths)?;
        let first = db.upsert_folder("first", "INBOX", None, Some("inbox"), true)?;
        let second = db.upsert_folder("second", "INBOX", None, Some("inbox"), true)?;
        for folder in [first, second] { seed(&db, folder)?; }
        let app = App::start_with_services(paths.clone(), Config::load(&paths.config_file)?, Network::new(false), Gui::SERVICES)?;
        app.set_folders(db.folders()?);
        let gui = Gui::new(app)?;
        gui.show_main();
        let s = Self { gui, db, first, second, dir };
        s.settle();
        Ok(s)
    }

    /// Run everything that is ready now.
    pub fn settle(&self) {
        for _ in 0..3 {
            POOL.with_borrow_mut(LocalPool::run_until_stalled);
            slint::platform::update_timers_and_animations();
            self.gui.tick();
        }
        POOL.with_borrow_mut(LocalPool::run_until_stalled);
    }

    #[track_caller]
    pub fn wait(&self, ready: impl Fn() -> bool) {
        let start = Instant::now();
        loop {
            self.settle();
            if ready() { return; }
            assert!(start.elapsed() < Duration::from_secs(60), "timed out");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Newest open window of this type.
    #[track_caller]
    pub fn window<T: ComponentHandle + 'static>(&self) -> T {
        self.wait(|| self.gui.frames.find::<T>().is_some());
        self.gui.frames.find().unwrap()
    }

    /// Run one command, as a menu item would.
    pub fn run(&self, name: &str) {
        assert!(self.gui.commands.enabled(name), "{name} is off or missing");
        self.gui.run(name, "");
        self.settle();
    }

    /// Visible element with this accessible label.
    #[track_caller]
    pub fn labelled(&self, window: &impl ElementRoot, label: &str) -> ElementHandle {
        ElementHandle::find_by_accessible_label(window, label).next().unwrap_or_else(|| panic!("nothing labelled {label}"))
    }

    /// Real mouse click in the middle of the element.
    #[track_caller]
    pub fn click(&self, window: &impl ElementRoot, label: &str) {
        self.labelled(window, label).mock_single_click(slint::platform::PointerEventButton::Left);
        self.settle();
    }

    /// Key press with modifiers held, such as `key(&w, "n", &[Key::Control])`.
    pub fn key(&self, window: &impl ComponentHandle, text: impl Into<slint::SharedString>, held: &[Key]) {
        let text = text.into();
        let send = |event| window.window().dispatch_event(event);
        for k in held { send(WindowEvent::KeyPressed { text: (*k).into() }); }
        send(WindowEvent::KeyPressed { text: text.clone() });
        send(WindowEvent::KeyReleased { text });
        for k in held.iter().rev() { send(WindowEvent::KeyReleased { text: (*k).into() }); }
        self.settle();
    }

    /// Write a PNG when THURN_SHOT_DIR is set.
    pub fn shot(&self, window: &impl ComponentHandle, name: &str) {
        let Some(dir) = std::env::var_os("THURN_SHOT_DIR") else { return };
        self.settle();
        let pixels = window.window().take_snapshot().expect("snapshot");
        let path = std::path::Path::new(&dir).join(format!("{name}.png"));
        image::save_buffer(&path, pixels.as_bytes(), pixels.width(), pixels.height(), image::ColorType::Rgba8).expect("write shot");
    }
}

/// Own process for a test that changes PATH or other process state. True inside it.
/// `test` is the full name. A wrong one fails, not passes.
pub fn alone(test: &str, env: &[(&str, &std::ffi::OsStr)]) -> bool {
    const INSIDE: &str = "THURN_TEST_ALONE";
    if std::env::var_os(INSIDE).is_some() { return true; }
    let out = std::process::Command::new(std::env::current_exe().unwrap()).args([test, "--exact", "--include-ignored", "--nocapture"])
        .env(INSIDE, "1").envs(env.iter().copied()).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && text.contains("test result: ok. 1 passed"), "{text}{}", String::from_utf8_lossy(&out.stderr));
    false
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(mut engine) = self.gui.engine.current.take() { engine.stop(); }
        for frame in self.gui.frames.all() { frame.close(); }
        Gui::forget();
    }
}

#[cfg(target_os = "linux")]
#[test]
fn timers_share_the_event_loop_and_cancel() -> anyhow::Result<()> {
    // Thread counts are process-wide; keep other UI tests out of this assertion.
    if !alone("testing::timers_share_the_event_loop_and_cancel", &[]) { return Ok(()) }
    let s = Session::new(0)?;
    let threads = || std::fs::read_dir("/proc/self/task").unwrap().count();
    let before = threads();
    let fired = Rc::new(std::cell::Cell::new(0));
    let timers: Vec<_> = (0..100).map(|_| {
        let fired = fired.clone();
        runtime::after(Duration::from_secs(60), move || fired.set(fired.get() + 1))
    }).collect();
    s.settle();
    assert!(threads() <= before + 4, "UI timers must not create sleeping OS threads");
    drop(timers);
    s.settle();
    assert_eq!(fired.get(), 0);
    assert_eq!(Rc::strong_count(&fired), 1, "cancelled timers release their callbacks");
    let done = fired.clone();
    let _timer = runtime::after(Duration::from_millis(5), move || done.set(1));
    s.wait(|| fired.get() == 1);
    Ok(())
}

#[test]
fn dialogs_answer_and_block_their_parent() -> anyhow::Result<()> {
    use crate::ui::dialogs::{MessageDialog, TextDialog};
    let s = Session::new(1)?;
    let answers = Rc::new(RefCell::new(Vec::new()));
    let got = answers.clone();
    s.gui.ask_text(None, "New Folder", "Folder name", "Old", "Create", move |t| got.borrow_mut().push(t));
    let dialog = s.window::<TextDialog>();
    s.shot(&dialog, "text-dialog");
    assert!(dialog.window().is_visible());
    let frame = s.gui.frames.all().pop().unwrap();
    let blocked = || dialog.global::<crate::ui::dialogs::Frame>().get_blocked();
    let yes = Rc::new(std::cell::Cell::new(false));
    let set = yes.clone();
    s.gui.confirm_in(Some(&frame), "Delete?", "This cannot be undone.", "Delete", move || set.set(true));
    let question = s.window::<MessageDialog>();
    s.shot(&question, "message-dialog");
    assert!(blocked());
    s.click(&question, "Delete");
    assert!(yes.get() && !blocked());
    // Escape is the safe answer.
    yes.set(false);
    let set = yes.clone();
    s.gui.confirm_in(Some(&frame), "Delete?", "", "Delete", move || set.set(true));
    let question = s.window::<MessageDialog>();
    s.key(&question, Key::Escape, &[]);
    assert!(!yes.get() && !blocked());
    dialog.set_text("Work".into());
    s.click(&dialog, "Create");
    assert_eq!(*answers.borrow(), ["Work"]);
    assert!(!frame.is_open());
    Ok(())
}

#[cfg(any(feature = "compose", feature = "tools"))]
type TestBucket = std::sync::Arc<std::sync::Mutex<thurn_mail::sharing::testing::Bucket>>;

#[cfg(any(feature = "compose", feature = "tools"))]
/// Storage server on this computer, with the account saved and "first" allowed to send from it.
pub fn storage(s: &Session) -> anyhow::Result<(thurn_mail::sharing::Settings, TestBucket)> {
    use std::sync::{Arc, Mutex};
    use thurn_mail::sharing::{Accounts, Rule, Settings, testing::{Bucket, automatic, mock}};
    let bucket = Arc::new(Mutex::new(Bucket::default()));
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let account = Settings {
        enabled: true, name: "Storage".into(), bucket: "bucket".into(), access_key: "EXAMPLE".into(),
        endpoint: format!("http://{}", listener.local_addr()?), ..Settings::default()
    };
    let served = bucket.clone();
    std::thread::spawn(move || tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
        .block_on(async { mock(tokio::net::TcpListener::from_std(listener).unwrap(), served).await }));
    Accounts::save(&s.gui.paths, account.clone(), "synthetic")?;
    Accounts::set_rule(&s.gui.paths, "first", Rule { threshold_mb: 1, ..automatic(&account) })?;
    Ok((account, bucket))
}

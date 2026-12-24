//! Run App without a window. Calls to the front end are recorded.
use crate::{App, Paths, Ui, activity::Entry, config::Config, runtime::{self, Runtime, Task}, store::{self, Folder, Row, Store}, sync::network::Network};
use futures_executor::{LocalPool, LocalSpawner};
use futures_util::task::LocalSpawnExt;
use std::{cell::{Cell, RefCell}, collections::HashSet, rc::Rc, time::{Duration, Instant}};

thread_local! {
    static POOL: RefCell<LocalPool> = RefCell::default();
    static SPAWNER: LocalSpawner = POOL.with_borrow(LocalPool::spawner);
}

type Question = (String, Box<dyn FnOnce()>);

#[derive(Default)]
pub struct Shown {
    pub statuses: RefCell<Vec<(String, bool)>>,
    pub alerts: RefCell<Vec<(i64, String, String)>>,
    pub hidden: RefCell<Vec<i64>>,
    pub closed: RefCell<Vec<i64>>,
    pub rows: RefCell<Vec<Row>>,
    pub undo: Cell<usize>,
    pub questions: RefCell<Vec<Question>>,
    pub failed_flags: Cell<usize>,
    app: std::cell::OnceCell<std::rc::Weak<App>>,
}

impl Ui for Shown {
    fn status(&self, text: &str, error: bool) { self.statuses.borrow_mut().push((text.into(), error)); }
    fn background_status(&self, _: &str, _: bool) {}
    fn alert(&self, title: &str, detail: &str) { panic!("{title}: {detail}"); }
    fn confirm(&self, title: &str, _: &str, _: &str, then: Box<dyn FnOnce()>) { self.questions.borrow_mut().push((title.into(), then)); }
    fn wake_at(&self, _: Instant) {}
    fn mail_alert(&self, id: i64, title: &str, body: &str) { self.alerts.borrow_mut().push((id, title.into(), body.into())); }
    fn event_alert(&self, id: i64, title: &str, body: &str) { self.alerts.borrow_mut().push((id, title.into(), body.into())); }
    fn sign_in_needed(&self, _: &str, _: bool) {}
    fn activity(&self, entry: &Entry, _: Option<usize>) {
        let app = self.app.get().unwrap().upgrade().unwrap();
        assert_eq!(app.activity.borrow().back().unwrap().text, entry.text);
    }
    fn undo_changed(&self, messages: usize) { self.undo.set(messages); }
    fn sends_changed(&self) {}
    fn folders_loaded(&self, folders: Vec<Folder>) { self.app.get().unwrap().upgrade().unwrap().set_folders(folders); }
    fn row_changed(&self, row: Row) { self.rows.borrow_mut().push(row); }
    fn tags_changed(&self) {}
    fn priorities_changed(&self) {}
    fn hide_rows(&self, ids: &[i64]) { self.hidden.borrow_mut().extend(ids); }
    fn moves_finished(&self) {}
    fn rows_stale(&self, _: Option<i64>) {}
    fn refresh_rows(&self) {}
    fn reload_rows(&self) {}
    fn close_messages(&self, ids: &[i64]) { self.closed.borrow_mut().extend(ids); }
    fn read_state_set(&self, _: &[i64], _: bool) {}
    fn flags_saved(&self, failed: &HashSet<i64>) { self.failed_flags.set(self.failed_flags.get() + failed.len()); }
    fn body_ready(&self, _: i64) {}
    fn refresh_message(&self) {}
    fn message_scanned(&self, _: Option<i64>) {}
    fn calendar_synced(&self, _: &str, _: Vec<thurn_pim::invite::Elsewhere>) {}
    fn contacts_synced(&self, _: &str) {}
    fn contacts_loaded(&self, _: bool) {}
    fn settings_applying(&self) {}
    fn settings_applied(&self, result: anyhow::Result<()>, edit: anyhow::Result<Option<&'static str>>) { result.unwrap(); edit.unwrap(); }
    fn refresh_settings(&self, cfg: Config, _: bool) { self.app.get().unwrap().upgrade().unwrap().cfg.replace(cfg.into()); }
    fn import_complete(&self, _: Vec<String>) {}
}

pub struct Session {
    pub app: Rc<App>,
    pub ui: Rc<Shown>,
    pub db: Store,
    /// Inbox of the offline account "first".
    pub inbox: i64,
    pub dir: tempfile::TempDir,
}

impl Session {
    /// One offline server account holding `count` messages, IDs from 1.
    pub fn new(count: u32) -> anyhow::Result<Self> {
        runtime::install(Runtime {
            spawn: |task: Task| SPAWNER.with(|s| s.spawn_local(task)).unwrap(),
            sleep: |delay| {
                let (tx, rx) = async_channel::bounded::<()>(1);
                std::thread::spawn(move || { std::thread::sleep(delay); drop(tx); });
                Box::pin(async move { let _ = rx.recv().await; })
            },
            wake: || {},
        });
        let dir = tempfile::tempdir()?;
        #[cfg(unix)]
        std::fs::set_permissions(dir.path(), std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        let paths = Paths { data_dir: dir.path().into(), config_file: dir.path().join("config.toml") };
        thurn_base::platform::filesystem::replace_private(&paths.config_file, br#"[view]
notify = false
[filters]
spam = "off"
[[account]]
name = "first"
[[account.identity]]
address = "first@example.org"
[account.imap]
host = "127.0.0.1"
port = 1
user = "first"
[account.auth]
method = "password"
password = "unused"
"#)?;
        let db = Store::open(&paths)?;
        let inbox = db.upsert_folder("first", "INBOX", None, Some("inbox"), true)?;
        let headers: Vec<_> = (1..=count).map(|uid| {
            let raw = format!("From: sender{uid}@example.org\r\nMessage-ID: <{uid}@example.org>\r\nSubject: Test {uid}\r\n\r\n");
            store::parse_header(uid, raw.as_bytes(), Some(uid.into()), 50, store::SEEN)
        }).collect();
        db.insert_headers(inbox, &headers)?;
        let cfg = Config::load(&paths.config_file)?;
        let app = App::start(paths, cfg, Network::new(false))?;
        let ui = Rc::new(Shown::default());
        ui.app.set(Rc::downgrade(&app)).unwrap();
        let weak: std::rc::Weak<Shown> = Rc::downgrade(&ui);
        app.attach(weak);
        app.set_folders(db.folders()?);
        Ok(Self { app, ui, db, inbox, dir })
    }

    #[track_caller]
    pub fn wait(&self, ready: impl Fn() -> bool) {
        let start = Instant::now();
        while !ready() {
            assert!(start.elapsed() < Duration::from_secs(60), "timed out: {:?}", self.ui.statuses.borrow().last());
            POOL.with_borrow_mut(LocalPool::run_until_stalled);
            self.app.handle_events(Duration::from_millis(6));
            self.app.reload_stale_folders();
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Stop the worker and keep its commands where a settings change would.
    pub fn hold_commands(&self) {
        if let Some(mut engine) = self.app.engine.current.take() { engine.stop(); }
        self.app.engine.applying.set(true);
        self.app.network.set_online(true);
    }
}

//! Snapshot IDs before mutations reorder the list. Keep at most one batch
//! of headers and queued commands in flight for each bulk operation.
use super::*;
pub(super) use thurn_app::mailbox::bulk::*;
#[cfg(test)]
use thurn_core::actions::Target;

impl Gui {
    pub(super) fn large_selection(&self) -> bool {
        self.list.selection.selection().size() > BATCH as u64
    }

    pub(super) fn selected_ids(&self, threads: bool) -> Vec<i64> {
        self.list.selection_ids(threads).unwrap_or_else(|e| {
            self.set_status(&format!("{e:#}"), true);
            vec![]
        })
    }

    pub(super) fn with_selection(&self, ids: Vec<i64>, tag: Option<String>, done: impl FnOnce(&Rc<Self>, Selection) + 'static) {
        let weak = self.weak.clone();
        self.app.with_selection(ids, tag, move |_, selection| if let Some(g) = weak.upgrade() { done(&g, selection); });
    }

    pub(super) fn bulk_selected(&self, change: Change, threads: bool) {
        let ids = self.selected_ids(threads);
        let tag = match &change {
            Change::Tag(Some(n)) => self.cfg().tags().get(*n).map(|t| t.keyword()),
            _ => None,
        };
        self.with_selection(ids, tag, move |g, selection| {
            g.start_batches(selection, change)
        });
    }
}

#[cfg(test)]
#[test]
#[ignore = "requires a display and a new or empty THURN_HOME"]
fn bulk_local_maildir() -> anyhow::Result<()> {
    run_bulk_local_maildir()
}

#[cfg(test)]
pub(crate) fn run_bulk_local_maildir() -> anyhow::Result<()> {
    let home = std::path::PathBuf::from(std::env::var("THURN_HOME")?);
    assert!(home.is_absolute() && (!home.try_exists()? || home.read_dir()?.next().is_none()));
    let paths = Paths::discover()?;
    assert_eq!(paths.config_file, home.join("config.toml"));
    let dir = home.join("Maildir");
    thurn_core::maildir::create(&dir)?;
    let n = BATCH * 2 + 1;
    for i in 0..n {
        let flags = if i < BATCH { store::FLAGGED } else { 0 };
        let entry = thurn_core::maildir::Entry::parse("cur", &i.to_string()).with_flags(flags);
        std::fs::write(
            dir.join(entry.rel()),
            format!(
                "From: Fixture <test@example.org>\r\nMessage-ID: <{i}@example.org>\r\nSubject: Test {i}\r\n\r\nBody {i}"
            ),
        )?;
    }
    thurn_core::accounts::add_local(&paths, "Local", &dir)?;
    gtk::init()?;
    let app = gtk::Application::builder()
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE)?;
    crate::build(&app, None, None, None, None)?;
    let g = GUI.with(|gui| gui.borrow().clone()).unwrap();
    // This test application has no notification ID. Keep fixture mail off the desktop.
    Arc::make_mut(&mut *g.cfg.borrow_mut()).view.notify = false;
    let wait = |stage: &str, ready: &dyn Fn() -> bool| {
        let start = Instant::now();
        while !ready() {
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "{stage}: {}",
                g.status.text()
            );
            glib::MainContext::default().iteration(false);
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    wait("opening", &|| {
        g.list.total() == n && g.rows.load.borrow().is_none()
    });
    g.list.selection.select_all();
    let ids = g.list.selection_ids(false)?;
    assert_eq!(ids.len(), n);
    g.toggle_flag(store::FLAGGED);
    wait("flagging", &|| {
        g.status.text() == format!("Processed {n} messages")
    });
    for batch in ids.chunks(BATCH) {
        assert!(
            g.store
                .selection_meta(batch, None)?
                .iter()
                .all(|m| m.flags & store::FLAGGED != 0)
        );
    }
    wait("refresh", &|| g.rows.load.borrow().is_none());
    for (action, value) in [("flag-color", "Purple"), ("set-priority", "high")] {
        g.list.selection.select_all();
        g.set_status("Testing selection", false);
        g.window.lookup_action(action).unwrap().activate(Some(&value.to_variant()));
        wait(action, &|| g.status.text() == format!("Processed {n} messages") && g.rows.load.borrow().is_none());
    }
    for batch in ids.chunks(BATCH) {
        assert!(g.store.selected_rows(batch)?.iter().all(|row|
            row.flag_color == store::FlagColor::Purple && row.priority == thurn_core::compose::Priority::High
                && row.flags & store::FLAGGED != 0));
    }
    g.list.selection.select_all();
    g.act(Target::Archive);
    wait("moving", &|| {
        g.last_act
            .borrow()
            .as_ref()
            .is_some_and(|(undo, _)| undo.len() == n)
    });
    assert_eq!(dir.join(".Archive/cur").read_dir()?.count(), n);
    assert_eq!(dir.join("cur").read_dir()?.count(), 0);
    g.undo_last();
    wait("undo", &|| dir.join("cur").read_dir().unwrap().count() == n);
    assert_eq!(dir.join(".Archive/cur").read_dir()?.count(), 0);
    Ok(())
}

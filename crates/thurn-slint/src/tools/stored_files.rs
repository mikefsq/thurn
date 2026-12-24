//! Files in one storage account.
use crate::{Gui, shared_files::{Panel, Source, confirm, work}, ui::tools::{StoredFile, StoredFilesWindow}, windows::Frame};
use slint::{ComponentHandle, Model};
use std::{cell::{Cell, RefCell}, rc::{Rc, Weak}};
use thurn_app::{sidebar::size_text, stored_files::{Op, change_all, count_text, matches_filter, state_name, upload}};
use thurn_mail::{compose::Draft, send::block_on, sharing::{Accounts, Object, State, Storage}};

struct Files {
    gui: Weak<Gui>,
    window: slint::Weak<StoredFilesWindow>,
    frame: Weak<Frame>,
    /// Storage account ID, name and location.
    id: String,
    name: String,
    target: String,
    /// Mail accounts that may send from here.
    senders: Vec<String>,
    objects: RefCell<Vec<Object>>,
    busy: Rc<Cell<bool>>,
}

pub fn open(gui: &Gui) {
    match Accounts::load(&gui.paths) {
        Ok(accounts) => match accounts.storage.first() {
            Some(first) => manage(gui, gui.main_frame().as_ref(), &first.id),
            None => gui.add_storage(),
        },
        Err(e) => gui.status(&format!("Cannot load file storage settings: {e:#}"), true),
    }
}

pub fn manage(gui: &Gui, parent: Option<&Rc<Frame>>, id: &str) {
    let Ok(accounts) = Accounts::load(&gui.paths) else { return };
    let Ok(s) = accounts.find(id) else { return };
    let Ok(w) = StoredFilesWindow::new() else { return };
    let cfg = gui.cfg();
    let senders: Vec<_> = cfg.mail_accounts().filter(|a| !a.mail_archived && accounts.sending(&a.name, Some(id)).is_ok_and(|s| s.is_some())).map(|a| a.name.clone()).collect();
    w.set_heading(format!("Stored Files — {}", s.name).into());
    w.set_accounts(super::model(accounts.storage.iter().map(|s| s.name.as_str().into())));
    w.set_account(accounts.storage.iter().position(|v| v.id == id).unwrap_or_default() as i32);
    w.set_location(format!("{} · {}{}", s.name, s.target(), if s.read_only { " · Read only" } else { "" }).into());
    w.set_read_only(s.read_only);
    w.set_senders(super::model(senders.iter().map(|s| cfg.account_label(s).into())));
    let frame = gui.open_modal(&w, parent);
    let files = Rc::new(Files {
        gui: gui.weak(), window: w.as_weak(), frame: Rc::downgrade(&frame), id: id.into(), name: s.name.clone(), target: s.target(),
        senders, objects: Default::default(), busy: Default::default(),
    });
    let busy = files.busy.clone();
    frame.may_close.replace(Some(Rc::new(move || !busy.get())));

    let ids: Vec<_> = accounts.storage.iter().map(|s| s.id.clone()).collect();
    let (g, f, parent) = (gui.weak(), Rc::downgrade(&frame), parent.map(Rc::downgrade));
    w.on_switch_account(move |i| {
        let (Some(g), Some(f), Some(next)) = (g.upgrade(), f.upgrade(), ids.get(i as usize)) else { return };
        f.close();
        manage(&g, parent.as_ref().and_then(Weak::upgrade).as_ref(), next);
    });
    let on = |run: fn(&Rc<Files>)| { let files = files.clone(); move || run(&files) };
    w.on_refresh(on(Files::load));
    w.on_upload(on(Files::upload));
    w.on_filter_changed(on(Files::filter));
    w.on_share(on(Files::share));
    let this = files.clone();
    w.on_run(move |i, op| this.run(i as usize, &op));
    let this = files.clone();
    w.on_bulk(move |op| this.bulk(&op));
    files.load();
}

impl Files {
    fn say(&self, text: &str, error: bool) {
        if let Some(w) = self.window.upgrade() {
            w.set_status(text.into());
            w.set_status_error(error);
        }
    }

    fn set_busy(&self, on: bool) {
        self.busy.set(on);
        if let Some(w) = self.window.upgrade() {
            w.set_busy(on);
            crate::windows::Screen::set_blocked(&w, on);
        }
    }

    fn load(self: &Rc<Self>) {
        let (Some(g), Some(w)) = (self.gui.upgrade(), self.window.upgrade()) else { return };
        w.set_loading(true);
        w.set_ready(false);
        w.set_count("Loading stored files…".into());
        let (this, paths, id) = (self.clone(), g.paths.clone(), self.id.clone());
        thurn_app::runtime::spawn(async move {
            let result = work(move || block_on(async move { Storage::connect(&paths, &id)?.inventory().await })).await;
            let Some(w) = this.window.upgrade() else { return };
            w.set_loading(false);
            match result {
                Ok(objects) => {
                    this.objects.replace(objects);
                    w.set_files(Default::default());
                    this.filter();
                    w.set_ready(true);
                }
                Err(e) => {
                    w.set_count("Inventory unavailable".into());
                    this.say(&format!("{e:#}"), true);
                }
            }
        });
    }

    /// Show the matching files. A hidden file loses its check mark.
    fn filter(self: &Rc<Self>) {
        let Some(w) = self.window.upgrade() else { return };
        let checked: Vec<_> = w.get_files().iter().filter(|f| f.checked).map(|f| f.index).collect();
        let (query, filter) = (w.get_query().trim().to_lowercase(), w.get_filter() as u32);
        let objects = self.objects.borrow();
        let rows: Vec<_> = objects.iter().enumerate().filter(|(_, o)| matches_filter(&o.name, o.state(), &query, filter)).map(|(i, o)| StoredFile {
            index: i as i32,
            checked: checked.contains(&(i as i32)),
            name: o.name.as_str().into(),
            tip: format!("{}\nSHA-256: {}", o.name, o.sha256).into(),
            size: size_text(o.size as usize).into(),
            uploaded: o.uploaded_date().into(),
            status: state_name(o.state()).into(),
            expires: o.expiry_date().into(),
            active: o.state() == State::Active,
            revocable: o.expires != 0,
            busy: false,
        }).collect();
        w.set_count(count_text(rows.len(), objects.len()).into());
        w.set_files(super::model(rows));
    }

    /// Files in the list that pass `keep`.
    fn shown(&self, keep: impl Fn(&StoredFile, &Object) -> bool) -> Vec<Object> {
        let Some(w) = self.window.upgrade() else { return vec![] };
        let objects = self.objects.borrow();
        w.get_files().iter().filter_map(|f| objects.get(f.index as usize).filter(|o| keep(&f, o)).cloned()).collect()
    }

    fn run(self: &Rc<Self>, row: usize, op: &str) {
        let Some(w) = self.window.upgrade() else { return };
        let files = w.get_files();
        let Some(mut file) = files.row_data(row) else { return };
        let Some(object) = self.objects.borrow().get(file.index as usize).cloned() else { return };
        let index = file.index;
        file.busy = true;
        files.set_row_data(row, file);
        let (say, reload) = (self.clone(), self.clone());
        let panel = Panel {
            gui: self.gui.clone(),
            parent: self.frame.clone(),
            say: Rc::new(move |text, error| say.say(text, error)),
            reload: Some(Rc::new(move || reload.load())),
        };
        let (weak, id, op) = (self.window.clone(), self.id.clone(), op.to_owned());
        thurn_app::runtime::spawn(async move {
            panel.run(Source::Bucket(id, object), &op).await;
            // The search may have moved the row.
            let Some(files) = weak.upgrade().map(|w| w.get_files()) else { return };
            if let Some((row, mut file)) = files.iter().enumerate().find(|(_, f)| f.index == index) {
                file.busy = false;
                files.set_row_data(row, file);
            }
        });
    }

    fn upload(self: &Rc<Self>) {
        let this = self.clone();
        thurn_app::runtime::spawn(async move {
            let (Some(g), Some(frame)) = (this.gui.upgrade(), this.frame.upgrade()) else { return };
            let files = g.pick_files(Some(&frame), "Upload Private Files", &[]).await;
            if files.is_empty() || !frame.is_open() { return; }
            let (paths, id, target) = (g.paths.clone(), this.id.clone(), this.target.clone());
            this.set_busy(true);
            this.say("Checking for duplicates and uploading private files…", false);
            let result = work(move || upload(&paths, &id, &target, &files)).await;
            this.set_busy(false);
            match result {
                Ok(text) => this.say(&text, false),
                Err(e) => this.say(&format!("Upload stopped. {e:#}"), true),
            }
            this.load();
        });
    }

    fn bulk(self: &Rc<Self>, name: &str) {
        let op = if name.starts_with("revoke") { Op::Revoke } else { Op::Delete };
        let targets = self.shown(|f, o| (op != Op::Revoke || o.expires != 0) && match name {
            "revoke-selected" | "delete-selected" => f.checked,
            "delete-expired" => o.state() == State::Expired,
            _ => true,
        });
        if targets.is_empty() { return self.say("No matching files.", false); }
        let this = self.clone();
        thurn_app::runtime::spawn(async move {
            let (Some(g), Some(frame)) = (this.gui.upgrade(), this.frame.upgrade()) else { return };
            let total = targets.len();
            if !confirm(&g, &frame, op, &format!("{total} file(s) in {}", this.name)).await { return; }
            let (paths, id) = (g.paths.clone(), this.id.clone());
            this.set_busy(true);
            this.say("Updating storage…", false);
            let result = work(move || change_all(&paths, &id, &targets, op)).await;
            this.set_busy(false);
            match result {
                Ok(()) => this.say(&format!("Updated {total} files."), false),
                Err(e) => this.say(&format!("{e:#}"), true),
            }
            this.load();
        });
    }

    fn share(self: &Rc<Self>) {
        let Some(w) = self.window.upgrade() else { return };
        let selected = self.shown(|f, _| f.checked);
        if selected.is_empty() { return self.say("Select a file first.", false); }
        if selected.len() > 32 { return self.say("Choose up to 32 files.", true); }
        let Some(mail) = self.senders.get(w.get_sender() as usize).cloned() else { return };
        let this = self.clone();
        thurn_app::runtime::spawn(async move {
            let (Some(g), Some(frame)) = (this.gui.upgrade(), this.frame.upgrade()) else { return };
            if selected.iter().any(|o| o.state() == State::Revoked) && g.choose(Some(&frame), "Share revoked files again?",
                "Including these files will create new links. Previously revoked URLs will stay invalid.", &["Cancel", "Include Files"], None).await != 1 { return; }
            this.set_busy(true);
            this.say("Preparing shared links…", false);
            let result = this.attach(&g, &mail, selected).await;
            this.set_busy(false);
            match result {
                Ok(()) => frame.close(),
                Err(e) => this.say(&format!("{e:#}"), true),
            }
        });
    }

    async fn attach(&self, g: &Gui, mail: &str, selected: Vec<Object>) -> anyhow::Result<()> {
        let s = Accounts::load(&g.paths)?.sending(mail, Some(&self.id))?
            .ok_or_else(|| anyhow::anyhow!("Sharing disabled for this sender"))?;
        let paths = g.paths.clone();
        let files = work(move || block_on(async move {
            let store = s.open(&paths)?;
            let mut files = vec![];
            for obj in selected { files.push(store.include(&paths, &obj, None).await?.1); }
            anyhow::Ok(files)
        })).await?;
        if !self.frame.upgrade().is_some_and(|f| f.is_open()) { return Ok(()); }
        let mut draft = Draft::new(&g.cfg(), mail)?;
        draft.shared = files;
        g.compose_draft(draft);
        Ok(())
    }
}

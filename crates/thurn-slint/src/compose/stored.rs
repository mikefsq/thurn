//! Share File: upload privately, manage links and include checked files.
use super::window::Compose;
use crate::{Gui, shared_files::{Panel, Source, work}, ui::compose as area, windows::Frame};
use anyhow::{Context, Result, ensure};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::{cell::RefCell, path::PathBuf, rc::{Rc, Weak}, time::Duration};
use thurn_app::{jobs, runtime, sidebar::size_text, stored_files::{count_text, matches_filter, state_name}};
use thurn_mail::{send::block_on, sharing::{Accounts, Object, Settings, State, Storage, Upload}};

struct Picker {
    ui: area::StoredPicker,
    composer: Weak<Compose>,
    frame: Weak<Frame>,
    account: String,
    storage: String,
    target: String,
    replace: Option<usize>,
    originals: RefCell<Vec<(Object, PathBuf)>>,
    upload: RefCell<Option<Upload>>,
    /// Every file with its checkbox. `shown` indexes this.
    files: RefCell<Vec<(Object, bool)>>,
    shown: RefCell<Vec<usize>>,
}

pub fn pick(gui: &Rc<Gui>, composer: &Rc<Compose>, storage: &Settings, local: Vec<PathBuf>, replace: Option<usize>) {
    let Ok(ui) = area::StoredPicker::new() else { return };
    ui.set_heading(format!("Share File — {}", storage.name).into());
    ui.set_location(format!("{} · {}", storage.name, storage.target()).into());
    let frame = gui.open_modal(&ui, Some(&composer.frame));
    let p = Rc::new(Picker {
        ui, composer: Rc::downgrade(composer), frame: Rc::downgrade(&frame),
        account: composer.account(), storage: storage.id.clone(), target: storage.target(), replace,
        originals: RefCell::default(), upload: RefCell::default(),
        files: RefCell::default(), shown: RefCell::default(),
    });
    let (weak, g) = (Rc::downgrade(&p), gui.weak());
    p.ui.on_refresh(move || if let (Some(p), Some(g)) = (weak.upgrade(), g.upgrade()) { p.load(&g, vec![]); });
    let weak = Rc::downgrade(&p);
    p.ui.on_filtered(move || if let Some(p) = weak.upgrade() { p.show(); });
    let weak = Rc::downgrade(&p);
    p.ui.on_check(move |i, on| {
        let Some(p) = weak.upgrade().filter(|p| p.ui.get_ready()) else { return };
        if let Some(&file) = p.shown.borrow().get(i as usize) { p.files.borrow_mut()[file].1 = on; }
        p.update_selection();
        let rows = p.ui.get_rows();
        if let Some(row) = rows.row_data(i as usize) { rows.set_row_data(i as usize, area::StoredRow { checked: on, ..row }); }
    });
    let weak = Rc::downgrade(&p);
    p.ui.on_cancel_upload(move || if let Some(p) = weak.upgrade() { p.cancel(); });
    let weak = Rc::downgrade(&p);
    p.ui.on_action(move |i, op| {
        let Some(p) = weak.upgrade().filter(|p| p.ui.get_ready()) else { return };
        let Some(&index) = p.shown.borrow().get(i as usize) else { return };
        let obj = p.files.borrow()[index].0.clone();
        p.action(obj, &op);
    });
    let (weak, g) = (Rc::downgrade(&p), gui.weak());
    p.ui.on_include(move || {
        let (Some(p), Some(g)) = (weak.upgrade().filter(|p| p.ui.get_ready()), g.upgrade()) else { return };
        p.busy(true);
        runtime::spawn(async move {
            if let Err(e) = p.include(&g).await { p.say(&format!("{e:#}"), true); }
            p.busy(false);
        });
    });
    p.load(gui, local);
    frame.on_closed(move || p.cancel());
}

impl Picker {
    fn say(&self, text: &str, error: bool) {
        self.ui.set_status(text.into());
        self.ui.set_status_error(error);
    }

    fn busy(&self, busy: bool) {
        self.ui.set_loading(busy);
        self.ui.set_ready(!busy);
    }

    fn cancel(&self) {
        if let Some(upload) = self.upload.borrow().as_ref() { upload.cancel(); }
    }

    fn open(&self) -> bool {
        self.frame.upgrade().is_some_and(|f| f.is_open())
    }

    async fn storage(&self, g: &Gui) -> Result<Storage> {
        let (paths, account, id, target) = (g.paths.clone(), self.account.clone(), self.storage.clone(), self.target.clone());
        work(move || {
            let s = Accounts::load(&paths)?.sending(&account, Some(&id))?.context("Sharing disabled for this sender")?;
            ensure!(s.target() == target, "Storage location changed. Reopen Share File.");
            s.open(&paths)
        }).await
    }

    fn load(self: &Rc<Self>, g: &Rc<Gui>, local: Vec<PathBuf>) {
        if self.ui.get_loading() { return; }
        self.busy(true);
        self.ui.set_count("Loading stored files…".into());
        let (p, g) = (self.clone(), g.clone());
        if !local.is_empty() {
            p.ui.set_uploading(true);
            p.upload.replace(Some(Upload::default()));
        }
        runtime::spawn(async move {
            let result = p.populate(&g, local).await;
            p.ui.set_uploading(false);
            p.upload.take();
            p.busy(false);
            if let Err(e) = result {
                p.say(&format!("{e:#}"), true);
                p.ui.set_count("Inventory unavailable".into());
                p.ui.set_ready(false);
            }
        });
    }

    async fn populate(&self, g: &Gui, local: Vec<PathBuf>) -> Result<()> {
        let mut storage = self.storage(g).await?;
        let mut added: Vec<Object> = vec![];
        let count = local.len();
        for (i, path) in local.into_iter().enumerate() {
            if !self.open() { return Ok(()); }
            let upload = self.upload.borrow().clone().context("Missing upload")?;
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            self.say(&format!("Uploading {name} ({} of {count})…", i + 1), false);
            self.ui.set_progress(0.);
            let timer = slint::Timer::default();
            let (progress, ui) = (upload.clone(), self.ui.clone_strong());
            timer.start(slint::TimerMode::Repeated, Duration::from_millis(80), move || {
                ui.set_progress(progress.progress());
            });
            let (paths, file, task) = (g.paths.clone(), path.clone(), upload.clone());
            let (store, result) = jobs::work("share-upload", move || {
                let result = block_on(storage.upload_private_with_progress(&paths, &file, &task));
                (storage, result)
            }).await.map_err(anyhow::Error::msg)?;
            storage = store;
            timer.stop();
            if upload.cancelled() {
                // Do not start another network request after cancelling a stalled transfer.
                self.say("Upload cancelled.", false);
                self.files.replace(added.into_iter().map(|o| (o, true)).collect());
                self.show();
                return Ok(());
            }
            match result {
                Ok((obj, _)) => {
                    self.originals.borrow_mut().push((obj.clone(), path));
                    if !added.iter().any(|o| o.same_file(&obj)) { added.push(obj); }
                    self.ui.set_progress(1.);
                    self.say("Anyone with the link can download the file until the link expires.", false);
                }
                Err(e) => { self.say(&format!("Upload failed: {e:#}"), true); break; }
            }
        }
        self.ui.set_uploading(false);
        if !self.open() { return Ok(()); }
        let files = work(move || block_on(storage.inventory())).await?;
        let mut old = self.files.take();
        old.retain(|(_, on)| *on);
        self.files.replace(files.into_iter().map(|o| {
            let checked = added.iter().any(|new| new.same_file(&o))
                || old.iter().any(|(prev, _)| prev.same_file(&o));
            (o, checked)
        }).collect());
        self.show();
        Ok(())
    }

    fn action(self: &Rc<Self>, obj: Object, op: &str) {
        let Some(g) = self.composer.upgrade().and_then(|c| c.gui.upgrade()) else { return };
        let weak = Rc::downgrade(self);
        let panel = Panel {
            gui: g.weak(), parent: self.frame.clone(),
            say: Rc::new(move |text, error| if let Some(p) = weak.upgrade() { p.say(text, error); }),
            reload: None,
        };
        self.busy(true);
        let (p, op) = (self.clone(), op.to_owned());
        runtime::spawn(async move {
            panel.run(Source::Bucket(p.storage.clone(), obj), &op).await;
            p.busy(false);
            if op != "copy" && p.open() { p.load(&g, vec![]); }
        });
    }

    fn update_selection(&self) {
        self.ui.set_selected_count(self.files.borrow().iter().filter(|(_, on)| *on).count() as i32);
    }

    /// Apply the filters. A file that leaves the view loses its check.
    fn show(&self) {
        let (query, filter) = (self.ui.get_query().trim().to_lowercase(), self.ui.get_filter() as u32);
        let (mut rows, mut shown) = (vec![], vec![]);
        for (i, (o, checked)) in self.files.borrow_mut().iter_mut().enumerate() {
            if !matches_filter(&o.name, o.state(), &query, filter) { *checked = false; continue; }
            shown.push(i);
            rows.push(area::StoredRow {
                name: o.name.as_str().into(),
                tip: format!("{}\nSHA-256: {}", o.name, o.sha256).into(),
                size: size_text(o.size as usize).into(),
                active: o.state() == State::Active,
                status: state_name(o.state()).into(),
                expires: o.expiry_date().into(),
                checked: *checked,
            });
        }
        self.ui.set_count(count_text(shown.len(), self.files.borrow().len()).into());
        self.shown.replace(shown);
        self.update_selection();
        self.ui.set_rows(ModelRc::new(VecModel::from(rows)));
    }

    async fn include(&self, g: &Rc<Gui>) -> Result<()> {
        let chosen: Vec<_> = self.files.borrow().iter().enumerate()
            .filter(|(_, (_, on))| *on).map(|(i, (o, _))| (i, o.clone())).collect();
        ensure!(!chosen.is_empty(), "Select a file first.");
        ensure!(chosen.len() <= 32, "Choose up to 32 files.");
        let Some(frame) = self.frame.upgrade() else { return Ok(()) };
        if chosen.iter().any(|(_, o)| o.state() == State::Revoked) && g.choose(Some(&frame), "Share revoked files again?",
            "New links will be created. Previously revoked URLs will stay invalid.", &["Cancel", "Include Files"], None).await != 1 { return Ok(()); }
        let storage = std::sync::Arc::new(self.storage(g).await?);
        let mut files = vec![];
        for (i, obj) in chosen {
            if !frame.is_open() { return Ok(()); }
            let verb = if obj.state() == State::Active { "Checking link" } else { "Creating link" };
            self.say(&format!("{verb} for {}…", obj.name), false);
            let original = self.originals.borrow().iter().find(|(o, _)| o.same_file(&obj)).map(|(_, p)| p.clone());
            let (paths, store) = (g.paths.clone(), storage.clone());
            let (active, pending) = work(move || block_on(store.include(&paths, &obj, original))).await?;
            self.files.borrow_mut()[i].0 = active;
            files.push(pending);
            self.show();
        }
        if frame.is_open() && let Some(composer) = self.composer.upgrade() {
            // The modal must release the editor before changing its document.
            frame.close();
            if let Err(e) = composer.include_stored(&self.account, files, self.replace) { composer.say(&e.to_string(), true); }
            // On macOS the first frame after the modal closes can precede the
            // new attachment row and body. Schedule a frame with both in place.
            composer.ui.window().request_redraw();
        }
        Ok(())
    }
}

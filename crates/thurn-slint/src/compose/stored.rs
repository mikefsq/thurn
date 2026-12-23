//! Share Stored File: choose files already in storage for this message.
use super::window::Compose;
use crate::{Gui, ui::compose as area};
use slint::{Model, ModelRc, VecModel};
use std::{cell::RefCell, rc::Rc};
use thurn_app::{jobs, runtime, sidebar::size_text, stored_files::{count_text, matches_filter, state_name}};
use thurn_mail::{send::block_on, sharing::{Accounts, Object, Pending, Settings, State, Storage}};

struct Picker {
    ui: area::StoredPicker,
    composer: std::rc::Weak<Compose>,
    storage: String,
    /// Every file with its checkbox. `shown` indexes this.
    files: RefCell<Vec<(Object, bool)>>,
    shown: RefCell<Vec<usize>>,
}

pub fn pick(gui: &Rc<Gui>, composer: &Rc<Compose>, storage: &Settings) {
    let Ok(ui) = area::StoredPicker::new() else { return };
    ui.set_heading(format!("Share Stored File — {}", storage.name).into());
    ui.set_location(format!("{} · {}", storage.name, storage.target()).into());
    let frame = gui.open_modal(&ui, Some(&composer.frame));
    let p = Rc::new(Picker {
        ui, composer: Rc::downgrade(composer), storage: storage.id.clone(),
        files: RefCell::default(), shown: RefCell::default(),
    });
    let (weak, g) = (Rc::downgrade(&p), gui.weak());
    p.ui.on_refresh(move || if let (Some(p), Some(g)) = (weak.upgrade(), g.upgrade()) { p.refresh(&g); });
    let weak = Rc::downgrade(&p);
    p.ui.on_filtered(move || if let Some(p) = weak.upgrade() { p.show(); });
    let weak = Rc::downgrade(&p);
    p.ui.on_check(move |i, on| {
        let Some(p) = weak.upgrade() else { return };
        if let Some(&file) = p.shown.borrow().get(i as usize) { p.files.borrow_mut()[file].1 = on; }
        let rows = p.ui.get_rows();
        if let Some(row) = rows.row_data(i as usize) { rows.set_row_data(i as usize, area::StoredRow { checked: on, ..row }); }
    });
    let (weak, g, f) = (Rc::downgrade(&p), gui.weak(), Rc::downgrade(&frame));
    p.ui.on_include(move || {
        let (Some(p), Some(g), Some(f)) = (weak.upgrade(), g.upgrade(), f.upgrade()) else { return };
        runtime::spawn(async move {
            match p.include(&g, &f).await {
                Ok(true) => f.close(),
                Ok(false) => {}
                Err(e) => p.say(&format!("{e:#}"), true),
            }
        });
    });
    p.refresh(gui);
    // The window owns its state until it closes.
    frame.on_closed(move || drop(p));
}

impl Picker {
    fn say(&self, text: &str, error: bool) {
        self.ui.set_status(text.into());
        self.ui.set_status_error(error);
    }

    fn refresh(self: &Rc<Self>, g: &Gui) {
        self.ui.set_loading(true);
        self.ui.set_ready(false);
        self.ui.set_count("Loading stored files…".into());
        let (p, paths, id) = (Rc::downgrade(self), g.paths.clone(), self.storage.clone());
        runtime::spawn(async move {
            let result = jobs::work("storage", move || block_on(async move { Storage::connect(&paths, &id)?.inventory().await })).await;
            let Some(p) = p.upgrade() else { return };
            p.ui.set_loading(false);
            match result.unwrap_or_else(|_| Err(anyhow::anyhow!("Storage operation interrupted"))) {
                Ok(files) => {
                    p.files.replace(files.into_iter().map(|o| (o, false)).collect());
                    p.ui.set_ready(true);
                    p.show();
                }
                Err(e) => {
                    p.ui.set_count("Inventory unavailable".into());
                    p.say(&format!("{e:#}"), true);
                }
            }
        });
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
                uploaded: o.uploaded_date().into(),
                status: state_name(o.state()).into(),
                expires: o.expiry_date().into(),
                checked: *checked,
            });
        }
        self.ui.set_count(count_text(shown.len(), self.files.borrow().len()).into());
        self.shown.replace(shown);
        self.ui.set_rows(ModelRc::new(VecModel::from(rows)));
    }

    /// False while the user must choose again.
    async fn include(&self, g: &Rc<Gui>, frame: &Rc<crate::windows::Frame>) -> anyhow::Result<bool> {
        let chosen: Vec<_> = self.files.borrow().iter().filter(|(_, on)| *on).map(|(o, _)| o.clone()).collect();
        if chosen.is_empty() { self.say("Select a file first.", false); return Ok(false); }
        if chosen.len() > 32 { self.say("Choose up to 32 files.", true); return Ok(false); }
        let Some(account) = self.composer.upgrade().map(|c| c.account()) else { return Ok(false) };
        if chosen.iter().any(|o| o.state() == State::Revoked) && g.choose(Some(frame), "Share revoked files again?",
            "Sending will create new links. Previously revoked URLs will stay invalid.", &["Cancel", "Include Files"], None).await != 1 { return Ok(false); }
        let Some(composer) = self.composer.upgrade() else { return Ok(false) };
        let settings = Accounts::load(&g.paths)?.sending(&account, Some(&self.storage))?
            .ok_or_else(|| anyhow::anyhow!("Sharing disabled for this sender"))?;
        let files = chosen.iter().map(|o| Pending::stored(&g.paths, &settings, o)).collect::<anyhow::Result<Vec<_>>>()?;
        composer.include_stored(&account, files)?;
        Ok(true)
    }
}

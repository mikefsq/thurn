use crate::{Gui, ui::tools::{CheckState, DoctorRow, DoctorWindow}};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::{cell::RefCell, rc::{Rc, Weak}};
use thurn_app::{accounts::{Check, Step, full_doctor_plan}, activity::diagnostics_auth_error, diagnostics::DoctorReport, jobs};

struct Doctor {
    gui: Weak<Gui>,
    window: slint::Weak<DoctorWindow>,
    rows: Rc<VecModel<DoctorRow>>,
    /// Account or storage ID, whether it is storage, account to sign in.
    targets: RefCell<Vec<(String, bool, Option<String>)>>,
    report: RefCell<DoctorReport>,
}

enum Event {
    Start(usize),
    Done(usize, Check, bool),
}

pub fn open(gui: &Gui) {
    let Ok(w) = DoctorWindow::new() else { return };
    let d = Rc::new(Doctor { gui: gui.weak(), window: w.as_weak(), rows: Default::default(), targets: Default::default(), report: Default::default() });
    w.set_rows(ModelRc::from(d.rows.clone()));
    w.set_can_start(!d.fill().is_empty());
    let this = d.clone();
    w.on_begin(move || this.start());
    let this = d.clone();
    w.on_copy(move || if let Some(g) = this.gui.upgrade() { super::copy_diagnostics(&g, Some(&this.report.borrow())); });
    let this = d.clone();
    w.on_edit(move |i| {
        let Some((key, storage, _)) = this.targets.borrow().get(i as usize).cloned() else { return };
        if let Some(g) = this.gui.upgrade() { if storage { g.edit_storage(&key) } else { g.open_settings(&key) } }
    });
    w.on_sign_in(move |i| {
        let Some((.., Some(account))) = d.targets.borrow().get(i as usize).cloned() else { return };
        if let Some(g) = d.gui.upgrade() { g.repair_account(&account, true); }
    });
    gui.open(&w, None);
}

impl Doctor {
    fn say(&self, text: &str) {
        if let Some(w) = self.window.upgrade() { w.set_status(text.into()); }
    }

    fn fill(&self) -> Vec<Step> {
        let Some(g) = self.gui.upgrade() else { return vec![] };
        let cfg = g.cfg();
        let plan = full_doctor_plan(&cfg, &g.paths);
        self.report.borrow_mut().reset(&plan);
        self.targets.replace(plan.iter().map(|s| (s.account.clone(), s.storage().is_some(), s.sign_in_account().map(str::to_owned))).collect());
        self.rows.set_vec(plan.iter().map(|step| DoctorRow {
            state: CheckState::Pending,
            account: step.storage().map_or_else(|| cfg.account_label(&step.account), |s| &s.name).into(),
            what: step.what.as_str().into(),
            detail: step.sync_summary().unwrap_or_else(|| "Pending".into()).into(),
            sign_in: Default::default(),
        }).collect::<Vec<_>>());
        self.say(&if plan.is_empty() { "no accounts to check".to_string() } else { format!("{} checks ready", plan.len()) });
        plan
    }

    fn start(self: &Rc<Self>) {
        let plan = self.fill();
        let (Some(g), Some(w)) = (self.gui.upgrade(), self.window.upgrade()) else { return };
        if plan.is_empty() { return; }
        w.set_can_start(false);
        w.set_start_label("Checking…".into());
        let paths = g.paths.clone();
        let (tx, rx) = async_channel::bounded(8);
        // A closed window drops the receiver, which ends the worker after its current check.
        let result = jobs::start("doctor", move || {
            let (mut done, mut bad, mut skipped) = (0, 0, 0);
            for (i, step) in plan.iter().enumerate() {
                let skip = step.skipped();
                if !skip && tx.send_blocking(Event::Start(i)).is_err() { break; }
                let check = thurn_mail::send::block_on(step.run(&paths));
                if skip { skipped += 1; } else { done += 1; }
                if check.result.is_err() { bad += 1; }
                if tx.send_blocking(Event::Done(i, check, skip)).is_err() { break; }
            }
            (done, bad, skipped)
        });
        let d = self.clone();
        thurn_app::runtime::spawn(async move {
            while let Ok(event) = rx.recv().await {
                if d.window.upgrade().is_none() { return; }
                d.show(event);
            }
            let result = match result { Ok(rx) => jobs::result(rx).await, Err(e) => Err(e) };
            let Some(w) = d.window.upgrade() else { return };
            w.set_can_start(true);
            w.set_start_label(if matches!(result, Ok((_, 0, _))) { "Check Again" } else { "Retry" }.into());
            d.say(&match result {
                Ok((done, bad, skipped)) => format!("{} passed · {bad} failed · {skipped} skipped", done - bad),
                Err(e) => e,
            });
        });
    }

    fn show(&self, event: Event) {
        let i = match &event { Event::Start(i) | Event::Done(i, ..) => *i };
        let Some(mut row) = self.rows.row_data(i) else { return };
        match event {
            Event::Start(_) => {
                row.state = CheckState::Running;
                row.detail = "connecting…".into();
                self.say(&format!("checking {} of {}…", i + 1, self.rows.row_count()));
            }
            Event::Done(_, check, skipped) => {
                self.report.borrow_mut().finish(i, &check, skipped);
                if skipped {
                    row.state = CheckState::Skipped;
                    row.detail = format!("Skipped · {}", check.result.unwrap_or_default()).into();
                } else {
                    row.what = format!("{}  ·  {} ms", check.what, check.millis).into();
                    row.state = if check.result.is_ok() { CheckState::Passed } else { CheckState::Failed };
                    if let Err(e) = &check.result && diagnostics_auth_error(e)
                        && let (Some(g), Some((.., Some(account)))) = (self.gui.upgrade(), self.targets.borrow().get(i))
                    {
                        row.sign_in = g.account_label(account).as_str().into();
                    }
                    row.detail = check.result.unwrap_or_else(|e| e).into();
                }
            }
        }
        self.rows.set_row_data(i, row);
    }
}

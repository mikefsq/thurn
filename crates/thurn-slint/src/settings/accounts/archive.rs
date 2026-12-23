//! Verify a local copy, then turn the account into a local archive after a restart.
use super::{area, frame, global, key};
use crate::{Gui, system::{Exit, begin_exit}};
use slint::ComponentHandle;
use std::{rc::Rc, time::{Duration, Instant}};
use thurn_store::store::verify::{self, Verified};

/// Result of the last check of the shown account.
pub fn show(gui: &Gui) {
    let ready = window_ready(gui);
    let Some(key) = key(gui) else { return };
    let checks = &gui.settings.accounts.checks;
    if !ready { checks.borrow_mut().remove(&key); }
    let check = checks.borrow().get(&key).cloned();
    global(gui, |a| {
        a.set_verified(check.is_some());
        a.set_verified_text(check.map(|v| slint::format!("Verified {} messages in {} folders.", v.messages, v.folders)).unwrap_or_default());
    });
}

fn window_ready(gui: &Gui) -> bool { super::window(gui).is_some_and(|w| w.global::<area::Account>().get_path_ready()) }

pub fn verify(gui: &Gui) {
    let (Some(account), Ok(dialog)) = (key(gui), area::VerifyWindow::new()) else { return };
    gui.settings.accounts.checks.borrow_mut().remove(&account);
    show(gui);
    let opened = gui.open_modal(&dialog, frame(gui).as_ref());
    let (tx, rx) = async_channel::bounded::<(usize, usize)>(1);
    let progress = dialog.as_weak();
    thurn_app::runtime::spawn(async move {
        while let Ok((done, total)) = rx.recv().await {
            let Some(d) = progress.upgrade() else { return };
            d.set_status(slint::format!("Checked {done} of {total} messages"));
            d.set_progress((done as f32 / total.max(1) as f32).min(1.));
        }
    });
    let stop = tx.clone();
    opened.on_closed(move || { stop.close(); });
    let (g, paths, name) = (gui.rc(), gui.paths.clone(), account.clone());
    thurn_app::runtime::spawn(async move {
        let result = thurn_app::jobs::work("verify", move || {
            let mut last = Instant::now();
            verify::verify(&paths, &name, |done, total| {
                if done != 0 && last.elapsed() < Duration::from_millis(100) { return !tx.is_closed(); }
                last = Instant::now();
                tx.force_send((done, total)).is_ok()
            })
        }).await.unwrap_or_else(|e| Err(anyhow::anyhow!(e)));
        if !opened.is_open() { return; }
        opened.close();
        match result {
            Err(e) => g.alert_in(frame(&g).as_ref(), "Mail is not ready to archive", &format!("{e:#}")),
            Ok(v) => {
                g.settings.accounts.checks.borrow_mut().insert(account, Rc::new(v));
                show(&g);
            }
        }
    });
}

pub fn convert(gui: &Gui) {
    let Some(v) = key(gui).and_then(|k| gui.settings.accounts.checks.borrow().get(&k).cloned()) else { return };
    let g = gui.rc();
    thurn_app::runtime::spawn(async move {
        let title = format!("Convert “{}” to a local archive?", v.archive_name);
        let detail = format!("The local Maildir will replace this account. Thurn will stop syncing it, delete its saved sign-ins and keep {} verified messages. Nothing on the server will change. On the next screen, choose the folder name and what else to keep.", v.messages);
        if g.choose(frame(&g).as_ref(), &title, &detail, &["Cancel", "Continue"], None).await == 1 { options(&g, v); }
    });
}

fn options(gui: &Gui, v: Rc<Verified>) {
    let Ok(dialog) = area::ArchiveWindow::new() else { return };
    let label = |text: &str, count: Option<u32>| match count {
        Some(0) => text.into(),
        Some(n) => slint::format!("{text} ({n})"),
        None => slint::format!("{text} (sync disabled)"),
    };
    dialog.set_name(v.archive_name.as_str().into());
    dialog.set_folder(v.folder_name().into());
    dialog.set_location(v.maildir.parent().unwrap_or(&v.maildir).to_string_lossy().as_ref().into());
    dialog.set_calendars_label(label("Convert calendars", v.calendars));
    dialog.set_books_label(label("Convert address books", v.books));
    dialog.set_has_calendars(v.calendars.is_some());
    dialog.set_has_books(v.books.is_some());
    dialog.set_calendars(v.calendars.is_some());
    dialog.set_books(v.books.is_some());
    let opened = Rc::downgrade(&gui.open_modal(&dialog, frame(gui).as_ref()));
    let (g, d) = (gui.weak(), dialog.as_weak());
    dialog.on_accepted(move || {
        let (Some(g), Some(d), Some(opened)) = (g.upgrade(), d.upgrade(), opened.upgrade()) else { return };
        match v.renamed_request(&g.paths, &d.get_folder(), d.get_calendars(), d.get_books()) {
            Ok(request) => {
                opened.close();
                begin_exit(&g, Exit::Archive(request));
            }
            Err(e) => {
                d.set_error(slint::format!("{e:#}"));
                d.invoke_focus_folder();
            }
        }
    });
}

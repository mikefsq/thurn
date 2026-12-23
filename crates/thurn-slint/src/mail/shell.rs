//! Window chrome: menus, toolbar, layout, status bar, undo and send bars, side bar.
use crate::{Gui, mail::{list, reader}, ui::mail as area};
use area::{AccountItem, PendingSend, ScheduledWindow, Shell, SignIn};
use slint::{ComponentHandle, Global, ModelRc, SharedString, VecModel};
use std::{cell::{Cell, RefCell}, collections::HashSet, rc::Rc, sync::Arc, time::{Duration, Instant}};
use thurn_app::{config::DefaultView, mailbox::View, ui_state::UiState};
use thurn_mail::compose::DraftSchedule;

mod keys;
mod layout;
mod sidebar;

pub use {keys::{edit_in, extra, list_letter, release}, sidebar::selection_changed};

crate::screen!(crate::ui::mail => ScheduledWindow);

#[derive(Default)]
pub struct State {
    /// When the status text goes away.
    expires: Cell<Option<Instant>>,
    foreground: Cell<bool>,
    /// Middle of each title in the menu strip.
    #[cfg(target_os = "macos")]
    titles: RefCell<Vec<slint::LogicalPosition>>,
    /// Accounts the server refused.
    blocked: RefCell<HashSet<String>>,
    side: sidebar::State,
}

fn shell(gui: &Gui) -> Shell<'static> {
    Global::<area::MainWindow>::as_weak(&gui.main_window().global::<Shell>()).upgrade().expect("main window")
}

fn model<T: Clone + 'static>(items: impl IntoIterator<Item = T>) -> ModelRc<T> { ModelRc::new(VecModel::from_iter(items)) }

pub fn install(gui: &Rc<Gui>) {
    layout::install(gui);
    keys::install(gui);
    sidebar::install(gui);
    let s = shell(gui);
    s.set_html(cfg!(feature = "blitz"));
    s.set_offline(!gui.network.online());
    let g = gui.weak();
    s.on_send_now(move |id| if let (Some(g), Ok(id)) = (g.upgrade(), id.parse()) { g.send_now(id); });
    let g = gui.weak();
    s.on_undo_send(move |id| if let (Some(g), Ok(id)) = (g.upgrade(), id.parse()) { g.undo_send(id); });
    let g = gui.weak();
    s.on_repair(move |account, sign_in| if let Some(g) = g.upgrade() { g.repair_account(&account, sign_in); });
    let g = gui.weak();
    s.on_refresh_tip(move || if let Some(g) = g.upgrade() { shell(&g).set_check_tip(g.check_tooltip().into()); });

    #[cfg(target_os = "macos")]
    {
        let g = gui.weak();
        s.on_track_titles(move |edges, top, bottom, open| if let Some(g) = g.upgrade() {
            let edges: Vec<f32> = slint::Model::iter(&edges).collect();
            g.mail.shell.titles.replace(edges.windows(2).map(|e| slint::LogicalPosition::new((e[0] + e[1]) / 2., (top + bottom) / 2.)).collect());
            crate::system::macos::track_titles(&edges, top, bottom, open);
        });
    }

    let c = &gui.commands;
    c.add("sync", |g, _| {
        g.engine.check_now(None, None);
        g.status(if g.network.online() { "Checking for new mail…" } else { "Offline · Mail will sync on reconnect" }, false);
    });
    c.add("sync-account", |g, name| {
        g.engine.check_now(Some(name), None);
        g.status(&format!("{}: checking for new mail…", g.account_label(name)), false);
    });
    c.add("sync-folder", |g, _| {
        let folder = match g.view.get() {
            View::Folder(id) => g.folder_state.list.borrow().iter().find(|f| f.id == id).cloned(),
            _ => None,
        };
        match folder {
            Some(f) => {
                g.engine.check_now(Some(&f.account), Some(&f.name));
                g.status(&format!("checking {} for new mail…", f.name), false);
            }
            None => {
                g.engine.check_now(None, None);
                g.status("checking for new mail…", false);
            }
        }
    });
    c.add("undo", |g, _| g.undo_last());
    c.add("scheduled", |g, _| scheduled(g));
    c.add("zoom-in", |g, _| zoom_by(g, 1.1));
    c.add("zoom-out", |g, _| zoom_by(g, 1. / 1.1));
    c.add("zoom-reset", |g, _| zoom_by(g, 0.));
    c.add("default-body-view", set_default_view);
    c.check("default-body-view", |g, view| g.cfg().view.default.as_str() == view);
    reader::set_zoom(gui, gui.state.borrow().zoom);
    refresh_config(gui);
    windows_changed(gui);
}

/// The pointer moved to another title of the menu strip while a menu was open. Click it.
#[cfg(target_os = "macos")]
pub fn open_title(gui: &Gui, title: usize) {
    use slint::platform::{PointerEventButton::Left, WindowEvent::{PointerPressed, PointerReleased}};
    let Some(position) = gui.mail.shell.titles.borrow().get(title).copied() else { return };
    let window = gui.main_window();
    window.window().dispatch_event(PointerPressed { position, button: Left });
    window.window().dispatch_event(PointerReleased { position, button: Left });
}

/// Status bar text on the right, such as "Inbox · 12 messages".
pub fn set_count(gui: &Gui, text: &str) { shell(gui).set_count(text.into()); }

/// Spinner next to the count.
pub fn set_loading(gui: &Gui, on: bool) { shell(gui).set_loading(on); }

/// Button that runs `select-thread`, such as "3 selected · Select entire conversations". "" hides it.
pub fn set_scope(gui: &Gui, label: &str) { shell(gui).set_scope(label.into()); }

pub fn collect_state(gui: &Gui, state: &mut UiState) { layout::collect(gui, state); }

pub fn show(gui: &Gui) {
    let Some(frame) = gui.main_frame() else { return };
    let hidden = !frame.visible();
    frame.present();
    // Hiding the window let go of the message.
    if hidden { reader::refresh_message(gui); }
}

pub fn apply_view(gui: &Gui) {
    refresh_config(gui);
    reader::configure(gui);
    list::tags_changed(gui);
    gui.commands_changed();
}

/// Menu parts, banners and pages that follow the configuration.
fn refresh_config(gui: &Gui) {
    let (s, cfg) = (shell(gui), gui.cfg());
    #[cfg(target_os = "macos")]
    s.set_menu_strip(!gui.state.borrow().hide_menu_bar);
    s.set_welcome(cfg.mailbox_names().next().is_none());
    s.set_accounts(model(cfg.mailbox_names().map(|key| AccountItem { key: key.into(), label: gui.account_label(key).into() })));
    let tags = cfg.tags();
    s.set_tags(model(tags.iter().enumerate().map(|(i, t)| SharedString::from(
        if i < 9 { format!("{}   ({})", t.name, i + 1) } else { t.name.clone() }))));
    refresh_sign_ins(gui);
}

pub fn windows_changed(gui: &Gui) {
    // Runs while the main window is still being built, too.
    if gui.mail.window.borrow().is_none() { return; }
    shell(gui).set_windows(model(gui.frames.visible().iter().map(|f| SharedString::from(f.title()))));
}

/// Once per app tick: list refresh, status expiry, delayed mark-read.
pub fn tick(gui: &Gui) {
    let state = &gui.mail.shell;
    if state.expires.get().is_some_and(|at| at <= Instant::now()) { set_status(gui, "", false); }
    let s = shell(gui);
    if s.get_offline() == gui.network.online() { s.set_offline(!gui.network.online()); }
    let next = [list::tick(gui), reader::tick(gui), state.expires.get()].into_iter().flatten().min();
    if let Some(at) = next { gui.wake_at(at); }
}

/// `foreground` text comes from a user action. Background text must not replace it, or an error.
pub fn status(gui: &Gui, text: &str, error: bool, foreground: bool) {
    let (s, state) = (shell(gui), &gui.mail.shell);
    if !foreground && !s.get_status().is_empty() && (state.foreground.get() || s.get_status_error()) { return; }
    state.foreground.set(foreground);
    set_status(gui, text, error);
}

fn set_status(gui: &Gui, text: &str, error: bool) {
    let s = shell(gui);
    s.set_status(text.into());
    s.set_status_error(error);
    let until = (!text.is_empty()).then(|| Instant::now() + Duration::from_secs(if error { 15 } else { 5 }));
    gui.mail.shell.expires.set(until);
    if let Some(at) = until { gui.wake_at(at); }
}

pub fn sign_in_needed(gui: &Gui, account: &str, needed: bool) {
    let changed = {
        let mut blocked = gui.mail.shell.blocked.borrow_mut();
        if needed { blocked.insert(account.to_owned()) } else { blocked.remove(account) }
    };
    if changed { refresh_sign_ins(gui); }
}

fn refresh_sign_ins(gui: &Gui) {
    let cfg = gui.cfg();
    let mut blocked = gui.mail.shell.blocked.borrow_mut();
    blocked.retain(|key| cfg.account(key).is_ok_and(|a| a.enabled && a.mail_enabled));
    let rows: Vec<_> = cfg.mail_accounts().filter(|a| blocked.contains(&a.name)).map(|a| {
        let (sign_in, hint) = match a.mail_oauth() {
            Some(_) if thurn_app::oauth::missing_registration(a) => (false, "Enter OAuth credentials under Servers → Sign-in."),
            Some(_) => (true, "Sign in again to receive new mail."),
            None => (false, "Check your sign-in settings."),
        };
        SignIn { account: a.name.as_str().into(), text: format!("Mail isn’t syncing for {}. {hint}", a.label()).into(), sign_in }
    }).collect();
    drop(blocked);
    shell(gui).set_sign_ins(model(rows));
}

pub fn undo_changed(gui: &Gui, messages: usize) {
    shell(gui).set_undo(if messages > 0 { format!("Undo move ({messages})").into() } else { SharedString::new() });
}

pub fn sends_changed(gui: &Gui) {
    use slint::Model;
    let now = Instant::now();
    let rows: Vec<_> = gui.outbox.pending.borrow().iter().map(|p| PendingSend {
        id: p.id.to_string().into(), text: p.describe().into(), countdown: p.countdown(now).into(),
    }).collect();
    let old = shell(gui).get_sends();
    let same = old.row_count() == rows.len() && old.iter().zip(&rows).all(|(a, b)| a.id == b.id);
    if same {
        // Same buttons, so a click during the countdown still lands.
        for (i, row) in rows.into_iter().enumerate() { old.set_row_data(i, row); }
        return;
    }
    let added = rows.len() > old.row_count();
    shell(gui).set_sends(model(rows));
    if added && gui.main_frame().is_some_and(|f| !f.visible()) { gui.show_main(); }
}

/// Message flags reached the store, or failed to in these folders.
pub fn flags_saved(gui: &Gui, failed: &HashSet<i64>) {
    if failed.is_empty() { return; }
    list::forget_views(gui, Some(failed));
    list::reload_rows(gui);
}

pub fn contacts_loaded(gui: &Gui) { refresh_side(gui, "contacts"); }

/// Load a side bar tab again if it is open: "calendar", "contacts", "tasks" or "files".
pub fn refresh_side(gui: &Gui, tab: &str) { sidebar::refresh(gui, tab); }

/// Factor 0 goes back to the platform size.
fn zoom_by(gui: &Gui, by: f64) {
    let zoom = if by == 0. { 1. } else { (gui.state.borrow().zoom * by).clamp(0.5, 3.) };
    gui.state.borrow_mut().zoom = zoom;
    reader::set_zoom(gui, zoom);
    gui.status(&format!("text size {:.0}%", zoom * 100.), false);
    gui.save_state();
}

/// The format buttons change one message. This is the default for the next one.
fn set_default_view(gui: &Rc<Gui>, key: &str) {
    if !matches!(key, "clean" | "original" | "text") || DefaultView::parse(key) == gui.cfg().view.default { return; }
    let edit = (vec!["view", "default"], thurn_app::accounts::Value::Str(key.into()));
    match thurn_app::accounts::update(&gui.paths.config_file, "", &[edit]) {
        Ok(cfg) => {
            Arc::make_mut(&mut gui.cfg.borrow_mut()).view.default = cfg.view.default;
            gui.commands_changed();
        }
        Err(e) => gui.status(&format!("Could not save the default message format: {e:#}"), true),
    }
}

fn scheduled(gui: &Rc<Gui>) {
    let ids = match gui.store.scheduled_messages() {
        Ok(ids) => ids,
        Err(e) => return gui.status(&format!("Could not check scheduled messages. {e}"), true),
    };
    let rows: Vec<_> = ids.into_iter().filter_map(|id| {
        let row = gui.store.row(id).ok()??;
        let Some(DraftSchedule::Scheduled(at)) = row.draft_schedule else { return None };
        let account = gui.account_label(&gui.account_of(row.folder_id)?);
        Some((format!("{} · {account}\n{}", thurn_app::outgoing::fmt_when(at), row.subject), row))
    }).collect();
    let Ok(window) = ScheduledWindow::new() else { return };
    window.set_messages(model(rows.iter().map(|(text, _)| SharedString::from(text))));
    let frame = Rc::downgrade(&gui.open(&window, gui.main_frame().as_ref()));
    let g = gui.weak();
    window.on_edit(move |i| {
        let (Some(g), Some((_, row))) = (g.upgrade(), rows.get(i as usize)) else { return };
        if let Some(frame) = frame.upgrade() { frame.close(); }
        g.compose_for("scheduled", row.clone(), None);
    });
}

#[cfg(test)]
mod tests;

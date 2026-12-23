//! Signature list and editor.
use super::{Gui, area, changed as edited, config, dirty, frame, list, reload_config, say, saved, show_account, window};
use slint::ComponentHandle;
use crate::rich_editor::RichEditor;
use std::{cell::RefCell, rc::Rc};
use thurn_app::{accounts, config::{Config, Signature}};

#[derive(Default)]
pub struct State {
    /// Signature in the editor, as saved.
    open: RefCell<Option<Signature>>,
    /// HTML of the editor right after loading. It can differ from the saved form.
    html: RefCell<String>,
    editor: RefCell<Option<Rc<RichEditor>>>,
    /// Selection after the page is built again.
    next: RefCell<Option<String>>,
}

pub fn reset(gui: &Gui) {
    let state = &gui.settings.signatures;
    state.open.take();
    state.next.take();
    state.editor.take();
}

pub fn connect(gui: &Gui, window: &area::SettingsWindow) {
    let screen = window.global::<area::Signatures>();
    let on = |f: fn(&Gui)| { let g = gui.weak(); move || if let Some(g) = g.upgrade() { f(&g); } };
    screen.on_create(on(create));
    screen.on_delete(on(delete));
    screen.on_edited(on(edited));
    gui.settings.signatures.editor.replace(Some(RichEditor::new(window.as_weak())));
    let g = gui.weak();
    screen.on_set_rich(move |on| if let Some(g) = g.upgrade() {
        if let Some(e) = editor(&g) { e.set_rich(on); }
        edited(&g);
    });
    let g = gui.weak();
    screen.on_select(move |i| if let Some(g) = g.upgrade() { select(&g, i as usize); });
}

fn editor(gui: &Gui) -> Option<Rc<RichEditor>> { gui.settings.signatures.editor.borrow().clone() }

pub fn load(gui: &Gui, cfg: &Config) {
    let state = &gui.settings.signatures;
    state.open.take();
    let next = state.next.take();
    let at = next.and_then(|n| cfg.signatures.iter().position(|s| s.name == n)).unwrap_or(0);
    show(gui, cfg, at);
}

fn show(gui: &Gui, cfg: &Config, at: usize) {
    let (Some(w), Some(editor)) = (window(gui), editor(gui)) else { return };
    // Loading reports edits. Nothing is open until it ends.
    gui.settings.signatures.open.take();
    let screen = w.global::<area::Signatures>();
    screen.set_names(list(cfg.signatures.iter().map(|s| s.name.as_str().into())));
    let sig = cfg.signatures.get(at).cloned();
    screen.set_at(if sig.is_some() { at as i32 } else { -1 });
    let shown = sig.clone().unwrap_or(Signature { name: String::new(), text: String::new(), html: None });
    let used: Vec<_> = cfg.accounts.iter().flat_map(|a| &a.identities)
        .filter(|i| sig.is_some() && i.use_signature.as_ref() == Some(&shown.name)).map(|i| i.address.as_str()).collect();
    screen.set_usage(if sig.is_none() { "".into() }
        else if used.is_empty() { "Choose this signature on an account’s Identities tab.".into() }
        else { slint::format!("Used by {}", used.join(", ")) });
    screen.set_name(shown.name.into());
    screen.set_rich(shown.html.is_some());
    editor.set_rich(shown.html.is_some());
    match &shown.html {
        Some(html) => editor.load_html(html, &[]),
        None => editor.load_plain(&shown.text),
    }
    gui.settings.signatures.html.replace(editor.to_html());
    gui.settings.signatures.open.replace(sig);
}

/// Editor contents, when they differ from the saved signature.
fn edits(gui: &Gui) -> Option<Signature> {
    let state = &gui.settings.signatures;
    let open = state.open.borrow().clone()?;
    let (w, editor) = (window(gui)?, editor(gui)?);
    let screen = w.global::<area::Signatures>();
    let now = Signature {
        name: screen.get_name().trim().into(),
        text: editor.to_plain().trim_end().into(),
        html: screen.get_rich().then(|| editor.to_html()),
    };
    let styled = now.html.is_some() != open.html.is_some() || now.html.as_ref().is_some_and(|h| *h != *state.html.borrow());
    (now.name != open.name || now.text != open.text.trim_end() || styled).then_some(now)
}

pub fn changed(gui: &Gui) -> bool { edits(gui).is_some() }

/// Whether the file changed.
pub fn save(gui: &Gui) -> anyhow::Result<bool> {
    let (Some(now), Some(old)) = (edits(gui), gui.settings.signatures.open.borrow().as_ref().map(|s| s.name.clone())) else { return Ok(false) };
    accounts::set_signature(&gui.paths.config_file, &old, &now.name, &now.text, now.html.as_deref())?;
    gui.settings.signatures.next.replace(Some(now.name.clone()));
    gui.settings.signatures.html.replace(now.html.clone().unwrap_or_default());
    gui.settings.signatures.open.replace(Some(now));
    Ok(true)
}

/// Edits of the previous signature are saved, not asked about.
fn select(gui: &Gui, at: usize) {
    match save(gui) {
        Ok(true) => reload_config(gui),
        Ok(false) => {}
        Err(e) => return say(gui, &format!("Not saved: {e:#}"), true),
    }
    if let Some(cfg) = config(gui) { show(gui, &cfg, at); }
    edited(gui);
}

fn create(gui: &Gui) {
    if dirty(gui) { return say(gui, "Save or revert your changes before adding a signature.", true); }
    match accounts::add_signature(&gui.paths.config_file) {
        Ok((_, name)) => {
            gui.settings.signatures.next.replace(Some(name));
            show_account(gui, "");
            saved(gui);
        }
        Err(e) => say(gui, &format!("{e:#}"), true),
    }
}

fn delete(gui: &Gui) {
    if dirty(gui) { return say(gui, "Save or revert your changes before deleting a signature.", true); }
    let Some(name) = gui.settings.signatures.open.borrow().as_ref().map(|s| s.name.clone()) else {
        return say(gui, "select the signature to delete", false);
    };
    let g = gui.weak();
    gui.confirm_in(frame(gui).as_ref(), &format!("Delete the signature {name:?}?"), "Identities using it will have no signature.", "Delete", move || {
        let Some(g) = g.upgrade() else { return };
        match accounts::remove_signature(&g.paths.config_file, &name) {
            Ok(_) => {
                show_account(&g, "");
                saved(&g);
            }
            Err(e) => say(&g, &format!("{e:#}"), true),
        }
    });
}

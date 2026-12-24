//! Composer windows and the commands that open one.
use crate::{Gui, screen};
use std::{cell::RefCell, rc::Rc};
use thurn_app::runtime;
use thurn_mail::compose::{Draft, OriginalMessage, ReplyKind, RichQuote};
use thurn_store::store::Row;

mod body;
mod delivery;
mod files;
mod quote;
mod recovery;
mod source;
mod stored;
mod window;
#[cfg(test)]
mod tests;

use window::Compose;

screen!(crate::ui::compose => ComposeWindow, SendLaterDialog, TemplateDialog, StoredPicker);

#[derive(Default)]
pub struct State {
    composers: RefCell<Vec<Rc<Compose>>>,
    #[cfg(feature = "blitz")]
    renderer: crate::renderer::Cache,
}

/// Message being answered, and its quote with sender formatting.
pub struct Response { original: OriginalMessage, quote: Option<Box<RichQuote>> }

pub fn install(gui: &Rc<Gui>) {
    #[cfg(feature = "blitz")]
    gui.compose.renderer.warm();
    let add = |name: &str, run: fn(&Rc<Gui>, &str)| gui.commands.add(name, run);
    add("compose", |g, _| { compose_new(g); });
    for name in ["reply", "reply-all", "reply-list", "forward", "forward-attached", "edit-new", "send-again", "redirect"] {
        gui.commands.add(name, move |g, _| match g.selected_row() {
            Some(row) => {
                let quote = if name.starts_with("reply") { g.selected_text() } else { None };
                open_for(g, name, row, quote);
            }
            None => g.status(if name.starts_with("reply") || name == "forward" { "select a message first" } else { "Select a message first" }, false),
        });
    }
    add("from-template", |g, _| source::pick_template(g));
    add("paste-quote", |g, _| {
        let front = g.compose.composers.borrow().iter().find(|c| c.is_front()).cloned();
        if let Some(c) = front.or_else(|| compose_new(g)) { c.editor.paste_quoted(); }
    });
    let g = gui.weak();
    runtime::spawn(async move { if let Some(g) = g.upgrade() { recovery::offer(&g).await; } });
}

fn compose_new(gui: &Gui) -> Option<Rc<Compose>> {
    let account = gui.mail_account_for(gui.selected_row().map(|r| r.folder_id))?;
    match Draft::new(&gui.cfg(), &account) {
        Ok(draft) => Compose::open(gui, draft, None, None),
        Err(e) => { gui.status(&format!("{e:#}"), true); None }
    }
}

pub fn open(gui: &Gui, draft: Draft) { Compose::open(gui, draft, None, None); }

pub fn open_mailto(gui: &Gui, uri: &str) {
    let Some(draft) = gui.mailto_draft(uri, gui.selected_row().map(|r| r.folder_id)) else { return };
    gui.show_main();
    Compose::open(gui, draft, None, None);
}

pub fn open_for(gui: &Gui, mode: &str, row: Row, quote: Option<String>) {
    let kind = match mode {
        "reply" => ReplyKind::Sender,
        "reply-all" => ReplyKind::All,
        "reply-list" => ReplyKind::List,
        "redirect" => return source::redirect(gui, row),
        "edit-new" => return source::prepare(gui, "edit", row),
        _ => return source::prepare(gui, mode, row),
    };
    source::reply(gui, row, kind, quote);
}

/// A send, save or file copy is running, so the program must not quit yet.
pub fn busy(gui: &Gui) -> bool { gui.compose.composers.borrow().iter().any(|c| c.busy()) }

/// Close every composer. False when one asks about its text first.
pub fn close_all(gui: &Gui) -> bool {
    let open = gui.compose.composers.borrow().clone();
    open.iter().all(|c| {
        c.frame.ask_close();
        !c.frame.is_open()
    })
}

/// Account names changed.
pub fn refresh_titles(gui: &Gui) {
    for c in gui.compose.composers.borrow().iter() { c.update_title(); }
}

//! Desktop menus and dialogs, including Connection Doctor, Keyboard Shortcuts, and
//! About.

mod lazy;
pub(crate) use lazy::menubar;
mod model;
pub(crate) use model::*;
mod actions;
pub(crate) use actions::*;
mod navigate;
mod transfer;
mod commands;
mod accounts;
mod doctor;
mod help;
use help::*;

use crate::{Gui, msgwin, settings};
use gtk::prelude::*;
use gtk::{gio, glib};
use thurn_core::store;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// Retain recent move destinations and message history for navigation.
#[derive(Default)]
pub(crate) struct State {
    pub last_move: RefCell<Option<(String, String)>>,
    back: RefCell<Vec<i64>>,
    forward: RefCell<Vec<i64>>,
    current: Cell<Option<i64>>,
    stepping: Cell<bool>,
}

thread_local! {
    /// Filled once the accounts are known: File → Get New Messages.
    static ACCOUNTS: gio::Menu = gio::Menu::new();
    static WINDOWS: gio::Menu = gio::Menu::new();
}

pub(crate) fn section(items: &[(&str, &str)]) -> gio::Menu {
    let m = gio::Menu::new();
    for (label, action) in items {
        m.append(Some(label), Some(action));
    }
    m
}

pub(crate) fn menu(sections: &[gio::Menu]) -> gio::Menu {
    let m = gio::Menu::new();
    for s in sections {
        m.append_section(None, s);
    }
    m
}

fn open_path(p: &std::path::Path) {
    let _ = gio::AppInfo::launch_default_for_uri(&gio::File::for_path(p).uri(), None::<&gio::AppLaunchContext>);
}


/// Records a move (for Move Again).
pub(crate) fn moved(g: &Gui, account: &str, folder: &str) {
    *g.menu_state.last_move.borrow_mut() = Some((account.to_string(), folder.to_string()));
}

fn margins(w: &impl IsA<gtk::Widget>, n: i32) {
    w.set_margin_start(n);
    w.set_margin_end(n);
    w.set_margin_top(n);
    w.set_margin_bottom(n);
}

fn shortcut_keys(keys: &[&str]) -> Vec<String> {
    let mut all = Vec::new();
    #[cfg(target_os = "macos")]
    all.extend(keys.iter().filter(|key| key.starts_with("<Control>") && **key != "<Control>m")
        .map(|key| key.replace("<Control>", "<Meta>"))); // Command-M minimizes.
    all.extend(keys.iter().map(|s| s.to_string()));
    all
}

// An empty action denotes a list-only shortcut handled by the key controller.
type Shortcut = (&'static str, &'static [&'static str], &'static str);
const SHORTCUTS: &[(&str, &[Shortcut])] = &[
    ("Messages", &[
        ("win.compose", &["<Control>n"], "New message"),
        ("win.reply", &["<Control>r"], "Reply"),
        ("win.reply-all", &["<Control><Shift>r"], "Reply all"),
        ("win.reply-list", &["<Control><Shift>l"], "Reply to list"),
        ("win.forward", &["<Control>l"], "Forward"),
        ("win.edit-new", &["<Control>e"], "Edit as new / Send again"),
        ("win.toggle-read", &["<Control>m"], "Mark read or unread"),
        ("win.toggle-flag", &["<Control>j"], "Toggle flag"),
        ("win.move", &["<Control><Shift>m"], "Move to…"),
        ("win.move-again", &["<Control><Alt>m"], "Move again"),
        ("win.source", &["<Control>u"], "Message source"),
        ("win.save-messages", &["<Control>s"], "Save as"),
        ("win.print", &["<Control>p"], "Print"),
        ("", &["A"], "Archive"),
        ("", &["Delete"], "Move to Trash"),
        ("", &["J"], "Move to Spam"),
        ("", &["K"], "Mute thread"),
        ("", &["M"], "Read / unread"),
        ("", &["S"], "Flag"),
        ("", &["1 … 9, 0"], "Apply a tag or clear all tags"),
    ]),
    ("Navigation", &[
        ("win.find", &["<Control>k", "<Control><Shift>f"], "Search messages"),
        ("win.find-message", &["<Control>f"], "Find in message"),
        ("win.find-next", &["<Control>g", "F3"], "Find next"),
        ("win.find-prev", &["<Control><Shift>g", "<Shift>F3"], "Find previous"),
        ("win.go-back", &["<Alt>Left"], "Back"),
        ("win.go-forward", &["<Alt>Right"], "Forward"),
        ("win.folder-prev", &["<Control>bracketleft"], "Previous folder"),
        ("win.folder-next", &["<Control>bracketright"], "Next folder"),
        ("", &["Shift+F10"], "Open folder or message menu"),
        ("", &["Alt+↑ / Alt+↓"], "Move selected account up / down"),
        ("", &["F8"], "Focus pane divider"),
        ("", &["N / P"], "Next / previous unread"),
        ("", &["F / B or ] / ["], "Next / previous message"),
    ]),
    ("Editing", &[
        ("win.edit-undo", &["<Control>z"], "Undo"),
        ("win.edit-redo", &["<Control><Shift>z", "<Control>y"], "Redo"),
        ("win.edit-cut", &["<Control>x"], "Cut"),
        ("win.edit-copy", &["<Control>c"], "Copy"),
        ("win.edit-paste", &["<Control>v"], "Paste"),
        ("app.paste-quote", &["<Control><Shift>v"], "Paste as a quotation while composing"),
        ("win.edit-select-all", &["<Control>a"], "Select all"),
    ]),
    ("Windows", &[
        ("win.sync", &["F5"], "Get new messages"),
        ("win.settings", &["<Control>comma"], "Settings"),
        ("win.open-file", &["<Control>o"], "Open file"),
        #[cfg(target_os = "macos")]
        ("app.minimize", &["<Meta>m"], "Minimize"),
        ("app.close-window", &["<Control>w"], "Close window"),
        ("win.zoom-in", &["<Control>plus", "<Control>equal", "<Control>KP_Add"], "Zoom in"),
        ("win.zoom-out", &["<Control>minus", "<Control>KP_Subtract"], "Zoom out"),
        ("win.zoom-reset", &["<Control>0", "<Control>KP_0"], "Reset zoom"),
        ("win.new-event", &["<Control>i"], "New event"),
        ("win.new-task", &["<Control>d"], "New task"),
        ("win.address-book", &["<Control><Shift>b"], "Address book"),
        ("win.calendar", &["<Control><Shift>c"], "Calendar"),
        ("win.shortcuts", &["<Control>question", "F1"], "Keyboard shortcuts"),
        ("app.quit", &["<Control>q"], "Quit"),
    ]),
];

#[cfg(test)]
pub(crate) fn menu_actions(menu: &gio::MenuModel) -> Vec<String> {
    let mut actions = Vec::new();
    for i in 0..menu.n_items() {
        if let Some(action) = menu.item_attribute_value(i, "action", None) {
            actions.push(action.str().unwrap().to_string());
        }
        for key in ["section", "submenu"] {
            if let Some(child) = menu.item_link(i, key) { actions.extend(menu_actions(&child)); }
        }
    }
    actions
}

#[test]
#[ignore = "requires isolated GTK"]
fn every_menu_action_is_registered() -> anyhow::Result<()> {
    let (app, g, ..) = crate::live::tests::test_mailboxes()?;
    build(&app);
    let check = |action: &str| {
        let (prefix, name) = action.split_once('.').unwrap();
        assert!(match prefix {
            "app" => app.has_action(name),
            "win" => g.window.has_action(name),
            _ => false,
        }, "{action}");
    };
    for action in menu_actions(&app.menubar().unwrap()) { check(&action); }
    shortcuts_window(&g.window);
    let help = gtk::Window::list_toplevels().into_iter().find(|x|
        x.downcast_ref::<gtk::Window>().is_some_and(|w| w.title().as_deref() == Some("Keyboard Shortcuts — thurn"))).unwrap();
    for &(action, keys, label) in SHORTCUTS.iter().flat_map(|(_, group)| *group) {
        assert!(crate::local_pim_test::find(&help, &|l: &gtk::Label| l.text() == label).is_some(), "{label}");
        if action.is_empty() { continue; }
        check(action);
        let actual = app.accels_for_action(action);
        let keys = shortcut_keys(keys);
        for key in &keys {
            let parsed = gtk::accelerator_parse(key).unwrap();
            assert!(actual.iter().any(|a| gtk::accelerator_parse(a) == Some(parsed)), "{action} {key}");
        }
        assert_eq!(actual.len(), keys.len(), "{action}");
        #[cfg(target_os = "macos")]
        if action == "win.compose" {
            assert!(crate::local_pim_test::find(&help, &|l: &gtk::Label| l.text().to_uppercase().contains("⌘N")).is_some());
        }
    }
    let search = crate::local_pim_test::find(&help, &|_: &gtk::SearchEntry| true).unwrap();
    let visible = |s: &str| crate::local_pim_test::find(&help, &|l: &gtk::Label| l.text() == s).unwrap().get_visible();
    search.set_text("REPLY all");
    crate::live::tests::wait(|| !visible("New message"));
    assert!(visible("Reply all"));
    search.set_text("no-match-here");
    crate::live::tests::wait(|| visible("No matching shortcuts"));
    search.set_text("");
    crate::live::tests::wait(|| visible("New message"));
    help.downcast::<gtk::Window>().unwrap().close();
    Ok(())
}

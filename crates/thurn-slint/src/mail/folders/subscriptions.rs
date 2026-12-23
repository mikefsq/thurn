//! Server subscriptions used by the subscribed-folders view and sync.
use crate::{Gui, ui::mail::{ServerFolderRow, SubscriptionsWindow}};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::{cell::RefCell, rc::Rc};
use thurn_app::{jobs, runtime};
use thurn_mail::{actions::{self, ServerFolder}, send::block_on};
use thurn_store::folder_tree::Node;

/// Server state and wanted state.
type Rows = Rc<RefCell<Vec<(ServerFolder, bool)>>>;

pub fn open(gui: &Gui, node: Option<&Node>) {
    let Some(name) = node.and_then(|n| n.key.first()).filter(|k| !k.is_empty()).cloned() else {
        return gui.set_status("Choose an account or one of its folders first", false);
    };
    let Ok(account) = gui.cfg().account(&name).cloned() else { return };
    let Ok(window) = SubscriptionsWindow::new() else { return };
    window.set_heading(format!("Subscriptions — {}", gui.account_label(&name)).into());
    window.set_only(actions::subscribed_only(&gui.store, &name));
    let rows = Rows::default();
    let (w, r) = (window.as_weak(), rows.clone());
    window.on_filter(move |text| if let Some(w) = w.upgrade() { fill(&w, &r.borrow(), &text); });
    let r = rows.clone();
    window.on_set(move |i, on| if let Some(row) = r.borrow_mut().get_mut(i as usize) { row.1 = on; });
    let frame = gui.open_modal(&window, gui.main_frame().as_ref());

    let (w, r) = (window.as_weak(), rows.clone());
    let (acct, paths) = (account.clone(), gui.paths.clone());
    runtime::spawn(async move {
        let result = jobs::work("folders", move || block_on(actions::server_folders(&acct, &paths)).map_err(|e| format!("{e:#}"))).await;
        let Some(w) = w.upgrade() else { return };
        match result.and_then(|r| r) {
            Ok(folders) => {
                r.replace(folders.into_iter().map(|f| { let on = f.subscribed; (f, on) }).collect());
                fill(&w, &r.borrow(), "");
                w.set_loading("".into());
            }
            Err(e) => w.set_loading(format!("No response from the server: {e}").into()),
        }
    });

    let (g, w, frame) = (gui.weak(), window.as_weak(), Rc::downgrade(&frame));
    window.on_apply(move || {
        let (Some(gui), Some(window)) = (g.upgrade(), w.upgrade()) else { return };
        let changes: Vec<_> = rows.borrow().iter().filter(|(f, on)| *on != f.subscribed).cloned().collect();
        let only = window.get_only();
        window.set_busy(true);
        let (account, paths) = (account.clone(), gui.paths.clone());
        let (g, w, frame, name) = (g.clone(), w.clone(), frame.clone(), name.clone());
        runtime::spawn(async move {
            let result = jobs::work("subscribe", move || block_on(actions::set_subscriptions(&account, &paths, &changes)).map_err(|e| format!("{e:#}"))).await;
            if let Some(w) = w.upgrade() { w.set_busy(false); }
            let Some(g) = g.upgrade() else { return };
            match result.and_then(|r| r) {
                Ok(()) => {
                    let _ = actions::set_subscribed_only(&g.store, &name, only);
                    g.engine.sync_now();
                    g.set_status(&format!("{name}: subscriptions saved"), false);
                    if let Some(frame) = frame.upgrade() { frame.close(); }
                }
                Err(e) => g.set_status(&format!("subscriptions: {e}"), true),
            }
        });
    });
}

fn fill(window: &SubscriptionsWindow, folders: &[(ServerFolder, bool)], filter: &str) {
    let filter = filter.to_lowercase();
    let rows: Vec<_> = folders.iter().enumerate().filter(|(_, (f, _))| f.name.to_lowercase().contains(&filter)).map(|(i, (f, on))| {
        let delim = f.delim.as_deref();
        ServerFolderRow {
            index: i as i32,
            leaf: delim.and_then(|d| f.name.rsplit(d).next()).unwrap_or(&f.name).into(),
            name: f.name.as_str().into(),
            depth: delim.map_or(0, |d| f.name.matches(d).count()) as i32,
            on: *on,
            locked: f.name.eq_ignore_ascii_case("INBOX"),
        }
    }).collect();
    window.set_folders(ModelRc::new(VecModel::from(rows)));
}

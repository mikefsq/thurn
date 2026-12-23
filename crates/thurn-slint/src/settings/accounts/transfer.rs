//! Encrypted backup of accounts and preferences.
use super::area;
use crate::Gui;
use slint::ComponentHandle;
use std::rc::Rc;
use thurn_app::{accounts, runtime::spawn};

pub fn export(gui: &Rc<Gui>) {
    let g = gui.clone();
    spawn(async move {
        let Some(path) = g.save_file(g.main_frame().as_ref(), "Export Accounts", "thurn-accounts.backup", &[]).await else { return };
        passphrase(&g, "Export Accounts", "Choose a backup passphrase. You’ll need it to restore your settings and sign-ins. Mail and stored files are excluded.", true, move |g, pass, keys| {
            let (g, path) = (g.clone(), path.clone());
            g.set_status("Encrypting account backup…", false);
            spawn(async move {
                let (paths, file) = (g.paths.clone(), path.clone());
                let result = thurn_app::jobs::work("account-export", move || accounts::export_with_storage(&paths, &file, &pass, keys)).await
                    .unwrap_or_else(|e| Err(anyhow::anyhow!(e)));
                match result {
                    Ok(_) => g.set_status(&format!("Encrypted account backup saved to {}", path.display()), false),
                    Err(e) => g.set_status(&format!("{e:#}"), true),
                }
            });
        });
    });
}

pub fn import(gui: &Rc<Gui>) {
    let g = gui.clone();
    spawn(async move {
        let Some(path) = g.pick_file(g.main_frame().as_ref(), "Import Accounts", &[]).await else { return };
        passphrase(&g, "Import Accounts", "Enter the backup passphrase to review this file before importing.", false, move |g, pass, _| {
            let (g, path) = (g.clone(), path.clone());
            g.set_status("Checking account backup…", false);
            spawn(async move { review(g, path, pass).await; });
        });
    });
}

async fn review(g: Rc<Gui>, path: std::path::PathBuf, pass: String) {
    let result = thurn_app::jobs::work("account-import", move || accounts::prepare_import(&path, &pass)).await
        .unwrap_or_else(|e| Err(anyhow::anyhow!(e)));
    g.set_status("", false);
    let parent = g.main_frame();
    let snapshot = match result {
        Ok(snapshot) => snapshot,
        Err(e) => return g.alert_in(parent.as_ref(), "Could not open backup", &format!("{e:#}")),
    };
    let detail = format!("{}\n\nThis replaces accounts, preferences, signatures and rules. Thurn keeps .bak copies of existing settings files and restarts. Mail and stored files are not included.", snapshot.summary());
    if g.choose(parent.as_ref(), "Replace settings with this backup?", &detail, &["Cancel", "Import and Restart"], None).await != 1 { return; }
    super::leave(&g, move |g| g.restore_accounts(snapshot));
}

fn passphrase(gui: &Gui, heading: &str, caption: &str, exporting: bool, done: impl Fn(&Rc<Gui>, String, bool) + 'static) {
    let Ok(dialog) = area::PassphraseWindow::new() else { return };
    dialog.set_heading(heading.into());
    dialog.set_caption(caption.into());
    dialog.set_exporting(exporting);
    let opened = Rc::downgrade(&gui.open_modal(&dialog, gui.main_frame().as_ref()));
    let (g, d) = (gui.weak(), dialog.as_weak());
    dialog.on_accepted(move |first, again, keys| {
        let (Some(g), Some(d), Some(opened)) = (g.upgrade(), d.upgrade(), opened.upgrade()) else { return };
        if exporting && first.chars().count() < 8 { return d.set_error("Enter at least 8 characters".into()); }
        if exporting && first != again { return d.set_error("The passphrases do not match".into()); }
        opened.close();
        done(&g, first.into(), exporting && keys);
    });
}

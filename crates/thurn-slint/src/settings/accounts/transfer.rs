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
            spawn(async move { review(g, path, pass, false).await; });
        });
    });
}

async fn review(g: Rc<Gui>, path: std::path::PathBuf, pass: String, preserve_storage: bool) {
    let result = thurn_app::jobs::work("account-import", move || accounts::prepare_import(&path, &pass)).await
        .unwrap_or_else(|e| Err(anyhow::anyhow!(e)));
    g.set_status("", false);
    let parent = super::frame(&g).or_else(|| g.main_frame());
    let snapshot = match result {
        Ok(snapshot) => if preserve_storage { snapshot.preserving_file_storage() } else { snapshot },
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
    let opened = Rc::downgrade(&gui.open_modal(&dialog, super::frame(gui).or_else(|| gui.main_frame()).as_ref()));
    let (g, d) = (gui.weak(), dialog.as_weak());
    dialog.on_accepted(move |first, again, keys| {
        let (Some(g), Some(d), Some(opened)) = (g.upgrade(), d.upgrade(), opened.upgrade()) else { return };
        if exporting && first.chars().count() < 8 { return d.set_error("Enter at least 8 characters".into()); }
        if exporting && first != again { return d.set_error("The passphrases do not match".into()); }
        opened.close();
        done(&g, first.into(), exporting && keys);
    });
}

/// Manual application backup: local files remain independent of remote transfer success.
pub fn storage_backup(gui: &Rc<Gui>, action: &str) {
    let action = action.to_owned();
    let storage = gui.settings.accounts.page.borrow().storage.clone();
    let Some(storage) = storage else { return };
    let g = gui.clone();
    spawn(async move {
        let parent = super::frame(&g);
        if action == "load" {
            let Some(path) = g.pick_file(parent.as_ref(), "Load Settings Backup", &[]).await else { return };
            passphrase(&g, "Load Settings Backup", "Enter the backup passphrase. Current file-storage connections and keys will be kept.", false, move |g, pass, _| {
                let (g, path) = (g.clone(), path.clone());
                spawn(async move { review(g, path, pass, true).await; });
            });
            return;
        }
        let sending = action == "send";
        if sending && storage.read_only { return super::say(&g, "This storage account is read only.", true); }
        if sending {
            let Some((_, filename)) = backup_choice(&g, true, false, vec![]).await else { return };
            let Some(path) = g.save_file(parent.as_ref(), "Save and Send Settings Backup", &filename, &[]).await else { return };
            passphrase(&g, "Send Settings Backup", "Choose a backup passphrase. A local encrypted backup is created first, then sent to storage. Keep the passphrase to load it later.", true, move |g, pass, keys| {
                transfer_backup(g, storage.clone(), path.clone(), filename.clone(), Some((pass, keys)));
            });
        } else {
            loop {
                if let Some(w) = super::window(&g) { w.set_busy(true); }
                super::say(&g, "Listing settings backups…", false);
                let (paths, account) = (g.paths.clone(), storage.clone());
                let result = thurn_app::jobs::work("list-backups", move || thurn_mail::send::block_on(async {
                    account.open(&paths)?.list_settings_backups().await
                })).await.unwrap_or_else(|e| Err(anyhow::anyhow!(e)));
                if let Some(w) = super::window(&g) { w.set_busy(g.engine.applying.get()); }
                let names = match result {
                    Ok(names) => names,
                    Err(e) => return super::say(&g, &format!("{e:#}"), true),
                };
                super::say(&g, "Choose a backup to fetch or delete.", false);
                let Some((action, filename)) = backup_choice(&g, false, storage.read_only, names).await else { return };
                if action == "fetch" {
                    let Some(path) = g.save_file(parent.as_ref(), "Fetch Settings Backup", &filename, &[]).await else { return };
                    transfer_backup(&g, storage, path, filename, None);
                    return;
                }
                let detail = format!("Delete {filename} from {}? Local backup files and current settings stay unchanged.", storage.name);
                if g.choose(parent.as_ref(), "Delete stored backup?", &detail, &["Cancel", "Delete Backup"], None).await != 1 { continue; }
                if let Some(w) = super::window(&g) { w.set_busy(true); }
                let (paths, account) = (g.paths.clone(), storage.clone());
                let result = thurn_app::jobs::work("delete-backup", move || thurn_mail::send::block_on(async {
                    account.open(&paths)?.delete_settings_backup(&filename).await
                })).await.unwrap_or_else(|e| Err(anyhow::anyhow!(e)));
                if let Some(w) = super::window(&g) { w.set_busy(g.engine.applying.get()); }
                if let Err(e) = result { return super::say(&g, &format!("{e:#}"), true); }
            }
        }
    });
}

fn transfer_backup(g: &Rc<Gui>, storage: thurn_mail::sharing::Settings, path: std::path::PathBuf, filename: String, export: Option<(String, bool)>) {
    let (g, paths) = (g.clone(), g.paths.clone());
    let sending = export.is_some();
    if let Some(w) = super::window(&g) { w.set_busy(true); }
    super::say(&g, if sending { "Creating and sending settings backup…" } else { "Fetching settings backup…" }, false);
    spawn(async move {
        let file = path.clone();
        let result = thurn_app::jobs::work("storage-backup", move || -> anyhow::Result<()> {
            if let Some((pass, keys)) = export {
                accounts::export_with_storage(&paths, &file, &pass, keys)?;
                thurn_mail::send::block_on(async {
                    storage.open(&paths)?.send_settings_backup(&file, &filename).await
                }).map_err(|e| anyhow::anyhow!("Local backup saved to {}. Upload failed: {e:#}", file.display()))
            } else {
                thurn_mail::send::block_on(async { storage.open(&paths)?.fetch_settings_backup(&file, &filename).await })
            }
        }).await.unwrap_or_else(|e| Err(anyhow::anyhow!(e)));
        if let Some(w) = super::window(&g) { w.set_busy(g.engine.applying.get()); }
        match result {
            Ok(()) => super::say(&g, &format!("{} Local backup: {}", if sending { "Backup sent." } else { "Backup fetched. Use Load Backup to apply it." }, path.display()), false),
            Err(e) => super::say(&g, &format!("{e:#}"), true),
        }
    });
}


async fn backup_choice(g: &Gui, sending: bool, read_only: bool, names: Vec<String>) -> Option<(String, String)> {
    let dialog = area::BackupWindow::new().ok()?;
    dialog.set_sending(sending);
    dialog.set_read_only(read_only);
    dialog.set_backups(super::list(names.iter().map(|n| n.as_str().into())));
    let hostname: String = gethostname::gethostname().to_string_lossy().chars()
        .map(|c| if c.is_ascii_alphanumeric() || "-_.".contains(c) { c } else { '-' }).collect();
    let hostname = hostname.trim_start_matches(['-', '_', '.']);
    dialog.set_name(if hostname.is_empty() { "thurn" } else { hostname }.into());
    let frame = g.open_modal(&dialog, super::frame(g).as_ref());
    let (tx, rx) = async_channel::bounded(1);
    let cancelled = tx.clone();
    frame.on_closed(move || { let _ = cancelled.try_send(None); });
    let (weak, opened) = (dialog.as_weak(), Rc::downgrade(&frame));
    dialog.on_action(move |action| {
        let (Some(d), Some(frame)) = (weak.upgrade(), opened.upgrade()) else { return };
        let filename = if sending {
            match thurn_mail::sharing::settings_backup_filename(&d.get_name(), jiff::Timestamp::now()) {
                Ok(name) => name,
                Err(e) => { d.set_error(e.to_string().into()); return; }
            }
        } else {
            let Some(name) = names.get(d.get_selected() as usize) else { return };
            name.clone()
        };
        if action == "delete" && read_only { return; }
        let _ = tx.try_send(Some((action.to_string(), filename)));
        frame.close();
    });
    rx.recv().await.ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn backup_picker_uses_selected_filename_and_blocks_read_only_delete() -> anyhow::Result<()> {
        let s = crate::testing::Session::new(1)?;
        for read_only in [false, true] {
            let result = Rc::new(RefCell::new(None));
            let (out, g) = (result.clone(), s.gui.clone());
            spawn(async move {
                out.replace(Some(backup_choice(&g, false, read_only, vec!["first.backup".into(), "second.backup".into()]).await));
            });
            let d = s.window::<area::BackupWindow>();
            d.set_selected(1);
            d.invoke_action("delete".into());
            s.settle();
            if read_only {
                assert!(result.borrow().is_none());
                d.invoke_action("fetch".into());
            }
            s.wait(|| result.borrow().is_some());
            assert_eq!(result.borrow().as_ref().unwrap().as_ref(), Some(&(if read_only { "fetch" } else { "delete" }.into(), "second.backup".into())));
        }
        Ok(())
    }
}

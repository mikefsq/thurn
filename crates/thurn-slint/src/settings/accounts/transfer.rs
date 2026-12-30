//! Full backups and the separate account transfer commands.
use super::area;
use crate::Gui;
use slint::ComponentHandle;
use std::rc::Rc;
use thurn_app::{accounts::{self, RestoreMode, remote_backup}, runtime::spawn};

pub fn export(gui: &Rc<Gui>) {
    export_file(gui, Prompt::AccountsExport);
}

fn export_file(gui: &Rc<Gui>, prompt: Prompt) {
    let g = gui.clone();
    spawn(async move {
        let settings = matches!(prompt, Prompt::SettingsExport);
        let (parent, heading) = if settings {
            (super::frame(&g), "Export Backup to File")
        } else {
            (g.main_frame(), "Export Accounts")
        };
        let filename = if settings { "thurn.backup" } else { "thurn-accounts.backup" };
        let Some(path) = g.save_file(parent.as_ref(), heading, filename, &[]).await else { return };
        let caption = "Choose a passphrase for the encrypted backup. Passwords and sign-ins stay on this device.";
        passphrase(&g, heading, caption, prompt, move |g, pass, keys, _| {
            let (g, path) = (g.clone(), path.clone());
            let window = if settings { super::window(&g) } else { None };
            if let Some(w) = &window {
                w.set_busy(true);
                super::say(&g, "Encrypting backup…", false);
            } else {
                g.set_status("Encrypting backup…", false);
            }
            spawn(async move {
                let paths = g.paths.clone();
                let file = path.clone();
                let result = thurn_app::jobs::work("account-export", move || {
                    if settings {
                        accounts::export_snapshot(&paths, &file, &pass)
                    } else {
                        accounts::export_with_storage(&paths, &file, &pass, keys).map(|_| ())
                    }
                }).await.unwrap_or_else(|e| Err(anyhow::anyhow!(e)));
                let (message, error) = match result {
                    Ok(_) => (format!("Encrypted backup saved to {}", path.display()), false),
                    Err(e) => (format!("{e:#}"), true),
                };
                if let Some(w) = window {
                    w.set_busy(g.engine.applying.get());
                    w.set_status(message.into());
                    w.set_status_error(error);
                    crate::system::repaint(w.window());
                } else {
                    g.set_status(&message, error);
                }
            });
        });
    });
}

pub fn import(gui: &Rc<Gui>) {
    let g = gui.clone();
    spawn(async move {
        let Some(path) = g.pick_file(g.main_frame().as_ref(), "Import Accounts", &[]).await else { return };
        passphrase(&g, "Import Accounts", "Enter the backup passphrase to review this file before importing.", Prompt::Import, move |g, pass, _, mode| {
            let (g, path) = (g.clone(), path.clone());
            g.set_status("Checking account backup…", false);
            spawn(async move { review(g, path, pass, mode, false).await; });
        });
    });
}

async fn review(g: Rc<Gui>, path: std::path::PathBuf, pass: String, mode: RestoreMode, preserve_storage: bool) {
    let paths = g.paths.clone();
    let result = thurn_app::jobs::work("account-import", move || accounts::review_backup(&paths, &path, &pass, mode, preserve_storage)).await
        .unwrap_or_else(|e| Err(anyhow::anyhow!(e)));
    confirm_review(g, result).await;
}

async fn confirm_review(g: Rc<Gui>, result: anyhow::Result<accounts::PreparedImport>) {
    g.set_status("", false);
    let parent = super::frame(&g).or_else(|| g.main_frame());
    let snapshot = match result {
        Ok(snapshot) => snapshot,
        Err(e) => return g.alert_in(parent.as_ref(), "Could not open backup", &format!("{e:#}")),
    };
    let detail = format!("{}\n\nThis replaces the account list, shared preferences, signatures and rules. Thurn keeps a copy of your current settings and restarts. Mail and stored files are excluded.", snapshot.summary());
    let heading = if snapshot.includes_sync() { "Restore accounts and sync data?" } else { "Replace settings with this backup?" };
    if g.choose(parent.as_ref(), heading, &detail, &["Cancel", "Import and Restart"], None).await != 1 { return; }
    super::leave(&g, move |g| g.restore_accounts(snapshot));
}

#[derive(Clone, Copy)]
enum Prompt { Import, AccountsExport, SettingsExport }

fn passphrase(gui: &Gui, heading: &str, caption: &str, prompt: Prompt, done: impl Fn(&Rc<Gui>, String, bool, RestoreMode) + 'static) {
    let Ok(dialog) = area::PassphraseWindow::new() else { return };
    dialog.set_heading(heading.into());
    dialog.set_caption(caption.into());
    let exporting = !matches!(prompt, Prompt::Import);
    dialog.set_exporting(exporting);
    let allow_keys = matches!(prompt, Prompt::AccountsExport);
    dialog.set_allow_storage_keys(allow_keys);
    let opened = Rc::downgrade(&gui.open_modal(&dialog, super::frame(gui).or_else(|| gui.main_frame()).as_ref()));
    let (g, d) = (gui.weak(), dialog.as_weak());
    dialog.on_accepted(move |first, again, keys| {
        let (Some(g), Some(d), Some(opened)) = (g.upgrade(), d.upgrade(), opened.upgrade()) else { return };
        if exporting && let Err(message) = accounts::check_passphrase(&first, &again) {
            return d.set_error(message.into());
        }
        opened.close();
        done(&g, first.into(), allow_keys && keys, RestoreMode::from_recovery(d.get_recover_device()));
    });
}

/// Manual application backup: local files remain independent of remote transfer success.
pub fn storage_backup(gui: &Rc<Gui>, action: &str) {
    if action == "export" { return export_file(gui, Prompt::SettingsExport); }
    let action = action.to_owned();
    let storage = gui.settings.accounts.page.borrow().storage.clone();
    let Some(account) = storage else { return };
    let profile = match thurn_app::private_sync::profile_name(&gui.store, &account.id) {
        Ok(name) => name,
        Err(e) => return super::say(gui, &e.to_string(), true),
    };
    let storage = remote_backup::Destination { account, profile };
    let g = gui.clone();
    spawn(async move {
        let parent = super::frame(&g);
        if action == "load" {
            let Some(path) = g.pick_file(parent.as_ref(), "Load Backup", &[]).await else { return };
            passphrase(&g, "Load Backup", "Enter the backup passphrase. Current file-storage connections and keys will be kept.", Prompt::Import, move |g, pass, _, mode| {
                let (g, path) = (g.clone(), path.clone());
                spawn(async move { review(g, path, pass, mode, true).await; });
            });
            return;
        }
        let sending = action == "send";
        if sending && let Err(e) = remote_backup::writable(&storage.account) { return super::say(&g, &e.to_string(), true); }
        if sending {
            let Some((_, filename)) = backup_choice(&g, true, false, vec![]).await else { return };
            let Some(path) = g.save_file(parent.as_ref(), "Save and Send Backup", &filename, &[]).await else { return };
            passphrase(&g, "Send Backup", "Choose a backup passphrase. A local encrypted backup is created first, then sent to storage. Keep the passphrase to load it later.", Prompt::SettingsExport, move |g, pass, _, _| {
                transfer_backup(g, storage.clone(), path.clone(), filename.clone(), Some(pass));
            });
        } else {
            loop {
                if let Some(w) = super::window(&g) { w.set_busy(true); }
                super::say(&g, "Listing backups…", false);
                let result = remote_backup::list_backups(g.paths.clone(), storage.clone()).await;
                if let Some(w) = super::window(&g) { w.set_busy(g.engine.applying.get()); }
                let names = match result {
                    Ok(names) => names,
                    Err(e) => return super::say(&g, &format!("{e:#}"), true),
                };
                super::say(&g, "", false);
                let Some((action, filename)) = backup_choice(&g, false, storage.account.read_only, names).await else { return };
                if action == "review" {
                    passphrase(&g, "Preview Backup", "Enter the passphrase used to create this backup. Thurn keeps your current file storage connections and keys.", Prompt::Import, move |g, pass, _, mode| {
                        let (g, storage, filename) = (g.clone(), storage.clone(), filename.clone());
                        spawn(async move {
                            let Some(w) = super::window(&g) else { return };
                            w.set_busy(true);
                            super::say(&g, "Checking stored backup…", false);
                            let result = remote_backup::review_stored(g.paths.clone(), storage, filename, pass, mode).await;
                            w.set_busy(g.engine.applying.get());
                            if super::frame(&g).is_some_and(|f| f.is_open()) {
                                super::say(&g, "", false);
                                confirm_review(g, result).await;
                            }
                        });
                    });
                    return;
                }
                if action == "fetch" {
                    let Some(path) = g.save_file(parent.as_ref(), "Download Backup", &filename, &[]).await else { return };
                    transfer_backup(&g, storage, path, filename, None);
                    return;
                }
                if action != "delete" { return; }
                let detail = format!("Delete {filename} from {}? Local backup files and current settings stay unchanged.", storage.account.name);
                if g.choose(parent.as_ref(), "Delete stored backup?", &detail, &["Cancel", "Delete Backup"], None).await != 1 { continue; }
                if let Some(w) = super::window(&g) { w.set_busy(true); }
                super::say(&g, "Deleting backup…", false);
                let result = remote_backup::delete_backup(g.paths.clone(), storage.clone(), filename).await;
                if let Some(w) = super::window(&g) { w.set_busy(g.engine.applying.get()); }
                if let Err(e) = result { return super::say(&g, &format!("{e:#}"), true); }
                super::private_sync::refresh(&g);
            }
        }
    });
}

fn transfer_backup(g: &Rc<Gui>, storage: remote_backup::Destination, path: std::path::PathBuf, filename: String, export: Option<String>) {
    let (g, paths) = (g.clone(), g.paths.clone());
    let sending = export.is_some();
    if let Some(w) = super::window(&g) { w.set_busy(true); }
    super::say(&g, if sending { "Creating and sending backup…" } else { "Fetching backup…" }, false);
    spawn(async move {
        let result = remote_backup::transfer_backup(paths, storage, path.clone(), filename, export).await;
        if let Some(w) = super::window(&g) { w.set_busy(g.engine.applying.get()); }
        match result {
            Ok(()) => super::say(&g, &format!("{} Local backup: {}", if sending { "Backup sent." } else { "Backup downloaded." }, path.display()), false),
            Err(e) => super::say(&g, &format!("{e:#}"), true),
        }
    });
}


// Only the display label changes. All operations use the original object name.
fn backup_label(filename: &str) -> String {
    let Some((name, stamp)) = filename.strip_suffix("Z.backup").and_then(|s| s.rsplit_once('_')) else {
        return filename.into();
    };
    if stamp.len() != 24 || !stamp.is_ascii() || !stamp[15..].bytes().all(|b| b.is_ascii_digit()) {
        return filename.into();
    }
    let Ok(time) = jiff::civil::DateTime::strptime("%Y%m%dT%H%M%S", &stamp[..15])
        .and_then(|dt| dt.to_zoned_datetime(jiff::tz::TimeZone::UTC)) else { return filename.into() };
    let local = time.with_time_zone(jiff::tz::TimeZone::system());
    let title = match name.split_once('-') {
        Some(("full", id)) if id.len() == 36 => "Full backup",
        Some(("automatic", id)) if id.len() == 36 => "Automatic (legacy)",
        Some(("manual", id)) if id.len() == 36 => "Manual (legacy)",
        _ => name,
    };
    format!("{title} · {}", local.strftime("%b %-d, %Y at %H:%M:%S %Z"))
}

async fn backup_choice(g: &Gui, sending: bool, read_only: bool, names: Vec<String>) -> Option<(String, String)> {
    let dialog = area::BackupWindow::new().ok()?;
    dialog.set_sending(sending);
    dialog.set_read_only(read_only);
    dialog.set_backups(super::list(names.iter().map(|n| backup_label(n).into())));
    dialog.set_name(remote_backup::suggested_name(&gethostname::gethostname().to_string_lossy()).into());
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
    fn backup_picker_labels_full_backups_and_preserves_custom_names() {
        let stamp = "_20261226T223130000000000Z.backup";
        let id = "12345678-1234-1234-1234-123456789012";
        assert!(backup_label(&format!("full-{id}{stamp}")).starts_with("Full backup · "));
        assert!(backup_label(&format!("my_mac{stamp}")).starts_with("my_mac · "));
        assert_eq!(backup_label("settings.backup"), "settings.backup");
    }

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

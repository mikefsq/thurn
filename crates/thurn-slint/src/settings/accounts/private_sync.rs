//! Presentation for the shared encrypted sync service.
use super::{area, frame, global, say, window};
use crate::Gui;
use slint::ComponentHandle;
use std::rc::Rc;
use sync::Progress;
use thurn_app::{jobs, private_sync as sync, runtime};
use thurn_auth::secrets::MasterPassword;

pub(crate) fn background_finished(g: &Gui, failed: bool) {
    let Some(w) = window(g) else { return };
    if w.get_busy()
        || !w.global::<area::Account>().get_sync_here()
        || w.global::<area::Form>().get_tab() != "Sync & Backup"
    {
        return;
    }
    refresh_status(g, failed);
    const WARNING: &str = "Background sync failed. Choose Sync Now for details.";
    if failed && !w.get_status_error() {
        say(g, WARNING, true);
    } else if !failed && w.get_status() == WARNING {
        say(g, "Background sync complete.", false);
    }
    crate::system::repaint(w.window());
}

fn progress_text(event: Progress) -> String {
    let (phase, area, current, total) = match event {
        Progress::Checking {
            area,
            current,
            total,
        } => ("Checking", area, current, total),
        Progress::Backup => return "Backing up account settings and sync data…".into(),
        Progress::Syncing {
            area,
            current,
            total,
        } => ("Syncing", area, current, total),
        Progress::CheckingRemote => return "Checking storage for changes…".into(),
        Progress::Checkpoint => return "Verifying the checkpoint and compacting history…".into(),
        Progress::Publishing => return "Publishing changes for other devices…".into(),
    };
    let name = area_name(area);
    format!("{phase} {name}… ({current} of {total})")
}

fn area_name(area: &str) -> &str {
    match area {
        "mail" => "mail display settings",
        "annotations" => "mail annotations",
        "preferences" => "mail preferences",
        "contacts" => "local contacts",
        "local-tasks" => "local tasks",
        "profiles" => "account settings",
        "subscriptions" => "calendar subscriptions",
        "calendar" => "calendar defaults",
        "visibility" => "calendar visibility",
        "tasks" => "task details",
        "links" => "task links",
        _ => area,
    }
}

pub(super) fn refresh(gui: &Gui) {
    refresh_status(gui, false);
}

fn refresh_status(gui: &Gui, failed: bool) {
    let Some(storage) = gui.settings.accounts.page.borrow().storage.clone() else {
        return;
    };
    let Ok(selected) = sync::selection(&gui.store) else {
        return say(gui, "Unable to read sync settings.", true);
    };
    let here = selected.as_ref().is_some_and(|s| s.storage == storage.id);
    let elsewhere = selected.is_some() && !here;
    let backups = if here {
        sync::backup_status(&gui.store).unwrap_or_else(|_| "Backup status unavailable".into())
    } else {
        String::new()
    };
    let description = match &selected {
        None if storage.read_only => "This storage account is read only.".into(),
        None => {
            "Devices using the same profile share account additions, edits and removals.".to_owned()
        }
        Some(_) if elsewhere => {
            "Another storage account is in use. Turn off sync there before switching.".into()
        }
        Some(_) if storage.read_only => "Paused while this account is read only.".into(),
        Some(_) => sync::summary(&gui.store, gui.services, storage.tasks_database, failed)
            .unwrap_or_else(|_| "Last check unavailable".into()),
    };
    let profile = match sync::profile_name(&gui.store, &storage.id) {
        Ok(name) => name,
        Err(e) => return say(gui, &e.to_string(), true),
    };
    global(gui, |a| {
        a.set_sync_profile(profile.into());
        a.set_sync_here(here);
        a.set_backup_status(backups.into());
        a.set_sync_elsewhere(elsewhere);
        a.set_sync_description(description.into());
    });
}

enum Action {
    Enable(String, Option<MasterPassword>),
    Join(Box<sync::JoinReview>, Vec<usize>),
    Sync,
    Disable,
    Usage,
    Compact,
    Backup,
}

enum Outcome {
    ChooseProfile,
    Join(Box<sync::JoinReview>),
    Done(&'static str),
    Usage(String),
}

fn perform(g: &Rc<Gui>, id: String, action: Action) {
    let initial = match action {
        Action::Disable => "Turning off sync…",
        Action::Join(..) => "Joining sync profile…",
        Action::Enable(..) => "Checking storage and passphrase…",
        Action::Sync => "Syncing private data…",
        Action::Usage => "Checking storage usage…",
        Action::Compact => "Checking and compacting history…",
        Action::Backup => "Backing up sync data and account settings…",
    };
    let paths = g.paths.clone();
    let services = g.services;
    run_job(g, id.clone(), initial, move |report| match action {
        Action::Disable => {
            sync::disable_for(&paths, Some(&id))?;
            Ok(Outcome::Done("Sync is off on this device."))
        }
        Action::Enable(profile, pass) => {
            let review = if let Some(pass) = pass {
                sync::review_profile(&paths, &id, &profile, &pass, report)?
            } else if let Some(review) = sync::review_saved_profile(&paths, &id, &profile, report)?
            {
                review
            } else {
                return Ok(Outcome::ChooseProfile);
            };
            if review.joining() {
                return Ok(Outcome::Join(Box::new(review)));
            }
            let choices = review.choices();
            review.confirm(&paths, &choices)?;
            sync::sync_with_progress(&paths, &id, services, false, report)
                .map_err(|e| e.context("Sync is enabled. The first run needs attention"))?;
            Ok(Outcome::Done("First sync complete."))
        }
        Action::Join(review, choices) => {
            review.confirm(&paths, &choices)?;
            sync::sync_with_progress(&paths, &id, services, false, report)
                .map_err(|e| e.context("Sync is enabled. The first run needs attention"))?;
            Ok(Outcome::Done("First sync complete."))
        }
        Action::Usage => Ok(Outcome::Usage(sync::usage(&paths, services, Some(&id))?)),
        Action::Compact => {
            sync::sync_with_progress(&paths, &id, services, true, report)?;
            Ok(Outcome::Done(
                "History checked and compacted where possible.",
            ))
        }
        Action::Backup => {
            sync::backup_with_progress(&paths, services, Some(&id), report)?;
            Ok(Outcome::Done(
                "Sync data and account settings backed up and verified.",
            ))
        }
        Action::Sync => {
            sync::sync_with_progress(&paths, &id, services, false, report)?;
            Ok(Outcome::Done("Sync complete."))
        }
    });
}

fn run_job(
    g: &Rc<Gui>,
    selected: String,
    initial: &str,
    work: impl FnOnce(&dyn Fn(Progress)) -> anyhow::Result<Outcome> + Send + 'static,
) {
    let (Some(w), Some(parent)) = (window(g), frame(g)) else {
        return;
    };
    if w.get_busy() {
        return;
    }
    w.set_busy(true);
    w.global::<area::Account>().set_sync_working(true);
    say(g, initial, false);
    let g = g.clone();
    let owner = Rc::downgrade(&parent);
    // One event per phase or area. Drain them before displaying the final
    // result so the last progress message cannot overwrite it.
    let (tx, rx) = async_channel::unbounded();
    let result = jobs::start("private-sync", move || {
        work(&|event| {
            let _ = tx.try_send(event);
        })
    });
    runtime::spawn(async move {
        while let Ok(event) = rx.recv().await {
            if !owner.upgrade().is_some_and(|f| f.is_open()) {
                return;
            }
            say(&g, &progress_text(event), false);
        }
        let result = match result {
            Ok(done) => jobs::result(done).await,
            Err(e) => Err(e),
        };
        if !owner.upgrade().is_some_and(|f| f.is_open()) {
            return;
        }
        let Some(w) = window(&g) else {
            return;
        };
        w.global::<area::Account>().set_sync_working(false);
        w.set_busy(g.engine.applying.get());
        refresh_status(&g, !matches!(result, Ok(Ok(_))));
        match result {
            Ok(Ok(Outcome::Done(text))) => say(&g, text, false),
            Ok(Ok(Outcome::ChooseProfile)) => {
                say(
                    &g,
                    "Choose a profile and save its password before enabling sync.",
                    false,
                );
                edit_profile(&g, selected, true);
            }
            Ok(Ok(Outcome::Join(review))) => {
                say(&g, "", false);
                if let Some(choices) = review_join(&g, &review).await
                    && owner.upgrade().is_some_and(|f| f.is_open())
                {
                    perform(&g, selected, Action::Join(review, choices));
                }
            }
            Ok(Ok(Outcome::Usage(report))) => {
                say(&g, "", false);
                g.alert_in(frame(&g).as_ref(), "Storage Usage", &report);
            }
            Ok(Err(e)) => say(&g, &format!("{e:#}"), true),
            Err(e) => say(&g, &e, true),
        }
    });
}

async fn review_join(g: &Gui, review: &sync::JoinReview) -> Option<Vec<usize>> {
    let parent = frame(g)?;
    let dialog = area::JoinWindow::new().ok()?;
    dialog.set_rows(super::list(review.rows.iter().map(|r| area::JoinRow {
        account: r.account.as_str().into(),
        login: r.login.as_str().into(),
        choices: super::list(r.choices.iter().map(|s| s.as_str().into())),
        selected: r.selected as i32,
        status: r.status.as_str().into(),
    })));
    dialog.set_areas(
        review
            .areas
            .iter()
            .map(|s| area_name(s))
            .collect::<Vec<_>>()
            .join(", ")
            .into(),
    );
    dialog.set_accounts(super::list(review.account_plan().iter().map(|a| {
        area::JoinAccount {
            title: a.title.as_str().into(),
            login: a.login.as_str().into(),
            services: a.services.as_str().into(),
            action: a.action.into(),
            paused: a.paused,
        }
    })));
    dialog.set_show_links(review.needs_data_review());
    dialog.set_legacy(review.legacy);
    let mut choices = review.choices();
    let update = |choices: &[usize]| match review.unmatched(choices) {
        Ok(names) => {
            dialog.set_unmatched(names.join(", ").into());
            dialog.set_error("".into());
        }
        Err(e) => dialog.set_error(e.to_string().into()),
    };
    update(&choices);
    let opened = g.open_modal(&dialog, Some(&parent));
    enum Event {
        Pick(usize, usize),
        Join,
        Cancel,
    }
    let (tx, rx) = async_channel::unbounded();
    let pick = tx.clone();
    let cancel = tx.clone();
    opened.on_closed(move || {
        let _ = cancel.try_send(Event::Cancel);
    });
    dialog.on_pick(move |row, choice| {
        let _ = pick.try_send(Event::Pick(row as usize, choice as usize));
    });
    dialog.on_join(move || {
        let _ = tx.try_send(Event::Join);
    });
    loop {
        match rx.recv().await.ok()? {
            Event::Cancel => return None,
            Event::Pick(i, value) => {
                // Reopening the disclosure recreates the combo boxes from this model.
                use slint::Model;
                let rows = dialog.get_rows();
                let mut row = rows.row_data(i)?;
                let original = review.rows.get(i)?;
                row.selected = value as i32;
                row.status = if value == original.selected {
                    original.status.as_str()
                } else if value == 0 {
                    "Skipped"
                } else {
                    "Manual choice"
                }
                .into();
                rows.set_row_data(i, row);
                *choices.get_mut(i)? = value;
                update(&choices);
            }
            Event::Join if dialog.get_error().is_empty() && opened.is_open() => {
                opened.close();
                return Some(choices);
            }
            Event::Join => {}
        }
    }
}

fn show_profiles(d: &area::ProfileNameWindow, result: Result<Vec<String>, String>) {
    d.set_searching(false);
    d.set_offline(result.is_err());
    d.set_creating(false);
    d.set_message("".into());
    let mut labels = vec!["Choose a profile…".into()];
    let mut selected = 0;
    match result {
        Ok(names) if names.is_empty() => {
            d.set_message("No remote profiles found.".into());
            if d.get_name().is_empty() {
                d.set_name(d.get_current());
            }
            d.set_creating(d.get_writable());
        }
        Ok(names) => {
            let current = d.get_current();
            if d.get_name() == current {
                d.set_name("".into());
            }
            for name in names {
                if name == current.as_str() {
                    selected = labels.len() as i32;
                }
                labels.push(name.into());
            }
        }
        Err(message) => {
            d.set_message(message.into());
            d.set_name(d.get_current());
        }
    }
    d.set_profiles(super::list(labels));
    d.set_selected(selected);
}

fn edit_profile(g: &Rc<Gui>, id: String, writable: bool) {
    let Ok(dialog) = area::ProfileNameWindow::new() else {
        return;
    };
    let name = match sync::profile_name(&g.store, &id) {
        Ok(name) => name,
        Err(e) => return say(g, &e.to_string(), true),
    };
    dialog.set_current(name.into());
    dialog.set_writable(writable);
    let opened = g.open_modal(&dialog, frame(g).as_ref());
    let weak = dialog.as_weak();
    *opened.may_close.borrow_mut() = Some(Rc::new(move || {
        !weak.upgrade().is_some_and(|d| d.get_saving())
    }));
    let opened = Rc::downgrade(&opened);
    let (weak, paths, storage) = (dialog.as_weak(), g.paths.clone(), id.clone());
    dialog.on_find(move || {
        let Some(d) = weak.upgrade() else { return };
        if d.get_searching() || d.get_saving() {
            return;
        }
        d.set_searching(true);
        let (weak, paths, storage) = (weak.clone(), paths.clone(), storage.clone());
        runtime::spawn(async move {
            let result = jobs::work("list-profiles", move || {
                sync::list_profiles(&paths, &storage).map_err(|e| format!("{e:#}"))
            })
            .await
            .and_then(|r| r);
            if let Some(d) = weak.upgrade() {
                show_profiles(&d, result);
            }
        });
    });
    let (weak, dialog_weak) = (g.weak(), dialog.as_weak());
    dialog.on_save(move || {
        use slint::Model;
        let (Some(g), Some(d)) = (weak.upgrade(), dialog_weak.upgrade()) else {
            return;
        };
        if d.get_searching() || d.get_saving() {
            return;
        }
        let offline = d.get_offline();
        let creating = d.get_creating();
        let name = if offline || creating {
            d.get_name()
        } else {
            let index = d.get_selected();
            let Some(name) = d
                .get_profiles()
                .row_data(index as usize)
                .filter(|_| index > 0)
            else {
                return;
            };
            name
        };
        if let Err(e) = sync::validate_profile(&name) {
            return d.set_message(e.to_string().into());
        }
        let password = MasterPassword::new(d.get_password().into());
        if !offline && let Err(e) = sync::check_password(&password) {
            return d.set_message(e.to_string().into());
        }
        d.set_saving(true);
        let (opened, paths, id, name) = (
            opened.clone(),
            g.paths.clone(),
            id.clone(),
            name.to_string(),
        );
        runtime::spawn(async move {
            let result = jobs::work("choose-profile", move || {
                let choice = if offline {
                    sync::ProfileChoice::Local
                } else if creating {
                    sync::ProfileChoice::Create(&password)
                } else {
                    sync::ProfileChoice::Existing(&password)
                };
                sync::choose_profile(&paths, &id, &name, choice).map_err(|e| format!("{e:#}"))
            })
            .await
            .and_then(|r| r);
            d.set_saving(false);
            let Some(opened) = opened.upgrade().filter(|f| f.is_open()) else {
                return;
            };
            if let Err(message) = result {
                return d.set_message(message.into());
            }
            d.set_password("".into());
            opened.close();
            refresh(&g);
            say(
                &g,
                if offline {
                    "Profile name saved locally."
                } else {
                    "Profile selected and password saved."
                },
                false,
            );
        });
    });
    dialog.invoke_find();
}

pub(super) fn action(g: &Rc<Gui>, action: &str) {
    let Some(storage) = g.settings.accounts.page.borrow().storage.clone() else {
        return;
    };
    let id = storage.id;
    match action {
        "profile" => edit_profile(g, id, storage.enabled && !storage.read_only),
        "now" => perform(g, id, Action::Sync),
        "usage" => perform(g, id, Action::Usage),
        "backup" => perform(g, id, Action::Backup),
        "compact" => {
            let gui = g.clone();
            g.confirm_in(frame(g).as_ref(),"Compact sync history?","Thurn will sync first, verify a new checkpoint and remove the older batches it replaces. Recovery snapshots stay in storage.","Compact",move||perform(&gui,id,Action::Compact));
        }
        "disable" => {
            let gui = g.clone();
            g.confirm_in(frame(g).as_ref(), "Turn off sync on this device?",
                "Your data and saved profile password will stay in place. Other devices can continue syncing.",
                "Turn Off", move || perform(&gui, id, Action::Disable));
        }
        "setup" => {
            let Some(w) = window(g) else { return };
            let profile = match sync::profile_name(&g.store, &id) {
                Ok(name) => name,
                Err(e) => return say(g, &e.to_string(), true),
            };
            if !w.global::<area::Account>().get_sync_here() {
                return perform(g, id, Action::Enable(profile, None));
            }
            let Ok(dialog) = area::PassphraseWindow::new() else {
                return;
            };
            dialog.set_configuring(true);
            dialog.set_heading("Configure Sync".into());
            dialog.set_caption(format!("Profile · {profile}\n\nEnter this profile’s existing password to verify it and sync now.").into());
            let opened = Rc::downgrade(&g.open_modal(&dialog, frame(g).as_ref()));
            let (weak, d) = (g.weak(), dialog.as_weak());
            dialog.on_accepted(move |first, _, _| {
                let (Some(g), Some(d), Some(opened)) =
                    (weak.upgrade(), d.upgrade(), opened.upgrade())
                else {
                    return;
                };
                if let Err(e) = sync::check_password(&first) {
                    return d.set_error(e.to_string().into());
                }
                opened.close();
                perform(
                    &g,
                    id.clone(),
                    Action::Enable(profile.clone(), Some(MasterPassword::new(first.into()))),
                );
            });
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{settings, testing::Session};
    use thurn_mail::sharing::{Accounts, Settings};

    #[test]
    fn private_sync_progress_and_outcome_update_without_user_input() -> anyhow::Result<()> {
        let s = Session::new(0)?;
        let storage = Settings {
            name: "Test storage".into(),
            bucket: "test-bucket".into(),
            enabled: true,
            access_key: "test-key".into(),
            tasks_database: true,
            ..Default::default()
        };
        Accounts::save(&s.gui.paths, storage.clone(), "fixture")?;
        settings::show(
            &s.gui,
            &format!("{}{}", super::super::STORAGE_PREFIX, storage.id),
        );
        let w = s.window::<area::SettingsWindow>();
        settings::set_tab(&s.gui, "Sync & Backup");
        s.settle();
        let account = w.global::<area::Account>();
        assert_eq!(account.get_sync_profile(), "Default");
        s.click(&w, "Choose Profile…");
        let picker = s.window::<area::ProfileNameWindow>();
        // The test keychain is thread-local, so the worker cannot connect.
        s.wait(|| !picker.get_searching());
        assert!(picker.get_offline());
        s.labelled(&picker, "Refresh");
        picker.set_name("../bad".into());
        s.click(&picker, "Save Locally");
        assert!(!picker.get_message().is_empty());
        picker.set_name("Work".into());
        s.click(&picker, "Save Locally");
        s.wait(|| account.get_sync_profile() == "Work");
        assert_eq!(account.get_sync_profile(), "Work");
        assert_eq!(sync::storage_profile(&s.gui.paths, &storage.id)?, "Work");
        assert!(sync::selection(&s.db)?.is_none());
        s.click(&w, "Choose Profile…");
        let picker = s.window::<area::ProfileNameWindow>();
        s.wait(|| !picker.get_searching());
        assert_eq!(picker.get_name(), "Work");
        show_profiles(&picker, Ok(vec!["Personal".into(), "Work".into()]));
        s.settle();
        assert_eq!(picker.get_selected(), 2);
        s.labelled(&picker, "Use Profile");
        s.labelled(&picker, "Profile password");
        s.shot(&picker, "choose-profile");
        picker.set_password("short".into());
        s.click(&picker, "Use Profile");
        assert!(picker.get_message().contains("12"));
        picker.set_selected(1);
        s.settle();
        assert!(picker.get_password().is_empty());
        picker.set_password("existing password".into());
        s.click(&picker, "Show Text");
        s.labelled(&picker, "Hide Text");
        s.click(&picker, "New profile");
        s.labelled(&picker, "Show Text");
        assert!(picker.get_message().is_empty());
        assert!(picker.get_creating());
        assert!(picker.get_password().is_empty());
        s.labelled(&picker, "Create and Use");
        picker.set_name("Other".into());
        picker.set_password("new password".into());
        s.shot(&picker, "create-profile");
        picker.set_password("short".into());
        s.click(&picker, "Create and Use");
        assert!(picker.get_message().contains("12"));
        show_profiles(&picker, Ok(vec![]));
        s.settle();
        assert!(picker.get_creating());
        assert_eq!(picker.get_name(), "Other");
        s.click(&picker, "Cancel");
        refresh(&s.gui);
        assert_eq!(account.get_sync_profile(), "Work");
        // Progress and outcome remain visible without any focus change.
        let parent = frame(&s.gui).unwrap();
        let (finish, release) = std::sync::mpsc::channel();
        run_job(
            &s.gui,
            storage.id.clone(),
            "Checking storage…",
            move |report| {
                report(Progress::Backup);
                release.recv_timeout(std::time::Duration::from_secs(15))?;
                report(Progress::Publishing);
                Ok(Outcome::Done("First sync complete."))
            },
        );
        assert!(w.get_busy() && w.global::<area::Account>().get_sync_working());
        assert_eq!(w.get_status(), "Checking storage…");
        s.wait(|| w.get_status().contains("Backing up") || !w.get_busy());
        assert_eq!(w.get_status(), "Backing up account settings and sync data…");
        s.labelled(&w, &w.get_status());
        s.shot(&w, "sync-progress");
        assert!(parent.is_open() && !parent.blocked());
        s.db.set_state(
            "",
            "private.sync.v1.named",
            Some(&format!(
                r#"{{"storage":"{}","target":"test","tasks":true,"mail":false}}"#,
                storage.id
            )),
        )?;
        s.db.set_state(
            "",
            "private.sync.v1.named.test.tasks.check",
            Some(r#"{"last":1798236000,"records":10,"bytes":515,"sent":3}"#),
        )?;
        finish.send(())?;
        s.wait(|| !w.get_busy());
        s.settle();
        assert!(w.global::<area::Account>().get_sync_here());
        assert!(!w.global::<area::Account>().get_sync_working());
        assert_eq!(w.get_status(), "First sync complete.");
        assert!(!w.get_status_error());
        s.labelled(&w, "Sync Now");
        assert!(
            w.global::<area::Account>()
                .get_sync_description()
                .contains("10 records (515 B)")
        );
        s.shot(&w, "sync-complete");
        s.click(&w, "Enable Sync");
        let confirm = s.window::<crate::ui::dialogs::MessageDialog>();
        s.labelled(&confirm, "Turn Off");
        s.click(&confirm, "Cancel");
        assert!(w.global::<area::Account>().get_sync_here());
        s.click(&w, "Configure…");
        let config = s.window::<area::PassphraseWindow>();
        assert!(config.get_configuring());
        s.labelled(&config, "Verify and Sync");
        s.labelled(&config, "Passphrase");
        assert!(
            crate::testing::ElementHandle::find_by_accessible_label(&config, "Passphrase again")
                .next()
                .is_none()
        );
        s.click(&config, "Cancel");
        background_finished(&s.gui, true);
        assert!(w.get_status_error());
        background_finished(&s.gui, false);
        assert!(!w.get_status_error());
        run_job(&s.gui, storage.id, "Starting…", |report| {
            report(Progress::CheckingRemote);
            anyhow::bail!("Storage unavailable")
        });
        s.wait(|| !w.get_busy());
        assert!(w.get_status_error());
        assert_eq!(w.get_status(), "Storage unavailable");
        assert!(!w.global::<area::Account>().get_sync_working());
        background_finished(&s.gui, false);
        assert_eq!(w.get_status(), "Storage unavailable");

        // One field reaches the existing-profile check, even with no confirmation.
        s.click(&w, "Configure…");
        let config = s.window::<area::PassphraseWindow>();
        config.invoke_accepted("fixture passphrase".into(), "".into(), false);
        s.wait(|| !w.get_busy() && w.get_status().contains("Turn off sync on this device"));

        // One click reaches the backup worker. This fixture's target is intentionally invalid.
        s.click(&w, "Back Up Now");
        s.wait(|| !w.get_busy() && w.get_status().contains("Storage destination changed"));
        assert!(w.get_status_error() && !parent.blocked());
        // With thread-local test credentials the listing fails in the worker.
        // Reaching it immediately verifies that no type chooser is in the way.
        s.click(&w, "Restore or Manage…");
        s.wait(|| !w.get_busy() && w.get_status().contains("secret key"));
        assert!(!parent.blocked());
        Ok(())
    }

    fn mock_storage() -> anyhow::Result<(tokio::runtime::Runtime, Settings)> {
        use std::sync::{Arc, Mutex};
        use thurn_mail::sharing::testing::{Bucket, mock};
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let bucket = Arc::new(Mutex::new(Bucket::default()));
        let storage = Settings {
            enabled: true,
            bucket: "bucket".into(),
            name: "Storage".into(),
            access_key: "EXAMPLE".into(),
            endpoint: format!("http://{}", listener.local_addr()?),
            ..Settings::default()
        };
        let rt = tokio::runtime::Runtime::new()?;
        let served = bucket.clone();
        rt.spawn(async move {
            mock(tokio::net::TcpListener::from_std(listener).unwrap(), served).await
        });
        Ok((rt, storage))
    }

    #[test]
    fn join_groups_services_and_recognizes_paused_accounts() -> anyhow::Result<()> {
        use slint::Model;
        let session = Session::new(0)?;
        let (_rt, storage) = mock_storage()?;
        let g = &session.gui;
        let setup = r#"[[account]]
name="Work"
identity=[{address="work@example.org"}]
imap={host="imap.fastmail.com",user="work@example.org"}
auth={method="password"}
dav={url="https://carddav.fastmail.com/"}
cal={url="https://caldav.fastmail.com/"}
[[account]]
name="Personal"
identity=[{address="personal@example.org"}]
imap={host="imap.gmail.com",user="personal@example.org"}
auth={method="password"}
cal={url="https://caldav.googleapis.com/"}
[[dav]]
name="Team"
kind="carddav"
user="work@example.org"
url="https://contacts.example.org/"
"#;
        let pass = "temporary test phrase";
        Accounts::save(&g.paths, storage.clone(), "fixture")?;
        std::fs::write(&g.paths.config_file, setup)?;
        sync::enable_selected(&g.paths, "Storage", true, sync::Options::all_data(), pass)?;
        sync::now(&g.paths)?;
        sync::disable(&g.paths)?;
        std::fs::write(
            &g.paths.config_file,
            setup.replace("name=\"Personal\"", "name=\"Personal\"\nenabled=false"),
        )?;
        let review = sync::review_full_setup(&g.paths, "Storage", pass, &|_| {})?;
        assert!(review.joining());
        settings::show(
            g,
            &format!("{}{}", super::super::STORAGE_PREFIX, storage.id),
        );
        let gui = g.clone();
        runtime::spawn(async move {
            assert!(review_join(&gui, &review).await.is_none());
        });
        let dialog = session.window::<area::JoinWindow>();
        let accounts = dialog.get_accounts();
        assert_eq!(accounts.row_count(), 3);
        assert!(accounts.iter().all(|a| a.action == "Matched"));
        let work = accounts.row_data(0).unwrap();
        assert_eq!(work.title, "Work · Fastmail");
        assert_eq!(
            work.services,
            "Mail (IMAP) · Calendar (CalDAV) · Tasks · Contacts (CardDAV)"
        );
        assert!(accounts.row_data(1).unwrap().paused);
        assert_eq!(accounts.row_data(2).unwrap().services, "Contacts (CardDAV)");
        assert!(dialog.get_unmatched().is_empty());
        assert!(!dialog.get_show_links());
        session.shot(&dialog, "join-accounts");
        session.click(&dialog, "Review Data Links…");
        assert!(dialog.get_show_links());
        dialog.invoke_pick(0, 0);
        session.settle();
        session.click(&dialog, "Hide Data Links");
        session.click(&dialog, "Review Data Links…");
        let link = dialog.get_rows().row_data(0).unwrap();
        assert_eq!(link.selected, 0);
        assert_eq!(link.status, "Skipped");
        session.click(&dialog, "Cancel");
        Ok(())
    }

    #[test]
    fn existing_sync_waits_for_the_review_and_cancel_leaves_it_off() -> anyhow::Result<()> {
        let session = Session::new(0)?;
        let (_rt, storage) = mock_storage()?;
        let g = &session.gui;
        let dir = tempfile::tempdir()?;
        let peer = thurn_base::Paths {
            data_dir: dir.path().into(),
            config_file: dir.path().join("config.toml"),
        };
        let remote = std::fs::read_to_string(&g.paths.config_file)?
            .replace("name = \"first\"", "name = \"Office\"")
            .replace("user = \"first\"", "user = \"FIRST\"")
            .replace("name = \"second\"", "name = \"Home\"")
            .replace("user = \"second\"", "user = \"different\"");
        thurn_base::platform::filesystem::replace_private(&peer.config_file, remote.as_bytes())?;
        let pass = "temporary test phrase";
        for p in [&peer, &g.paths] {
            Accounts::save(p, storage.clone(), "fixture")?;
        }
        let extra = sync::Options {
            annotations: true,
            ..Default::default()
        };
        sync::enable_selected(&peer, "Storage", false, extra, pass)?;
        sync::now(&peer)?;
        settings::show(
            g,
            &format!("{}{}", super::super::STORAGE_PREFIX, storage.id),
        );
        let w = session.window::<area::SettingsWindow>();
        settings::set_tab(g, "Sync & Backup");
        session.settle();
        // Keep mock credentials on this test's thread, including the commit.
        let open = || -> anyhow::Result<_> {
            let review = sync::review_enable(&g.paths, "Storage", false, extra, pass, &|_| {})?;
            assert!(review.joining());
            let gui = g.clone();
            let (tx, rx) = async_channel::bounded(1);
            runtime::spawn(async move {
                let choices = review_join(&gui, &review).await;
                let _ = tx.try_send((review, choices));
            });
            Ok((session.window::<area::JoinWindow>(), rx))
        };
        let (dialog, result) = open()?;
        assert!(sync::selection(&session.db)?.is_none());
        assert!(dialog.get_unmatched().contains("Home"));
        session.shot(&dialog, "join-existing");
        session.click(&dialog, "Cancel");
        assert!(sync::selection(&session.db)?.is_none());
        assert!(result.try_recv()?.1.is_none());
        let (dialog, result) = open()?;
        use slint::Model;
        dialog.invoke_pick(1, dialog.get_rows().row_data(0).unwrap().selected);
        session.settle();
        assert!(!dialog.get_error().is_empty());
        dialog.invoke_pick(1, 0);
        session.settle();
        assert!(dialog.get_error().is_empty());
        session.click(&dialog, "Join Existing Sync");
        let (review, choices) = result.try_recv()?;
        let choices = choices.unwrap();
        assert_eq!(choices[1], 0);
        review.confirm(&g.paths, &choices)?;
        assert!(!w.get_busy());
        assert!(sync::selection(&session.db)?.is_some());
        Ok(())
    }
}

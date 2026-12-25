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
    const WARNING: &str = "Background sync or backup failed. Choose Sync Now for details.";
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
        Progress::Backup {
            area,
            current,
            total,
        } => ("Backing up", area, current, total),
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
        "accounts" => "account settings",
        "mail" => "mail display settings",
        "annotations" => "mail annotations",
        "preferences" => "mail preferences",
        "contacts" => "local contacts",
        "local-tasks" => "local tasks",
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
        return say(gui, "Unable to read private sync settings.", true);
    };
    let here = selected.as_ref().is_some_and(|s| s.storage == storage.id);
    let elsewhere = selected.is_some() && !here;
    let extra = selected
        .as_ref()
        .filter(|_| here)
        .map(|s| s.extra)
        .unwrap_or_default();
    let backups = if here {
        sync::backup_status(&gui.store, gui.services, storage.tasks_database)
            .unwrap_or_else(|_| "Backup status unavailable".into())
    } else {
        String::new()
    };
    let description = match selected {
        None if storage.read_only => "This storage account is read only.".into(),
        None => {
            "Choose which data to sync across devices. You can back up account settings separately."
                .to_owned()
        }
        Some(_) if elsewhere => {
            "Another storage account is in use. Turn off sync there before switching.".into()
        }
        Some(_) if storage.read_only => "Paused while this account is read only.".into(),
        Some(_) => sync::summary(&gui.store, gui.services, storage.tasks_database, failed)
            .unwrap_or_else(|_| "Last check unavailable".into()),
    };
    global(gui, |a| {
        a.set_sync_here(here);
        a.set_sync_automatic(extra.automatic);
        a.set_sync_account_backup(extra.account_backup);
        a.set_backup_status(backups.into());
        a.set_sync_elsewhere(elsewhere);
        a.set_sync_description(description.into());
    });
}

enum Action {
    Enable(MasterPassword, bool, sync::Options),
    Join(Box<sync::JoinReview>, Vec<usize>),
    Sync,
    Disable,
    Usage,
    Compact,
    Backup(sync::BackupScope),
    Daily { accounts: bool, enabled: bool },
    Snapshots,
    Review(String),
    Restore(Box<sync::Review>),
    Delete(String),
}

enum Outcome {
    Join(Box<sync::JoinReview>),
    Done(&'static str),
    Usage(String),
    Snapshots(Vec<String>),
    Review(Box<sync::Review>),
}

fn perform(g: &Rc<Gui>, id: String, action: Action) {
    let initial = match action {
        Action::Disable => "Turning off private sync…",
        Action::Join(..) => "Joining private sync…",
        Action::Enable(..) => "Checking storage and passphrase…",
        Action::Sync => "Syncing private data…",
        Action::Usage => "Checking storage usage…",
        Action::Compact => "Checking and compacting history…",
        Action::Backup(_) => "Saving backup…",
        Action::Daily { .. } => "Updating the daily backup schedule…",
        Action::Snapshots => "Loading snapshots…",
        Action::Review(_) => "Reviewing snapshot…",
        Action::Restore(_) => "Restoring snapshot…",
        Action::Delete(_) => "Deleting snapshot…",
    };
    let paths = g.paths.clone();
    let services = g.services;
    run_job(g, id.clone(), initial, move |report| match action {
        Action::Disable => {
            sync::disable_for(&paths, Some(&id))?;
            Ok(Outcome::Done("Private sync is off on this device."))
        }
        Action::Enable(pass, mail, extra) => {
            let review = sync::review_enable(&paths, &id, mail, extra, &pass, report)?;
            if review.joining() {
                return Ok(Outcome::Join(Box::new(review)));
            }
            let choices = review.choices();
            review.confirm(&paths, &choices)?;
            sync::sync_with_progress(&paths, &id, services, false, report)
                .map_err(|e| e.context("Private sync is enabled. The first run needs attention"))?;
            Ok(Outcome::Done("Private sync is on. First sync complete."))
        }
        Action::Join(review, choices) => {
            review.confirm(&paths, &choices)?;
            sync::sync_with_progress(&paths, &id, services, false, report)
                .map_err(|e| e.context("Private sync is enabled. The first run needs attention"))?;
            Ok(Outcome::Done("Private sync is on. First sync complete."))
        }
        Action::Usage => Ok(Outcome::Usage(sync::usage(&paths, services, Some(&id))?)),
        Action::Compact => {
            sync::sync_with_progress(&paths, &id, services, true, report)?;
            Ok(Outcome::Done(
                "History checked and compacted where possible.",
            ))
        }
        Action::Backup(scope) => {
            sync::backup_with_progress(&paths, services, Some(&id), scope, report)?;
            Ok(Outcome::Done("Backup saved and verified."))
        }
        Action::Daily { accounts, enabled } => {
            sync::set_daily(&paths, &id, accounts, enabled)?;
            Ok(Outcome::Done("Daily backup schedule updated."))
        }
        Action::Snapshots => Ok(Outcome::Snapshots(sync::snapshots(
            &paths,
            services,
            Some(&id),
        )?)),
        Action::Review(name) => Ok(Outcome::Review(Box::new(sync::preview(
            &paths,
            services,
            Some(&id),
            &name,
        )?))),
        Action::Restore(review) => {
            sync::restore(&paths, services, Some(&id), *review)?;
            Ok(Outcome::Done(
                "Restored. Changes will be sent at the next sync.",
            ))
        }
        Action::Delete(name) => {
            sync::delete_snapshot(&paths, services, Some(&id), &name)?;
            Ok(Outcome::Done("Recovery snapshot deleted."))
        }
        Action::Sync => {
            sync::sync_with_progress(&paths, &id, services, false, report)?;
            Ok(Outcome::Done("Private sync complete."))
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
            Ok(Ok(Outcome::Snapshots(names))) => {
                say(&g, "", false);
                if let Some((kind, name)) =
                    super::transfer::stored_choice(&g, false, false, names, true).await
                {
                    if kind == "delete" {
                        if g.choose(
                            frame(&g).as_ref(),
                            "Delete this recovery snapshot?",
                            &format!(
                                "{name}\nThis removes the stored recovery copy for every device."
                            ),
                            &["Cancel", "Delete"],
                            None,
                        )
                        .await
                            == 1
                        {
                            perform(&g, selected, Action::Delete(name));
                        }
                    } else {
                        perform(&g, selected, Action::Review(name));
                    }
                }
            }
            Ok(Ok(Outcome::Review(review))) => {
                say(&g, "", false);
                if review.changes == 0 {
                    g.alert_in(frame(&g).as_ref(), "No changes to restore", &review.detail);
                } else if g
                    .choose(
                        frame(&g).as_ref(),
                        "Restore this snapshot?",
                        &review.detail,
                        &["Cancel", "Restore"],
                        None,
                    )
                    .await
                    == 1
                {
                    perform(&g, selected, Action::Restore(review));
                }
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

pub(super) fn action(g: &Rc<Gui>, action: &str) {
    let Some(storage) = g.settings.accounts.page.borrow().storage.clone() else {
        return;
    };
    let id = storage.id;
    match action {
        "now" => perform(g, id, Action::Sync),
        "usage" => perform(g, id, Action::Usage),
        "daily-on" | "daily-off" | "accounts-on" | "accounts-off" => perform(
            g,
            id,
            Action::Daily {
                accounts: action.starts_with("accounts-"),
                enabled: action.ends_with("-on"),
            },
        ),
        "backup" | "recover" => {
            let backing_up = action == "backup";
            let g = g.clone();
            runtime::spawn(async move {
                let parent = frame(&g);
                if backing_up {
                    let choice = g.choose(parent.as_ref(), "What would you like to back up?",
                        "Sync data includes the selected areas on this device. Account settings exclude passwords and sign-ins.",
                        &["Cancel", "Sync Data", "Settings", "Both"], Some(3)).await;
                    let scope = match choice {
                        1 => sync::BackupScope::SyncData,
                        2 => sync::BackupScope::AccountSettings,
                        3 => sync::BackupScope::Both,
                        _ => return,
                    };
                    perform(&g, id, Action::Backup(scope));
                } else {
                    match g.choose(parent.as_ref(), "Restore or manage backups",
                        "Choose a backup to preview or delete. You can also download account settings to a file.",
                        &["Cancel", "Sync Data", "Account Settings"], None).await {
                        1 => perform(&g, id, Action::Snapshots),
                        2 => super::transfer::storage_backup(&g, "fetch"),
                        _ => {}
                    }
                }
            });
        }
        "compact" => {
            let gui = g.clone();
            g.confirm_in(frame(g).as_ref(),"Compact private sync history?","Thurn will sync first, verify a new checkpoint and remove the older batches it replaces. Recovery snapshots stay in storage.","Compact",move||perform(&gui,id,Action::Compact));
        }
        "disable" => {
            let gui = g.clone();
            g.confirm_in(frame(g).as_ref(), "Turn off private sync on this device?",
                "Your local data and encrypted changes in storage will stay in place. Other devices can continue syncing.",
                "Turn Off", move || perform(&gui, id, Action::Disable));
        }
        "setup" => {
            let Ok(dialog) = area::PassphraseWindow::new() else {
                return;
            };
            dialog.set_heading("Set Up Private Sync".into());
            dialog.set_private_sync(true);
            dialog.set_task_database(storage.tasks_database);
            if let Some(s) = sync::selection(&g.store).ok().flatten() {
                dialog.set_configuring(true);
                dialog.set_heading("Configure Private Sync".into());
                dialog.set_task_database(s.task_details(storage.tasks_database));
                dialog.set_sync_mail(s.mail);
                dialog.set_sync_annotations(s.extra.annotations);
                dialog.set_sync_preferences(s.extra.preferences);
                dialog.set_sync_calendar(s.extra.calendar);
                dialog.set_sync_visibility(s.extra.visibility);
                dialog.set_sync_subscriptions(s.extra.subscriptions);
                dialog.set_sync_links(s.extra.links);
                dialog.set_sync_local_tasks(s.extra.local_tasks);
                dialog.set_sync_contacts(s.extra.contacts);
                dialog.set_sync_automatic(s.extra.automatic);
                dialog.set_sync_account_backup(s.extra.account_backup);
            }
            dialog.set_caption("Use the same private storage and passphrase on each device. Enter at least 12 characters. Thurn saves the passphrase in your credential store.".into());
            let opened = Rc::downgrade(&g.open_modal(&dialog, frame(g).as_ref()));
            let (weak, d) = (g.weak(), dialog.as_weak());
            dialog.on_accepted(move |first, again, mail| {
                let (Some(g), Some(d), Some(opened)) =
                    (weak.upgrade(), d.upgrade(), opened.upgrade())
                else {
                    return;
                };
                let tasks = d.get_task_database();
                let extra = sync::Options {
                    task_details: Some(tasks),
                    annotations: d.get_sync_annotations(),
                    preferences: d.get_sync_preferences(),
                    calendar: d.get_sync_calendar(),
                    visibility: d.get_sync_visibility(),
                    subscriptions: d.get_sync_subscriptions(),
                    links: tasks && d.get_sync_links(),
                    local_tasks: tasks && d.get_sync_local_tasks(),
                    contacts: d.get_sync_contacts(),
                    automatic: d.get_sync_automatic(),
                    account_backup: d.get_sync_account_backup(),
                };
                if !mail && !tasks && !extra.any() {
                    return d.set_error("Choose what to sync first.".into());
                }
                if let Err(e) = sync::check_password(&first, &again) {
                    return d.set_error(e.to_string().into());
                }
                opened.close();
                perform(
                    &g,
                    id.clone(),
                    Action::Enable(MasterPassword::new(first.into()), mail, extra),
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
        s.click(&w, "Enable Private Sync");
        let dialog = s.window::<area::PassphraseWindow>();
        // The progress text and final result must appear after modal dismissal
        // without any manual focus change, click, or settings navigation.
        dialog.global::<area::Frame>().invoke_close();
        let parent = frame(&s.gui).unwrap();
        let (finish, release) = std::sync::mpsc::channel();
        run_job(
            &s.gui,
            storage.id.clone(),
            "Checking storage…",
            move |report| {
                report(Progress::Backup {
                    area: "accounts",
                    current: 2,
                    total: 2,
                });
                release.recv_timeout(std::time::Duration::from_secs(15))?;
                report(Progress::Publishing);
                Ok(Outcome::Done("First sync complete."))
            },
        );
        assert!(w.get_busy() && w.global::<area::Account>().get_sync_working());
        assert_eq!(w.get_status(), "Checking storage…");
        s.wait(|| w.get_status().contains("2 of 2") || !w.get_busy());
        assert_eq!(w.get_status(), "Backing up account settings… (2 of 2)");
        s.labelled(&w, &w.get_status());
        s.shot(&w, "sync-progress");
        assert!(parent.is_open() && !parent.blocked());
        s.db.set_state(
            "",
            "private.sync.v1",
            Some(&format!(
                r#"{{"storage":"{}","target":"test","tasks":true,"mail":false}}"#,
                storage.id
            )),
        )?;
        s.db.set_state(
            "",
            "private.sync.v1.test.tasks.check",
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
        s.click(&w, "Back Up Now…");
        let choices = s.window::<crate::ui::dialogs::MessageDialog>();
        s.labelled(&choices, "Both");
        s.click(&choices, "Cancel");
        s.click(&w, "Restore or Manage…");
        let choices = s.window::<crate::ui::dialogs::MessageDialog>();
        s.labelled(&choices, "Account Settings");
        s.click(&choices, "Cancel");
        s.click(&w, "Enable Private Sync");
        let confirm = s.window::<crate::ui::dialogs::MessageDialog>();
        s.labelled(&confirm, "Turn Off");
        s.click(&confirm, "Cancel");
        assert!(w.global::<area::Account>().get_sync_here());
        s.click(&w, "Configure…");
        let config = s.window::<area::PassphraseWindow>();
        assert!(config.get_task_database());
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
        Ok(())
    }

    #[test]
    fn existing_sync_waits_for_the_review_and_cancel_leaves_it_off() -> anyhow::Result<()> {
        use std::sync::{Arc, Mutex};
        use thurn_mail::sharing::testing::{Bucket, mock};
        let session = Session::new(0)?;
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

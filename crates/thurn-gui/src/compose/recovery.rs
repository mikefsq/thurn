//! Edits coalesce for up to five seconds. Serialization and disk I/O run
//! outside GTK. Only the editor that owns a checkpoint may retire it.
use super::*;
use thurn_core::send::EditorCopy;

#[derive(Default)]
pub(super) struct Autosave {
    pub(super) changed: Cell<bool>,
    copy: RefCell<Option<EditorCopy>>,
    writing: Cell<bool>,
    closed: Cell<bool>,
}

impl Compose {
    pub(super) fn wire_recovery(self: &Rc<Self>) {
        self.recovery.changed.set(false);
        let changed = || {
            let weak = self.weak();
            move || {
                if let Some(c) = weak.upgrade() {
                    c.recovery.changed.set(true);
                }
            }
        };
        for e in [
            &self.to,
            &self.cc,
            &self.bcc,
            &self.reply_to,
            &self.from_other,
            &self.subject,
        ] {
            let mark = changed();
            e.connect_changed(move |_| mark());
        }
        for e in [
            &self.from,
            &self.priority,
            &self.format,
            &self.security,
            &self.protocol,
        ] {
            let mark = changed();
            e.connect_selected_notify(move |_| mark());
        }
        let mark = changed();
        self.editor.view.buffer().connect_changed(move |_| mark());
        let weak = self.weak();
        glib::timeout_add_local(std::time::Duration::from_secs(5), move || {
            let Some(c) = weak.upgrade().filter(|c| !c.recovery.closed.get()) else {
                return glib::ControlFlow::Break;
            };
            if c.state.get() == SendState::Editing && c.recovery.changed.get() {
                c.checkpoint(false);
            }
            glib::ControlFlow::Continue
        });
    }

    fn addresses(&self) -> [&gtk::Entry; 4] {
        [&self.to, &self.cc, &self.bcc, &self.reply_to]
    }

    pub(super) fn checkpoint(self: &Rc<Self>, force: bool) {
        let Some(g) = self.gui.upgrade() else { return };
        let state = &self.recovery;
        if state.writing.get() {
            state.changed.set(true);
            return;
        }
        state.changed.set(false);
        if !force && !self.modified() && state.copy.borrow().is_none() {
            return;
        }
        let draft = self.collect();
        let fields = self.addresses().map(|e| e.text().to_string());
        let mut copy = state.copy.take().unwrap_or_default();
        state.writing.set(true);
        let paths = g.paths.clone();
        let c = self.clone();
        glib::spawn_future_local(async move {
            let saved = gio::spawn_blocking(move || {
                let result = copy.save(&paths, draft, fields);
                (copy, result)
            })
            .await;
            c.recovery.writing.set(false);
            match saved {
                Ok((copy, result)) => {
                    c.recovery.copy.replace(Some(copy));
                    if c.recovery.closed.get() {
                        return c.clear_recovery();
                    }
                    if let Err(e) = result {
                        c.recovery.changed.set(true);
                        c.say(&format!("Could not save a recovery copy. {e}"), true);
                    } else if c.recovery.changed.get() && c.state.get() == SendState::Queued {
                        c.checkpoint(true);
                    }
                }
                Err(_) => c.say("Could not save a recovery copy.", true),
            }
        });
    }

    pub(super) fn clear_recovery(&self) {
        self.recovery.closed.set(true);
        if let Some(mut copy) = self.recovery.copy.take()
            && let Some(g) = self.gui.upgrade()
            && let Err(e) = copy.clear(&g.paths)
        {
            g.set_status(&format!("Could not remove the recovery copy. {e}"), true);
        }
    }

    pub(crate) fn offer_recovery(g: &Rc<Gui>) {
        let copies = match EditorCopy::pending(&g.paths) {
            Ok(copies) if copies.is_empty() => return,
            Ok(copies) => copies,
            Err(e) => {
                return g.set_status(&format!("Cannot check for unsaved messages. {e}"), true);
            }
        };
        let ask=gtk::AlertDialog::builder().message("Recover unsaved messages?")
            .detail("Thurn closed with messages still open. Review each one and check Sent before sending again. Nothing will be sent automatically.")
            .buttons(["Later","Review Messages"]).default_button(1).cancel_button(0).build();
        let weak = g.weak.clone();
        ask.choose(Some(&g.window), gio::Cancellable::NONE, move |answer| {
            if answer != Ok(1) {
                return;
            }
            glib::spawn_future_local(async move {
                for mut copy in copies {
                    let Some(g) = weak.upgrade() else { break };
                    let (paths, cfg) = (g.paths.clone(), g.cfg());
                    let loaded = gio::spawn_blocking(move || {
                        let result = copy.open(&paths, &cfg);
                        (copy, result)
                    })
                    .await;
                    match loaded {
                        Ok((copy, Ok((draft, fields)))) => {
                            let c = Self::open(&g, draft, None, None);
                            if let Some(fields) = fields {
                                for (entry, text) in c.addresses().into_iter().zip(fields) {
                                    entry.set_text(&text);
                                }
                            }
                            c.recovery.copy.replace(Some(copy));
                            c.recovery.changed.set(false);
                            c.pristine.replace("recovered".into());
                            c.say(
                                "Recovered locally. Check Sent before sending another copy.",
                                false,
                            );
                        }
                        Ok((mut copy, Err(e))) => {
                            let review = gtk::AlertDialog::builder()
                                .message("Unable to recover a message")
                                .detail(format!("{e:#}\n\nKeep this copy to try again at the next launch."))
                                .buttons(["Keep Copy", "Discard Copy…"])
                                .cancel_button(0).default_button(0).build();
                            if review.choose_future(Some(&g.window)).await == Ok(1) {
                                let confirm = gtk::AlertDialog::builder()
                                    .message("Permanently discard this recovery copy?")
                                    .detail("This removes the local unsaved message and its attachments. Saved drafts and sent mail stay in place.")
                                    .buttons(["Cancel", "Discard Copy"])
                                    .cancel_button(0).default_button(0).build();
                                if confirm.choose_future(Some(&g.window)).await == Ok(1) {
                                    let paths = g.paths.clone();
                                    match gio::spawn_blocking(move || copy.clear(&paths)).await {
                                        Ok(Ok(())) => (),
                                        _ => g.set_status("Could not remove the recovery copy.", true),
                                    }
                                }
                            }
                        }
                        Err(_) => g.set_status(
                            "Could not open the recovery copy. It has been kept.",
                            true,
                        ),
                    }
                }
            });
        });
    }
}

#[test]
#[ignore = "requires an isolated GTK session and an empty THURN_HOME"]
fn interrupted_editor() -> anyhow::Result<()> {
    use crate::live::tests::{test_mailboxes, wait};
    const CHILD: &str = "THURN_TEST_CRASH_EDITOR";
    if std::env::var_os(CHILD).is_some() {
        let (_app, g, ..) = test_mailboxes()?;
        g.open_mailto("mailto:receiver@example.org");
        let c = g.send_queue.composers.borrow()[0].clone();
        c.subject.set_text("Recovery test");
        c.editor.view.buffer().set_text("First edit");
        wait(|| c.recovery.copy.borrow().is_some());
        c.editor.view.buffer().set_text("Final edit");
        c.send();
        assert_eq!(c.state.get(), SendState::Queued);
        wait(|| !c.recovery.writing.get());
        // No Quit, GTK shutdown, destructors or timeout to send the message.
        std::process::exit(73);
    }
    let status = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "--ignored",
            "compose::recovery::interrupted_editor",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .status()?;
    assert_eq!(status.code(), Some(73));
    let paths = thurn_core::Paths::discover()?;
    let cfg = thurn_core::config::Config::load(&paths.config_file)?;
    let mut pending = EditorCopy::pending(&paths)?;
    assert_eq!(pending.len(), 1);
    let mut copy = pending.pop().unwrap();
    let (draft, fields) = copy.open(&paths, &cfg)?;
    assert_eq!(fields.unwrap()[0], "receiver@example.org");
    assert_eq!(draft.body.trim(), "Final edit");
    assert_eq!(draft.subject, "Recovery test");
    assert!(draft.send_at.is_none());
    assert!(
        thurn_core::store::Store::open(&paths)?
            .scheduled_messages()?
            .is_empty()
    );
    // A failed update cannot corrupt the last complete checkpoint.
    let mut invalid = draft;
    invalid.attachments.push(paths.data_dir.clone());
    let mut bad = paths.clone();
    bad.data_dir = paths.config_file.clone();
    assert!(copy.save(&bad, invalid, Default::default()).is_err());
    assert_eq!(copy.open(&paths, &cfg)?.0.body.trim(), "Final edit");
    copy.clear(&paths)?;
    assert!(EditorCopy::pending(&paths)?.is_empty());
    Ok(())
}

#[test]
#[ignore = "requires isolated GTK and an empty THURN_HOME"]
fn abandoned_checkpoint() -> anyhow::Result<()> {
    use crate::live::tests::{click_dialog, test_mailboxes, wait};
    let (_app, g, ..) = test_mailboxes()?;
    let mut draft = Draft::new(&g.cfg(), "first")?;
    draft.account = "removed".into();
    EditorCopy::default().save(&g.paths, draft, Default::default())?;
    for choice in ["Cancel", "Discard Copy"] {
        Compose::offer_recovery(&g);
        click_dialog("Review Messages");
        click_dialog("Discard Copy…");
        click_dialog(choice);
        wait(|| !gtk::Window::list_toplevels().iter().any(|w| w.is_visible()
            && w.downcast_ref::<gtk::Window>().is_some_and(|win| win.is_modal())));
        wait(|| EditorCopy::pending(&g.paths).unwrap().is_empty() == (choice == "Discard Copy"));
        assert!(g.send_queue.composers.borrow().is_empty());
    }
    Ok(())
}

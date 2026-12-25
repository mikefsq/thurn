//! Edits coalesce for up to five seconds. Serialization and disk I/O run
//! outside GTK. Only the editor that owns a checkpoint may retire it.
use super::*;
#[cfg(test)]
use thurn_mail::send::EditorCopy;

pub(super) use thurn_app::outgoing::recovery::{self, Autosave};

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
        recovery::schedule(Rc::downgrade(self), |c| &c.recovery,
            |c| c.state.get() == SendState::Editing, Self::checkpoint);
    }

    fn addresses(&self) -> [&gtk::Entry; 4] {
        [&self.to, &self.cc, &self.bcc, &self.reply_to]
    }

    pub(super) fn checkpoint(self: &Rc<Self>, force: bool) {
        let Some(g) = self.gui.upgrade() else { return };
        let c = self.clone();
        self.recovery.checkpoint(g.paths.clone(), force, || self.modified(),
            || (self.collect(), self.addresses().map(|e| e.text().to_string())),
            move |result| match result {
                Ok(true) if c.state.get() == SendState::Queued => c.checkpoint(true),
                Err(error) => c.say(&error, true),
                Ok(_) => {}
            });
    }

    pub(super) fn clear_recovery(&self) {
        if let Some(g) = self.gui.upgrade() && let Err(error) = self.recovery.close(&g.paths) {
            g.set_status(&error, true);
        }
    }
    pub(crate) fn offer_recovery(g: &Rc<Gui>) {
        let g = g.clone();
        glib::spawn_future_local(async move {
            recovery::review(&g, || !g.quitting.get(), async |q| {
                gtk::AlertDialog::builder().message(q.title).detail(q.detail).buttons(q.buttons)
                    .default_button(q.default as i32).cancel_button(0).build()
                    .choose_future(Some(&g.window)).await == Ok(1)
            }, |copy, draft, fields| {
                let c = Self::open(&g, draft, None, None);
                if let Some(fields) = fields {
                    for (entry, text) in c.addresses().into_iter().zip(fields) {
                        entry.set_text(&text);
                    }
                }
                c.recovery.restore(copy);
                c.pristine.replace("recovered".into());
                c.say("Recovered locally. Check Sent before sending another copy.", false);
            }).await;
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
        wait(|| c.recovery.has_copy());
        c.editor.view.buffer().set_text("Final edit");
        c.send();
        assert_eq!(c.state.get(), SendState::Queued);
        wait(|| !c.recovery.writing());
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
    let paths = thurn_base::Paths::discover()?;
    let cfg = thurn_app::config::Config::load(&paths.config_file)?;
    let mut pending = EditorCopy::pending(&paths)?;
    assert_eq!(pending.len(), 1);
    let mut copy = pending.pop().unwrap();
    let (draft, fields) = copy.open(&paths, &cfg)?;
    assert_eq!(fields.unwrap()[0], "receiver@example.org");
    assert_eq!(draft.body.trim(), "Final edit");
    assert_eq!(draft.subject, "Recovery test");
    assert!(draft.send_at.is_none());
    assert!(
        thurn_store::store::Store::open(&paths)?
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

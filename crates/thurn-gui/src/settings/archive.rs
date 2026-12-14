use super::Settings;
use gtk::prelude::*;
use gtk::{gio, glib};
use std::{cell::RefCell, collections::HashMap, rc::Rc};
use thurn_core::store::verify::Verified;

// Keep completed checks while navigating between accounts. Only the visible
// row needs widgets. The final handoff rechecks the proof with sync stopped.
#[derive(Default)]
pub(super) struct Verifications {
    checks: RefCell<HashMap<String, Rc<Verified>>>,
    current: RefCell<Option<Row>>,
}

struct Row {
    key: String,
    convert: gtk::Button,
    summary: gtk::Label,
}

impl Verifications {
    pub(super) fn clear(&self) {
        self.checks.borrow_mut().clear();
        self.refresh();
    }

    fn reset(&self, key: &str) {
        self.checks.borrow_mut().remove(key);
        self.refresh();
    }

    fn record(&self, key: &str, verified: Verified) {
        self.checks
            .borrow_mut()
            .insert(key.into(), Rc::new(verified));
        self.refresh();
    }

    fn get(&self, key: &str) -> Option<Rc<Verified>> {
        self.checks.borrow().get(key).cloned()
    }

    fn refresh(&self) {
        let row = self.current.borrow();
        let Some(row) = row.as_ref() else { return };
        let check = self.get(&row.key);
        row.convert.set_sensitive(check.is_some());
        row.summary.set_visible(check.is_some());
        if let Some(v) = check {
            row.summary.set_text(&format!(
                "Verified {} messages in {} folders.",
                v.messages, v.folders
            ));
        }
    }

    fn attach(&self, grid: &gtk::Grid, key: &str, ready: bool) -> (gtk::Button, gtk::Button) {
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        buttons.set_halign(gtk::Align::Start);
        let verify = gtk::Button::with_label("Verify Mail for Archiving…");
        verify.set_tooltip_text(Some(
            "Check every message and attachment in the local Maildir.",
        ));
        let convert = gtk::Button::with_label("Convert to Local Archive…");
        convert.set_tooltip_text(Some(
            "Verify mail first, then convert this Maildir to a local archive.",
        ));
        buttons.append(&verify);
        buttons.append(&convert);
        let summary = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .css_classes(["dim", "caption"])
            .build();
        grid.attach(&buttons, 1, 6, 1, 1);
        grid.attach(&summary, 1, 7, 1, 1);
        self.current.replace(Some(Row {
            key: key.into(),
            convert: convert.clone(),
            summary,
        }));
        if !ready {
            self.reset(key);
            verify.set_sensitive(false);
            verify.set_tooltip_text(Some(
                "Wait for the storage change to finish before verifying.",
            ));
        }
        self.refresh();
        (verify, convert)
    }
}

impl Settings {
    pub(super) fn archive_row(self: &Rc<Self>, grid: &gtk::Grid, name: &str, ready: bool) {
        let (verify, convert) = self.archives.attach(grid, name, ready);
        let weak = Rc::downgrade(self);
        let key = name.to_owned();
        verify.connect_clicked(move |_| {
            if let Some(s) = weak.upgrade() {
                s.verify_mail(&key);
            }
        });
        let weak = Rc::downgrade(self);
        let key = name.to_owned();
        convert.connect_clicked(move |_| {
            if let Some(s) = weak.upgrade() {
                s.confirm_archive(&key);
            }
        });
    }

    fn confirm_archive(self: &Rc<Self>, key: &str) {
        let Some(v) = self.archives.get(key) else {
            return;
        };
        let ask = gtk::AlertDialog::builder()
            .message(format!("Convert “{}” to a local archive?", v.archive_name))
            .detail(format!("The local Maildir will replace this account. Thurn will stop syncing it, delete its saved sign-ins and keep {} verified messages. Nothing on the server will change. On the next screen, choose the folder name and what else to keep.", v.messages))
            .buttons(["Cancel", "Continue"]).cancel_button(0).default_button(0).build();
        let weak = Rc::downgrade(self);
        ask.choose(Some(&self.window), gio::Cancellable::NONE, move |res| {
            if matches!(res, Ok(1))
                && let Some(s) = weak.upgrade()
            {
                let Some(gui) = s.gui.upgrade() else { return };
                let weak = s.gui.clone();
                let dialog = archive_options(&s.window, v, gui.paths.clone(), move |request| {
                    if let Some(g) = weak.upgrade() {
                        g.archive_request.replace(Some(request));
                        g.restart();
                    }
                });
                dialog.present();
            }
        });
    }

    fn verify_mail(self: &Rc<Self>, key: &str) {
        let Some(gui) = self.gui.upgrade() else {
            return;
        };
        self.archives.reset(key);
        let dialog = gtk::Window::builder()
            .title("Verify Mail for Archiving")
            .modal(true)
            .transient_for(&self.window)
            .destroy_with_parent(true)
            .default_width(440)
            .build();
        let panel = gtk::Box::new(gtk::Orientation::Vertical, 12);
        panel.set_margin_top(18);
        panel.set_margin_bottom(18);
        panel.set_margin_start(18);
        panel.set_margin_end(18);
        let status = gtk::Label::new(Some("Checking the last sync and local Maildir…"));
        status.set_wrap(true);
        let progress = gtk::ProgressBar::new();
        let cancel = gtk::Button::with_label("Cancel");
        cancel.set_halign(gtk::Align::End);
        panel.append(&status);
        panel.append(&progress);
        panel.append(&cancel);
        dialog.set_child(Some(&panel));
        let d = dialog.downgrade();
        cancel.connect_clicked(move |_| {
            if let Some(d) = d.upgrade() {
                d.close();
            }
        });
        dialog.present();

        let paths = gui.paths.clone();
        let account = key.to_owned();
        let key = account.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let (finished, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut last = std::time::Instant::now();
            let check = thurn_core::store::verify::verify(&paths, &key, |done, total| {
                if done != 0 && last.elapsed() < std::time::Duration::from_millis(100) {
                    return true;
                }
                last = std::time::Instant::now();
                tx.send((done, total)).is_ok()
            });
            let _ = finished.send(check);
        });
        let weak = Rc::downgrade(self);
        glib::timeout_add_local(std::time::Duration::from_millis(120), move || {
            let Some(s) = weak
                .upgrade()
                .filter(|s| s.window.is_visible() && dialog.is_visible())
            else {
                return glib::ControlFlow::Break;
            };
            if let Some((done, total)) = rx.try_iter().last() {
                status.set_text(&format!("Checked {done} of {total} messages"));
                progress.set_fraction((done as f64 / total as f64).min(1.0));
            }
            let checked = match result.try_recv() {
                Err(std::sync::mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
                Err(_) => Err(anyhow::anyhow!("Verification was interrupted.")),
                Ok(r) => r,
            };
            dialog.close();
            match checked {
                Err(e) => gtk::AlertDialog::builder()
                    .message("Mail is not ready to archive")
                    .detail(format!("{e:#}"))
                    .build()
                    .show(Some(&s.window)),
                Ok(v) => s.archives.record(&account, v),
            }
            glib::ControlFlow::Break
        });
    }
}

fn archive_options(
    parent: &gtk::Window,
    verified: Rc<Verified>,
    paths: thurn_core::Paths,
    finish: impl Fn(thurn_core::store::verify::Request) + 'static,
) -> gtk::Window {
    let dialog = gtk::Window::builder()
        .title("Convert to Local Archive")
        .transient_for(parent)
        .modal(true)
        .destroy_with_parent(true)
        .default_width(465)
        .build();
    let panel = gtk::Box::new(gtk::Orientation::Vertical, 10);
    panel.set_margin_top(18);
    panel.set_margin_bottom(18);
    panel.set_margin_start(18);
    panel.set_margin_end(18);
    dialog.set_child(Some(&panel));

    let label = |text: &str| {
        gtk::Label::builder()
            .label(text)
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .max_width_chars(52)
            .build()
    };
    let heading = label(&verified.archive_name);
    heading.add_css_class("heading");
    panel.append(&heading);
    let folder = gtk::Entry::builder()
        .text(verified.folder_name())
        .hexpand(true)
        .build();
    let folder_label = label("Maildir folder name");
    folder_label.set_mnemonic_widget(Some(&folder));
    panel.append(&folder_label);
    panel.append(&folder);
    let parent_path = verified
        .maildir
        .parent()
        .unwrap_or(&verified.maildir)
        .display();
    let location = label(&format!("In {parent_path}"));
    location.add_css_class("dim");
    panel.append(&location);
    panel.append(&gtk::Separator::new(gtk::Orientation::Horizontal));

    let choice = |label: &str, count: Option<u32>| {
        let title = match count {
            Some(0) => label.to_owned(),
            Some(n) => format!("{label} ({n})"),
            None => format!("{label} (sync disabled)"),
        };
        let check = gtk::CheckButton::with_label(&title);
        check.set_active(count.is_some());
        check.set_sensitive(count.is_some());
        panel.append(&check);
        check
    };
    let calendars = choice("Convert calendars", verified.calendars);
    let contacts = choice("Convert address books", verified.books);
    panel.append(&label("Thurn will sync the selected calendars and address books once more before making local copies. If a sync fails, Thurn will keep the online account. Server-only attachments stay on the server."));
    panel.append(&label("Thurn will restart. Unsaved settings will be lost."));
    let error = label("");
    error.add_css_class("error");
    error.set_visible(false);
    panel.append(&error);
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    actions.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Cancel");
    let ok = gtk::Button::with_label("OK");
    ok.add_css_class("suggested-action");
    actions.append(&cancel);
    actions.append(&ok);
    panel.append(&actions);
    let win = dialog.downgrade();
    cancel.connect_clicked(move |_| {
        if let Some(w) = win.upgrade() {
            w.close();
        }
    });
    let esc = gtk::ShortcutController::new();
    esc.add_shortcut(gtk::Shortcut::new(
        gtk::ShortcutTrigger::parse_string("Escape"),
        Some(gtk::NamedAction::new("window.close")),
    ));
    dialog.add_controller(esc);
    let win = dialog.downgrade();
    ok.connect_clicked(move |_| {
        let Some(w) = win.upgrade() else { return };
        match verified.renamed_request(
            &paths,
            &folder.text(),
            calendars.is_active(),
            contacts.is_active(),
        ) {
            Ok(request) => {
                w.close();
                finish(request);
            }
            Err(e) => {
                error.set_text(&format!("{e:#}"));
                error.set_visible(true);
                folder.grab_focus();
            }
        }
    });
    dialog
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a GTK display"]
    fn conversion_follows_verification_for_this_account_only() {
        gtk::init().unwrap();
        let checks = Verifications::default();
        let grid = gtk::Grid::new();
        let (verify, convert) = checks.attach(&grid, "a", true);
        let row = verify.parent().unwrap().downcast::<gtk::Box>().unwrap();
        assert_eq!(row.orientation(), gtk::Orientation::Horizontal);
        assert_eq!(verify.next_sibling().unwrap(), convert);
        assert!(verify.is_visible() && convert.is_visible());
        assert!(verify.is_sensitive() && !convert.is_sensitive());
        let result = || Verified {
            messages: 300,
            folders: 5,
            archive_name: "A".into(),
            maildir: "/tmp/example".into(),
            calendars: Some(1),
            books: Some(0),
            proof: "a:proof".into(),
        };
        let parent = gtk::Window::new();
        let submitted = Rc::new(std::cell::Cell::new(false));
        for accept in [false, true] {
            let submitted2 = submitted.clone();
            let paths = thurn_core::Paths {
                config_file: "/tmp/unused-config".into(),
                data_dir: "/tmp/unused-data".into(),
            };
            let dlg = archive_options(&parent, Rc::new(result()), paths, move |_| {
                submitted2.set(true)
            });
            let panel = dlg.child().unwrap();
            let mut choices = Vec::new();
            let mut child = panel.first_child();
            let mut folder = None;
            while let Some(widget) = child {
                child = widget.next_sibling();
                if let Some(check) = widget.downcast_ref::<gtk::CheckButton>() {
                    choices.push(check.clone());
                }
                if let Some(entry) = widget.downcast_ref::<gtk::Entry>() {
                    folder = Some(entry.clone());
                }
            }
            assert_eq!(choices.len(), 2);
            assert!(choices.iter().all(|c| c.is_active() && c.is_sensitive()));
            choices[0].set_active(false);
            assert!(choices[1].is_active());
            let folder = folder.unwrap();
            assert_eq!(folder.text(), "example");
            let buttons = panel.last_child().unwrap();
            let cancel = buttons
                .first_child()
                .unwrap()
                .downcast::<gtk::Button>()
                .unwrap();
            let ok = buttons
                .last_child()
                .unwrap()
                .downcast::<gtk::Button>()
                .unwrap();
            assert_eq!(cancel.label().as_deref(), Some("Cancel"));
            assert_eq!(ok.label().as_deref(), Some("OK"));
            folder.set_text("../bad");
            ok.emit_clicked();
            assert!(!submitted.get());
            folder.set_text("example");
            if accept {
                ok.emit_clicked();
            } else {
                cancel.emit_clicked();
            }
            assert_eq!(submitted.get(), accept);
        }
        checks.record("a", result());
        assert!(convert.is_sensitive());
        let other = gtk::Grid::new();
        assert!(!checks.attach(&other, "b", true).1.is_sensitive());
        let again = gtk::Grid::new();
        let (_, convert) = checks.attach(&again, "a", true);
        assert!(convert.is_sensitive());
        checks.reset("a");
        assert!(!convert.is_sensitive());
        checks.record("a", result());
        checks.clear();
        assert!(!convert.is_sensitive());
        checks.record("a", result());
        let (verify, convert) = checks.attach(&gtk::Grid::new(), "a", false);
        assert!(!verify.is_sensitive() && !convert.is_sensitive());
    }
}

use super::*;
use thurn_app::outgoing::attachments;
pub(super) type Picker = std::rc::Weak<Compose>;

pub(super) fn upload_button(panel: &Panel, account: &thurn_mail::sharing::Settings) -> gtk::Button {
    let b = gtk::Button::with_label("Upload Files…");
    b.set_tooltip_text(Some(
        "Store files privately without creating download links",
    ));
    let (p, id, target) = (panel.clone(), account.id.clone(), account.target());
    b.connect_clicked(move |_| {
        let (Some(w), Some(g)) = (p.parent.upgrade(), p.gui.upgrade()) else { return };
        let (p, id, paths, target) = (p.clone(), id.clone(), g.paths.clone(), target.clone());
        glib::spawn_future_local(async move {
            let dialog = gtk::FileDialog::builder()
                .title("Upload Private Files").accept_label("Upload").modal(true).build();
            let Ok(items) = dialog.open_multiple_future(Some(&w)).await else { return };
            let files: Vec<_> = (0..items.n_items())
                .filter_map(|i| items.item(i).and_downcast::<gio::File>()?.path()).collect();
            if files.len() != items.n_items() as usize {
                return p.say("Choose local files.", true);
            }
            w.set_sensitive(false);
            w.set_deletable(false);
            p.say("Checking for duplicates and uploading private files…", false);
            let r = work(move || {
                thurn_app::stored_files::upload(&paths, &id, &target, &files)
            }).await;
            w.set_sensitive(true);
            w.set_deletable(true);
            match r {
                Ok(s) => p.say(&s, false),
                Err(e) => p.say(&format!("Upload stopped. {e:#}"), true),
            }
            p.reload();
        });
    });
    b
}

pub(super) fn share_controls(
    panel: &Panel,
    actions: &gtk::Box,
    rows: &Rows,
    accounts: &Accounts,
    id: &str,
    picker: Option<Picker>,
) {
    let Some(gui) = panel.gui.upgrade() else {
        return;
    };
    let cfg = gui.cfg();
    let senders = attachments::senders(&cfg, accounts, id);
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    actions.append(&bar);
    let labels: Vec<_> = senders.iter().map(|s| cfg.account_label(s)).collect();
    let from = gtk::DropDown::from_strings(&labels);
    if picker.is_none() {
        if senders.is_empty() {
            bar.append(&gtk::Label::new(Some(
                "Choose this storage account in a sender’s File Sharing settings to compose mail.",
            )));
            return;
        }
        bar.append(&gtk::Label::new(Some("From")));
        bar.append(&from);
    }
    let add = gtk::Button::with_label(if picker.is_some() {
        "Include Selected Files"
    } else {
        "Share in New Message…"
    });
    add.add_css_class("suggested-action");
    bar.append(&add);
    let Ok(account) = accounts.find(id) else { return };
    let target = account.target();
    let (p, rows, id) = (panel.clone(), rows.clone(), id.to_owned());
    add.connect_clicked(move |_| {
        let (Some(w), Some(gui)) = (p.parent.upgrade(), p.gui.upgrade()) else {
            return;
        };
        let selected: Vec<_> = rows
            .borrow()
            .iter()
            .filter(|(c, _)| c.is_active())
            .map(|(_, o)| o.clone())
            .collect();
        if selected.is_empty() {
            return p.say("Select a file first.", false);
        }
        let revoked = match attachments::confirm_reissue(selected.iter()) {
            Ok(revoked) => revoked,
            Err(e) => return p.say(&e.to_string(), true),
        };
        let composer = picker.as_ref().and_then(|c| c.upgrade());
        let mail = if let Some(c) = &composer {
            c.sharing_sender()
        } else if picker.is_none() {
            let Some(s) = senders.get(from.selected() as usize) else {
                return;
            };
            s.clone()
        } else {
            return;
        };
        let (id, p, target) = (id.clone(), p.clone(), target.clone());
        glib::spawn_future_local(async move {
            if revoked {
                let dlg = gtk::AlertDialog::builder()
                    .message("Share revoked files again?")
                    .detail(
                        "Including these files will create new links. Previously revoked URLs will stay invalid.",
                    )
                    .buttons(["Cancel", "Include Files"])
                    .cancel_button(0)
                    .default_button(0)
                    .build();
                if !matches!(dlg.choose_future(Some(&w)).await, Ok(1)) {
                    return;
                }
            }
            w.set_sensitive(false);
            w.set_deletable(false);
            p.say("Preparing shared links…", false);
            let result = attachments::include_selection(&gui, &mail, &id, &target, selected).await;
            w.set_sensitive(true);
            w.set_deletable(true);
            let attach = || -> anyhow::Result<()> {
                let files = result?;
                if let Some(c) = composer {
                    c.include_stored(&mail, files)?;
                } else {
                    let mut d = thurn_mail::compose::Draft::new(&gui.cfg(), &mail)?;
                    d.shared = files;
                    Compose::open(&gui, d, None, None);
                }
                Ok(())
            };
            match attach() {
                Ok(()) => w.close(),
                Err(e) => {
                    p.say(&format!("{e:#}"), true);
                    p.reload();
                }
            }
        });
    });
}

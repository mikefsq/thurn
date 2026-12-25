//! File sharing is opt-in, independent of the selected mail provider.
use crate::Gui;
use gtk::{gio, glib, prelude::*};
use std::rc::Rc;
use thurn_base::Paths;
use thurn_mail::sharing::{Link, Settings};

mod forms;
pub(crate) use forms::{Form, RuleForm};
mod manage;
pub(crate) use manage::{manage, open_stored_files, pick};
use thurn_mail::sharing::{Accounts, Mode, Object, Rule, State};
async fn work<T: Send + 'static>(
    f: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    gio::spawn_blocking(f)
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("Storage operation interrupted")))
}
pub(super) fn show_links(gui: &Rc<Gui>, container: &gtk::Box, links: Vec<Link>) {
    container.set_visible(!links.is_empty());
    if links.is_empty() {
        return;
    }
    let list = gtk::Box::new(gtk::Orientation::Vertical, 3);
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .max_content_height(150)
        .propagate_natural_height(true)
        .child(&list)
        .build();
    container.append(&scroller);
    for link in links {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.set_margin_start(12);
        row.set_margin_end(12);
        let name = gtk::Label::builder()
            .label(format!(
                "{} · {} · {}",
                link.name,
                link.size_label,
                link.host()
            ))
            .hexpand(true)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .build();
        name.set_tooltip_text(Some(&format!(
            "{}\n{}\nSHA-256: {}",
            link.name,
            link.host(),
            link.sha256
        )));
        let button = gtk::Button::with_label("Save & Verify…");
        button.set_sensitive(link.downloadable());
        row.append(&name);
        row.append(&button);
        list.append(&row);
        if link.sent {
            let status = gtk::Label::builder()
                .max_width_chars(28)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .build();
            status.set_label(if link.storage().is_none() {
                "Storage unavailable"
            } else if link.legacy {
                "Legacy link"
            } else {
                &link.expiry
            });
            status.connect_label_notify(|l| l.set_tooltip_text(Some(&l.label())));
            row.append(&status);
            manage::sent_menu(gui, &row, &link, &status);
        }
        let weak = Rc::downgrade(gui);
        button.connect_clicked(move |b| {
            let (Some(g), Some(parent)) = (weak.upgrade(), b.root().and_downcast::<gtk::Window>())
            else {
                return;
            };
            let link = link.clone();
            let button = b.downgrade();
            glib::spawn_future_local(async move {
                let dialog = gtk::FileDialog::builder()
                    .title(format!("Download from {}", link.host()))
                    .initial_name(&link.name)
                    .modal(true)
                    .build();
                let Ok(file) = dialog.save_future(Some(&parent)).await else {
                    return;
                };
                let Some(path) = file.path() else {
                    return g.set_status("Choose a local file", true);
                };
                let (paths, cfg) = (g.paths.clone(), g.cfg());
                if let Some(b) = button.upgrade() {
                    b.set_sensitive(false);
                }
                g.set_status("Downloading and checking SHA-256…", false);
                let result = gio::spawn_blocking(move || {
                    thurn_app::stored_files::Source::Mail(link).download(&paths, &cfg, &path)
                })
                .await;
                if let Some(b) = button.upgrade() {
                    b.set_sensitive(true);
                }
                match result {
                    Ok(Ok(None)) => g.set_status("Saved. SHA-256 matches the email.", false),
                    Ok(Ok(Some(warning))) => g.set_status(warning, true),
                    Ok(Err(e)) => g.set_status(&format!("{e:#}"), true),
                    Err(_) => g.set_status("Download stopped", true),
                }
            });
        });
    }
}

pub(super) fn forward(
    gui: &Rc<Gui>,
    mut d: thurn_mail::compose::Draft,
    original: thurn_mail::compose::OriginalMessage,
    links: Vec<Link>,
) {
    use crate::compose::Compose;
    if links.is_empty() {
        Compose::respond(gui, d, original, None);
        return;
    }
    let (g, paths, mail) = (gui.clone(), gui.paths.clone(), d.account.clone());
    gui.set_status("Checking shared files…", false);
    glib::spawn_future_local(async move {
        let result = work(move || {
            thurn_app::outgoing::attachments::forward(&paths, &mail, links)
        })
        .await;
        g.set_status("", false);
        let (question, detail, buttons) = match &result {
            Ok((_, summary)) => (
                "Include shared files?",
                format!(
                    "{summary}\n\nActive links keep their expiration. Include creates new links for expired or revoked files."
                ),
                vec!["Cancel", "Forward Without Files", "Include Files"],
            ),
            Err(e) => (
                "Cannot include shared files",
                format!("{e:#}\n\nYou can forward the message without its shared files."),
                vec!["Cancel", "Forward Without Files"],
            ),
        };
        let dialog = gtk::AlertDialog::builder()
            .message(question)
            .detail(detail)
            .buttons(buttons)
            .cancel_button(0)
            .default_button(0)
            .build();
        match dialog.choose_future(Some(&g.window)).await {
            Ok(2) => {
                if let Ok((files, _)) = result {
                    let (paths, mail) = (g.paths.clone(), d.account.clone());
                    g.set_status("Preparing shared links…", false);
                    let result = work(move || thurn_app::outgoing::attachments::include_forward(&paths, &mail, files)).await;
                    match result {
                        Ok(files) => { d.shared = files; g.set_status("", false); }
                        Err(e) => return g.set_status(&format!("{e:#}"), true),
                    }
                }
            }
            Ok(1) => {}
            _ => return,
        }
        Compose::respond(&g, d, original, None);
    });
}

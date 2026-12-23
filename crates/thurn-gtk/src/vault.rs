//! Gate account recovery and sync on unlocking the profile's credential store.
use gtk::{gio, prelude::*};
use thurn_auth::secrets;
use thurn_base::Paths;

pub async fn prepare(app: &gtk::Application) -> anyhow::Result<bool> {
    let paths = Paths::discover()?;
    let create = !secrets::has_vault(&paths)?;
    // A separate THURN_HOME with desktop access disabled may be running
    // unattended. An explicit 'account vault' still enables it there.
    if create
        && (!secrets::enabled()
            || gio::spawn_blocking(secrets::available)
                .await
                .unwrap_or(false))
    {
        return Ok(true);
    }

    prompt(app, paths, create).await
}

async fn prompt(app: &gtk::Application, paths: Paths, create: bool) -> anyhow::Result<bool> {
    let title = if create {
        "Create a credential vault"
    } else {
        "Unlock Thurn"
    };
    let dialog = gtk::Window::builder()
        .application(app)
        .title(title)
        .modal(true)
        .resizable(false)
        .build();
    let panel = crate::dialogs::dialog_panel();
    dialog.set_child(Some(&panel));
    let description = if create {
        "The system keyring is unavailable. A master password can protect saved passwords and sign-in tokens on this device. You’ll need it each time Thurn starts.\n\nExisting keyring entries stay there. You may need to sign in again. If the keyring is temporarily unavailable, skip setup and unlock it."
    } else {
        "Enter your master password to unlock saved sign-ins on this device."
    };
    panel.append(
        &gtk::Label::builder()
            .label(description)
            .xalign(0.0)
            .wrap(true)
            .max_width_chars(47)
            .build(),
    );
    let field = |text: &str| {
        let entry = gtk::PasswordEntry::builder()
            .show_peek_icon(true)
            .hexpand(true)
            .build();
        let label = gtk::Label::builder().label(text).xalign(0.).build();
        label.set_mnemonic_widget(Some(&entry));
        panel.append(&label);
        panel.append(&entry);
        entry
    };
    let password = field(if create {
        "Master password (12 or more characters)"
    } else {
        "Master password"
    });
    let confirm = if create {
        field("Repeat master password")
    } else {
        gtk::PasswordEntry::new()
    };
    let status = gtk::Label::builder()
        .accessible_role(gtk::AccessibleRole::Status)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .max_width_chars(47)
        .xalign(0.0)
        .build();
    panel.append(&status);
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    buttons.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label(if create { "Skip for Now" } else { "Quit" });
    let submit = gtk::Button::with_label(if create { "Create Vault" } else { "Unlock" });
    submit.add_css_class("suggested-action");
    buttons.append(&cancel);
    buttons.append(&submit);
    panel.append(&buttons);
    dialog.set_default_widget(Some(&submit));

    // Reuse the same window across unsuccessful attempts.
    let pending = std::rc::Rc::new(std::cell::Cell::new(
        None::<gio::GioFutureResult<gtk::ResponseType>>,
    ));
    for (button, response) in [
        (&cancel, gtk::ResponseType::Cancel),
        (&submit, gtk::ResponseType::Accept),
    ] {
        let pending = pending.clone();
        button.connect_clicked(move |_| {
            if let Some(reply) = pending.take() {
                reply.resolve(response);
            }
        });
    }
    let closing = pending.clone();
    dialog.connect_close_request(move |_| {
        if let Some(reply) = closing.take() {
            reply.resolve(gtk::ResponseType::Close);
        }
        gtk::glib::Propagation::Stop
    });
    password.set_activates_default(!create);
    confirm.set_activates_default(true);
    if create {
        let confirm = confirm.clone();
        password.connect_activate(move |_| {
            confirm.grab_focus();
        });
    }
    password.grab_focus();
    let proceed = loop {
        let pending = pending.clone();
        let response = gio::GioFuture::new(&dialog, move |window, _, reply| {
            pending.set(Some(reply));
            window.present();
        })
        .await;
        if response != gtk::ResponseType::Accept {
            break create && response == gtk::ResponseType::Cancel;
        }
        let secret = secrets::MasterPassword::new(password.text().to_string());
        if create && secret.as_str() != confirm.text().as_str() {
            confirm.set_text("");
            crate::dialogs::show_status(
                &status,
                "The passwords don’t match. Repeat the master password.",
                true,
            );
            confirm.grab_focus();
            continue;
        }
        submit.grab_focus();
        password.set_text("");
        confirm.set_text("");
        dialog.set_sensitive(false);
        dialog.set_deletable(false);
        status.remove_css_class("error");
        status.set_label(if create {
            "Creating vault…"
        } else {
            "Unlocking…"
        });
        let paths = paths.clone();
        let result = gio::spawn_blocking(move || secrets::open_vault(&paths, secret, create))
            .await
            .map_err(|_| anyhow::anyhow!("Credential store interrupted"))?;
        match result {
            Ok(()) => break true,
            Err(e) => {
                dialog.set_sensitive(true);
                dialog.set_deletable(true);
                crate::dialogs::show_status(&status, &format!("{e:#}"), true);
                password.grab_focus();
            }
        }
    };
    password.set_text("");
    confirm.set_text("");
    dialog.destroy();
    Ok(proceed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gtk::glib;

    // Run twice in separate processes with the same disposable profile.
    #[test]
    #[ignore = "requires GTK and a temporary THURN_HOME"]
    fn prompt_retries_and_unlocks() -> anyhow::Result<()> {
        let home = std::path::PathBuf::from(std::env::var("THURN_HOME")?);
        let paths = Paths::discover()?;
        assert_eq!(paths.config_file, home.join("config.toml"));
        let create = !secrets::has_vault(&paths)?;
        assert!(!paths.config_file.exists());
        gtk::init()?;
        let app = gtk::Application::builder()
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE)?;
        let context = glib::MainContext::default();
        context.block_on(async {
            let a = app.clone();
            let job = context.spawn_local(async move { prompt(&a, paths, create).await });
            glib::timeout_future(std::time::Duration::from_millis(100)).await;
            let window = app.windows().pop().unwrap();
            let fields = window.child().unwrap().observe_children();
            let entries: Vec<_> = (0..fields.n_items())
                .filter_map(|i| fields.item(i)?.downcast::<gtk::PasswordEntry>().ok())
                .collect();
            assert_eq!(entries.len(), if create { 2 } else { 1 });
            let button = window
                .default_widget()
                .unwrap()
                .downcast::<gtk::Button>()
                .unwrap();
            entries[0].set_text("incorrect attempt");
            button.emit_clicked();
            let start = std::time::Instant::now();
            loop {
                assert!(
                    start.elapsed().as_secs() < 60,
                    "Vault prompt did not recover"
                );
                glib::timeout_future(std::time::Duration::from_millis(50)).await;
                if window.is_sensitive() {
                    break;
                }
            }
            assert!(!secrets::using_vault());
            let retry = &entries[usize::from(create)];
            let focus = gtk::prelude::GtkWindowExt::focus(&window).unwrap();
            assert!(focus == *retry || focus.is_ancestor(retry));
            assert!(
                crate::local_pim_test::find(window.upcast_ref(), &|l: &gtk::Label| l
                    .has_css_class("error"))
                .is_some()
            );
            for e in &entries {
                assert!(
                    crate::local_pim_test::find(window.upcast_ref(), &|l: &gtk::Label| l
                        .mnemonic_widget()
                        .as_ref()
                        == Some(e.upcast_ref()))
                    .is_some()
                );
            }
            for field in entries {
                field.set_text("temporary test password");
            }
            button.emit_clicked();
            assert!(job.await.unwrap()?);
            assert!(secrets::using_vault());
            Ok(())
        })
    }
}

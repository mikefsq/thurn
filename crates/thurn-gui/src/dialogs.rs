use super::*;

/// A small window asking for one line of text. `done` gets it on OK.
pub fn ask_text(parent: &gtk::Window, title: &str, label: &str, initial: &str, ok: &str, done: impl Fn(String) + 'static) {
    let dlg = gtk::Window::builder().title(title).transient_for(parent).modal(true).default_width(420).resizable(false).build();
    let b = gtk::Box::new(gtk::Orientation::Vertical, 8);
    b.set_margin_start(12);
    b.set_margin_end(12);
    b.set_margin_top(12);
    b.set_margin_bottom(12);
    b.append(&gtk::Label::builder().label(label).xalign(0.0).wrap(true).build());
    let entry = gtk::Entry::builder().text(initial).activates_default(true).build();
    b.append(&entry);
    let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    buttons.set_halign(gtk::Align::End);
    let cancel = gtk::Button::with_label("Cancel");
    let go = gtk::Button::with_label(ok);
    go.add_css_class("suggested-action");
    buttons.append(&cancel);
    buttons.append(&go);
    b.append(&buttons);
    dlg.set_child(Some(&b));
    dlg.set_default_widget(Some(&go));
    let d = dlg.clone();
    cancel.connect_clicked(move |_| d.close());
    let (d, e) = (dlg.clone(), entry.clone());
    let done = Rc::new(done);
    go.connect_clicked(move |_| {
        let t = e.text().trim().to_string();
        if !t.is_empty() {
            d.close();
            done(t);
        }
    });
    let keys = gtk::EventControllerKey::new();
    let d = dlg.clone();
    keys.connect_key_pressed(move |_, k, _, _| {
        if k == gdk::Key::Escape {
            d.close();
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    dlg.add_controller(keys);
    dlg.present();
    entry.grab_focus();
    entry.select_region(0, -1);
}

pub async fn confirm_unscanned(parent: &gtk::Window, name: &str, action: &str) -> bool {
    let proceed = format!("{action} Anyway");
    let dialog = gtk::AlertDialog::builder().message(format!("{action} {name}?"))
        .detail(thurn_core::filters::UNSCANNED_WARNING).buttons(["Cancel", &proceed])
        .cancel_button(0).default_button(0).modal(true).build();
    dialog.choose_future(Some(parent)).await == Ok(1)
}

/// Run the callback only after confirmation of an irreversible action.
pub fn confirm(parent: &gtk::Window, message: &str, detail: &str, yes: &str, done: impl FnOnce() + 'static) {
    let d = gtk::AlertDialog::builder().message(message).detail(detail).buttons(["Cancel", yes]).cancel_button(0).default_button(0).modal(true).build();
    d.choose(Some(parent), None::<&gio::Cancellable>, move |r| {
        if r == Ok(1) {
            done();
        }
    });
}

pub(crate) fn show_status(label: &gtk::Label, text: &str, error: bool) {
    label.set_text(text);
    if error { label.add_css_class("error"); } else { label.remove_css_class("error"); }
}

pub(crate) fn clear_box(b: &gtk::Box) {
    while let Some(child) = b.first_child() { b.remove(&child); }
}

pub(crate) fn attach_popover(pop: &gtk::Popover, parent: &impl IsA<gtk::Widget>, at: Option<&gdk::Rectangle>) {
    pop.set_parent(parent);
    pop.set_pointing_to(at);
    pop.connect_closed(|p| {
        let p = p.clone();
        glib::idle_add_local_once(move || if p.parent().is_some() { p.unparent(); });
    });
}

/// Share the same safe default for navigation, closing a window and Quit.
pub(crate) fn unsaved(parent: &gtk::Window, what: &str, done: impl FnOnce(Option<bool>) + 'static) {
    let dialog = gtk::AlertDialog::builder()
        .message(format!("Save changes to {what}?"))
        .buttons(["Keep Editing", "Discard Changes", "Save"])
        .cancel_button(0).default_button(0).build();
    dialog.choose(Some(parent), gio::Cancellable::NONE, move |r| match r {
        Ok(1) => done(Some(false)),
        Ok(2) => done(Some(true)),
        _ => done(None)
    });
}

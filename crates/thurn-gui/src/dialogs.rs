use super::*;

/// Bubble Escape so an open dropdown or an input method gets first refusal.
/// Closing through GTK preserves any pending-operation and unsaved-edit guards.
pub(crate) fn dismiss_on_escape(dialog: &gtk::Window) {
    let keys = gtk::EventControllerKey::new();
    let weak = dialog.downgrade();
    keys.connect_key_pressed(move |_, key, _, _| {
        if key == gdk::Key::Escape && let Some(window) = weak.upgrade() {
            window.close();
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    dialog.add_controller(keys);
}

pub(crate) fn require_text(entry: &gtk::Entry, action: &gtk::Button) {
    action.set_sensitive(!entry.text().trim().is_empty());
    let weak = action.downgrade();
    entry.connect_changed(move |e| {
        if let Some(button) = weak.upgrade() {
            button.set_sensitive(!e.text().trim().is_empty());
        }
    });
    entry.set_activates_default(true);
}

pub(crate) fn dialog_panel() -> gtk::Box {
    gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(12)
        .margin_start(16).margin_end(16).margin_top(16).margin_bottom(16).build()
}

/// A small window asking for one line of text. `done` gets it on OK.
pub fn ask_text(parent: &gtk::Window, title: &str, label: &str, initial: &str, ok: &str, done: impl Fn(String) + 'static) {
    let dlg = gtk::Window::builder().title(title).transient_for(parent).modal(true).default_width(420).resizable(false).build();
    let b = dialog_panel();
    let caption = gtk::Label::builder().label(label).xalign(0.0).wrap(true).max_width_chars(48)
        .wrap_mode(gtk::pango::WrapMode::WordChar).build();
    let entry = gtk::Entry::builder().text(initial).build();
    caption.set_mnemonic_widget(Some(&entry));
    b.append(&caption);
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
    require_text(&entry, &go);
    dlg.set_default_widget(Some(&go));
    let d = dlg.downgrade();
    cancel.connect_clicked(move |_| if let Some(d) = d.upgrade() { d.close(); });
    let (d, e) = (dlg.downgrade(), entry.downgrade());
    go.connect_clicked(move |_| {
        let (Some(d), Some(e)) = (d.upgrade(), e.upgrade()) else { return };
        let t = e.text().trim().to_string();
        if !t.is_empty() {
            d.close();
            done(t);
        }
    });
    dismiss_on_escape(&dlg);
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

#[test]
#[ignore = "requires isolated GTK"]
fn dialog_keyboard() {
    use crate::{live::tests::wait, local_pim_test::find};
    gtk::init().unwrap();
    let parent = gtk::Window::new();
    let opener = gtk::Button::with_label("New Folder");
    parent.set_child(Some(&opener));
    parent.present();
    wait(|| opener.is_mapped());
    opener.grab_focus();
    for dark in [false, true] {
        parent.settings().set_gtk_application_prefer_dark_theme(dark);
        ask_text(&parent, "New Folder", "Folder name", "", "Create", |_| panic!("unexpected submit"));
        let win = gtk::Window::list_toplevels().into_iter()
            .filter_map(|w| w.downcast::<gtk::Window>().ok())
            .find(|w| w.title().as_deref() == Some("New Folder")).unwrap();
        let field = find(win.upcast_ref(), &|_: &gtk::Entry| true).unwrap();
        wait(|| field.is_mapped() && field.width() > 0);
        assert!(find(win.upcast_ref(), &|l: &gtk::Label| l.mnemonic_widget().as_ref() == Some(field.upcast_ref())).is_some());
        let action = win.default_widget().unwrap();
        assert!(!action.is_sensitive());
        field.set_text("Work");
        assert!(action.is_sensitive());
        assert!(win.child_focus(gtk::DirectionType::TabForward));
        assert!(win.child_focus(gtk::DirectionType::TabBackward));
        assert!(gtk::prelude::GtkWindowExt::focus(&win).unwrap().is_ancestor(&field));
        let keys = win.observe_controllers().iter::<glib::Object>().flatten()
            .find_map(|c| c.downcast::<gtk::EventControllerKey>().ok()).unwrap();
        assert!(keys.emit_by_name::<bool>("key-pressed", &[&gdk::Key::Escape, &0u32, &gdk::ModifierType::empty()]));
        wait(|| !win.is_visible());
        assert_eq!(gtk::prelude::GtkWindowExt::focus(&parent).as_ref(), Some(opener.upcast_ref()));
    }
    parent.close();
}

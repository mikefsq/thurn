use super::*;

pub(super) fn shortcuts_window(parent: &gtk::ApplicationWindow) {
    let w = gtk::Window::builder().title("Keyboard Shortcuts — thurn").default_width(560).default_height(640).transient_for(parent).build();
    let b = gtk::Box::new(gtk::Orientation::Vertical, 6);
    margins(&b, 14);
    let grid = gtk::Grid::builder().row_spacing(3).column_spacing(18).build();
    let mut row = 0;
    for (title, keys) in SHORTCUTS {
        grid.attach(&gtk::Label::builder().label(*title).xalign(0.0).css_classes(["heading"]).margin_top(if row == 0 { 0 } else { 10 }).build(), 0, row, 2, 1);
        row += 1;
        for &(action, keys, what) in *keys {
            let k = shortcut_keys(keys).iter().map(|key| {
                if !action.is_empty() && let Some((key, mods)) = gtk::accelerator_parse(key) {
                    #[cfg(target_os = "macos")]
                    if mods.contains(gtk::gdk::ModifierType::META_MASK) {
                        return format!("⌘{}", gtk::accelerator_get_label(key, mods - gtk::gdk::ModifierType::META_MASK));
                    }
                    return gtk::accelerator_get_label(key, mods).to_string();
                }
                (*key).to_string()
            }).collect::<Vec<_>>().join(" / ");
            grid.attach(&gtk::Label::builder().label(&k).xalign(0.0).css_classes(["monospace"]).build(), 0, row, 1, 1);
            grid.attach(&gtk::Label::builder().label(what).xalign(0.0).build(), 1, row, 1, 1);
            row += 1;
        }
    }
    b.append(&grid);
    w.set_child(Some(&gtk::ScrolledWindow::builder().child(&b).build()));
    w.present();
}

pub(super) fn about(parent: &gtk::ApplicationWindow) {
    let dialog = gtk::AboutDialog::builder()
        .transient_for(parent)
        .modal(true)
        .program_name("Thurn")
        .version(thurn_core::build::VERSION)
        .system_information(format!(
            "Commit\t{}\nTag\t{}\nBranch\t{}\nBuilt\t{}",
            thurn_core::build::HASH,
            thurn_core::build::TAG,
            thurn_core::build::BRANCH,
            thurn_core::build::DATE
        ))
        .license_type(gtk::License::Gpl30)
        .build();
    // GtkAboutDialog supports one website. Keep its pages intact above a shared link footer.
    let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
    if let Some(pages) = dialog.child() {
        dialog.set_child(gtk::Widget::NONE);
        body.append(&pages);
    }
    body.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    let links = gtk::Label::builder().justify(gtk::Justification::Center)
        .margin_top(12).margin_bottom(12).margin_start(12).margin_end(12).build();
    links.set_markup(&format!(
        "<a href=\"https://www.6l6.us/thurn/\">Thurn Homepage</a>  ·  <a href=\"{}\">Source Code</a>\n\
         <a href=\"{}\">Privacy Statement</a>  ·  <a href=\"https://www.6l6.us/thurn/terms/\">Terms of Service</a>",
        env!("CARGO_PKG_REPOSITORY"), crate::PRIVACY_URL,
    ));
    body.append(&links);
    dialog.set_child(Some(&body));
    // The app bundle and uninstalled builds have no desktop icon theme entry.
    let svg = glib::Bytes::from_static(include_bytes!("../../../../packaging/dev.thurn.Mail.svg"));
    let stream = gio::MemoryInputStream::from_bytes(&svg);
    let size = 128 * parent.scale_factor();
    match gtk::gdk_pixbuf::Pixbuf::from_stream_at_scale(&stream, size, size, true, gio::Cancellable::NONE) {
        Ok(icon) => dialog.set_logo(Some(&gtk::gdk::Texture::for_pixbuf(&icon))),
        Err(_) => dialog.set_logo_icon_name(Some("dev.thurn.Mail")),
    }
    dialog.present();
}

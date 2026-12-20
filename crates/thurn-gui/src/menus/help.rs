use super::*;

pub(super) fn shortcuts_window(parent: &gtk::ApplicationWindow) {
    let w = gtk::Window::builder().title("Keyboard Shortcuts — thurn").default_width(560).default_height(640).transient_for(parent).build();
    let b = gtk::Box::new(gtk::Orientation::Vertical, 6);
    margins(&b, 14);
    let grid = gtk::Grid::builder().row_spacing(3).column_spacing(18).build();
    let search = gtk::SearchEntry::builder().placeholder_text("Search shortcuts by action or key").build();
    b.append(&search);
    let mut groups = vec![];
    let mut row = 0;
    for (title, keys) in SHORTCUTS {
        let heading = gtk::Label::builder().label(*title).xalign(0.0).css_classes(["heading"]).margin_top(if row == 0 { 0 } else { 10 }).build();
        grid.attach(&heading, 0, row, 2, 1);
        let mut lines = vec![];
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
            let key = gtk::Label::builder().label(&k).xalign(0.).css_classes(["monospace"]).build();
            let label = gtk::Label::builder().label(what).xalign(0.).wrap(true).build();
            grid.attach(&key, 0, row, 1, 1);
            grid.attach(&label, 1, row, 1, 1);
            lines.push((format!("{title} {what} {k} {}", keys.join(" ")).to_lowercase(), key, label));
            row += 1;
        }
        groups.push((heading, lines));
    }
    let none = gtk::Label::builder().label("No matching shortcuts").visible(false).build();
    let empty = none.clone();
    search.connect_search_changed(move |search| {
        let query = search.text().to_lowercase();
        let mut found = false;
        for (heading, lines) in &groups {
            let mut any = false;
            for (text, key, label) in lines {
                let show = query.split_whitespace().all(|q| text.contains(q));
                key.set_visible(show);
                label.set_visible(show);
                any |= show;
            }
            heading.set_visible(any);
            found |= any;
        }
        empty.set_visible(!found);
    });
    b.append(&none);
    b.append(&gtk::ScrolledWindow::builder().child(&grid).vexpand(true).build());
    w.set_child(Some(&b));
    w.present();
    search.grab_focus();
}

pub(super) fn about(gui: &Rc<Gui>) {
    let parent = &gui.window;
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
    let copy = crate::tools::copy_button(gui, None);
    copy.set_halign(gtk::Align::Center);
    copy.set_margin_bottom(12);
    body.append(&copy);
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

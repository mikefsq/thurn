use super::*;

impl Gui {
    /// Probe account servers sequentially and report progress per connection.
    pub(crate) fn connection_doctor(self: &Rc<Self>) {
        let window = gtk::Window::builder().title("Connection Doctor — thurn").default_width(820).default_height(480).transient_for(&self.window).build();
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::None);
        let status = gtk::Label::builder().xalign(0.0).hexpand(true).css_classes(["dim"]).build();
        let start = gtk::Button::with_label("Start");
        start.add_css_class("suggested-action");
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        bar.append(&status);
        let report = Rc::new(RefCell::new(crate::tools::DoctorReport::default()));
        bar.append(&crate::tools::copy_button(self, Some(report.clone())));
        bar.append(&start);
        let b = gtk::Box::new(gtk::Orientation::Vertical, 8);
        margins(&b, 10);
        b.append(&gtk::ScrolledWindow::builder().child(&list).vexpand(true).build());
        b.append(&bar);
        window.set_child(Some(&b));
        type Line = (gtk::Label, gtk::Label, gtk::Label, Option<gtk::Button>);
        let lines: Rc<RefCell<Vec<Line>>> = Default::default();
        let fill = {
            let report = report.clone();
            let (list, lines, status, w) = (list.clone(), lines.clone(), status.clone(), Rc::downgrade(self));
            move || {
                let Some(g) = w.upgrade() else { return Vec::new() };
                list.remove_all();
                let cfg = g.cfg();
                let plan = thurn_core::accounts::full_doctor_plan(&cfg, &g.paths);
                report.borrow_mut().reset(&plan);
                let mut v = vec![];
                for step in &plan {
                    let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
                    row.set_margin_top(4);
                    row.set_margin_bottom(4);
                    let mark = gtk::Label::builder().label("·").width_chars(2).valign(gtk::Align::Start).css_classes(["dim"]).build();
                    row.append(&mark);
                    let label = step.storage().map_or_else(|| cfg.account_label(&step.account), |s| &s.name);
                    row.append(&gtk::Label::builder().label(label).tooltip_text(label).width_chars(14).max_width_chars(20).xalign(0.0).valign(gtk::Align::Start).ellipsize(gtk::pango::EllipsizeMode::End).build());
                    let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
                    text.set_hexpand(true);
                    let what = gtk::Label::builder().label(&step.what).xalign(0.0).wrap(true).build();
                    let detail = gtk::Label::builder().label("Pending").xalign(0.0).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).selectable(true).css_classes(["dim", "caption"]).build();
                    text.append(&what);
                    text.append(&detail);
                    row.append(&text);
                    let edit = gtk::Button::with_label("Edit Settings");
                    edit.set_valign(gtk::Align::Start);
                    let (weak, key, storage) = (Rc::downgrade(&g), step.account.clone(), step.storage().is_some());
                    edit.connect_clicked(move |_| {
                        if let Some(g) = weak.upgrade() { settings::Settings::edit_connection(&g, key.clone(), storage); }
                    });
                    let sign_in = step.sign_in_account().map(|key| {
                        let b = gtk::Button::builder().label("Sign In…").visible(false).valign(gtk::Align::Start).build();
                        b.set_tooltip_text(Some(&format!("Sign in as {}", cfg.account_label(key))));
                        let (weak, key) = (Rc::downgrade(&g), key.to_owned());
                        b.connect_clicked(move |_| {
                            if let Some(g) = weak.upgrade() { settings::Settings::repair_connection(&g, key.clone(), true); }
                        });
                        row.append(&b);
                        b
                    });
                    row.append(&edit);
                    list.append(&row);
                    v.push((mark, what, detail, sign_in));
                }
                *lines.borrow_mut() = v;
                status.set_text(&if plan.is_empty() { "no accounts to check".to_string() } else { format!("{} checks ready", plan.len()) });
                plan
            }
        };
        start.set_sensitive(!fill().is_empty());
        enum Ev {
            Start(usize),
            Done(usize, thurn_core::accounts::Check, bool),
        }
        let w = Rc::downgrade(self);
        let window_weak = window.downgrade();
        start.connect_clicked(move |start2| {
            let Some(g) = w.upgrade() else { return };
            let plan = fill();
            if plan.is_empty() {
                return;
            }
            start2.set_sensitive(false);
            start2.set_label("Checking…");
            let paths = g.paths.clone();
            let (start3, status3, lines3) = (start2.clone(), status.clone(), lines.clone());
            let report = report.clone();
            let alive = window_weak.clone();
            let label = status3.clone();
            crate::jobs::run_streaming("doctor", 8, move |tx| {
                let (mut done, mut bad, mut skipped) = (0, 0, 0);
                for (i, step) in plan.iter().enumerate() {
                    if !step.skipped() && tx.send_blocking(Ev::Start(i)).is_err() { break; }
                    let c = thurn_core::send::block_on(step.run(&paths));
                    if step.skipped() { skipped += 1; } else { done += 1; }
                    if c.result.is_err() { bad += 1; }
                    if tx.send_blocking(Ev::Done(i, c, step.skipped())).is_err() { break; }
                }
                Ok((done, bad, skipped))
            }, move |ev| {
                if !alive.upgrade().is_some_and(|w| w.is_visible()) { return false; }
                match ev {
                    Ev::Start(i) => {
                        if let Some((mark, _, detail, _)) = lines3.borrow().get(i) {
                            mark.set_label("…");
                            detail.set_text("connecting…");
                            detail.remove_css_class("error");
                        }
                        status3.set_text(&format!("checking {} of {}…", i + 1, lines3.borrow().len()));
                    }
                    Ev::Done(i, c, skipped) => {
                        report.borrow_mut().finish(i, &c, skipped);
                        if let Some((mark, what, detail, sign_in)) = lines3.borrow().get(i) {
                            if skipped {
                                mark.set_label("–");
                                detail.set_text(&format!("Skipped · {}", c.result.unwrap_or_default()));
                                return true;
                            }
                            let ok = c.result.is_ok();
                            mark.set_label(if ok { "✓" } else { "✗" });
                            mark.remove_css_class("dim");
                            mark.add_css_class(if ok { "verified" } else { "error" });
                            what.set_text(&format!("{}  ·  {} ms", c.what, c.millis));
                            match &c.result {
                                Ok(t) => detail.set_text(t),
                                Err(e) => {
                                    if let Some(b) = sign_in { b.set_visible(crate::tools::diagnostics_auth_error(e)); }
                                    detail.set_text(e);
                                    detail.remove_css_class("dim");
                                }
                            }
                        }
                    }
                }
                true
            }, move |result| {
                start3.set_sensitive(true);
                start3.set_label(if matches!(result, Ok((_, 0, _))) { "Check Again" } else { "Retry" });
                label.set_text(&match result {
                    Ok((done, bad, skipped)) => format!("{} passed · {bad} failed · {skipped} skipped", done - bad),
                    Err(e) => e,
                });
            });
        });
        window.present();
    }
}

#[test]
#[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
fn storage_diagnosis_and_retry() -> anyhow::Result<()> {
    use crate::{live::tests::{test_mailboxes, wait}, local_pim_test::find};
    let (_app, gui, _db, _, _) = test_mailboxes()?;
    let file = gui.paths.data_dir.join("file-sharing.json");
    std::fs::write(&file, r#"{"storage":[{"name":"Test storage","enabled":true,"id":"d65c3a95-d61f-40b3-ab78-2a9c035fd849","bucket":"offline","access_key":"sample","endpoint":"https://unused.invalid"}],"rules":{}}"#)?;
    gui.connection_doctor();
    let window = gtk::Window::list_toplevels().into_iter().filter_map(|w| w.downcast::<gtk::Window>().ok())
        .find(|w| w.title().is_some_and(|s| s.starts_with("Connection Doctor"))).unwrap();
    let click = |label| crate::compose::find_button(window.upcast_ref(), label).unwrap().emit_clicked();
    let text = |value: &str| find(window.upcast_ref(), &|l: &gtk::Label| l.text().contains(value));
    click("Start");
    wait(|| text("3 failed · 2 skipped").is_some());
    let storage = text("Test storage").unwrap().ancestor(gtk::ListBoxRow::static_type()).unwrap();
    crate::compose::find_button(&storage, "Edit Settings").unwrap().emit_clicked();
    let settings = gtk::Window::list_toplevels().into_iter().filter_map(|w| w.downcast::<gtk::Window>().ok())
        .find(|w| w.title().is_some_and(|s| s.starts_with("Settings"))).unwrap();
    wait(|| settings.is_mapped());
    assert!(find(settings.upcast_ref(), &|e: &gtk::Entry| e.text() == "offline").is_some());
    settings.close();
    std::fs::remove_file(file)?;
    click("Retry");
    wait(|| text("2 failed · 2 skipped").is_some());
    assert!(text("Test storage").is_none());
    window.close();
    gui.window.close();
    Ok(())
}

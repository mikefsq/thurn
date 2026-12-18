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
        bar.append(&start);
        let b = gtk::Box::new(gtk::Orientation::Vertical, 8);
        margins(&b, 10);
        b.append(&gtk::ScrolledWindow::builder().child(&list).vexpand(true).build());
        b.append(&bar);
        window.set_child(Some(&b));
        type Line = (gtk::Label, gtk::Label, gtk::Label);
        let lines: Rc<RefCell<Vec<Line>>> = Default::default();
        let fill = {
            let (list, lines, status, w) = (list.clone(), lines.clone(), status.clone(), Rc::downgrade(self));
            move || -> usize {
                let Some(g) = w.upgrade() else { return 0 };
                list.remove_all();
                let cfg = thurn_core::config::Config::load(&g.paths.config_file).unwrap_or_else(|_| g.cfg().as_ref().clone());
                let plan = thurn_core::accounts::doctor_plan(&cfg);
                let mut v = vec![];
                for step in &plan {
                    let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
                    row.set_margin_top(4);
                    row.set_margin_bottom(4);
                    let mark = gtk::Label::builder().label("·").width_chars(2).valign(gtk::Align::Start).css_classes(["dim"]).build();
                    row.append(&mark);
                    row.append(&gtk::Label::builder().label(cfg.account_label(&step.account)).width_chars(14).xalign(0.0).valign(gtk::Align::Start).ellipsize(gtk::pango::EllipsizeMode::End).build());
                    let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
                    text.set_hexpand(true);
                    let what = gtk::Label::builder().label(&step.what).xalign(0.0).wrap(true).build();
                    let detail = gtk::Label::builder().label("Pending").xalign(0.0).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).selectable(true).css_classes(["dim", "caption"]).build();
                    text.append(&what);
                    text.append(&detail);
                    row.append(&text);
                    list.append(&row);
                    v.push((mark, what, detail));
                }
                *lines.borrow_mut() = v;
                status.set_text(&if plan.is_empty() { "no accounts to check".to_string() } else { format!("{} checks ready", plan.len()) });
                plan.len()
            }
        };
        let n = fill();
        start.set_sensitive(n > 0);
        enum Ev {
            Start(usize),
            Done(usize, thurn_core::accounts::Check),
        }
        let (w, start2, status2, lines2) = (Rc::downgrade(self), start.clone(), status.clone(), lines.clone());
        start.connect_clicked(move |_| {
            let Some(g) = w.upgrade() else { return };
            if fill() == 0 {
                return;
            }
            start2.set_sensitive(false);
            start2.set_label("Checking…");
            let paths = g.paths.clone();
            let cfg = thurn_core::config::Config::load(&paths.config_file).unwrap_or_else(|_| g.cfg().as_ref().clone());
            let (start3, status3, lines3) = (start2.clone(), status2.clone(), lines2.clone());
            let label = status3.clone();
            crate::jobs::run_streaming("doctor", 8, move |tx| {
                let (mut done, mut bad) = (0, 0);
                for (i, step) in thurn_core::accounts::doctor_plan(&cfg).iter().enumerate() {
                    if tx.send_blocking(Ev::Start(i)).is_err() { break; }
                    let c = thurn_core::send::block_on(step.run(&paths));
                    done += 1;
                    if c.result.is_err() { bad += 1; }
                    if tx.send_blocking(Ev::Done(i, c)).is_err() { break; }
                }
                Ok((done, bad))
            }, move |ev| {
                match ev {
                    Ev::Start(i) => {
                        if let Some((mark, _, detail)) = lines3.borrow().get(i) {
                            mark.set_label("…");
                            detail.set_text("connecting…");
                            detail.remove_css_class("error");
                        }
                        status3.set_text(&format!("checking {} of {}…", i + 1, lines3.borrow().len()));
                    }
                    Ev::Done(i, c) => {
                        if let Some((mark, what, detail)) = lines3.borrow().get(i) {
                            let ok = c.result.is_ok();
                            mark.set_label(if ok { "✓" } else { "✗" });
                            mark.remove_css_class("dim");
                            mark.add_css_class(if ok { "verified" } else { "error" });
                            what.set_text(&format!("{}  ·  {} ms", c.what, c.millis));
                            match &c.result {
                                Ok(t) => detail.set_text(t),
                                Err(e) => {
                                    detail.set_text(e);
                                    detail.add_css_class("error");
                                }
                            }
                        }
                    }
                }
                true
            }, move |result| {
                start3.set_sensitive(true);
                start3.set_label("Start Again");
                label.set_text(&match result {
                    Ok((done, 0)) => format!("All {done} checks passed"),
                    Ok((done, bad)) => format!("{bad} of {done} checks failed"),
                    Err(e) => e,
                });
            });
        });
        window.present();
    }
}

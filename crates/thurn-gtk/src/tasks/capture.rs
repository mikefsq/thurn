use super::*;

pub(crate) struct FromMail {
    pub(super) title: String,
    pub(super) link: MailSource,
    pub(super) selection: Option<String>,
}

impl Gui {
    pub(crate) fn task_from_message(self: &Rc<Self>, row: &Row) {
        let pane = self.main_pane();
        self.capture_message(
            row,
            self.shown.get().is_some_and(|(id, _)| id == row.id).then_some(&pane),
        );
    }

    pub(crate) fn capture_message(self: &Rc<Self>, row: &Row, pane: Option<&crate::display::Pane<'_>>) {
        let link = match MailSource::capture(&self.store, row) {
            Ok(v) => v,
            Err(e) => return self.set_status(&e.to_string(), true),
        };
        let origin = pane
            .and_then(|p| p.p.stack.root().and_downcast::<gtk::Window>())
            .unwrap_or_else(|| self.window.clone().upcast())
            .downgrade();
        let title = thurn_app::tasks::capture::title(row);
        let weak = Rc::downgrade(self);
        let capture = move |selection| {
            if let Some(g) = weak.upgrade() {
                let w = g.task_host(false);
                if !w.ready() {
                    g.set_status("Finish the current task edit before capturing mail.", true);
                    return;
                }
                w.mail_origin.replace(Some(origin));
                w.capture(false, None, Some(FromMail { title, link, selection }));
            }
        };
        if let Some(pane) = pane {
            Self::selected_text(pane, capture)
        } else {
            capture(None)
        }
    }
}

impl TaskWindow {
    // Share the same controls, validation, pending state and undo history with
    // the inspector. Only their host changes for quick entry.
    pub(super) fn begin_capture(self: &Rc<Self>, project: bool) {
        let mail = self.mail_origin.borrow().as_ref().and_then(|o| o.upgrade());
        let d = gtk::Window::builder()
            .title(if mail.is_some() {
                "Quick Capture"
            } else if project {
                "New Project"
            } else {
                "New Task"
            })
            .transient_for(mail.as_ref().unwrap_or(&self.window))
            .modal(true)
            .default_width(500)
            .default_height(385)
            .build();
        self.inner.set_end_child(gtk::Widget::NONE);
        self.inspector.set_visible(true);
        let panel = column();
        panel.append(&self.inspector);
        let status = label("");
        status.add_css_class("caption");
        status.set_wrap(true);
        status.set_ellipsize(gtk::pango::EllipsizeMode::None);
        status.set_max_width_chars(60);
        pad(&status, 6);
        panel.append(&status);
        self.status.bind_property("label", &status, "label").build();
        d.set_child(Some(&panel));
        let weak = Rc::downgrade(self);
        d.connect_close_request(move |_| {
            if let Some(w) = weak.upgrade() {
                w.cancel();
            }
            glib::Propagation::Stop
        });
        let keys = gtk::EventControllerKey::new();
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, state| {
            let Some(w) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if w.positions.picking.get() {
                return glib::Propagation::Proceed;
            }
            match key {
                gdk::Key::Escape => w.cancel(),
                gdk::Key::s if state.intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::META_MASK) => {
                    w.save_form(false)
                }
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        d.add_controller(keys);
        self.quick.replace(Some(d));
    }

    pub(super) fn end_capture(&self) {
        if let Some(d) = self.quick.take() {
            d.set_visible(false);
            if let Some(b) = d.child().and_downcast::<gtk::Box>() {
                b.remove(&self.inspector);
            }
            d.destroy();
            self.inner.set_end_child(Some(&self.inspector));
            self.layout();
            if let Some(origin) = self
                .mail_origin
                .take()
                .and_then(|o| o.upgrade())
                .filter(|o| o.is_visible())
            {
                origin.present();
            }
        }
    }
}

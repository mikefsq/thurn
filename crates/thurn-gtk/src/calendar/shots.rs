use super::*;

impl CalendarWin {
    /// (Screenshots) a view, a day, a zone, a search, an open event.
    pub fn shot_setup(self: &Rc<Self>, view: &str, date: Option<Date>) {
        if let Some(d) = date {
            self.anchor.set(d);
        }
        self.view.set(match view {
            "day" => View::Day,
            "month" => View::Month,
            "year" => View::Year,
            _ => View::Week,
        });
        if let Ok(q) = std::env::var("THURN_SHOT_SEARCH") {
            self.search.set_text(&q);
        }
        if let Ok(z) = std::env::var("THURN_SHOT_TZ") {
            self.tz.set(cal::zone(&z));
        }
        self.redraw();
        if let Ok(v) = std::env::var("THURN_SHOT_NEWEVENT") {
            self.new_event_now();
            let w = Rc::downgrade(self);
            glib::timeout_add_local_once(std::time::Duration::from_millis(2500), move || {
                let Some(me) = w.upgrade() else { return };
                let p = &me.editor;
                eprintln!("event editor open: {}", p.is_visible());
                if v == "cancel"
                    && let Some(c) = p.child().and_then(|c| crate::compose::find_button(&c, "Cancel"))
                {
                    c.emit_clicked();
                    let p2 = p.clone();
                    glib::timeout_add_local_once(std::time::Duration::from_millis(500), move || eprintln!("after Cancel, open: {}", p2.is_visible()));
                }
            });
        }
        if std::env::var("THURN_SHOT_PRINT").is_ok() {
            let w = Rc::downgrade(self);
            glib::timeout_add_local_once(std::time::Duration::from_millis(1500), move || {
                if let Some(me) = w.upgrade() {
                    me.print();
                }
            });
        }
        if let Ok(r) = std::env::var("THURN_SHOT_REPEAT") {
            self.repeat_dialog(self.anchor.get(), Some(self.tz.get()), Some(&r), |_| {});
            glib::timeout_add_local_once(std::time::Duration::from_millis(1500), || {
                crate::devshots::snapshot_titled(|t| t == "Custom Repeat", &crate::devshots::path("tool3.png"));
            });
        }
        if let Ok(t) = std::env::var("THURN_SHOT_EDIT") {
            let w = Rc::downgrade(self);
            glib::timeout_add_local_once(std::time::Duration::from_millis(2000), move || {
                let Some(me) = w.upgrade() else { return };
                let hit = me.hits.borrow().iter().find(|(_, o)| o.summary == t).cloned();
                if let (Some(((x, y, w2, h), o)), Some(a)) = (hit, me.area.borrow().clone()) {
                    me.open(&o, a.upcast_ref(), gtk::gdk::Rectangle::new(x as i32, y as i32, w2 as i32, h as i32));
                }
            });
        }
    }
}

pub(super) fn editor_opened(invitees: &gtk::Entry, completion: &Rc<crate::complete::AddressCompletion>, panel: &gtk::ScrolledWindow) {
    if let Ok(t) = std::env::var("THURN_SHOT_INVITEE") {
        let (inv, comp) = (invitees.clone(), completion.clone());
        glib::timeout_add_local_once(std::time::Duration::from_millis(500), move || {
            if std::env::var("THURN_SHOT_FOCUS").is_ok() {
                inv.grab_focus();
            }
            inv.set_text(&t);
            let c2 = comp.clone();
            glib::timeout_add_local_once(std::time::Duration::from_millis(500), move || crate::compose::snapshot(&c2.suggest, &crate::devshots::path("tool3.png")));
        });
    }
    if std::env::var("THURN_SHOT_EDIT").is_ok() {
        let p2 = panel.clone();
        glib::timeout_add_local_once(std::time::Duration::from_millis(800), move || crate::compose::snapshot(&p2, &crate::devshots::path("tool2.png")));
    }
}

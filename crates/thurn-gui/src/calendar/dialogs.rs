use super::*;
use cal::{DAY_CODES, NTH};

// The picker shows an inclusive calendar day. Timed events with a TZID
// store the corresponding end of day in UTC, which may be a different date.
fn repeat_until(date: Date, zone: Option<Tz>) -> String {
    zone.and_then(|tz| cal::at_local(tz, date.at(23, 59, 59, 0)))
        .map(|end| end.instant.strftime("%Y%m%dT%H%M%SZ").to_string())
        .unwrap_or_else(|| date.strftime("%Y%m%d").to_string())
}

fn repeat_day(value: &str, zone: Tz) -> Option<Date> {
    if value.ends_with('Z') {
        let utc = DateTime::strptime("%Y%m%dT%H%M%SZ", value).ok()?;
        return Some(zone.display(Tz::UTC.strict(utc)?).date());
    }
    Date::strptime("%Y%m%d", value.get(..8)?).ok()
}

pub(super) fn pattern_description(rule: &str, zone: Tz) -> String {
    let Some(mut fields) = thurn_ical::ical::RRule::parse(rule) else { return rule.to_string() };
    if let Some(end) = fields.get("UNTIL").and_then(|v| repeat_day(v, zone)) {
        fields.set("UNTIL", end.strftime("%Y%m%d"));
    } else if fields.count().is_none() {
        return format!("{} · No end date", cal::describe_rule(rule));
    }
    cal::describe_rule(&fields.to_string())
}

#[test]
fn repeat_includes_last_evening_in_event_zone() {
    let date = jiff::civil::date(2026, 3, 8);
    let zone = cal::zone("America/Los_Angeles");
    assert_eq!(repeat_until(date, None), "20260308");
    let until = repeat_until(date, Some(zone));
    assert_eq!(until, "20260309T065959Z");
    let rule = format!("FREQ=DAILY;UNTIL={until}");
    assert!(pattern_description(&rule, zone).ends_with("until 8 Mar 2026"));
    let late = date.at(22, 0, 0, 0);
    assert_eq!(cal::preview_rule(&rule, late, late, zone).unwrap(), [late]);
}

impl CalendarWin {
    /// Return None to the callback if the recurrence dialog is cancelled.
    pub(super) fn repeat_dialog(&self, start: Date, zone: Option<Tz>, current: Option<&str>, done: impl Fn(Option<String>) + 'static) {
        let selected = Rc::new(RefCell::new(None));
        let dlg = gtk::Window::builder().title("Custom Repeat").transient_for(&self.window).modal(true).default_width(380).build();
        let grid = gtk::Grid::builder().row_spacing(8).column_spacing(10).margin_start(14).margin_end(14).margin_top(14).margin_bottom(14).build();
        let label = |t: &str| gtk::Label::builder().label(t).xalign(1.0).css_classes(["dim"]).build();
        let mut freq = "WEEKLY".to_string();
        let (mut interval, mut count, mut until, mut byday, mut bymonthday) = (1.0, None, None, vec![], None);
        let fields = current.and_then(thurn_ical::ical::RRule::parse).unwrap_or_default();
        for (k, v) in fields.fields() {
            match k.to_ascii_uppercase().as_str() {
                "FREQ" => freq = v.to_ascii_uppercase(),
                "INTERVAL" => interval = v.parse().unwrap_or(1.0),
                "COUNT" => count = v.parse::<f64>().ok(),
                "UNTIL" => until = repeat_day(v, zone.unwrap_or(Tz::UTC)),
                "BYDAY" => byday = v.split(',').map(str::to_string).collect(),
                "BYMONTHDAY" => bymonthday = v.parse::<i64>().ok(),
                _ => {}
            }
        }
        let freq_dd = gtk::DropDown::from_strings(&["Daily", "Weekly", "Monthly", "Yearly"]);
        freq_dd.set_selected(["DAILY", "WEEKLY", "MONTHLY", "YEARLY"].iter().position(|f| *f == freq).unwrap_or(1) as u32);
        let every = gtk::SpinButton::with_range(1.0, 99.0, 1.0);
        every.set_value(interval);
        let unit = gtk::Label::new(None);
        let every_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        every_row.append(&every);
        every_row.append(&unit);
        let start_code = DAY_CODES[start.weekday().to_monday_zero_offset() as usize].0;
        let days_row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        days_row.add_css_class("linked");
        let mut day_btns = vec![];
        for (code, name) in DAY_CODES {
            let b = gtk::ToggleButton::with_label(&name[..2]);
            b.set_active(if byday.is_empty() { code == start_code } else { byday.iter().any(|d| d.ends_with(code) && d.len() == 2) });
            days_row.append(&b);
            day_btns.push((code, b));
        }
        let nth = ((start.day() - 1) / 7 + 1) as i32;
        let last_week = start.day() + 7 > start.days_in_month();
        let by_nth_text = format!("on the {} {}", NTH.iter().find(|(n, _)| *n == if last_week && nth >= 4 { -1 } else { nth }).map(|(_, t)| *t).unwrap_or("first"), DAY_CODES[start.weekday().to_monday_zero_offset() as usize].1);
        let on_day = gtk::CheckButton::with_label(&format!("on day {}", bymonthday.unwrap_or(start.day() as i64)));
        let on_nth = gtk::CheckButton::with_label(&by_nth_text);
        on_nth.set_group(Some(&on_day));
        if byday.iter().any(|d| d.len() > 2) {
            on_nth.set_active(true);
        } else {
            on_day.set_active(true);
        }
        let month_row = gtk::Box::new(gtk::Orientation::Vertical, 2);
        month_row.append(&on_day);
        month_row.append(&on_nth);
        let end_dd = gtk::DropDown::from_strings(&["Never", "After", "On date"]);
        let times = gtk::SpinButton::with_range(1.0, 999.0, 1.0);
        times.set_value(count.unwrap_or(10.0));
        let (until_btn, until_cal) = date_time(until.unwrap_or(start + 90.days()).to_datetime(Time::MIN)).0;
        end_dd.set_selected(if count.is_some() { 1 } else if until.is_some() { 2 } else { 0 });
        let end_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        end_row.append(&end_dd);
        end_row.append(&times);
        end_row.append(&gtk::Label::builder().label("times").css_classes(["dim"]).build());
        end_row.append(&until_btn);
        let show = {
            let (f, u, d, m, e, t, ub) = (freq_dd.clone(), unit.clone(), days_row.clone(), month_row.clone(), end_dd.clone(), times.clone(), until_btn.clone());
            move || {
                let i = f.selected();
                u.set_text(["day(s)", "week(s)", "month(s)", "year(s)"][i as usize]);
                d.set_sensitive(i == 1);
                m.set_sensitive(i >= 2);
                t.set_sensitive(e.selected() == 1);
                ub.set_sensitive(e.selected() == 2);
            }
        };
        show();
        let s1 = show.clone();
        freq_dd.connect_selected_notify(move |_| s1());
        let s2 = show.clone();
        end_dd.connect_selected_notify(move |_| s2());
        let rows: [(&str, gtk::Widget); 6] = [
            ("Repeat", freq_dd.clone().upcast()),
            ("Every", every_row.upcast()),
            ("On", days_row.upcast()),
            ("", month_row.upcast()),
            ("Ends", end_row.upcast()),
            ("", gtk::Label::new(None).upcast()),
        ];
        for (i, (l, w)) in rows.iter().enumerate() {
            grid.attach(&label(l), 0, i as i32, 1, 1);
            grid.attach(w, 1, i as i32, 1, 1);
        }
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        bar.set_halign(gtk::Align::End);
        let cancel = gtk::Button::with_label("Cancel");
        let ok = gtk::Button::with_label("OK");
        ok.add_css_class("suggested-action");
        bar.append(&cancel);
        bar.append(&ok);
        grid.attach(&bar, 0, rows.len() as i32, 2, 1);
        dlg.set_child(Some(&grid));
        let d2 = dlg.downgrade();
        cancel.connect_clicked(move |_| if let Some(d) = d2.upgrade() { d.close(); });
        let (d2, result) = (dlg.downgrade(), selected.clone());
        ok.connect_clicked(move |_| {
            let f = freq_dd.selected();
            let mut parts = thurn_ical::ical::RRule::default();
            parts.set("FREQ", ["DAILY", "WEEKLY", "MONTHLY", "YEARLY"][f as usize]);
            let n = every.value() as i64;
            if n > 1 {
                parts.set("INTERVAL", n);
            }
            match f {
                1 => {
                    let picked: Vec<&str> = day_btns.iter().filter(|(_, b)| b.is_active()).map(|(c, _)| *c).collect();
                    if !picked.is_empty() {
                        parts.set("BYDAY", picked.join(","));
                    }
                }
                2 | 3 => {
                    if f == 3 {
                        parts.set("BYMONTH", start.month());
                    }
                    if on_nth.is_active() {
                        let n = if last_week && nth >= 4 { -1 } else { nth };
                        parts.set("BYDAY", format!("{n}{}", DAY_CODES[start.weekday().to_monday_zero_offset() as usize].0));
                    } else {
                        parts.set("BYMONTHDAY", bymonthday.unwrap_or(start.day() as i64));
                    }
                }
                _ => {}
            }
            match end_dd.selected() {
                1 => parts.set("COUNT", times.value() as i64),
                2 => {
                    let d = until_cal.date();
                    if let Some(u) = selected_date(&d) {
                        parts.set("UNTIL", repeat_until(u, zone));
                    }
                }
                _ => {}
            }
            *result.borrow_mut() = Some(parts.to_string());
            if let Some(d) = d2.upgrade() { d.close(); }
        });
        dlg.connect_close_request(move |_| {
            done(selected.take());
            glib::Propagation::Proceed
        });
        dlg.present();
    }
}

impl CalendarWin {
    pub(super) fn dialog(&self, title: &str, rows: &[(&str, gtk::Widget)], ok: &str) -> (gtk::Window, gtk::Button) {
        let dlg = gtk::Window::builder().title(title).transient_for(&self.window).modal(true).default_width(440).build();
        crate::dialogs::dismiss_on_escape(&dlg);
        let grid = gtk::Grid::builder().row_spacing(8).column_spacing(10).margin_start(16).margin_end(16).margin_top(16).margin_bottom(16).build();
        for (i, (l, w)) in rows.iter().enumerate() {
            if !l.is_empty() {
                let label = crate::adaptive::caption(l, w);
                label.set_wrap(false);
                grid.attach(&label, 0, i as i32, 1, 1);
            }
            w.set_hexpand(true);
            grid.attach(w, 1, i as i32, 1, 1);
        }
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        bar.set_halign(gtk::Align::End);
        let cancel = gtk::Button::with_label("Cancel");
        let okb = gtk::Button::with_label(ok);
        okb.add_css_class("suggested-action");
        bar.append(&cancel);
        bar.append(&okb);
        grid.attach(&bar, 0, rows.len() as i32, 2, 1);
        dlg.set_child(Some(&grid));
        let d2 = dlg.downgrade();
        cancel.connect_clicked(move |_| if let Some(dlg) = d2.upgrade() { dlg.close(); });
        (dlg, okb)
    }

    /// Ask the organizer for another time (this time of a repeating one).
    pub(super) fn propose_dialog(self: &Rc<Self>, obj: cal::Object, occ: cal::Occurrence, route: &str, graph: bool) {
        let fmt = |t: CalendarTime| t.strftime("%Y-%m-%d %H:%M").to_string();
        let start = gtk::Entry::builder().text(fmt(occ.start.in_zone(Tz::LOCAL))).build();
        let end = gtk::Entry::builder().text(fmt(occ.end.in_zone(Tz::LOCAL))).build();
        let say = gtk::Entry::builder().placeholder_text("optional").build();
        let mut rows: Vec<(&str, gtk::Widget)> = vec![("Starts", start.clone().upcast()), ("Ends", end.clone().upcast()), ("Comment", say.clone().upcast())];
        let note = if occ.recurring { "For this time only. Your local time." } else { "Your local time." };
        let action = if graph { "Microsoft 365 sends a tentative response with the proposed time." } else { "Send the proposal to the organizer. Your event stays at its current time." };
        rows.push(("", gtk::Label::builder().label(format!("{route}\n{note} {action}")).xalign(0.).wrap(true).max_width_chars(48)
            .css_classes(["dim", "caption"]).build().upcast()));
        let (dlg, ok) = self.dialog(&format!("{} — Propose New Time", occ.summary), &rows, "Send");
        let (w, d2) = (Rc::downgrade(self), dlg.clone());
        ok.connect_clicked(move |_| {
            let Some(me) = w.upgrade() else { return };
            let parse = |e: &gtk::Entry| {
                DateTime::strptime("%Y-%m-%d %H:%M", e.text().trim()).ok().and_then(|n| Tz::LOCAL.strict(n))
            };
            let (Some(a), Some(b)) = (parse(&start), parse(&end)) else {
                gtk::AlertDialog::builder().message("Use times like 2026-12-10 15:00").build().show(Some(&d2));
                return;
            };
            if b <= a {
                return gtk::AlertDialog::builder().message("Choose an end after the start.").build().show(Some(&d2));
            }
            let (Some(g), Some(c)) = (me.gui(), me.calendar(obj.calendar)) else { return };
            let (cfg, paths, obj, occ, text) = (g.cfg().as_ref().clone(), g.paths.clone(), obj.clone(), occ.clone(), say.text().to_string());
            d2.close();
            let instance = if occ.recurring { occ.instance } else { None };
            me.run("Proposing", move || {
                thurn_core::send::block_on(invite::propose(&cfg, &paths, &obj, &c, &occ.uid, instance, occ.end - occ.start, a, b, &text)).map_err(|e| format!("{e:#}"))
            });
        });
        dlg.present();
    }

    pub(super) fn delegate_dialog(self: &Rc<Self>, obj: cal::Object, route: &str, series: bool, graph: bool) {
        let Some(g) = self.gui() else { return };
        let to = gtk::Entry::builder().placeholder_text("address").build();
        let completion = crate::complete::AddressCompletion::new(&g);
        completion.attach(&to);
        let say = gtk::Entry::builder().placeholder_text("optional").build();
        let what = if series { "the entire series" } else { "this invitation" };
        let note = if graph { format!("Microsoft 365 forwards {what}. This does not delegate your response.") }
            else { format!("Delegate {what}. The delegate gets the invitation and the organizer gets a delegation notice.") };
        let rows: Vec<(&str, gtk::Widget)> = vec![
            ("To", to.clone().upcast()),
            ("Comment", say.clone().upcast()),
            ("", gtk::Label::builder().label(format!("{route}\n{note}")).max_width_chars(48).xalign(0.0).wrap(true).css_classes(["dim", "caption"]).build().upcast()),
        ];
        let (dlg, ok) = self.dialog(if graph { "Forward Invitation" } else { "Delegate" }, &rows, "Send");
        let (w, d2) = (Rc::downgrade(self), dlg.clone());
        ok.connect_clicked(move |_| {
            let _keep = &completion;
            let Some(me) = w.upgrade() else { return };
            let addresses = thurn_core::compose::parse_addrs(&to.text());
            let [addr] = addresses.as_slice() else {
                gtk::AlertDialog::builder().message("Enter one recipient address.").build().show(Some(&d2));
                return;
            };
            let (Some(g), Some(c)) = (me.gui(), me.calendar(obj.calendar)) else { return };
            let addr = addr.clone();
            let (cfg, paths, obj, text) = (g.cfg().as_ref().clone(), g.paths.clone(), obj.clone(), say.text().to_string());
            d2.close();
            me.run("Delegating", move || thurn_core::send::block_on(invite::delegate(&cfg, &paths, &obj, &c, &addr, &text)).map_err(|e| format!("{e:#}")));
        });
        dlg.present();
    }

    pub(super) fn color_button(initial: &str) -> gtk::ColorDialogButton {
        let b = gtk::ColorDialogButton::new(Some(gtk::ColorDialog::builder().with_alpha(false).build()));
        b.set_rgba(&gtk::gdk::RGBA::parse(initial).unwrap_or(gtk::gdk::RGBA::BLUE));
        b.set_halign(gtk::Align::Start);
        b
    }

    pub(super) fn calendar_info(self: &Rc<Self>, c: &Calendar) {
        let name = gtk::Entry::builder().text(&c.name).build();
        let color = Self::color_button(&hex(&rgba_of(c)));
        let mut rows: Vec<(&str, gtk::Widget)> = vec![("Name", name.clone().upcast()), ("Color", color.clone().upcast())];
        let location = if c.is_local() { "On this computer" } else { &c.url };
        let where_ = gtk::Label::builder().label(location).tooltip_text(location).xalign(0.0).selectable(true)
            .ellipsize(gtk::pango::EllipsizeMode::Middle).max_width_chars(36).css_classes(["dim"]).build();
        rows.push((if c.is_subscription() { "Subscribed to" } else { "Location" }, where_.upcast()));
        if c.is_subscription() {
            let refresh = self.gui().and_then(|g| cal::subscription(&g.cfg(), c).and_then(|s| s.refresh.clone())).unwrap_or_else(|| "1h".into());
            rows.push(("Refresh", gtk::Label::builder().label(format!("Every {refresh} · Read only\nUnsubscribe to stop updates."))
                .xalign(0.).build().upcast()));
        } else if !c.is_local() {
            let d = &c.details;
            let account = self.account_label(&c.account);
            let remote = d.account_label.as_deref().filter(|r| *r != account)
                .map(|r| format!("{account} · {r}")).unwrap_or(account);
            let source = match d.service {
                cal::Service::Jmap => "JMAP", cal::Service::Graph => "Microsoft 365",
                cal::Service::GoogleTasks=>"Google Tasks",cal::Service::GraphTasks=>"Microsoft To Do",cal::Service::JmapTasks=>"JMAP Tasks",
                cal::Service::CalDav => "CalDAV", _ => "Sync to refresh",
            };
            let mut info = |title, text: &str| rows.push((title, gtk::Label::builder().label(text)
                .xalign(0.).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).max_width_chars(44).selectable(true).build().upcast()));
            info("Account", &remote);
            info("Service", source);
            if let Some(home) = &d.home { info("Home", home); }
            info("Owner", if d.owned == Some(true) { "You" } else { d.owner.as_deref().unwrap_or("Unknown") });
            info("Contents", c.contents());
            info("Your access", &d.access_label());
            if let Some(subscribed) = d.subscribed { info("Subscription", if subscribed { "Subscribed" } else { "Not subscribed" }); }
            info("Sync", if c.sync_enabled { "Enabled on this device" } else { "Paused on this device" });
        }
        let (dlg, ok) = self.dialog(&format!("{} — Info", c.name), &rows, "Save");
        name.set_editable(c.can_rename());
        color.set_sensitive(c.can_rename());
        ok.set_sensitive(c.can_rename());
        let (w, c2, d2) = (Rc::downgrade(self), c.clone(), dlg.clone());
        ok.connect_clicked(move |_| {
            let Some(me) = w.upgrade() else { return };
            d2.close();
            let new_name = name.text().trim().to_string();
            let new_color = hex(&color.rgba());
            let name_change = if new_name != c2.name { new_name.clone() } else { String::new() };
            let color_change = if !c2.color.eq_ignore_ascii_case(&new_color) { new_color } else { String::new() };
            if name_change.is_empty() && color_change.is_empty() {
                return;
            }
            let Some(g) = me.gui() else { return };
            let (paths, c3) = (g.paths.clone(), c2.clone());
            if c3.is_subscription() {
                let cfg = g.cfg();
                let Some(s) = cal::subscription(&cfg, &c3).cloned() else { return };
                me.run_config("Saving", move || {
                    let cfg = thurn_core::accounts::set_subscription(&paths.config_file, &s.name, &name_change, &color_change).map_err(|e| format!("{e:#}"))?;
                    // Update the cache immediately after a successful rename or color change.
                    let store = thurn_core::store::Store::open(&paths).map_err(|e| format!("{e:#}"))?;
                    if let Some(s) = cfg.subscriptions.iter().find(|x| x.url == s.url) {
                        store.upsert_calendar(cal::SUBSCRIPTIONS, &c3.url, &s.name, s.color.as_deref().unwrap_or(""), true, false).map_err(|e| format!("{e:#}"))?;
                    }
                    Ok("Saved".into())
                });
            } else {
                let Ok(acct) = g.cfg().pim_account(&c3.account) else { return };
                me.run("Saving", move || {
                    thurn_core::send::block_on(cal::set_calendar(&acct, &paths, &c3, &name_change, &color_change)).map(|_| "Saved".into()).map_err(|e| format!("{e:#}"))
                });
            }
        });
        dlg.present();
    }

    pub(super) fn calendar_delete(self: &Rc<Self>, c: &Calendar) {
        let (msg, detail, button) = if c.is_subscription() {
            (format!("Unsubscribe from {}?", c.name), "Stop refreshing this read-only feed and remove its events from Thurn. The publisher’s calendar stays unchanged.".to_string(), "Unsubscribe")
        } else {
            let kind = if c.has_tasks() && !c.has_events() { "task list" } else { "calendar" };
            let where_ = if c.is_local() { "on this computer" } else { "on the server for everyone using it on every device" };
            (format!("Delete the {kind} {}?", self.calendar_label(c)),
                format!("This permanently deletes its {} {where_}. Export first to keep a copy.", c.contents().to_lowercase()),
                "Delete with Contents")
        };
        let ask = gtk::AlertDialog::builder().message(msg).detail(detail).buttons(["Cancel", button]).cancel_button(0).default_button(0).build();
        let (w, c2) = (Rc::downgrade(self), c.clone());
        ask.choose(Some(&self.window), gio::Cancellable::NONE, move |r| {
            let (Some(me), Ok(1)) = (w.upgrade(), r) else { return };
            let Some(g) = me.gui() else { return };
            let paths = g.paths.clone();
            if c2.is_subscription() {
                let cfg = g.cfg();
                let Some(s) = cal::subscription(&cfg, &c2).cloned() else { return };
                me.run_config("Unsubscribing", move || {
                    let cfg = thurn_core::accounts::remove_subscription(&paths.config_file, &s.name).map_err(|e| format!("{e:#}"))?;
                    let _ = thurn_core::send::block_on(cal::sync_subscriptions(&cfg, &paths, false));
                    Ok(format!("Unsubscribed from {}", s.name))
                });
            } else {
                let Ok(acct) = g.cfg().pim_account(&c2.account) else { return };
                me.run("Deleting", move || {
                    thurn_core::send::block_on(cal::delete_calendar(&acct, &paths, &c2, true)).map(|_| format!("Deleted {}", c2.name)).map_err(|e| format!("{e:#}"))
                });
            }
        });
    }

    pub(super) fn new_calendar(self: &Rc<Self>) {
        self.calendar_dialog(false, cal::CollectionKind::Events);
    }

    pub(crate) fn calendar_dialog(self: &Rc<Self>, local: bool, kind: cal::CollectionKind) {
        let Some(g) = self.gui() else { return };
        let cfg = g.cfg();
        let task = kind == cal::CollectionKind::Tasks;
        let mut accts: Vec<String> = cal::accounts(&cfg).into_iter().filter(|a| cal::supports_creation(a, kind)).map(|a| a.name).collect();
        if local { accts.clear(); }
        accts.push(thurn_core::config::LOCAL_PIM.to_owned());
        let labels: Vec<_> = accts.iter().map(|key| g.account_label(key)).collect();
        let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        let which = gtk::DropDown::from_strings(&refs);
        let name = gtk::Entry::builder().placeholder_text("Name").activates_default(true).build();
        let color = Self::color_button(palette(self.cals.borrow().len()));
        let targets = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let (dlg, ok) = self.dialog(if task { "New Task List" } else { "New Calendar" },
            &[("Location", which.clone().upcast()), ("", targets.clone().upcast()), ("Name", name.clone().upcast()), ("Color", color.clone().upcast())],
            if task { "Create List" } else { "Create Calendar" });
        dlg.set_default_widget(Some(&ok));
        gtk::prelude::GtkWindowExt::set_focus(&dlg, Some(&name));
        // A missing selection during discovery must not send a create to a different home.
        let selected = Rc::new(RefCell::new(None::<Option<String>>));
        let ready = {
            let (ok, name, selected) = (ok.downgrade(), name.downgrade(), selected.clone());
            move || if let (Some(ok), Some(name)) = (ok.upgrade(), name.upgrade()) {
                ok.set_sensitive(selected.borrow().is_some() && !name.text().trim().is_empty());
            }
        };
        let changed = ready.clone();
        name.connect_changed(move |_| changed());
        let load = {
            let (paths, accts, cfg, selected) = (g.paths.clone(), accts.clone(), cfg.clone(), selected.clone());
            move |which: &gtk::DropDown| {
                selected.take();
                ready();
                crate::dialogs::clear_box(&targets);
                let Some(key) = accts.get(which.selected() as usize) else { return };
                let Ok(account) = cfg.pim_account(key) else { return };
                if key == thurn_core::config::LOCAL_PIM || graph_calendar::uses_graph(&account) || cal::google_dav(&account)
                    || (kind==cal::CollectionKind::Tasks && cal::task_service(&account).is_some_and(cal::Service::native_tasks)) {
                    selected.replace(Some(None));
                    ready();
                    return;
                }
                let status = gtk::Label::builder().label("Finding writable locations…").wrap(true).max_width_chars(38).build();
                targets.append(&status);
                let (paths, ready, selected, status) = (paths.clone(), ready.clone(), selected.clone(), status.downgrade());
                glib::spawn_future_local(async move {
                    let result = gio::spawn_blocking(move || thurn_core::send::block_on(cal::creation_targets_for(&account, &paths,kind))).await;
                    let Some(status) = status.upgrade() else { return };
                    let Some(targets) = status.parent().and_downcast::<gtk::Box>() else { return };
                    let choices = match result {
                        Ok(Ok(v)) if !v.is_empty() => v,
                        Ok(Err(e)) => return status.set_text(&e.to_string()),
                        _ => return status.set_text("No writable location found."),
                    };
                    status.set_text("Calendar home or provider account");
                    let names: Vec<_> = choices.iter().map(|(_, label)| label.as_str()).collect();
                    let picker = gtk::DropDown::from_strings(&names);
                    picker.set_sensitive(choices.len() > 1);
                    targets.append(&picker);
                    selected.replace(Some(Some(choices[0].0.clone())));
                    ready();
                    picker.connect_selected_notify(move |d| {
                        selected.replace(choices.get(d.selected() as usize).map(|(id,_)| Some(id.clone())));
                        ready();
                    });
                });
            }
        };
        load(&which);
        which.connect_selected_notify(load);
        let (w, d2, paths) = (Rc::downgrade(self), dlg.downgrade(), g.paths.clone());
        ok.connect_clicked(move |_| {
            let Some(me) = w.upgrade() else { return };
            let n = name.text().trim().to_string();
            let Some(target) = selected.borrow().clone() else { return };
            let Ok(acct) = cfg.pim_account(&accts[which.selected() as usize]) else { return };
            let (paths, c) = (paths.clone(), hex(&color.rgba()));
            if let Some(d) = d2.upgrade() { d.close(); }
            let created = std::sync::Arc::new(std::sync::OnceLock::new());
            let id = created.clone();
            let after: AfterSave = Some(Box::new(move |me| {
                if task {
                    me.task_scope.set(id.get().copied());
                    me.show_tasks(false);
                    me.fill_tasks();
                }
            }));
            me.run_job("Creating collection", None, after, false, move || {
                let result = thurn_core::send::block_on(cal::create_collection(&acct, &paths, kind, target.as_deref(), &n, &c));
                result.map(|cal| {
                    let _ = created.set(cal.task_list_id());
                    format!("Created {} · {}", cal.name, cal.contents())
                }).map_err(|e| format!("{e:#}"))
            });
        });
        dlg.present();
    }

    pub(super) fn new_subscription(self: &Rc<Self>) {
        let Some(g) = self.gui() else { return };
        let url = gtk::Entry::builder().placeholder_text("webcal://… or https://….ics").build();
        let name = gtk::Entry::builder().placeholder_text("Name").build();
        let color = Self::color_button(palette(self.cals.borrow().len()));
        let refresh = gtk::DropDown::from_strings(&["Every hour", "Every day", "Every week"]);
        let rows = [
            ("Calendar URL", url.clone().upcast()),
            ("Name", name.clone().upcast()),
            ("Color", color.clone().upcast()),
            ("Refresh", refresh.clone().upcast()),
            ("", gtk::Label::builder().label("Read-only calendar · Auto-refresh").xalign(0.0).css_classes(["dim"]).build().upcast()),
        ];
        let (dlg, ok) = self.dialog("New Calendar Subscription", &rows, "Subscribe");
        crate::dialogs::require_text(&url, &ok);
        dlg.set_default_widget(Some(&ok));
        let (w, d2, paths) = (Rc::downgrade(self), dlg.clone(), g.paths.clone());
        ok.connect_clicked(move |_| {
            let Some(me) = w.upgrade() else { return };
            let u = url.text().trim().to_string();
            if u.is_empty() {
                return;
            }
            let n = Some(name.text().trim().to_string())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| u.rsplit('/').next().unwrap_or("Subscription").trim_end_matches(".ics").to_string());
            let r = ["1h", "1d", "7d"][refresh.selected() as usize].to_string();
            let (paths, c) = (paths.clone(), hex(&color.rgba()));
            d2.close();
            me.run_config("Subscribing", move || {
                let cfg = thurn_core::accounts::add_subscription(&paths.config_file, &n, &u, Some(&c), Some(&r)).map_err(|e| format!("{e:#}"))?;
                thurn_core::send::block_on(cal::sync_subscriptions(&cfg, &paths, true)).map(|_| format!("Subscribed to {n}")).map_err(|e| format!("{e:#}"))
            });
        });
        dlg.present();
    }
}

use super::*;

pub(super) fn icon(name: &str, tip: &str) -> gtk::Button {
    gtk::Button::builder()
        .icon_name(name)
        .tooltip_text(tip)
        .css_classes(["flat", "task-control"])
        .build()
}

pub(super) fn stripe(color: &str) -> gtk::DrawingArea {
    let bar = gtk::DrawingArea::builder().width_request(4).build();
    if let Ok(color) = gdk::RGBA::parse(color) {
        bar.set_draw_func(move |_, ctx, _, _| {
            ctx.set_source_rgba(color.red().into(), color.green().into(), color.blue().into(), 1.);
            let _ = ctx.paint();
        });
    }
    bar
}

// Populate on demand. The popup and its callbacks live only until dismissal.
pub(super) fn context(row: &gtk::ListBoxRow, build: impl Fn(&gtk::ListBoxRow, &gtk::Box) + 'static) {
    let click = gtk::GestureClick::new();
    click.set_button(3);
    click.set_propagation_phase(gtk::PropagationPhase::Capture);
    click.connect_pressed(move |gesture, _, x, y| {
        let Some(row) = gesture.widget().and_downcast::<gtk::ListBoxRow>() else {
            return;
        };
        gesture.set_state(gtk::EventSequenceState::Claimed);
        let menu = gtk::Popover::builder().has_arrow(false).build();
        let body = gtk::Box::new(gtk::Orientation::Vertical, 1);
        build(&row, &body);
        if body.first_child().is_none() {
            return;
        }
        menu.set_child(Some(&body));
        dialogs::attach_popover(&menu, &row, Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        menu.popup();
    });
    row.add_controller(click);
}

impl TaskWindow {
    pub(super) fn command(self: &Rc<Self>, body: &gtk::Box, name: &str, f: impl Fn(&Rc<Self>) + 'static) {
        let item = gtk::Button::builder().child(&label(name)).css_classes(["flat"]).build();
        item.connect_clicked(|b| {
            if let Some(pop) = b.ancestor(gtk::Popover::static_type()).and_downcast::<gtk::Popover>() {
                pop.popdown();
            }
        });
        self.click(&item, f);
        body.append(&item);
    }
}

pub(super) fn relative(day: Date, today: Date) -> String {
    if day == today {
        return "Today".into();
    }
    if today.checked_add(1.day()).ok() == Some(day) {
        return "Tomorrow".into();
    }
    if today.checked_sub(1.day()).ok() == Some(day) {
        return "Yesterday".into();
    }
    day.strftime(if day.year() == today.year() {
        "%b %-d"
    } else {
        "%b %-d, %Y"
    })
    .to_string()
}

// Date-only values stay civil dates. Retain a timed deadline's original zone
// (including floating time) when only the day changes.
pub(super) fn pick(
    anchor: &impl IsA<gtk::Widget>,
    kind: &str,
    initial: Option<TaskDate>,
    timed: bool,
    apply: impl Fn(Option<TaskDate>) + 'static,
) -> gtk::Popover {
    let body = column();
    let pop = gtk::Popover::builder().child(&body).build();
    let (at, rect) = crate::calendar::anchor(
        anchor.upcast_ref(),
        gdk::Rectangle::new(0, 0, anchor.width(), anchor.height()),
    );
    dialogs::attach_popover(&pop, &at, Some(&rect));
    let today = jiff::Zoned::now().date();
    let (day, time, zone) = match initial {
        Some(TaskDate::Day(d)) => (d, None, None),
        Some(TaskDate::Time { local, zone }) => (local.date(), Some(local.time()), zone),
        None => (today, None, None),
    };
    let heading = label(kind);
    heading.add_css_class("heading");
    body.append(&heading);
    let calendar = gtk::Calendar::new();
    let select = |c: &gtk::Calendar, d: Date| {
        if let Ok(dt) = glib::DateTime::from_local(d.year().into(), d.month().into(), d.day().into(), 12, 0, 0.) {
            c.select_day(&dt);
        }
    };
    select(&calendar, day);
    let shortcuts = line();
    for (name, days) in [("Today", 0i64), ("Tomorrow", 1), ("Next Week", 7)] {
        let b = gtk::Button::with_label(name);
        let c = calendar.clone();
        b.connect_clicked(move |_| {
            if let Ok(day) = today.checked_add(days.days()) {
                select(&c, day)
            }
        });
        shortcuts.append(&b);
    }
    body.append(&shortcuts);
    body.append(&calendar);
    let reminder = kind == "Reminder";
    let has_time = gtk::CheckButton::with_label("Time");
    has_time.set_active(time.is_some() || reminder);
    has_time.set_sensitive(!reminder);
    let clock = crate::calendar::time_field(time.unwrap_or_else(|| today.at(9, 0, 0, 0).time()));
    has_time
        .bind_property("active", &clock, "sensitive")
        .sync_create()
        .build();
    if timed {
        let b = line();
        b.append(&has_time);
        b.append(&clock);
        b.append(&label(zone.as_deref().unwrap_or("Local time")));
        body.append(&b);
    }
    let buttons = line();
    let clear = gtk::Button::with_label("Clear");
    let ok = gtk::Button::with_label("Apply");
    ok.add_css_class("suggested-action");
    let err = label("");
    err.set_hexpand(true);
    err.add_css_class("error");
    buttons.append(&clear);
    buttons.append(&err);
    buttons.append(&ok);
    body.append(&buttons);
    // Applying can rebuild the outline before the close animation ends.
    let weak = pop.downgrade();
    let apply = Rc::new(move |value| {
        let Some(p) = weak.upgrade() else { return };
        p.set_visible(false);
        if p.parent().is_some() {
            p.unparent();
        }
        apply(value);
    });
    let reset = apply.clone();
    clear.connect_clicked(move |_| reset(None));
    ok.connect_clicked(move |_| {
        let Some(day) = crate::calendar::selected_date(&calendar.date()) else {
            return;
        };
        let value = if timed && has_time.is_active() {
            let Some(t) = cal::input::typed_time(&clock.text()) else {
                err.set_text("Invalid time");
                return;
            };
            TaskDate::Time {
                local: day.to_datetime(t),
                zone: zone.clone(),
            }
        } else {
            TaskDate::Day(day)
        };
        apply(Some(value));
    });
    pop.popup();
    pop
}

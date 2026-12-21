// Keep the editor's change tracking and provider checks common to capture,
// single selection and bulk edits. A picker emits one complete value on Apply.
use super::*;
use jiff::tz::TimeZone;

fn shown_date(value: &str, reminder: bool) -> Option<TaskDate> {
    if !reminder {
        return editor::date(value).ok().flatten();
    }
    let instant = value.parse::<Timestamp>().ok()?;
    Some(TaskDate::Time {
        local: instant.to_zoned(TimeZone::system()).datetime(),
        zone: None,
    })
}

pub(super) fn date_button(
    w: &Rc<TaskWindow>,
    name: &'static str,
    entry: &gtk::Entry,
    timed: Rc<Cell<bool>>,
    mixed: bool,
    immediate: bool,
) -> gtk::Button {
    let reminder = name == "Reminder";
    let format = move |s: &str| {
        let today = jiff::Zoned::now().date();
        match shown_date(s, reminder) {
            None => "Choose date…".into(),
            Some(TaskDate::Day(day)) => widgets::relative(day, today),
            Some(TaskDate::Time { local, zone }) => format!(
                "{}  {} {}",
                widgets::relative(local.date(), today),
                local.strftime("%H:%M"),
                zone.unwrap_or_default()
            ),
        }
    };
    let b = gtk::Button::with_label(if mixed { "Mixed · unchanged" } else { "" });
    if !mixed {
        b.set_label(&format(&entry.text()));
    }
    let button = b.downgrade();
    entry.connect_changed(move |e| {
        if let Some(b) = button.upgrade() {
            b.set_label(&format(&e.text()))
        }
    });
    let weak = Rc::downgrade(w);
    let entry = entry.clone();
    b.connect_clicked(move |b| {
        let initial = shown_date(&entry.text(), reminder);
        let input = entry.clone();
        let weak = weak.clone();
        widgets::pick(
            b,
            name,
            initial,
            reminder || timed.get() && matches!(name, "Start" | "Deadline"),
            move |d| {
                let Some(w) = weak.upgrade() else { return };
                let save = immediate && !w.dirty.get();
                let value = if reminder && let Some(TaskDate::Time { local, .. }) = d {
                    let Ok(z) = local.to_zoned(TimeZone::system()) else {
                        return w.say("Choose a valid local time.");
                    };
                    if z.datetime() != local {
                        return w.say("This local time does not exist.");
                    }
                    z.timestamp().to_string()
                } else {
                    editor::date_text(&d)
                };
                if input.text().as_str() != value || mixed {
                    input.set_text(&value);
                    if value.is_empty() && mixed {
                        input.emit_by_name::<()>("changed", &[]);
                    }
                    if save {
                        w.save_form(false);
                    }
                }
            },
        );
    });
    b
}

pub(super) const SERIES: [&str; 5] = ["None", "Daily", "Weekly", "Monthly", "Yearly"];

pub(super) fn choice(
    w: &Rc<TaskWindow>,
    entry: &gtk::Entry,
    priority: bool,
    mixed: bool,
    immediate: bool,
) -> gtk::DropDown {
    let values: &[&str] = if priority {
        &[
            "None",
            "1 · Highest",
            "2 · High",
            "3 · High",
            "4 · High",
            "5 · Normal",
            "6 · Low",
            "7 · Low",
            "8 · Low",
            "9 · Lowest",
        ]
    } else {
        &SERIES
    };
    let mut names = values.to_vec();
    if mixed {
        names.push("Mixed · unchanged");
    }
    let dd = gtk::DropDown::from_strings(&names);
    let pos = if mixed {
        values.len() as u32
    } else if priority {
        entry.text().parse().unwrap_or(0)
    } else {
        SERIES
            .iter()
            .position(|s| s.eq_ignore_ascii_case(&entry.text()))
            .unwrap_or(0) as u32
    };
    dd.set_selected(pos);
    let input = entry.clone();
    let weak = Rc::downgrade(w);
    dd.connect_selected_notify(move |d| {
        let Some(w) = weak.upgrade() else { return };
        let save = immediate && !w.dirty.get();
        let n = d.selected() as usize;
        if n >= values.len() {
            return;
        }
        let value = if n == 0 {
            String::new()
        } else if priority {
            n.to_string()
        } else {
            values[n].to_lowercase()
        };
        input.set_text(&value);
        if mixed && n == 0 {
            input.emit_by_name::<()>("changed", &[]);
        }
        if save {
            w.save_form(false);
        }
    });
    dd
}

pub(super) fn interval(entry: &gtk::Entry) -> gtk::Box {
    let b = line();
    let dd = gtk::DropDown::from_strings(&["Off", "Daily", "Weekly", "Every two weeks", "Custom days"]);
    let n = entry.text().parse::<u16>().unwrap_or(0);
    let custom = gtk::SpinButton::with_range(1., 65535., 1.);
    custom.set_value(n.max(1) as f64);
    let position = [0, 1, 7, 14].iter().position(|v| *v == n).unwrap_or(4) as u32;
    dd.set_selected(position);
    custom.set_visible(position == 4);
    b.append(&dd);
    b.append(&custom);
    let input = entry.clone();
    let days = custom.clone();
    dd.connect_selected_notify(move |d| {
        let n = d.selected();
        days.set_visible(n == 4);
        let value = match n {
            0 => String::new(),
            1 => "1".into(),
            2 => "7".into(),
            3 => "14".into(),
            _ => days.value_as_int().to_string(),
        };
        input.set_text(&value);
    });
    let input = entry.clone();
    custom.connect_value_changed(move |c| input.set_text(&c.value_as_int().to_string()));
    b
}

// The entry contains the pending addition. Keep the existing tags removable
// without duplicating them as a comma-separated string on screen.
pub(super) fn tags(value: &gtk::Entry, cat: &organize::Catalogue) -> gtk::Box {
    let b = column();
    let chips = gtk::FlowBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .max_children_per_line(5)
        .min_children_per_line(1)
        .build();
    b.append(&chips);
    let input = gtk::Entry::builder()
        .placeholder_text(value.placeholder_text().unwrap_or_default())
        .build();
    b.append(&input);
    let known: std::collections::BTreeSet<_> = cat
        .tags
        .values()
        .filter(|t| !t.dropped)
        .map(|t| t.name.clone())
        .collect();
    let committed = Rc::new(RefCell::new(
        value
            .text()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>(),
    ));
    let tags = committed.clone();
    let weak = input.downgrade();
    value.connect_activate(move |v| {
        if let Some(e) = weak.upgrade() {
            *tags.borrow_mut() = v
                .text()
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            e.set_text("");
            e.emit_by_name::<()>("changed", &[]);
        }
    });
    let all = value.clone();
    let tags = committed.clone();
    let latest = value.clone();
    input.connect_activate(move |e| {
        *tags.borrow_mut() = latest
            .text()
            .split(", ")
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        e.set_text("");
    });
    let refresh = move |e: &gtk::Entry| {
        while let Some(child) = chips.first_child() {
            chips.remove(&child);
        }
        let text = e.text();
        let mut tokens = committed.borrow().clone();
        for tag in text.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if !tokens.iter().any(|t| t.eq_ignore_ascii_case(tag)) {
                tokens.push(tag.into());
            }
        }
        let joined = tokens.join(", ");
        if joined != all.text() {
            all.set_text(&joined);
        }
        let input = e.downgrade();
        for (i, tag) in committed.borrow().iter().enumerate() {
            let l = label(&format!("{tag} ×"));
            l.set_max_width_chars(16);
            let chip = gtk::Button::builder()
                .child(&l)
                .tooltip_text(format!("Remove {tag}"))
                .css_classes(["task-tag", "flat"])
                .build();
            let weak = input.clone();
            let tags = committed.clone();
            chip.connect_clicked(move |_| {
                if let Some(e) = weak.upgrade() {
                    tags.borrow_mut().remove(i);
                    e.emit_by_name::<()>("changed", &[]);
                }
            });
            chips.insert(&chip, -1);
        }
        let prefix = text.rsplit(',').next().unwrap_or_default().trim().to_lowercase();
        if !prefix.is_empty() {
            for tag in known
                .iter()
                .filter(|s| s.to_lowercase().starts_with(&prefix) && !tokens.contains(s))
                .take(4)
            {
                let add = gtk::Button::with_label(&format!("+ {tag}"));
                add.add_css_class("flat");
                let weak = input.clone();
                let value = text
                    .rsplit_once(',')
                    .map_or_else(|| tag.clone(), |(prior, _)| format!("{prior}, {tag}"));
                add.connect_clicked(move |_| {
                    if let Some(e) = weak.upgrade() {
                        e.set_text(&value);
                        e.emit_activate();
                        e.grab_focus();
                    }
                });
                chips.insert(&add, -1);
            }
        }
        chips.set_visible(chips.first_child().is_some());
    };

    refresh(&input);
    input.connect_changed(refresh);
    b
}

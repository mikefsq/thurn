//! Mail sync preferences use the effective account policy as their editing baseline.

use super::{Kind, Settings, Value};
use gtk::prelude::*;
use std::cell::RefCell;
use std::rc::Rc;
use thurn_core::config::{Account, Attachments, Window};

type Edits = Vec<(Vec<String>, Value)>;

#[derive(Clone, Copy, PartialEq)]
enum Amount {
    All,
    None,
    Limit(u64),
}

impl From<Window> for Amount {
    fn from(window: Window) -> Self {
        match window {
            Window::All => Self::All,
            Window::None => Self::None,
            Window::Days(days) => Self::Limit(days.into()),
        }
    }
}

#[derive(Clone, Copy)]
enum Units { Age, Size, Interval }

impl Units {
    fn choices(self) -> &'static [(&'static str, u64)] {
        match self {
            Self::Age => &[("days", 1), ("weeks", 7), ("months", 30), ("years", 365)],
            Self::Size => &[("bytes", 1), ("KiB", 1024), ("MiB", 1 << 20), ("GiB", 1 << 30)],
            Self::Interval => &[("seconds", 1), ("minutes", 60), ("hours", 3600)],
        }
    }

    fn encode(self, value: Amount) -> String {
        match value {
            Amount::All => "all".into(),
            Amount::None => "none".into(),
            Amount::Limit(n) => match self {
                Self::Age => format!("{n}d"),
                Self::Size => n.to_string(),
                Self::Interval => format!("{n}s"),
            },
        }
    }
}

struct Quantity {
    key: &'static str,
    label: &'static str,
    initial: Amount,
    units: Units,
    mode: Option<gtk::DropDown>,
    number: gtk::Entry,
    unit: gtk::DropDown,
}

impl Quantity {
    fn new(key: &'static str, label: &'static str, initial: Amount, units: Units, modes: Option<[&str; 3]>) -> (Self, gtk::Box) {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let controls = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let n = match initial {
            Amount::Limit(n) => n,
            _ => match units { Units::Age => 30, Units::Size => 1 << 20, Units::Interval => 300 },
        };
        let choices = units.choices();
        let index = choices.iter().rposition(|(_, scale)| n > 0 && n % scale == 0).unwrap_or(0);
        let number = gtk::Entry::builder().input_purpose(gtk::InputPurpose::Digits)
            .width_chars(5).max_width_chars(10).text((n / choices[index].1).to_string()).build();
        let unit_labels = move |one: bool| {
            let names: Vec<_> = choices.iter().map(|(label, _)| if one { label.trim_end_matches('s') } else { *label }).collect();
            gtk::StringList::new(&names)
        };
        let unit = gtk::DropDown::new(Some(unit_labels(n / choices[index].1 == 1)), None::<gtk::Expression>);
        unit.set_selected(index as u32);
        let menu = unit.clone();
        number.connect_changed(move |e| {
            let selected = menu.selected();
            menu.set_model(Some(&unit_labels(e.text().trim() == "1")));
            menu.set_selected(selected);
        });
        controls.append(&number);
        controls.append(&unit);
        let mode = modes.map(|names| {
            let menu = gtk::DropDown::from_strings(&names);
            menu.set_selected(match initial { Amount::All => 0, Amount::None => 1, Amount::Limit(_) => 2 });
            controls.set_visible(menu.selected() == 2);
            let controls = controls.clone();
            menu.connect_selected_notify(move |m| controls.set_visible(m.selected() == 2));
            row.append(&menu);
            menu
        });
        row.append(&controls);
        (Self { key, label, initial, units, mode, number, unit }, row)
    }

    fn amount(&self) -> anyhow::Result<Amount> {
        let value = match self.mode.as_ref().map(|m| m.selected()) {
            Some(0) => Amount::All,
            Some(1) => Amount::None,
            _ => {
                let scale = self.units.choices().get(self.unit.selected() as usize)
                    .ok_or_else(|| anyhow::anyhow!("Choose a unit for {}.", self.label))?.1;
                let n = self.number.text().trim().parse::<u64>().ok().and_then(|n| n.checked_mul(scale))
                    .ok_or_else(|| anyhow::anyhow!("{} requires a whole number in range.", self.label))?;
                if matches!(self.units, Units::Age) && n > u64::from(u32::MAX) {
                    anyhow::bail!("{} exceeds the supported date range.", self.label);
                }
                if matches!(self.units, Units::Interval) && n == 0 && self.initial != Amount::Limit(0) {
                    anyhow::bail!("Choose a mail check interval of at least one second.");
                }
                Amount::Limit(n)
            }
        };
        Ok(value)
    }

    fn edit(&self) -> anyhow::Result<Option<Value>> {
        let value = self.amount()?;
        Ok((value != self.initial).then(|| Value::Str(self.units.encode(value))))
    }
}

struct FolderPicker {
    key: &'static str,
    initial: Vec<String>,
    selected: Rc<RefCell<Vec<String>>>,
}

impl FolderPicker {
    fn new(key: &'static str, initial: &[String], available: &[String]) -> (Self, gtk::MenuButton) {
        let button = gtk::MenuButton::new();
        let selected = Rc::new(RefCell::new(initial.to_vec()));
        fn summary(button: &gtk::MenuButton, names: &[String]) {
            button.set_label(&match names {
                [] => "None".into(), [one] => one.clone(), _ => format!("{} folders", names.len()),
            });
        }
        summary(&button, initial);
        let pop = gtk::Popover::new();
        let panel = gtk::Box::new(gtk::Orientation::Vertical, 6);
        let list = gtk::Box::new(gtk::Orientation::Vertical, 2);
        let scroll = gtk::ScrolledWindow::builder().child(&list).min_content_width(220).max_content_height(300)
            .propagate_natural_height(true).hscrollbar_policy(gtk::PolicyType::Never).build();
        panel.append(&scroll);
        let make_check = {
            let selected = selected.clone();
            let button = button.downgrade();
            move |name: &str| {
                let check = gtk::CheckButton::with_label(name);
                check.set_active(selected.borrow().iter().any(|n| n == name));
                let (selected, button, name) = (selected.clone(), button.clone(), name.to_owned());
                check.connect_toggled(move |c| {
                    let mut names = selected.borrow_mut();
                    if c.is_active() { names.push(name.clone()); } else { names.retain(|n| n != &name); }
                    if let Some(b) = button.upgrade() { summary(&b, &names); }
                });
                check
            }
        };
        let mut names = available.to_vec();
        names.extend_from_slice(initial);
        names.sort();
        names.dedup();
        for name in &names { list.append(&make_check(name)); }
        // Folders can be configured before the first server listing.
        let entry = gtk::Entry::builder().placeholder_text("Folder name").hexpand(true).build();
        let add = gtk::Button::with_label("Add");
        let custom = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        custom.append(&entry);
        custom.append(&add);
        panel.append(&custom);
        add.connect_clicked(move |_| {
            let input = entry.text();
            let name = input.trim();
            if name.is_empty() { return; }
            let mut child = list.first_child();
            while let Some(w) = child {
                if let Some(check) = w.downcast_ref::<gtk::CheckButton>()
                    && check.label().as_deref() == Some(name) {
                    check.set_active(true);
                    entry.set_text("");
                    return;
                }
                child = w.next_sibling();
            }
            let check = make_check(name);
            list.append(&check);
            check.set_active(true);
            entry.set_text("");
        });
        pop.set_child(Some(&panel));
        button.set_popover(Some(&pop));
        (Self { key, initial: initial.to_vec(), selected }, button)
    }
}

pub(super) struct SyncForm {
    quantities: Vec<Quantity>,
    folders: Vec<FolderPicker>,
    summary: gtk::Label,
}

impl SyncForm {
    pub(super) fn new(settings: &Settings, account: &Account) -> Self {
        let tab = settings.tab("Sync");
        let summary = gtk::Label::builder().xalign(0.0).wrap(true).max_width_chars(60).build();
        tab.append(&summary);
        let offline = settings.section(&tab, "Offline mail");
        let schedule = settings.section(&tab, "Folders and updates");
        let policy = &account.sync;
        let mut quantities = Vec::new();
        let attach = |grid: &gtk::Grid, row, label: &str, w: &gtk::Widget| {
            let l = Settings::field_label(label);
            grid.attach(&l, 0, row, 1, 1);
            grid.attach(w, 1, row, 1, 1);
        };
        let mut quantity = |grid: &gtk::Grid, row, key, label, initial, units, modes| {
            let (q, widget) = Quantity::new(key, label, initial, units, modes);
            attach(grid, row, label, widget.upcast_ref());
            quantities.push(q);
            widget
        };
        quantity(&offline, 0, "headers", "Show in message list", policy.headers.into(), Units::Age,
            Some(["All messages", "None", "From the past"]));
        quantity(&offline, 1, "bodies", "Download message bodies", policy.bodies.into(), Units::Age,
            Some(["All messages", "When opened", "From the past"]));
        let attachments = match policy.attachments {
            Attachments::All => Amount::All, Attachments::UpTo(0) => Amount::None, Attachments::UpTo(n) => Amount::Limit(n),
        };
        quantity(&offline, 2, "attachments", "Download attachments", attachments, Units::Size,
            Some(["All attachments", "On demand", "Up to"]));
        quantity(&offline, 3, "max_body_size", "Maximum message size for offline download", Amount::Limit(policy.max_body_size), Units::Size, None)
            .set_tooltip_text(Some("Includes the message text and all attachments. Larger messages download when you open them."));
        if account.receives_graph() {
            quantity(&schedule, 0, "graph_inbox_interval", "Check Inbox every",
                Amount::Limit(policy.graph_inbox_interval.as_secs()), Units::Interval, None);
            quantity(&schedule, 1, "poll_interval", "Check other folders every",
                Amount::Limit(policy.poll_interval.as_secs()), Units::Interval, None)
                .set_tooltip_text(Some("Thurn checks for new, moved and renamed folders every 30 minutes and on manual refresh."));
        } else {
            quantity(&schedule, 0, "poll_interval", "Check for new mail every", Amount::Limit(policy.poll_interval.as_secs()), Units::Interval, None);
        }

        let data = settings.data.borrow();
        let mut folders = Vec::new();
        let mut folder = |row, key, label, names: &[String]| {
            let (picker, button) = FolderPicker::new(key, names, &data.folders);
            attach(&schedule, row, label, button.upcast_ref());
            folders.push(picker);
        };
        if account.imap.is_some() && !account.receives_graph() {
            folder(1, "watch", "Watch for instant updates", &policy.watch);
        }
        folder(2, "exclude", "Skip these folders", &policy.exclude);
        settings.field(&schedule, 3, &account.name, "When a local mail file is deleted", &["sync","local_delete"],
            Kind::LabeledChoice(&["trash","expunge","ignore"], &["Move to server Trash", "Delete permanently on server", "Keep on server"]),
            "Applies when another program deletes a file from your Maildir.");
        let delete = schedule.child_at(1, 3).and_downcast::<gtk::DropDown>().unwrap();
        let note = Settings::account_detail(&schedule, 4, "", "");
        let explain = move |choice: &gtk::DropDown| note.set_text(match choice.selected() {
            0 => "Deleting a file outside Thurn moves the message to Trash on the server and your other devices.",
            1 => "Deleting a file outside Thurn permanently deletes the server copy without moving it to Trash.",
            _ => "Deleting a file outside Thurn leaves the server copy unchanged.",
        });
        explain(&delete);
        delete.connect_selected_notify(explain);
        Self { quantities, folders, summary }
    }

    pub(super) fn update_summary(&self) {
        let describe = || -> anyhow::Result<String> {
            let mut parts: Vec<String> = Vec::new();
            for q in &self.quantities {
                if matches!(q.units, Units::Interval) { continue; }
                let amount = q.amount()?;
                let limit = || {
                    let unit = q.unit.selected_item().and_downcast::<gtk::StringObject>().unwrap();
                    format!("{} {}", q.number.text().trim(), unit.string())
                };
                let part = match (q.key, amount) {
                    ("headers", Amount::All) => "List all messages.".into(),
                    ("headers", Amount::None) => return Ok("No new message headers will be downloaded.".into()),
                    ("headers", _) => format!("List messages from the last {}.", limit()),
                    ("bodies", Amount::None) => {
                        parts.push("Download messages when you open them.".into());
                        break;
                    }
                    ("bodies", Amount::All) => "Keep all listed messages offline.".into(),
                    ("bodies", _) => format!("Keep the last {} offline.", limit()),
                    ("attachments", Amount::All) => "Include all attachments.".into(),
                    ("attachments", Amount::None | Amount::Limit(0)) => "Download attachments on demand.".into(),
                    ("attachments", _) => format!("Include attachments up to {} each.", limit()),
                    ("max_body_size", _) => format!("Messages over {} download when opened.", limit()),
                    _ => continue,
                };
                parts.push(part);
            }
            Ok(parts.join(" "))
        };
        self.summary.set_text(&describe().unwrap_or_else(|e| e.to_string()));
    }

    pub(super) fn edits(&self) -> anyhow::Result<Edits> {
        let mut edits = Vec::new();
        for q in &self.quantities {
            if let Some(value) = q.edit()? {
                edits.push((vec!["sync".into(), q.key.into()], value));
            }
        }
        for f in &self.folders {
            let names = f.selected.borrow();
            if names.len() != f.initial.len() || !names.iter().all(|n| f.initial.contains(n)) {
                edits.push((vec!["sync".into(), f.key.into()], Value::List(names.clone())));
            }
        }
        Ok(edits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a GTK display"]
    fn sync_controls_preserve_defaults_and_custom_values() {
        gtk::init().unwrap();
        let modes = Some(["All messages", "When opened", "From the past"]);
        let (age, _) = Quantity::new("bodies", "Bodies", Amount::Limit(365), Units::Age, modes);
        assert_eq!(age.number.text(), "1");
        assert_eq!(age.unit.selected(), 3);
        assert_eq!(age.edit().unwrap(), None);
        age.number.set_text("2");
        assert_eq!(age.edit().unwrap(), Some(Value::Str("730d".into())));
        age.mode.as_ref().unwrap().set_selected(1);
        assert_eq!(age.edit().unwrap(), Some(Value::Str("none".into())));
        let (size, _) = Quantity::new("max_body_size", "Size", Amount::Limit(12345), Units::Size, None);
        assert_eq!(size.number.text(), "12345");
        assert_eq!(size.edit().unwrap(), None);
        size.number.set_text("25");
        size.unit.set_selected(2);
        assert_eq!(size.edit().unwrap(), Some(Value::Str((25 << 20).to_string())));
        let (interval, _) = Quantity::new("poll_interval", "Interval", Amount::Limit(300), Units::Interval, None);
        assert_eq!(interval.number.text(), "5");
        interval.number.set_text("0");
        assert!(interval.edit().is_err());

        let names = vec!["INBOX".into(), "Accounts, Europe".into()];
        let (picker, menu) = FolderPicker::new("watch", &names, &[]);
        let form = SyncForm { quantities: vec![age, size, interval], folders: vec![picker], summary: gtk::Label::new(None) };
        form.update_summary();
        assert_eq!(form.summary.text(), "Download messages when you open them.");
        let [age, _, interval] = &form.quantities[..] else { unreachable!() };
        age.mode.as_ref().unwrap().set_selected(2);
        form.update_summary();
        assert_eq!(form.summary.text(), "Keep the last 2 years offline. Messages over 25 MiB download when opened.");
        age.number.set_text("1");
        interval.number.set_text("5");
        form.quantities[1].number.set_text("12345");
        form.quantities[1].unit.set_selected(0);
        assert!(form.edits().unwrap().is_empty());
        let panel = menu.popover().unwrap().child().unwrap();
        let custom = panel.last_child().unwrap();
        let entry = custom.first_child().and_downcast::<gtk::Entry>().unwrap();
        entry.set_text("Future folder");
        custom.last_child().and_downcast::<gtk::Button>().unwrap().emit_clicked();
        assert_eq!(form.edits().unwrap()[0].1, Value::List(vec!["INBOX".into(), "Accounts, Europe".into(), "Future folder".into()]));
    }
}

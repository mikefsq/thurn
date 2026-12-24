//! Values behind the settings screens. The screens name each field by its config path.
use crate::ui::settings as area;
use slint::{Model, ModelRc, SharedString, VecModel};
use std::{cell::RefCell, rc::Rc};
use thurn_app::accounts::{AccountSettings, Value};

pub type Edits = Vec<(Vec<String>, Value)>;

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Text,
    /// Carries the label for its error.
    Port(&'static str),
    Number,
    Int,
    /// Comma separated.
    List,
    Dir,
    /// Starts blank and goes to secure storage, never to config.toml.
    Secret,
    Check,
    /// An absent setting is on.
    CheckOn,
    /// Stored as one of two words, "off" when unticked and `.0` when ticked. Absent is on.
    Toggle(&'static str),
    Choice(&'static [&'static str]),
    /// First choice removes the setting. The rest stand for `values`.
    Options,
    Spin,
    /// Any number of entries.
    Picks,
    /// Counts for unsaved changes only. Its owner writes the edit.
    Extra,
}

#[derive(Clone, Default, PartialEq)]
struct Now { text: String, on: bool, index: i32, chosen: Vec<String> }

pub struct Field {
    path: Vec<String>,
    kind: Kind,
    original: Option<String>,
    start: Now,
    now: Now,
    values: Vec<String>,
    pick_labels: Vec<String>,
    labels: ModelRc<SharedString>,
    hint: SharedString,
    enabled: bool,
}

impl Field {
    pub fn hint(&mut self, hint: impl Into<SharedString>) -> &mut Self { self.hint = hint.into(); self }

    /// Labels of a drop-down filled by Rust.
    pub fn labels(&mut self, labels: impl IntoIterator<Item = impl Into<SharedString>>) -> &mut Self {
        let labels: Vec<SharedString> = labels.into_iter().map(Into::into).collect();
        // Drop-down redraws its value only for another model.
        if !self.labels.iter().eq(labels.iter().cloned()) { self.labels = ModelRc::new(VecModel::from(labels)); }
        self
    }

    /// `labels` has one entry more than `values`, for the unset choice in front.
    pub fn options(&mut self, values: Vec<String>, labels: impl IntoIterator<Item = impl Into<SharedString>>) -> &mut Self {
        let at = self.original.as_ref().and_then(|o| values.iter().position(|v| v == o));
        self.values = values;
        self.at(at.map_or(0, |i| i as i32 + 1)).labels(labels)
    }

    /// Starting index of a drop-down or number.
    pub fn at(&mut self, index: i32) -> &mut Self {
        self.start.index = index;
        self.now.index = index;
        self
    }

    /// Values and labels of a multiple choice, with the chosen values.
    pub fn picks(&mut self, items: Vec<(String, String)>, chosen: &[String]) -> &mut Self {
        (self.values, self.pick_labels) = items.into_iter().unzip();
        self.start.chosen = chosen.to_vec();
        self.now.chosen = chosen.to_vec();
        self
    }

    pub fn starts_on(&mut self, on: bool) -> &mut Self {
        self.start.on = on;
        self.now.on = on;
        self
    }

    pub fn starts_as(&mut self, text: impl Into<String>) -> &mut Self {
        self.start.text = text.into();
        self.now.text.clone_from(&self.start.text);
        self
    }

    fn value(&self) -> Result<Option<Value>, String> {
        let removed = || self.original.is_some().then_some(Value::Remove);
        let name = || self.path.join(".");
        Ok(match self.kind {
            Kind::Text | Kind::Port(_) | Kind::Number | Kind::Int | Kind::List | Kind::Dir => {
                let t = self.now.text.trim();
                if t.is_empty() { return Ok(removed()); }
                Some(match self.kind {
                    Kind::Port(label) => match t.parse() {
                        Ok(n @ 1..=65535) => Value::Int(n),
                        _ => return Err(format!("{label} · Enter a port between 1 and 65535.")),
                    },
                    Kind::Number => match t.replace(',', ".").parse::<f64>() {
                        Ok(n) if n >= 0. => Value::Float(n),
                        _ => return Err(format!("{}: not a number", name())),
                    },
                    Kind::Int if name() == "filters.batch_messages" && t.parse::<std::num::NonZeroU32>().is_err() =>
                        return Err("Enter at least 1 message per scan.".into()),
                    Kind::Int => Value::Int(t.parse().map_err(|_| format!("{}: not a whole number", name()))?),
                    Kind::List => Value::List(t.split(',').map(|x| x.trim().to_owned()).filter(|x| !x.is_empty()).collect()),
                    Kind::Dir => {
                        let path = thurn_base::expand_home(t);
                        if !path.is_absolute() {
                            return Err(format!("{}: give the whole path (like /mnt/data/mail or ~/mail)", name()));
                        }
                        std::fs::create_dir_all(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                        Value::Str(t.into())
                    }
                    _ => Value::Str(t.into()),
                })
            }
            Kind::Check | Kind::CheckOn => Some(Value::Bool(self.now.on)),
            Kind::Toggle(on) => Some(Value::Str(if self.now.on { on } else { "off" }.into())),
            Kind::Choice(values) => values.get(self.now.index as usize).map(|v| Value::Str((*v).into())),
            Kind::Options => match (self.now.index as usize).checked_sub(1).and_then(|i| self.values.get(i)) {
                Some(v) => Some(Value::Str(v.clone())),
                None => removed(),
            },
            Kind::Spin => Some(Value::Int(self.now.index.into())),
            Kind::Picks => Some(Value::List(self.now.chosen.clone())),
            // Verified copy goes to secure storage first, then the plain value leaves config.toml.
            Kind::Secret => removed(),
            Kind::Extra => None,
        })
    }

    fn changed(&self) -> bool {
        // Spaces around a value are no change.
        let text = |now: &Now| if self.kind == Kind::Secret { now.text.clone() } else { now.text.trim().to_owned() };
        let order = |now: &Now| { let mut c = now.chosen.clone(); c.sort(); c };
        order(&self.now) != order(&self.start) || text(&self.now) != text(&self.start) || self.now.on != self.start.on || self.now.index != self.start.index
    }
}

#[derive(Default)]
pub struct Form { fields: Vec<Field> }

impl Form {
    /// Field at a dotted config path, showing the saved value.
    pub fn field(&mut self, values: &AccountSettings, key: &str, kind: Kind) -> &mut Field {
        self.field_or(values, key, kind, None)
    }

    /// `absent` stands in for a value missing from config.toml.
    pub fn field_or(&mut self, values: &AccountSettings, key: &str, kind: Kind, absent: Option<&str>) -> &mut Field {
        let path: Vec<&str> = key.split('.').collect();
        let original = values.get(&path).or_else(|| absent.map(str::to_owned));
        let saved = original.as_deref();
        let start = Now {
            text: if kind == Kind::Secret { String::new() } else { saved.unwrap_or_default().into() },
            on: match kind {
                Kind::Check => saved == Some("true"),
                Kind::CheckOn => saved != Some("false"),
                Kind::Toggle(_) => saved != Some("off"),
                _ => false,
            },
            chosen: vec![],
            index: match kind {
                Kind::Choice(values) => values.iter().position(|v| Some(*v) == saved).unwrap_or(0) as i32,
                Kind::Spin => saved.and_then(|v| v.parse().ok()).unwrap_or(0),
                _ => 0,
            },
        };
        let hint = if kind == Kind::Secret && original.is_some() { "(unchanged)" } else { "" };
        self.push(Field {
            path: path.into_iter().map(str::to_owned).collect(), kind, original, now: start.clone(), start,
            values: vec![], pick_labels: vec![], labels: Default::default(), hint: hint.into(), enabled: true,
        })
    }

    /// Field without a config path of its own.
    pub fn extra(&mut self, key: &str) -> &mut Field { self.field(&AccountSettings::default(), key, Kind::Extra) }

    fn push(&mut self, field: Field) -> &mut Field {
        self.fields.push(field);
        self.fields.last_mut().unwrap()
    }

    pub fn get(&self, key: &str) -> Option<&Field> { self.fields.iter().find(|f| f.path.iter().map(String::as_str).eq(key.split('.'))) }

    fn at(&mut self, key: &str) -> Option<&mut Field> {
        self.fields.iter_mut().find(|f| f.path.iter().map(String::as_str).eq(key.split('.')))
    }

    pub fn has(&self, path: &[String]) -> bool { self.fields.iter().any(|f| f.path == path) }

    pub fn text(&self, key: &str) -> &str { self.get(key).map_or("", |f| &f.now.text) }
    pub fn on(&self, key: &str) -> bool { self.get(key).is_some_and(|f| f.now.on) }
    pub fn index(&self, key: &str) -> i32 { self.get(key).map_or(0, |f| f.now.index) }
    pub fn enabled(&self, key: &str) -> bool { self.get(key).is_none_or(|f| f.enabled) }

    pub fn chosen(&self, key: &str) -> &[String] { self.get(key).map_or(&[], |f| &f.now.chosen) }

    pub fn set_picks(&mut self, key: &str, items: Vec<(String, String)>, chosen: &[String]) {
        if let Some(field) = self.at(key) { field.picks(items, chosen); }
    }

    pub fn baseline_on(&mut self, key: &str, value: bool) {
        if let Some(field) = self.at(key) { field.starts_on(value); }
    }

    pub fn changed_field(&self, key: &str) -> bool { self.get(key).is_some_and(Field::changed) }

    pub fn pick(&mut self, key: &str, index: usize, on: bool) {
        let Some(f) = self.at(key) else { return };
        let Some(value) = f.values.get(index).cloned() else { return };
        if key == "storage.accounts" && on {
            if value == "*" { f.now.chosen.clear(); }
            else { f.now.chosen.retain(|v| v != "*"); }
        }
        f.now.chosen.retain(|v| *v != value);
        if on { f.now.chosen.push(value); }
    }

    /// Choose a typed entry, new or listed.
    pub fn add_pick(&mut self, key: &str, text: &str) {
        let text = text.trim();
        let Some(f) = self.at(key).filter(|_| !text.is_empty()) else { return };
        let index = f.values.iter().position(|v| v == text).unwrap_or_else(|| {
            f.values.push(text.into());
            f.pick_labels.push(text.into());
            f.values.len() - 1
        });
        self.pick(key, index, true);
    }

    /// Take `text` as the saved value.
    pub fn restart(&mut self, key: &str, text: &str) { if let Some(f) = self.at(key) { f.starts_as(text); } }

    pub fn set_text(&mut self, key: &str, text: impl Into<String>) { if let Some(f) = self.at(key) { f.now.text = text.into(); } }
    pub fn set_on(&mut self, key: &str, on: bool) { if let Some(f) = self.at(key) { f.now.on = on; } }
    pub fn set_index(&mut self, key: &str, index: i32) { if let Some(f) = self.at(key) { f.now.index = index; } }
    pub fn set_hint(&mut self, key: &str, hint: &str) { if let Some(f) = self.at(key) { f.hint = hint.into(); } }
    pub fn set_labels(&mut self, key: &str, labels: &[&str]) { if let Some(f) = self.at(key) { f.labels(labels.iter().copied()); } }
    pub fn enable(&mut self, key: &str, on: bool) { if let Some(f) = self.at(key) { f.enabled = on; } }

    pub fn changed(&self, key: &str) -> bool { self.get(key).is_some_and(Field::changed) }
    pub fn dirty(&self) -> bool { self.fields.iter().any(Field::changed) }

    /// Config edits of all changed fields, or what to tell the user.
    pub fn edits(&self) -> Result<Edits, String> {
        let mut edits = vec![];
        for f in self.fields.iter().filter(|f| f.changed() && (f.kind != Kind::Secret || f.enabled)) {
            if let Some(value) = f.value()? { edits.push((f.path.clone(), value)); }
        }
        Ok(edits)
    }

    /// Entered credentials with their kind in secure storage.
    /// An own calendar password comes before a shared DAV entry that it replaces.
    pub fn passwords(&self) -> Vec<(&'static str, String)> {
        let mut found: Vec<_> = self.fields.iter()
            .filter(|f| f.kind == Kind::Secret && f.enabled && !f.now.text.is_empty())
            .map(|f| (secret_kind(&f.path), f.now.text.clone())).collect();
        found.sort_by_key(|(kind, _)| *kind != "cal");
        found
    }

    /// Show "(unchanged)" for a password that only secure storage holds.
    pub fn stored_secrets(&self) -> Vec<(String, &'static str)> {
        if !thurn_auth::secrets::enabled() { return vec![]; }
        self.fields.iter().filter(|f| f.kind == Kind::Secret && f.original.is_none())
            .map(|f| (f.path.join("."), secret_kind(&f.path))).collect()
    }
}

/// DAV credentials can have an entry apart from the mail account.
fn secret_kind(path: &[String]) -> &'static str {
    match path[0].as_str() { "dav" => "dav", "cal" => "cal", _ => "password" }
}

/// Connect one window. `changed` gets the key after each edit by the user.
pub fn wire(global: &area::Form<'_>, form: &Rc<RefCell<Form>>, changed: impl Fn(&str) + 'static) {
    let f = form.clone();
    global.on_text(move |_, key| f.borrow().text(&key).into());
    let f = form.clone();
    global.on_on(move |_, key| f.borrow().on(&key));
    let f = form.clone();
    global.on_index(move |_, key| f.borrow().index(&key));
    let f = form.clone();
    global.on_choices(move |_, key| f.borrow().get(&key).map_or_else(ModelRc::default, |f| f.labels.clone()));
    let f = form.clone();
    global.on_hint(move |_, key| f.borrow().get(&key).map(|f| f.hint.clone()).unwrap_or_default());
    let f = form.clone();
    global.on_enabled(move |_, key| f.borrow().enabled(&key));
    let f = form.clone();
    global.on_picks(move |_, key| f.borrow().get(&key).map_or_else(ModelRc::default, |f| ModelRc::new(VecModel::from_iter(
        f.values.iter().zip(&f.pick_labels).map(|(v, label)| area::Pick { label: label.into(), on: f.now.chosen.contains(v) })))));
    let changed = Rc::new(changed);
    let (f, c) = (form.clone(), changed.clone());
    global.on_pick(move |key, index, on| { f.borrow_mut().pick(&key, index as usize, on); c(&key); });
    let (f, c) = (form.clone(), changed.clone());
    global.on_add_pick(move |key, text| { f.borrow_mut().add_pick(&key, &text); c(&key); });
    let (f, c) = (form.clone(), changed.clone());
    global.on_set_text(move |key, text| { f.borrow_mut().set_text(&key, text); c(&key); });
    let (f, c) = (form.clone(), changed.clone());
    global.on_set_on(move |key, on| { f.borrow_mut().set_on(&key, on); c(&key); });
    let f = form.clone();
    global.on_set_index(move |key, index| { f.borrow_mut().set_index(&key, index); changed(&key); });
}

/// Every row asks again. Call after changing the form from Rust.
pub fn refresh(global: &area::Form<'_>) { global.set_rev(global.get_rev() + 1); }

/// Message under a field, which gets the focus. "" key clears it.
pub fn show_error(global: &area::Form<'_>, key: &str, text: &str) {
    global.set_error_key(key.into());
    global.set_error(text.into());
    if !key.is_empty() { focus(global, key); }
}

pub fn focus(global: &area::Form<'_>, key: &str) {
    global.set_focus_key(key.into());
    global.set_focus_rev(global.get_focus_rev() + 1);
}

#[test]
fn edits_follow_the_kind_of_each_field() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("config.toml");
    std::fs::write(&file, "[view]\nnotify = false\n[calendar]\nweek_start = \"sunday\"\nday_start = 8\n[filters]\nspam = \"off\"\n")?;
    let values = AccountSettings::read(&file, "")?;
    let mut form = Form::default();
    form.field(&values, "calendar.week_start", Kind::Choice(&["monday", "sunday"]));
    form.field(&values, "calendar.day_start", Kind::Port("Working day from"));
    form.field(&values, "calendar.reminders", Kind::CheckOn);
    form.field(&values, "filters.spam", Kind::Toggle("auto"));
    form.field(&values, "auth.password", Kind::Secret);
    form.field(&values, "compose.default", Kind::Options).options(vec!["a".into()], ["Automatic", "A"]);
    assert_eq!((form.index("calendar.week_start"), form.on("calendar.reminders"), form.on("filters.spam")), (1, true, false));
    assert!(!form.dirty() && form.edits().unwrap().is_empty());
    form.set_text("calendar.day_start", " 8 ");
    assert!(!form.dirty());
    form.set_text("calendar.day_start", "70000");
    assert_eq!(form.edits().unwrap_err(), "Working day from · Enter a port between 1 and 65535.");
    form.set_text("calendar.day_start", "");
    form.set_index("calendar.week_start", 0);
    form.set_on("filters.spam", true);
    form.set_text("auth.password", "secret");
    form.set_index("compose.default", 1);
    let edits: Vec<_> = form.edits().unwrap().into_iter().map(|(path, value)| (path.join("."), value)).collect();
    assert_eq!(edits, [("calendar.week_start".into(), Value::Str("monday".into())), ("calendar.day_start".into(), Value::Remove),
        ("filters.spam".into(), Value::Str("auto".into())), ("compose.default".into(), Value::Str("a".into()))]);
    assert_eq!(form.passwords(), [("password", "secret".to_owned())]);
    form.enable("auth.password", false);
    assert!(form.passwords().is_empty());
    Ok(())
}

//! Project and tag chooser. The outline shortcuts and the details pane stage changes in the same form.
use super::*;
use slint::LogicalPosition as Point;
use crate::ui::tasks::TaskPicker;
use organize::Edits;
use slint::ComponentHandle;

#[derive(Clone)]
pub(super) enum Destination { Existing(Option<cal::TaskBinding>), Create(String) }

#[derive(Clone)]
enum Choice { Project(Destination, String), Tag(String) }

struct Shown { choice: Choice, active: bool, created: bool }

/// Where to return focus and whether to commit the choice immediately.
#[derive(Clone, Copy, PartialEq)]
enum Origin { Inspector, Inbox, Outline }

/// Open chooser.
pub struct Picks {
    project: bool,
    origin: Origin,
    options: Vec<(String, Choice)>,
    /// Tags of each selected task.
    values: Vec<Vec<String>>,
    can_create: bool,
    dest: String,
    edits: Edits,
    rows: Vec<Shown>,
}

impl Picks {
    fn filter(&mut self, text: &str) -> Vec<slint::SharedString> {
        let name = text.trim();
        let q = name.to_lowercase();
        let mut exact = false;
        let mut shown = vec![];
        self.rows.clear();
        for (title, choice) in &self.options {
            if !title.to_lowercase().contains(&q) { continue; }
            let mut prefix = "";
            if let Choice::Tag(tag) = choice {
                exact |= tag.to_lowercase() == q;
                let n = self.values.iter().filter(|v| v.iter().any(|s| s.to_lowercase() == tag.to_lowercase())).count();
                prefix = match self.edits.get(tag) {
                    Some(true) => "✓  ",
                    Some(false) => "□  ",
                    None if n == self.values.len() => "✓  ",
                    None if n > 0 => "−  ",
                    None => "□  ",
                };
            } else if let Choice::Project(_, project_name) = choice {
                exact |= project_name.to_lowercase() == q;
            }
            shown.push(format!("{prefix}{title}").into());
            self.rows.push(Shown { choice: choice.clone(), active: prefix.starts_with('✓'), created: false });
        }
        if self.can_create && !q.is_empty() && !exact && (self.project || !q.contains(',')) {
            let (title, choice) = if self.project {
                (format!("Create “{name}” in {}", self.dest), Choice::Project(Destination::Create(name.into()), name.into()))
            } else {
                (format!("Create “{name}”"), Choice::Tag(name.into()))
            };
            shown.push(title.as_str().into());
            self.rows.push(Shown { choice, active: false, created: true });
        }
        shown
    }
}

pub(super) fn wire(w: &Rc<TaskWindow>, p: TaskPicker<'_>) {
    let weak = Rc::downgrade(w);
    p.on_typed(move |text| if let Some(w) = weak.upgrade() { w.filter_picks(&text); });
    let weak = Rc::downgrade(w);
    p.on_chosen(move |i| if let Some(w) = weak.upgrade() { w.choose_pick(i as usize); });
    let weak = Rc::downgrade(w);
    p.on_apply(move || if let Some(w) = weak.upgrade() { w.apply_picks(); });
    let weak = Rc::downgrade(w);
    p.on_close(move || if let Some(w) = weak.upgrade() {
        w.close_picks();
    });
}

impl TaskWindow {
    fn picker_ui(&self, f: impl FnOnce(TaskPicker<'_>)) {
        let quick = self.quick.borrow().as_ref().map(|q| q.window.clone_strong());
        match quick {
            Some(q) => f(q.global()),
            None => f(self.window.global()),
        }
    }

    pub(super) fn quick_pick(self: &Rc<Self>, project: bool) {
        if !self.organizing() && !self.ready() { return; }
        if !self.check_field(&self.selected(), if project { "Project" } else { "Tags" }) { return; }
        self.picker(self.row_anchor(), project, true);
    }

    pub(super) fn picker(self: &Rc<Self>, at: Point, project: bool, from_outline: bool) {
        if self.picking.get() || self.busy.get() { return; }
        let m = self.model();
        let form = self.editing.borrow();
        let Some(f) = form.as_ref() else { return };
        let Some((list, values)) = f.assignment_data(project) else {
            return self.say(if project { "Choose one writable list that supports subtasks." } else { "Choose a writable list with tag support." });
        };
        let mut options = vec![];
        if project {
            for (i, r) in m.items.iter().enumerate() {
                if !r.workflow.project || r.finished() || m.context[i].unresolved || f.contains_branch(&m, i) { continue; }
                let index = m.index(r.task.calendar);
                if !f.accepts_project(&m.lists[index]) { continue; }
                let title = format!("{}  —  {}", r.task.summary, m.labels[index]);
                options.push((title, Choice::Project(Destination::Existing(Some(r.task.binding.clone())), r.task.summary.clone())));
            }
            options.sort_by_cached_key(|(title, _)| title.to_lowercase());
            options.insert(0, ("No project · move to top level".to_owned(), Choice::Project(Destination::Existing(None), "Find or create a project".into())));
        } else {
            let p = self.prefs.borrow();
            for id in p.organize.ordered() {
                let t = &p.organize.tags[&id];
                if !t.dropped { options.push((p.organize.path(&id), Choice::Tag(t.name.clone()))); }
            }
            for name in values.iter().flatten() {
                if !options.iter().any(|(_, o)| matches!(o, Choice::Tag(n) if n.to_lowercase() == name.to_lowercase())) {
                    options.push((name.clone(), Choice::Tag(name.clone())));
                }
            }
        }
        let heading = if values.len() > 1 { format!("{} tasks selected", values.len()) } else { String::new() };
        let origin = if !from_outline { Origin::Inspector } else if self.organizing() { Origin::Inbox } else { Origin::Outline };
        let picks = Picks {
            project, origin, options, values,
            can_create: !project || list.is_some_and(Calendar::can_create_task),
            dest: list.map(|c| m.labels[m.index(c.id)].clone()).unwrap_or_default(),
            edits: Edits::new(),
            rows: vec![],
        };
        drop(form);
        self.picks.replace(Some(picks));
        self.picking.set(true);
        self.picker_ui(|p| {
            p.set_project(project);
            p.set_heading(heading.into());
            p.set_text("".into());
            p.set_anchor_x(at.x);
            p.set_anchor_y(at.y);
        });
        self.filter_picks("");
        self.picker_ui(|p| p.set_open(true));
    }

    fn filter_picks(&self, text: &str) {
        let Some(rows) = self.picks.borrow_mut().as_mut().map(|p| p.filter(text)) else { return };
        self.picker_ui(|p| {
            p.set_rows(slint::ModelRc::new(slint::VecModel::from(rows)));
            p.set_selected(0);
        });
    }

    fn close_picks(&self) -> Option<Picks> {
        self.picker_ui(|p| p.set_open(false));
        self.picking.set(false);
        let picks = self.picks.take()?;
        if picks.origin != Origin::Inspector { self.focus_selection(); }
        Some(picks)
    }

    fn choose_pick(self: &Rc<Self>, i: usize) {
        let choice = {
            let mut picks = self.picks.borrow_mut();
            let Some(p) = picks.as_mut() else { return };
            let Some(Shown { choice, active, created }) = p.rows.get(i) else { return };
            match choice {
                Choice::Project(dest, title) => Some((dest.clone(), title.clone())),
                Choice::Tag(name) => {
                    let (name, on, created) = (name.clone(), !active, *created);
                    if created { p.options.push((name.clone(), Choice::Tag(name.clone()))); }
                    p.edits.insert(name, on);
                    None
                }
            }
        };
        let Some((dest, title)) = choice else {
            self.picker_ui(|p| p.set_text("".into()));
            return self.filter_picks("");
        };
        let Some(picks) = self.close_picks() else { return };
        self.change(|f| f.assign(dest, &title));
        if picks.origin == Origin::Outline { self.save_form(false); }
    }

    fn apply_picks(self: &Rc<Self>) {
        let Some(picks) = self.close_picks() else { return };
        if !picks.edits.is_empty() {
            self.change_tags(|f| f.apply_tags(&picks.edits));
            if picks.origin == Origin::Outline { self.save_form(false); }
        }
    }
}

//! Project and tag chooser. The outline shortcuts and the details pane stage changes in the same form.
use super::*;
use slint::LogicalPosition as Point;
use crate::ui::tasks::TaskPicker;
use organize::Edits;
use slint::ComponentHandle;

#[derive(Clone)]
pub(super) enum Destination { Existing(Option<cal::TaskBinding>), Create(String) }

#[derive(Clone)]
enum Choice { Project(Destination), Tag(String) }

struct Shown { title: String, choice: Choice, active: bool, created: bool }

/// Open chooser.
pub struct Picks {
    project: bool,
    /// Save at once. Set when opened from the outline.
    immediate: bool,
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
            } else {
                exact |= title.rsplit(" › ").next().is_some_and(|s| s.to_lowercase() == q);
            }
            shown.push(format!("{prefix}{title}").into());
            self.rows.push(Shown { title: title.clone(), choice: choice.clone(), active: prefix.starts_with('✓'), created: false });
        }
        if self.can_create && !q.is_empty() && !exact && (self.project || !q.contains(',')) {
            let (title, choice) = if self.project {
                (format!("Create “{name}” in {}", self.dest), Choice::Project(Destination::Create(name.into())))
            } else {
                (format!("Create “{name}”"), Choice::Tag(name.into()))
            };
            shown.push(title.as_str().into());
            self.rows.push(Shown { title, choice, active: false, created: true });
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
        let outline = w.close_picks().is_some_and(|p| p.immediate);
        if outline { w.focus_selection(); }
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
        if !self.ready() || !self.check_field(&self.selected(), if project { "Project" } else { "Tags" }) { return; }
        self.picker(self.row_anchor(), project, true);
    }

    pub(super) fn picker(self: &Rc<Self>, at: Point, project: bool, immediate: bool) {
        if self.picking.get() || self.busy.get() { return; }
        let m = self.model();
        let form = self.editing.borrow();
        let Some(f) = form.as_ref() else { return };
        let Some((list, values)) = f.assignment_data(project) else {
            return self.say(if project { "Choose one writable list that supports subtasks." } else { "Choose a writable list with tag support." });
        };
        let mut options = vec![];
        if project {
            options.push(("No project · move to top level".to_owned(), Choice::Project(Destination::Existing(None))));
            for (i, r) in m.items.iter().enumerate() {
                if r.task.calendar == list.id && r.workflow.project && !r.finished() && !m.context[i].unresolved && !f.contains_branch(&m, i) {
                    options.push((m.path(i), Choice::Project(Destination::Existing(Some(r.task.binding.clone())))));
                }
            }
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
        let picks = Picks {
            project, immediate, options, values,
            can_create: !project || list.can_create_task(),
            dest: m.labels[m.index(list.id)].clone(),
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
        self.picks.take()
    }

    fn choose_pick(self: &Rc<Self>, i: usize) {
        let choice = {
            let mut picks = self.picks.borrow_mut();
            let Some(p) = picks.as_mut() else { return };
            let Some(Shown { title, choice, active, created }) = p.rows.get(i) else { return };
            match choice {
                Choice::Project(dest) => Some((dest.clone(), title.clone())),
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
        let immediate = self.close_picks().is_some_and(|p| p.immediate);
        self.change(|f| f.assign(dest, &title));
        self.finish_picks(immediate);
    }

    fn apply_picks(self: &Rc<Self>) {
        let Some(picks) = self.close_picks() else { return };
        if !picks.edits.is_empty() {
            self.change_tags(|f| f.apply_tags(&picks.edits));
            self.finish_picks(picks.immediate);
        } else if picks.immediate {
            self.focus_selection();
        }
    }

    fn finish_picks(self: &Rc<Self>, immediate: bool) {
        if immediate {
            self.focus_selection();
            self.save_form(false);
        }
    }
}

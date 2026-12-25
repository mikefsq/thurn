//! Task rows: which ones, their selection, menu and keys.
use super::*;
use position::Place;
use slint::{Model as _, platform::Key};
use std::collections::{BTreeSet, HashMap};
use thurn_app::tasks::outline::{hierarchy, outline, scope};
use window::is;

/// One item of a context menu.
pub(super) type Command = (String, Run);
type Run = Rc<dyn Fn(&Rc<TaskWindow>)>;

pub(super) struct Layout<'a> {
    pub day: Date,
    pub project: Option<usize>,
    pub aggregate: bool,
    pub compact: bool,
    pub planning: bool,
    pub tagged: bool,
    pub view: &'a str,
    pub query: &'a str,
    pub cfg: Option<&'a thurn_app::config::Config>,
}

pub(super) fn strings(items: impl IntoIterator<Item = impl Into<SharedString>>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from_iter(items.into_iter().map(Into::into)))
}

impl TaskWindow {
    pub(super) fn connect_outline(self: &Rc<Self>) {
        let ui = self.window.global::<Outline>();
        ui.set_rows(self.rows.clone().into());
        macro_rules! with {
            ($on:ident, |$w:ident $(, $arg:ident)*| $body:expr) => {{
                let weak = Rc::downgrade(self);
                ui.$on(move |$($arg),*| if let Some($w) = weak.upgrade() { $body });
            }};
        }
        with!(on_press, |w, row| w.drag.pressed.set(row as usize));
        with!(on_click, |w, row, control, shift| w.click_row(row as usize, control, shift));
        with!(on_activate, |w, row| if w.ready() && w.select_rows([row as usize]) { w.inline() });
        let weak = Rc::downgrade(self);
        ui.on_open_menu(move |row| weak.upgrade().is_some_and(|w| w.row_menu(row as usize)));
        with!(on_menu_run, |w, item| {
            let run = w.menu.borrow().get(item as usize).map(|c| c.1.clone());
            if let Some(run) = run { run(&w) }
        });
        with!(on_toggle_done, |w, row, done| {
            let task = w.task_at(row as usize);
            if let Some(i) = task && w.model().items[i].task.done != done {
                if w.ready() { w.complete(&[i], done, false) } else { w.repaint_row(row as usize) }
            }
        });
        with!(on_project_action, |w, row, deadline| w.project_action(row as usize, deadline));
        with!(on_toggle_children, |w, row| w.toggle_children(row as usize));
        with!(on_tag, |w, _row, tag| if w.ready() { w.set_search(&thurn_app::tasks::search::term("tag", &tag)) });
        with!(on_mail, |w, row| if let Some(link) = w.task_at(row as usize).and_then(|i| w.model().items[i].workflow.source.clone()) {
            w.open_source(&link)
        });
        with!(on_date, |w, row, planned, x, y| if let Some(i) = w.task_at(row as usize) {
            w.date_popup(vec![i], Point::new(x, y), planned)
        });
        with!(on_flag, |w, row| if let Some(i) = w.task_at(row as usize) && w.ready() { w.toggle_flag(i) });
        with!(on_section, |w, row| {
            let key = match w.shown.borrow().get(row as usize) {
                Some(Some(planner::Row::Section(s))) => s.key.clone(),
                _ => return,
            };
            if w.ready() { w.toggle_section(&key) }
        });
        with!(on_event, |w, row| if let Some(Some(planner::Row::Event(e))) = w.shown.borrow().get(row as usize) { w.open_event(e) });
        let weak = Rc::downgrade(self);
        ui.on_key(move |text, ctrl, shift, alt| weak.upgrade().is_some_and(|w| w.row_key(&text, ctrl, shift, alt)));
    }

    pub(super) fn task_at(&self, row: usize) -> Option<usize> { self.visible.borrow().get(row).copied().flatten() }

    /// A refused checkbox click falls back to the model.
    fn repaint_row(&self, row: usize) {
        if let Some(data) = self.rows.row_data(row) { self.rows.set_row_data(row, data); }
    }

    /// Follow the visible order, skipping ancestor rows and search misses.
    pub(super) fn inbox_rows(&self) -> Vec<usize> {
        if self.window.global::<Outline>().get_inbox_count() == 0 { return vec![]; }
        self.shown.borrow().iter().enumerate().filter_map(|(n, row)| {
            matches!(row, Some(planner::Row::Task(_, true))).then_some(n)
        }).collect()
    }

    pub(super) fn browse_inbox(self: &Rc<Self>, step: i32) {
        if !self.ready() { return; }
        let rows = self.inbox_rows();
        let current = self.positions.selected.borrow().first().copied()
            .and_then(|row| rows.iter().position(|&n| n == row));
        let Some(index) = current.unwrap_or_default().checked_add_signed(step as isize) else { return };
        let Some(&row) = rows.get(index) else { return };
        self.select_row(row);
        self.show_details();
        if !self.narrow.get() { self.focus_selection(); }
    }

    fn click_row(self: &Rc<Self>, row: usize, control: bool, shift: bool) {
        self.window.invoke_focus_outline();
        if self.task_at(row).is_none() { return; }
        let done = if shift {
            let from = self.positions.anchor.get();
            self.select_rows(self.tasks_between(from, row))
        } else {
            let mut rows = if control { self.positions.selected.borrow().clone() } else { BTreeSet::new() };
            if !rows.remove(&row) { rows.insert(row); }
            self.select_rows(rows)
        };
        if !done { return; }
        if !shift { self.positions.anchor.set(row); }
        self.set_cursor(row);
    }

    fn tasks_between(&self, a: usize, b: usize) -> Vec<usize> {
        (a.min(b)..=a.max(b)).filter(|&n| self.task_at(n).is_some()).collect()
    }

    fn step(self: &Rc<Self>, to: usize, down: bool, control: bool, shift: bool) {
        let count = self.visible.borrow().len();
        let task = |n: &usize| self.task_at(*n).is_some();
        // Past the last task on this side means stay.
        let Some(row) = (if down { (to..count).find(task) } else { (0..=to.min(count.saturating_sub(1))).rev().find(task) }) else { return };
        if !control {
            let rows = if shift { self.tasks_between(self.positions.anchor.get(), row) } else { vec![row] };
            if !self.select_rows(rows) { return; }
            if !shift { self.positions.anchor.set(row); }
        }
        self.set_cursor(row);
    }

    fn select_cursor(self: &Rc<Self>, row: usize) -> bool {
        self.positions.selected.borrow().contains(&row) || self.select_rows([row])
    }

    /// Keys while the outline has the focus.
    fn row_key(self: &Rc<Self>, text: &str, ctrl: bool, shift: bool, alt: bool) -> bool {
        if self.picking.get() || self.entry.borrow().is_some() || self.inline_edit.get() { return false; }
        let cursor = self.cursor().filter(|&n| self.task_at(n).is_some());
        let last = self.visible.borrow().len().saturating_sub(1);
        if !alt {
            let at = cursor.unwrap_or(0);
            let page = 10;
            let step = match text {
                t if is(t, Key::UpArrow) => Some((at.saturating_sub(1), false)),
                t if is(t, Key::DownArrow) => Some((cursor.map_or(0, |n| n + 1), true)),
                t if is(t, Key::Home) => Some((0, true)),
                t if is(t, Key::End) => Some((last, false)),
                t if is(t, Key::PageUp) => Some((at.saturating_sub(page), true)),
                t if is(t, Key::PageDown) => Some(((at + page).min(last), false)),
                _ => None,
            };
            if let Some((to, down)) = step {
                self.step(to, down, ctrl, shift);
                return true;
            }
        }
        if ctrl && !alt && text == "a" {
            self.select_rows(self.tasks_between(0, last));
            return true;
        }
        let Some(row) = cursor else { return false };
        if ctrl && text == "v" {
            self.paste_rows();
            return true;
        }
        if alt { return false; }
        if ctrl && text == " " {
            self.click_row(row, true, false);
            return true;
        }
        let enter = is(text, Key::Return);
        let ours = !ctrl && matches!(text, "p" | "t" | "P" | "d" | "f") || enter || text == " " && !shift;
        if !ours { return false; }
        if !self.select_cursor(row) { return true; }
        match text {
            "d" | "P" => self.pick_dates(text == "P"),
            "f" => self.toggle_flags(),
            "p" | "t" => self.quick_pick(text == "p"),
            _ if enter && !ctrl => self.add_row(shift, None),
            _ => self.complete_by_key(),
        }
        true
    }

    fn project_action(self: &Rc<Self>, row: usize, deadline: bool) {
        if !self.ready() { return; }
        let Some(i) = self.task_at(row) else { return };
        let m = self.model();
        let ctx = &m.context[i];
        if !m.items[i].workflow.project { return; }
        if let Some(target) = if deadline { ctx.next_due } else { ctx.next_action } {
            // Reveal only the branch leading to the task, preserving the current workspace.
            let mut p = self.prefs.borrow_mut();
            let mut parent = m.context[target].parent;
            while let Some(j) = parent {
                p.collapsed.remove(&m.items[j].id());
                if j == i { break; }
                parent = m.context[j].parent;
            }
            drop(p);
            self.reveal(&m.items[target].id());
        } else if !deadline && ctx.end == i + 1 && self.select_rows([row]) {
            self.add_row(true, None);
        }
    }

    pub(super) fn fold_projects(self: &Rc<Self>, collapse: bool) {
        if !self.ready() { return; }
        let m = self.model();
        let mut p = self.prefs.borrow_mut();
        let mut branch = 0..0;
        for i in self.visible.borrow().iter().flatten().copied() {
            if !m.items[i].workflow.project || m.context[i].end == i + 1 { continue; }
            if branch.contains(&i) { continue; }
            branch = i..m.context[i].end;
            let id = m.items[i].id();
            if collapse { p.collapsed.insert(id); } else { p.collapsed.remove(&id); }
        }
        let selected: Vec<_> = self.selected().into_iter().map(|i| {
            let mut target = i;
            let mut parent = m.context[i].parent;
            while let Some(j) = parent {
                if p.collapsed.contains(&m.items[j].id()) { target = j; }
                parent = m.context[j].parent;
            }
            m.items[target].id()
        }).collect();
        drop(p);
        self.redraw(&selected);
    }

    fn toggle_children(self: &Rc<Self>, row: usize) {
        let Some(i) = self.task_at(row) else { return };
        if !self.ready() { return; }
        let m = self.model();
        let key = m.items[i].id();
        {
            let mut p = self.prefs.borrow_mut();
            if !p.collapsed.remove(&key) { p.collapsed.insert(key.clone()); }
        }
        // A hidden selection moves to the closed parent.
        let selected: Vec<_> = self.selected().into_iter()
            .map(|j| if j > i && j < m.context[i].end { key.clone() } else { m.items[j].id() }).collect();
        self.redraw(&selected);
    }

    fn toggle_flag(self: &Rc<Self>, i: usize) {
        let row = &self.model().items[i];
        let mut workflow = row.workflow.clone();
        workflow.flagged = !workflow.flagged;
        self.submit(vec![TaskAction::Edit(Box::new(row.clone()), TaskEdit::default(), workflow)], false);
    }

    fn row_menu(self: &Rc<Self>, row: usize) -> bool {
        let Some(i) = self.task_at(row) else { return false };
        if !self.ready() || !self.select_cursor(row) { return false; }
        self.window.invoke_focus_outline();
        self.set_cursor(row);
        let ids = self.selected();
        let m = self.model();
        let item = &m.items[i];
        let single = ids.len() == 1;
        let mut menu: Vec<Command> = vec![];
        let mut add = |name: String, f: Run| menu.push((name, f));
        add("Show Details".into(), Rc::new(|w| w.show_details()));
        if single && let Some((_, j)) = m.block_reason(i) && j != i {
            let (list, id) = (m.items[j].task.binding.list.id, m.items[j].id());
            add("Show Blocker".into(), Rc::new(move |w| w.jump(list.to_string(), &id)));
        }
        if single && let Some(tag) = item.task.categories.first() {
            let (view, id) = (format!("tag:{tag}"), item.id());
            add(format!("Show in Tags · {tag}"), Rc::new(move |w| w.jump(view.clone(), &id)));
        }
        if single { add("Show in Projects".into(), Rc::new(|w| w.show_project())); }
        add("Assign Project…".into(), Rc::new(|w| w.quick_pick(true)));
        add("Assign Tags…".into(), Rc::new(|w| w.quick_pick(false)));
        if single && let Some(source) = item.workflow.source.clone() {
            add("Open Original Email".into(), Rc::new(move |w| w.open_source(&source)));
        }
        if single { add("Reveal in List".into(), Rc::new(|w| w.reveal_selected())); }
        let writable = ids.iter().all(|&j| {
            let t = &m.items[j].task;
            t.check_edit(&m.lists[m.index(t.calendar)]).is_ok()
        });
        if writable {
            if single {
                add("Edit Title".into(), Rc::new(|w| w.inline()));
                add("Add Below".into(), Rc::new(|w| w.add_row(false, None)));
                add("Paste as Tasks…".into(), Rc::new(|w| w.paste_rows()));
                if m.lists[m.index(item.task.calendar)].task_capabilities().is_some_and(|c| c.hierarchy) {
                    add("Add Subtask".into(), Rc::new(|w| w.add_row(true, None)));
                }
            }
            if ids.iter().all(|&j| !m.items[j].task.cancelled) && let Some(done) = Self::completion_target(&m, &ids) {
                add(if done { "Complete" } else { "Reopen" }.into(), Rc::new(move |w| w.complete(&w.selected(), done, false)));
            }
            let flagged = ids.iter().all(|&j| m.items[j].workflow.flagged);
            add(if flagged { "Remove Flag" } else { "Flag" }.into(), Rc::new(move |w| w.adjust(if flagged { "unflag" } else { "flag" })));
            add("Set Plan…".into(), Rc::new(|w| w.pick_dates(true)));
            add("Set Deadline…".into(), Rc::new(|w| w.pick_dates(false)));
            add("Plan for Today".into(), Rc::new(|w| w.adjust("today")));
            add("Move to List…".into(), Rc::new(|w| w.move_list()));
            if ids.iter().any(|&j| m.context[j].end > j + 1) {
                add("Delete and Promote Children…".into(), Rc::new(|w| w.delete(false)));
                add("Delete Subtree…".into(), Rc::new(|w| w.delete(true)));
            } else {
                add("Delete…".into(), Rc::new(|w| w.delete(false)));
            }
        }
        self.window.global::<Outline>().set_menu(strings(menu.iter().map(|c| &c.0)));
        self.menu.replace(menu);
        true
    }

    /// Title editor inside the row.
    pub(super) fn inline(self: &Rc<Self>) {
        let Some(i) = self.single() else { return };
        if !self.ready() { return; }
        let Some(row) = self.positions.selected.borrow().first().copied() else { return };
        let Some((_, editable)) = self.form_title() else { return };
        if !editable {
            self.show_details();
            return self.say("This task is read only.");
        }
        self.window.global::<Outline>().set_edit_text(self.model().items[i].task.summary.as_str().into());
        self.inline_edit.set(true);
        self.dirty.set(true);
        self.set_cursor(row);
        self.set_editing(row, true);
    }

    fn set_editing(&self, row: usize, on: bool) {
        if let Some(mut data) = self.rows.row_data(row) {
            data.editing = on;
            self.rows.set_row_data(row, data);
        }
    }

    /// Clear the selection and take this row.
    pub(super) fn select_row(self: &Rc<Self>, row: usize) {
        if self.select_rows([row]) {
            self.positions.anchor.set(row);
            self.set_cursor(row);
        }
    }

    /// The title editor is part of the outline.
    pub(super) fn outline_focused(&self) -> bool { self.window.get_outline_focus() || self.inline_edit.get() }

    /// The outline takes no input while a worker writes.
    pub(super) fn set_busy(&self, busy: bool) {
        self.busy.set(busy);
        self.window.global::<Outline>().set_busy(busy);
    }

    /// Tick a task before its write ends.
    pub(super) fn show_done(&self, id: &str, done: bool) {
        for (n, place) in self.positions.rows.borrow().iter().enumerate() {
            if place.as_ref().is_some_and(|p| p.id == id) && let Some(mut row) = self.rows.row_data(n) {
                row.done = done;
                self.rows.set_row_data(n, row);
            }
        }
    }

    pub(super) fn selected(&self) -> Vec<usize> {
        let visible = self.visible.borrow();
        let ids: BTreeSet<_> = self.positions.selected.borrow().iter().filter_map(|&n| visible.get(n).copied().flatten()).collect();
        ids.into_iter().collect()
    }

    pub(super) fn selected_ids(&self) -> Vec<String> {
        let m = self.model();
        self.selected().iter().map(|&i| m.items[i].id()).collect()
    }

    pub(super) fn single(&self) -> Option<usize> {
        let s = self.selected();
        if let [i] = s[..] { return Some(i); }
        self.say("Select one task.");
        None
    }

    pub(super) fn reveal(self: &Rc<Self>, id: &str) {
        if !self.ready() { return; }
        let m = self.model();
        let Some(i) = m.items.iter().position(|r| r.id() == id) else {
            return self.say("Task unavailable. Check list visibility and refresh.");
        };
        // Keep the current view if the task is visible. A filtered or collapsed
        // task opens in its workspace, without making storage the default view.
        self.redraw(&[id.to_owned()]);
        if !self.selected_ids().iter().any(|key| key == id) {
            let item = &m.items[i];
            let view = if item.workflow.inbox && !item.finished() {
                "Inbox".to_owned()
            } else if let Some(p) = m.project_of(i) {
                format!("project:{}", m.items[p].id())
            } else if self.prefs.borrow().includes("All Tasks", item) {
                "All Tasks".to_owned()
            } else {
                item.task.binding.list.id.to_string()
            };
            self.jump(view, id);
        }
        self.focus_selection();
        self.show_details();
    }

    /// The outline shows tasks in their own order.
    pub(super) fn manual(&self) -> bool {
        let v = &self.prefs.borrow().view;
        self.saved_view.get().is_none() && self.search_text().trim().is_empty() && self.sort() == 0
            && (matches!(v.as_str(), "All Tasks" | "Projects")
                || !VIEWS.contains(&v.as_str()) && !v.starts_with("day:") && !v.starts_with("tag:"))
    }

    pub(super) fn draw(self: &Rc<Self>) { self.redraw(&self.selected_ids()); }

    pub(super) fn redraw(self: &Rc<Self>, ids: &[String]) { self.render(ids, None); }

    pub(super) fn render(self: &Rc<Self>, ids: &[String], replacement: Option<Model>) {
        if !self.held() { self.fill(ids, replacement); }
    }

    /// Build all rows. Drags use it to open a branch, everything else goes through `render`.
    pub(super) fn fill(self: &Rc<Self>, ids: &[String], replacement: Option<Model>) {
        let ui = self.window.global::<Outline>();
        let shell = self.window.global::<TaskShell>();
        let search = self.window.global::<TaskSearch>();
        let text = self.search_text();
        let sort = self.sort();
        let old_query = self.positions.drawn.replace((text.clone(), sort)).0;
        if self.prefs.borrow().view != "Today" || old_query != text { self.acknowledged.borrow_mut().clear(); }
        // Places outlive the model, row numbers do not.
        let previous = self.selected_places();
        let old_index = self.positions.selected.borrow().first().copied();
        let cursor = self.cursor().and_then(|n| self.place(n));
        let top = self.top();
        if let Some(model) = replacement {
            self.invalidate_events();
            self.prefs.borrow_mut().organize.import(&model);
            self.model.replace(Rc::new(model));
            self.navigation();
        }
        let m = self.model();
        let view = self.prefs.borrow().view.clone();
        let day = jiff::Zoned::now().date();
        let query = text.trim().to_lowercase();
        self.clear_planner();
        self.month_grid();
        let date_range = planner::range(&view);
        let saved = self.saved_view.get().and_then(|i| self.prefs.borrow().saved.get(i).cloned());
        let planning = saved.is_none() && (matches!(view.as_str(), "Today" | "Upcoming") || date_range.is_some());
        let review = saved.is_none() && view == "Review";
        let project = if review { self.review_panel(day) } else { m.project(&view) };
        let history = saved.is_none() && view == "Changed";
        let mut shown = if history {
            let prefs = self.prefs.borrow();
            let matches = scope(&m, &view, &prefs, day, &query);
            let mut rows: Vec<_> = (0..m.items.len()).filter(|&i| matches(i)).map(|i| (i, true)).collect();
            rows.sort_by_key(|&(i, _)| std::cmp::Reverse(m.items[i].task.changed()));
            rows
        } else if let Some(v) = &saved {
            let prefs = self.prefs.borrow();
            let hits = v.hits(&m, &prefs, day, &query);
            if v.outline() {
                let mut matched = vec![false; m.items.len()];
                for (i, _) in hits { matched[i] = true; }
                hierarchy(&m, &view, !query.is_empty() || v.filtered(), sort as u32, &prefs, day, matched)
            } else {
                hits
            }
        } else if review {
            project.map(|root| (root..m.context[root].end).map(|i| (i, true)).collect()).unwrap_or_default()
        } else {
            outline(&m, &view, &query, sort as u32, &self.prefs.borrow(), day)
        };
        if saved.is_none() && view == "Today" && !self.acknowledged.borrow().is_empty() {
            // Completion can move a task to the end of the provider list. Keep
            // row and order until cleanup, also across refreshes.
            let before: HashMap<_, _> = self.positions.rows.borrow().iter().enumerate()
                .filter_map(|(n, place)| Some((place.as_ref()?.id.clone(), n))).collect();
            let mut held = self.acknowledged.borrow_mut();
            let mut keep = HashSet::new();
            for (i, r) in m.items.iter().enumerate() {
                if r.task.done && held.contains(&r.id()) && self.prefs.borrow().includes("Today", r) && before.contains_key(&r.id()) {
                    keep.insert(r.id());
                    shown.push((i, true));
                }
            }
            *held = keep;
            shown.sort_by_cached_key(|&(i, _)| before.get(&m.items[i].id()).copied().unwrap_or(usize::MAX));
        }
        shell.set_show_hide_done(!self.acknowledged.borrow().is_empty());
        let day_name = date_range.map(|(a, z)| if a == z {
            a.strftime("%A, %b %-d").to_string()
        } else {
            format!("{} – {}", dates::relative(a, day), dates::relative(z, day))
        });
        let folder_name = self.prefs.borrow().organize.folder_label(&view);
        let name = m.lists.iter().position(|c| c.task_list_id().id.to_string() == view).map(|i| m.labels[i].as_str())
            .or_else(|| VIEWS.iter().copied().find(|&v| v == view))
            .or(day_name.as_deref())
            .or(folder_name.as_deref())
            .or_else(|| view.strip_prefix("tag:"))
            .or_else(|| project.map(|i| m.items[i].task.summary.as_str()))
            .unwrap_or("List unavailable");
        let count = shown.iter().filter(|(i, hit)| *hit && (view != "Today" || !m.items[*i].finished())).count();
        let heading = if let Some(v) = &saved {
            let suffix = if !v.available(&m, &self.prefs.borrow()) {
                " · Source unavailable"
            } else if sort != v.sort as usize || text != v.query {
                " · Modified"
            } else {
                ""
            };
            format!("{} · {count}{suffix}", v.name)
        } else if query.is_empty() && (view == "Projects" || view.starts_with("folder:")) {
            // Count projects in scope even when a collapsed parent hides a subproject.
            let prefs = self.prefs.borrow();
            let matches = scope(&m, &view, &prefs, day, "");
            let projects = m.items.iter().enumerate().filter(|(i, r)| r.workflow.project && matches(*i)).count();
            format!("{name}   ·   {projects}")
        } else if review && let Some(i) = project {
            format!("Review · {}", m.items[i].task.summary)
        } else {
            format!("{name}   ·   {count}")
        };
        shell.set_heading(heading.into());
        search.set_enabled(!review);
        search.set_can_sort(!review && !history);
        search.set_show_sort(!history);
        ui.set_can_search(!review);
        let tagged = history || saved.as_ref().map_or_else(|| view == "Tags" || view.starts_with("tag:"), |v| !v.outline());
        if saved.is_none() && self.tag_ordering() && let Some(tag) = view.strip_prefix("tag:") {
            let p = self.prefs.borrow();
            if let Some(key) = p.organize.find(tag) && !p.organize.tags[&key].order.is_empty() {
                shown.retain(|(_, hit)| *hit);
                p.organize.sort(&key, &m, &mut shown);
            }
        }
        let shown: Vec<planner::Row> = if let Some(v) = &saved {
            self.view_rows(v, &shown)
        } else if view == "Tags" {
            self.tag_rows(shown)
        } else if planning {
            self.plan(&view, day, shown)
        } else {
            shown.into_iter().map(|(i, hit)| planner::Row::Task(i, hit)).collect()
        };
        if saved.is_none() { self.organization_bar(&view); }
        ui.set_inbox_count(if view == "Inbox" && saved.is_none() { count as i32 } else { 0 });
        let clear = shown.is_empty() && saved.is_none() && query.is_empty() && !m.lists.is_empty();
        ui.set_inbox_clear(clear && view == "Inbox");
        ui.set_waiting_clear(clear && view == "Waiting For");
        ui.set_projects_clear(clear && view == "Projects" && self.prefs.borrow().organize.projects.is_empty()
            && m.lists.iter().any(|list| list.can_create_task()));
        ui.set_empty(if !shown.is_empty() {
            "".into()
        } else if let Some(tag) = view.strip_prefix("tag:").filter(|_| query.is_empty()) {
            let hidden = m.items.iter().filter(|r| r.finished() && thurn_app::tasks::organize::has(r, tag)).count();
            if hidden > 0 { format!("{hidden} finished tasks hidden · See Completed") }
            else { "No tasks yet · Choose New Task to use this tag".into() }
        } else if review {
            "All caught up. Set a next review date in project details.".into()
        } else if m.lists.is_empty() {
            "No task lists. Open Manage Lists to create or enable one.".into()
        } else {
            if saved.is_some() || !text.trim().is_empty() {
                "No matching tasks. Try a different search or filter."
            } else {
                match view.as_str() {
                    "Inbox" => "Inbox clear",
                    "Today" => "Nothing planned or due today.",
                    "Upcoming" => "Nothing coming up. Set a planned date or deadline on a task to see it here.",
                    "Tags" if !self.prefs.borrow().organize.selected.is_empty() => "No tasks match these tags. Choose All Tags to clear the selection.",
                    "Tags" => "No tagged tasks. Select a task in All Tasks and press T to assign tags.",
                    "Untagged" => "All open tasks have tags.",
                    "Completed" => "Tasks you finish will appear here.",
                    "Projects" if ui.get_projects_clear() => "No projects yet",
                    "Projects" if self.prefs.borrow().organize.projects.is_empty() => "No projects. Choose a writable list to create one.",
                    "Projects" => "No matching projects. Choose All Projects to clear your selection.",
                    "Waiting For" => "No pending follow-ups",
                    "Flagged" => "Flag a task to keep it here for quick access.",
                    _ => "No tasks to show."
                }
            }.to_owned()
        }.into());
        let mut group = String::new();
        let mut places = vec![];
        for item in &shown {
            if let planner::Row::Section(s) = item { group = s.group.clone(); }
            places.push(match item {
                planner::Row::Task(i, _) => Some(Place { id: m.items[*i].id(), group: group.clone() }),
                _ => None,
            });
        }
        let chosen = self.choose_places(ids, &previous, old_index, &places, &view, &text);
        let cfg = self.gui.upgrade().map(|g| g.cfg());
        let layout = Layout {
            day,
            project,
            aggregate: VIEWS.contains(&view.as_str()) || planning || view.starts_with("tag:") || view.starts_with("folder:"),
            compact: self.prefs.borrow().compact,
            planning,
            tagged,
            view: &view,
            query: &query,
            cfg: cfg.as_deref(),
        };
        let rows: Vec<_> = shown.iter().zip(&places).enumerate().map(|(n, (item, place))| match item {
            planner::Row::Task(i, hit) => TaskRow {
                selected: chosen.contains(&n),
                ..self.task_row(&m, *i, *hit, &place.as_ref().unwrap().group, &layout)
            },
            planner::Row::Section(s) => TaskRow {
                kind: RowKind::Section,
                title: s.title.as_str().into(),
                count: if s.count == 0 { "".into() } else { slint::format!("{}", s.count) },
                collapsed: s.closed,
                children: true,
                late: s.error,
                day: s.day.map(|d| d.to_string()).unwrap_or_default().into(),
                ..Default::default()
            },
            planner::Row::Event(e) => TaskRow {
                kind: RowKind::Event,
                title: e.summary.as_str().into(),
                time: e.time.as_str().into(),
                tip: "Open in Calendar".into(),
                ..Default::default()
            },
        }).collect();
        if saved.is_none() && (view == "Projects" || view.starts_with("folder:")) {
            let mut projects = rows.iter().filter(|r| r.project && r.children && r.can_collapse).peekable();
            let planner = self.window.global::<TaskPlanner>();
            planner.set_can_fold_projects(projects.peek().is_some());
            planner.set_projects_expanded(projects.any(|r| !r.collapsed));
        }
        ui.set_compact(layout.compact);
        self.visible.replace(shown.iter().map(|r| match r { planner::Row::Task(i, _) => Some(*i), _ => None }).collect());
        self.shown.replace(shown.into_iter().map(Some).collect());
        let same_view = self.positions.drawn_view.replace((view.clone(), self.saved_view.get())) == (view, self.saved_view.get());
        let old_places = self.positions.rows.replace(places);
        let first = chosen.first().copied();
        self.positions.selected.replace(chosen);
        self.show_rows(rows, &old_places, same_view);
        let place_row = |place: &Place| self.positions.rows.borrow().iter().position(|p| p.as_ref() == Some(place));
        let row = cursor.as_ref().and_then(place_row).or(first);
        ui.set_cursor(row.map_or(-1, |n| n as i32));
        if let Some(n) = row && self.positions.anchor.get() != n && !same_view { self.positions.anchor.set(n); }
        if !same_view {
            self.window.invoke_scroll_top();
        } else if let Some((place, offset)) = top && let Some(n) = place_row(&place) && ui.get_top() != n as i32 {
            self.pin(n, offset);
        }
        self.inspect();
    }

    /// Rows that stay selected. A task that left hands over to its neighbour.
    fn choose_places(&self, ids: &[String], previous: &[Place], old_index: Option<usize>, places: &[Option<Place>], view: &str, search: &str) -> BTreeSet<usize> {
        let existing: HashSet<_> = places.iter().flatten().collect();
        let mut wanted: HashSet<&Place> = previous.iter().filter(|k| ids.contains(&k.id) && existing.contains(k)).collect();
        let mut found: HashSet<&str> = wanted.iter().map(|k| k.id.as_str()).collect();
        for place in places.iter().flatten() {
            // One lost tag advances in its section. No jump to the same task under another tag.
            if view == "Tags" && previous.iter().any(|old| old.id == place.id && old.group != place.group) { continue; }
            if ids.contains(&place.id) && found.insert(&place.id) { wanted.insert(place); }
        }
        if !ids.is_empty() && wanted.is_empty() && !previous.is_empty() && search.is_empty() && let Some(old) = old_index
            && let Some((_, place)) = places.iter().enumerate().filter_map(|(n, p)| Some((n, p.as_ref()?)))
                .min_by_key(|(n, p)| (p.group != previous[0].group, n.abs_diff(old)))
        {
            wanted.insert(place);
        }
        places.iter().enumerate().filter(|(_, p)| p.as_ref().is_some_and(|p| wanted.contains(p))).map(|(n, _)| n).collect()
    }

    /// Change only the rows that differ, so the list keeps its place.
    fn show_rows(&self, mut rows: Vec<TaskRow>, old: &[Option<Place>], same_view: bool) {
        let count = self.rows.row_count();
        if !same_view || old.len() != count { return self.rows.set_vec(rows); }
        let new = self.positions.rows.borrow();
        let same = |a: usize, b: usize| old[a] == new[b];
        let short = count.min(rows.len());
        let head = (0..short).take_while(|&n| same(n, n)).count();
        let tail = (0..short - head).take_while(|&n| same(count - 1 - n, rows.len() - 1 - n)).count();
        let added = rows.len() - tail - head;
        for _ in head..count - tail { self.rows.remove(head); }
        for (n, row) in rows.iter().enumerate().skip(head).take(added) { self.rows.insert(n, row.clone()); }
        for (n, row) in rows.iter_mut().enumerate() {
            if (head..head + added).contains(&n) { continue; }
            let Some(before) = self.rows.row_data(n) else { continue };
            // Models compare by address.
            if before.tags.iter().eq(row.tags.iter()) { row.tags = before.tags.clone(); }
            if before != *row { self.rows.set_row_data(n, row.clone()); }
        }
    }
}

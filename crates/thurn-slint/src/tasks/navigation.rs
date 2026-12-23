//! Side bar: views, saved views, folders, lists, projects and tags.
use super::*;
use slint::Model as _;
use std::collections::HashMap;
use thurn_app::tasks::outline::{Count, Counts};

/// What a side bar row does.
#[derive(Clone, Default)]
struct Entry {
    view: String,
    saved: Option<usize>,
    /// Key of the arrow, and whether it is stored when closed.
    fold: Option<(String, bool)>,
    /// Key of the checkbox, true for a project.
    check: Option<(String, bool)>,
}

#[derive(Default)]
pub(super) struct State {
    rows: Rc<VecModel<NavRow>>,
    entries: RefCell<Vec<Entry>>,
    menu: RefCell<Vec<outline::Command>>,
}

struct Builder<'a> { w: &'a Rc<TaskWindow>, rows: Vec<NavRow>, entries: Vec<Entry> }

impl Builder<'_> {
    fn add(&mut self, mut row: NavRow, text: &str, view: &str, count: Count, entry: Entry) {
        let w = self.w;
        row.text = text.into();
        row.total = count.total as i32;
        row.late = count.late as i32;
        row.selected = entry.saved == w.saved_view.get() && w.prefs.borrow().view == view
            || view.strip_prefix("review:").is_some_and(|s| w.reviewing.borrow().as_deref() == Some(s));
        let fixed = view.starts_with("review:") || entry.saved.is_some()
            || VIEWS.contains(&view) && !matches!(view, "Today" | "Inbox" | "Flagged" | "Completed" | "Review");
        if !fixed { row.target = format!("scope:{view}").into(); }
        self.rows.push(row);
        self.entries.push(Entry { view: view.into(), ..entry });
    }

    fn heading(&mut self, row: NavRow, text: &str, fold: Option<(String, bool)>) {
        self.rows.push(NavRow { text: text.into(), heading: true, gap: true, ..row });
        self.entries.push(Entry { fold, ..Default::default() });
    }

    fn fold(row: &mut NavRow, open: bool) { row.fold = if open { 1 } else { 2 }; }

    /// Checkbox that puts a tag or project into the Tags or Projects view.
    fn check(&self, row: &mut NavRow, key: &str, project: bool) -> Option<(String, bool)> {
        let p = self.w.prefs.borrow();
        let set = if project { &p.organize.projects } else { &p.organize.selected };
        row.check = if set.contains(key) { 2 } else { 1 };
        row.check_tip = if project { "Include in Projects" } else { "Include in Tags" }.into();
        Some((key.to_owned(), project))
    }
}

impl TaskWindow {
    pub(super) fn connect_navigation(self: &Rc<Self>) {
        let ui = self.window.global::<TaskNav>();
        ui.set_rows(self.nav.rows.clone().into());
        macro_rules! with {
            ($on:ident, |$w:ident $(, $arg:ident)*| $body:expr) => {{
                let weak = Rc::downgrade(self);
                ui.$on(move |$($arg),*| if let Some($w) = weak.upgrade() { $body });
            }};
        }
        with!(on_open, |w, row| w.open_entry(row as usize));
        with!(on_fold, |w, row| if let Some((key, closed)) = w.nav_entry(row).and_then(|e| e.fold) {
            {
                let mut p = w.prefs.borrow_mut();
                let set = if closed { &mut p.nav_closed } else { &mut p.nav_open };
                if !set.remove(&key) { set.insert(key); }
            }
            w.navigation();
        });
        with!(on_check, |w, row, on| if let Some((key, project)) = w.nav_entry(row).and_then(|e| e.check) {
            if !w.ready() { return w.navigation(); }
            w.saved_view.set(None);
            w.prefs.borrow_mut().view = if project { "Projects" } else { "Tags" }.into();
            w.reorganize(|cat| {
                let set = if project { &mut cat.projects } else { &mut cat.selected };
                if on { set.insert(key); } else { set.remove(&key); }
            });
        });
        let weak = Rc::downgrade(self);
        ui.on_open_menu(move |row| weak.upgrade().is_some_and(|w| w.nav_menu(row)));
        with!(on_menu_run, |w, item| {
            let run = w.nav.menu.borrow().get(item as usize).map(|c| c.1.clone());
            if let Some(run) = run { run(&w) }
        });
        let weak = Rc::downgrade(self);
        ui.on_step(move |by| weak.upgrade().map_or(-1, |w| w.nav_step(by)));
    }

    fn nav_entry(&self, row: i32) -> Option<Entry> { self.nav.entries.borrow().get(usize::try_from(row).ok()?).cloned() }

    /// Move the cursor over headings to the next row.
    fn nav_step(&self, by: i32) -> i32 {
        let ui = self.window.global::<TaskNav>();
        let count = self.nav.rows.row_count() as i32;
        let mut at = (ui.get_cursor() + by).clamp(0, count - 1);
        let sign = by.signum();
        let heading = |n: i32| self.nav.rows.row_data(n as usize).is_some_and(|r| r.heading);
        while (0..count).contains(&at) && heading(at) { at += sign; }
        // Past an end: come back to the last real row.
        if !(0..count).contains(&at) {
            at = at.clamp(0, count - 1);
            while (0..count).contains(&at) && heading(at) { at -= sign; }
        }
        ui.set_cursor(at);
        at
    }

    fn open_entry(self: &Rc<Self>, row: usize) {
        let Some(Entry { view, saved, .. }) = self.nav_entry(row as i32).filter(|e| !e.view.is_empty() || e.saved.is_some()) else { return };
        if !self.ready() { return; }
        self.window.global::<TaskNav>().set_cursor(row as i32);
        self.remember_workspace();
        let previous = self.saved_view.replace(saved);
        if previous.is_some() && saved.is_none() {
            self.set_search("");
            self.set_sort(0);
        }
        let saved = saved.and_then(|n| self.prefs.borrow().saved.get(n).cloned());
        let leaving_review = self.prefs.borrow().view == "Review";
        let view = if let Some(id) = view.strip_prefix("review:") {
            self.reviewing.replace(Some(id.to_owned()));
            "Review".to_string()
        } else {
            view
        };
        if view == "Review" && !leaving_review { self.set_search(""); }
        if let Some((day, _)) = planner::range(&view) { self.month.set(day.first_of_month()); }
        self.prefs.borrow_mut().view = view;
        if let Some(s) = saved {
            self.set_search(&s.query);
            self.set_sort(s.sort as usize);
        }
        self.navigation();
        self.redraw(&[]);
        self.restore_workspace();
        if self.narrow.get() {
            self.window.global::<TaskShell>().set_nav_on(false);
            self.back();
        }
    }

    fn nav_menu(self: &Rc<Self>, row: i32) -> bool {
        let Some(entry) = self.nav_entry(row).filter(|e| !e.view.is_empty() || e.saved.is_some()) else { return false };
        let menu = if let Some(i) = entry.saved {
            vec![
                ("Rename…".to_owned(), Rc::new(move |w: &Rc<Self>| w.rename_view(i)) as Rc<dyn Fn(&Rc<Self>)>),
                ("Edit View…".to_owned(), Rc::new(move |w: &Rc<Self>| w.edit_view(Some(i)))),
                ("Remove Saved View".to_owned(), Rc::new(move |w: &Rc<Self>| w.remove_view(i))),
            ]
        } else if entry.view.starts_with("review:") {
            vec![]
        } else {
            let own = self.organization_menu(&entry.view);
            if own.is_empty() { self.list_menu(&entry.view) } else { own }
        };
        if menu.is_empty() { return false; }
        self.window.global::<TaskNav>().set_menu(outline::strings(menu.iter().map(|c| &c.0)));
        self.nav.menu.replace(menu);
        true
    }

    fn list_menu(&self, target: &str) -> Vec<outline::Command> {
        let mut menu: Vec<outline::Command> = vec![];
        let view = target.to_owned();
        menu.push(("New Task…".into(), Rc::new(move |w| {
            if !w.ready() { return; }
            w.saved_view.set(None);
            w.prefs.borrow_mut().view = view.clone();
            w.navigation();
            w.redraw(&[]);
            w.capture(false, None, None);
        })));
        if !VIEWS.contains(&target) && !target.contains(':') {
            for view in ["All Tasks", "Today"] {
                fn hidden<'a>(p: &'a mut Prefs, view: &str) -> &'a mut HashSet<String> {
                    if view == "Today" { &mut p.exclude_today } else { &mut p.exclude_all }
                }
                let key = target.to_owned();
                let verb = if hidden(&mut self.prefs.borrow_mut(), view).contains(&key) { "Include in" } else { "Exclude from" };
                menu.push((format!("{verb} {view}"), Rc::new(move |w| {
                    if !w.ready() { return; }
                    {
                        let mut p = w.prefs.borrow_mut();
                        let set = hidden(&mut p, view);
                        if !set.remove(&key) { set.insert(key.clone()); }
                    }
                    w.navigation();
                    w.draw();
                    w.persist();
                })));
            }
        }
        menu.push(("New Task List…".into(), Rc::new(|w| w.new_list())));
        menu.push(("Manage Lists…".into(), Rc::new(|w| w.manage_lists())));
        menu
    }

    pub(super) fn navigation(self: &Rc<Self>) {
        let m = self.model();
        let Some(g) = self.gui.upgrade() else { return };
        let cfg = g.cfg();
        let today = jiff::Zoned::now().date();
        let icons = self.window.global::<Icons>();
        let folder = icons.get_folder();
        let Counts { views, lists, projects } = m.counts(&self.prefs.borrow(), today);
        let mut b = Builder { w: self, rows: vec![], entries: vec![] };
        let view_icons = [
            icons.get_mail_unread(), icons.get_weather_clear(), icons.get_x_office_calendar(), icons.get_media_playback_start(),
            icons.get_view_list(), folder.clone(), icons.get_view_refresh(), icons.get_object_select(),
            icons.get_document_open_recent(), icons.get_starred(), icons.get_bookmark_new(), icons.get_edit_clear(),
        ];
        let view = self.prefs.borrow().view.clone();
        for ((name, icon), count) in VIEWS.into_iter().zip(view_icons).zip(views) {
            b.add(NavRow { icon, ..Default::default() }, name, name, count, Entry::default());
            if name == "Review" && view == "Review" {
                for i in self.review_queue(today) {
                    let row = NavRow { icon: folder.clone(), indent: 16, ..Default::default() };
                    b.add(row, &m.items[i].task.summary, &format!("review:{}", m.items[i].id()), Count::default(), Entry::default());
                }
            }
        }
        let saved = self.view_names();
        if !saved.is_empty() { b.heading(NavRow::default(), "Saved Views", None); }
        for (i, (name, scope, count)) in saved.into_iter().enumerate() {
            b.add(NavRow { icon: icons.get_system_search(), ..Default::default() }, &name, &scope, count, Entry { saved: Some(i), ..Default::default() });
        }
        let project_view = view == "Projects" || view.starts_with("folder:") || view.starts_with("project:");
        let tag_view = view == "Tags" || view == "Untagged" || view.starts_with("tag:");
        self.positions.workspace.set(project_view || tag_view);
        let cat = self.prefs.borrow().organize.clone();
        let closed = |key: &str| self.prefs.borrow().nav_closed.contains(key);
        let project_count = |i: usize| Count { total: m.context[i].end - i - 1 - m.context[i].completed, late: 0 };
        if tag_view {
            self.tag_tree(&mut b, &m, true);
            if !cat.tags.is_empty() { b.heading(NavRow::default(), "Task lists", None); }
        }
        if project_view {
            if !cat.folders.is_empty() { b.heading(NavRow::default(), "Project folders", None); }
            for (key, name) in &cat.folders {
                let target = format!("folder:{key}");
                let open = !closed(&target);
                let mut row = NavRow { icon: folder.clone(), ..Default::default() };
                Builder::fold(&mut row, open);
                b.add(row, name, &target, Count::default(), Entry { fold: Some((target.clone(), true)), ..Default::default() });
                if !open { continue; }
                for (i, r) in m.items.iter().enumerate().filter(|(_, r)| r.workflow.project && cat.filing.get(&r.id()) == Some(key)) {
                    let mut row = NavRow { icon: folder.clone(), ..Default::default() };
                    let check = b.check(&mut row, &r.id(), true);
                    b.add(row, &r.task.summary, &format!("project:{}", r.id()), project_count(i), Entry { check, ..Default::default() });
                }
            }
        }
        let mut seen = HashSet::new();
        for c in &m.lists {
            if !seen.insert(&c.account) { continue; }
            let open = !closed(&c.account);
            let mut row = NavRow { stripe: rows::color(&cfg.account_color(&c.account)), ..Default::default() };
            Builder::fold(&mut row, open);
            b.heading(row, if c.is_local() { "On this computer" } else { cfg.account_label(&c.account) }, Some((c.account.clone(), true)));
            if !open { continue; }
            for list in m.lists.iter().filter(|l| l.account == c.account) {
                let key = list.task_list_id().id.to_string();
                let open = if project_view { !closed(&key) } else { self.prefs.borrow().nav_open.contains(&key) };
                let mut row = NavRow { lock: !list.can_create_task(), ..Default::default() };
                Builder::fold(&mut row, open);
                if !projects.contains_key(&list.id) { row.fold = 3; }
                b.add(row, &list.display_label(), &key, lists.get(&list.id).copied().unwrap_or_default(), Entry { fold: Some((key.clone(), project_view)), ..Default::default() });
                if !open { continue; }
                for &i in projects.get(&list.id).into_iter().flatten() {
                    let item = &m.items[i];
                    let filed = cat.filing.get(&item.id()).and_then(|key| cat.folders.get(key));
                    if project_view && filed.is_some() { continue; }
                    let mut row = NavRow {
                        icon: folder.clone(),
                        indent: 22 + item.task.depth.min(5) as i32 * 10,
                        dim: item.workflow.paused || item.finished(),
                        ..Default::default()
                    };
                    let check = if project_view { b.check(&mut row, &item.id(), true) } else { None };
                    let name = filed.map_or_else(|| item.task.summary.clone(), |f| format!("{f} › {}", item.task.summary));
                    b.add(row, &name, &format!("project:{}", item.id()), project_count(i), Entry { check, ..Default::default() });
                }
            }
        }
        if !tag_view { self.tag_tree(&mut b, &m, false); }
        let Builder { rows, entries, .. } = b;
        let ui = self.window.global::<TaskNav>();
        let current = rows.iter().rposition(|r| r.selected);
        self.nav.entries.replace(entries);
        if rows.len() == self.nav.rows.row_count() {
            for (n, row) in rows.into_iter().enumerate() {
                if self.nav.rows.row_data(n).as_ref() != Some(&row) { self.nav.rows.set_row_data(n, row); }
            }
        } else {
            self.nav.rows.set_vec(rows);
        }
        ui.set_cursor(current.map_or(-1, |n| n as i32));
    }

    /// `active` shows checkboxes and nests names under their parent.
    fn tag_tree(self: &Rc<Self>, b: &mut Builder<'_>, m: &Model, active: bool) {
        let today = jiff::Zoned::now().date();
        let cat = self.prefs.borrow().organize.clone();
        if cat.tags.is_empty() { return; }
        let mut counts = HashMap::<String, Count>::new();
        for (i, r) in m.items.iter().enumerate().filter(|(_, r)| !r.finished()) {
            for tag in &r.task.categories {
                counts.entry(tag.to_lowercase()).or_default().add(m.context[i].dates.due().is_some_and(|d| d.date() < today));
            }
        }
        b.heading(NavRow::default(), "Tags", None);
        let closed = |id: &str| self.prefs.borrow().nav_closed.contains(&format!("tag-group:{id}"));
        let parents: HashSet<_> = cat.tags.values().map(|t| t.parent.as_str()).collect();
        for id in cat.ordered() {
            let tag = &cat.tags[&id];
            let (mut next, mut depth, mut hidden) = (tag.parent.as_str(), 0, false);
            while let Some(t) = cat.tags.get(next) {
                if closed(next) || depth >= cat.tags.len() {
                    hidden = true;
                    break;
                }
                next = &t.parent;
                depth += 1;
            }
            if hidden { continue; }
            let mut row = NavRow { icon: self.window.global::<Icons>().get_bookmark_new(), ..Default::default() };
            let check = if active { b.check(&mut row, &id, false) } else { None };
            let mut fold = None;
            if parents.contains(id.as_str()) {
                Builder::fold(&mut row, !closed(&id));
                fold = Some((format!("tag-group:{id}"), true));
            }
            if active { row.indent = depth.min(8) as i32 * 10; }
            let path = if active { tag.name.clone() } else { cat.path(&id) };
            let title = if tag.dropped { format!("{path} · dropped") } else { path };
            let count = counts.get(&tag.name.to_lowercase()).copied().unwrap_or_default();
            b.add(row, &title, &format!("tag:{}", tag.name), count, Entry { fold, check, ..Default::default() });
        }
    }
}

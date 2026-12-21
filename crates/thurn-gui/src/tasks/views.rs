// A view is a local projection. Never write its grouping or order to a task.
use super::*;
use std::collections::{BTreeMap, HashMap};

const GROUPS: [&str; 6] = ["No grouping", "Project", "Tag", "Deadline", "Task list", "Task outline"];
fn outline_group() -> u32 {
    5
}
const MODES: [&str; 3] = ["All of", "Any of", "None of"];

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Saved {
    // Keep these first four fields in order. serde also reads the original
    // [name, scope, query, sort] array as a struct sequence.
    pub name: String,
    pub scope: String,
    pub query: String,
    pub sort: u32,
    #[serde(default = "outline_group")]
    group: u32,
    #[serde(default)]
    rules: Group,
    #[serde(default)]
    pub(super) orders: HashMap<String, Vec<String>>,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
struct Group {
    mode: u32,
    children: Vec<Rule>,
}
#[derive(Clone, PartialEq, Serialize, Deserialize)]
enum Rule {
    Term(String),
    Group(Group),
}

impl Group {
    fn at(&mut self, path: &[usize]) -> &mut Self {
        let mut g = self;
        for &i in path {
            let Rule::Group(child) = &mut g.children[i] else {
                unreachable!()
            };
            g = child;
        }
        g
    }
    fn rename(&mut self, old: &str, new: &str) {
        for child in &mut self.children {
            match child {
                Rule::Term(s) => *s = organize::rename_terms(s, old, new),
                Rule::Group(g) => g.rename(old, new),
            }
        }
    }
    fn valid(&self) -> bool {
        self.children.iter().all(|r| match r {
            Rule::Term(s) => !search::terms(s).is_empty(),
            Rule::Group(g) => !g.children.is_empty() && g.valid(),
        })
    }
    fn compile(&self) -> Compiled {
        Compiled::Group(
            self.mode,
            self.children
                .iter()
                .map(|r| match r {
                    Rule::Term(s) => Compiled::Term(search::terms(&s.to_lowercase())),
                    Rule::Group(g) => g.compile(),
                })
                .collect(),
        )
    }
}
enum Compiled {
    Group(u32, Vec<Compiled>),
    Term(Vec<String>),
}
impl Compiled {
    fn matches(&self, m: &Model, i: usize, day: Date) -> bool {
        match self {
            Self::Term(words) => search::matches(m, i, words, day),
            Self::Group(mode, rules) => {
                let hit = |r: &Compiled| r.matches(m, i, day);
                rules.is_empty()
                    || match mode {
                        1 => rules.iter().any(hit),
                        2 => !rules.iter().any(hit),
                        _ => rules.iter().all(hit),
                    }
            }
        }
    }
}
impl Saved {
    pub(super) fn filtered(&self) -> bool {
        !self.rules.children.is_empty()
    }
    pub(super) fn outline(&self) -> bool {
        self.group == outline_group()
    }
    pub(super) fn rename_tag(&mut self, old: &str, new: &str) {
        self.query = organize::rename_terms(&self.query, old, new);
        self.rules.rename(old, new);
    }
    pub(super) fn available(&self, m: &Model, p: &Prefs) -> bool {
        let v = &self.scope;
        VIEWS.contains(&v.as_str())
            || planner::range(v).is_some()
            || m.project(v).is_some()
            || p.organize.folder_label(v).is_some()
            || v.strip_prefix("tag:").is_some_and(|s| p.organize.find(s).is_some())
            || m.lists.iter().any(|l| l.task_list_id().id.to_string() == *v)
    }
    pub(super) fn hits(&self, m: &Model, p: &Prefs, day: Date, query: &str) -> Vec<(usize, bool)> {
        if !self.available(m, p) {
            return vec![];
        }
        let rules = self.rules.compile();
        let scope = outline::scope(m, &self.scope, p, day, query);
        (0..m.items.len())
            .filter(|&i| scope(i) && rules.matches(m, i, day))
            .map(|i| (i, true))
            .collect()
    }
    fn groups(&self, m: &Model, p: &Prefs, shown: &[(usize, bool)], sort: u32) -> Vec<(String, String, Vec<usize>)> {
        let mut groups = BTreeMap::<String, (String, Vec<usize>)>::new();
        for &(i, _) in shown {
            let r = &m.items[i];
            let mut add = |key: String, title: String| {
                let ids = &mut groups.entry(key).or_insert_with(|| (title, vec![])).1;
                if ids.last() != Some(&i) {
                    ids.push(i);
                }
            };
            match self.group {
                1 => {
                    if let Some(j) = m.project_of(i) {
                        add(m.items[j].id(), m.path(j))
                    } else {
                        add("-".into(), "No project".into())
                    }
                }
                2 => {
                    if r.task.categories.is_empty() {
                        add("-".into(), "Untagged".into())
                    } else {
                        for name in &r.task.categories {
                            if let Some(key) = p.organize.find(name) {
                                add(key.clone(), p.organize.path(&key))
                            } else {
                                add(name.to_lowercase(), name.clone());
                            }
                        }
                    }
                }
                3 => {
                    if let Some(d) = m.context[i].dates.due() {
                        add(d.date().to_string(), d.date().strftime("%a, %b %-d, %Y").to_string())
                    } else {
                        add("z".into(), "No deadline".into())
                    }
                }
                4 => add(
                    r.task.binding.list.id.to_string(),
                    m.labels[m.index(r.task.calendar)].clone(),
                ),
                _ => add(String::new(), String::new()),
            }
        }
        let mut out = vec![];
        for (key, (title, mut ids)) in groups {
            let key = if self.group == 0 {
                String::new()
            } else {
                format!("{}:{key}", self.group)
            };
            match sort {
                1 => ids.sort_by_key(|&i| m.context[i].dates.due().map_or(i64::MAX, |d| d.instant.as_second())),
                2 => ids.sort_by_key(|&i| match m.items[i].task.priority {
                    0 => 10,
                    p => p,
                }),
                _ => {
                    if let Some(order) = self.orders.get(&key) {
                        let rank: HashMap<_, _> = order.iter().enumerate().map(|(n, id)| (id, n)).collect();
                        ids.sort_by_cached_key(|&i| rank.get(&m.items[i].id()).copied().unwrap_or(usize::MAX));
                    }
                }
            }
            out.push((key, title, ids));
        }
        if self.group != 3 {
            out.sort_by_cached_key(|(_, title, _)| title.to_lowercase());
        }
        out
    }
}

impl TaskWindow {
    pub(super) fn view_rows(self: &Rc<Self>, v: &Saved, shown: &[(usize, bool)]) -> Vec<planner::Row> {
        if v.outline() {
            return shown.iter().map(|&(i, hit)| planner::Row::Task(i, hit)).collect();
        }
        let mut out = vec![];
        for (key, title, ids) in v.groups(&self.model(), &self.prefs.borrow(), shown, self.sort.selected()) {
            let items = ids.into_iter().map(|i| planner::Row::Task(i, true)).collect::<Vec<_>>();
            if key.is_empty() {
                out.extend(items);
            } else {
                self.group_rows(&mut out, &title, key, None, items);
            }
        }
        out
    }
    pub(super) fn save_view(self: &Rc<Self>) {
        self.edit_view(self.saved_view.get());
    }
    pub(super) fn edit_view(self: &Rc<Self>, index: Option<usize>) {
        if !self.ready() {
            return;
        }
        let p = self.prefs.borrow();
        let original = index.and_then(|n| p.saved.get(n).cloned());
        let mut draft = original.clone().unwrap_or_default();
        if index == self.saved_view.get() {
            draft.scope = p.view.clone();
            draft.query = self.search.text().to_string();
            draft.sort = self.sort.selected();
        }
        drop(p);
        Editor::open(self, draft, index.zip(original));
    }
    pub(super) fn apply_view(self: &Rc<Self>, i: usize) {
        let v = self.prefs.borrow().saved[i].clone();
        self.saved_view.set(Some(i));
        self.prefs.borrow_mut().view = v.scope;
        self.search.set_text(&v.query);
        self.sort.set_selected(v.sort);
        self.navigation();
        self.redraw(&[]);
        self.persist();
    }
}

struct Editor {
    owner: Weak<TaskWindow>,
    dialog: glib::WeakRef<gtk::Window>,
    draft: RefCell<Saved>,
    original: Option<(usize, Saved)>,
    name: gtk::Entry,
    rules: gtk::Box,
    preview: gtk::Label,
    save: gtk::Button,
    copy: gtk::Button,
}

impl Editor {
    fn open(w: &Rc<TaskWindow>, v: Saved, original: Option<(usize, Saved)>) {
        let d = gtk::Window::builder()
            .transient_for(&w.window)
            .modal(true)
            .title("Task View")
            .default_width(560)
            .default_height(530)
            .build();
        dialogs::dismiss_on_escape(&d);
        let body = column();
        pad(&body, 14);
        d.set_child(Some(&body));
        let name = gtk::Entry::builder()
            .placeholder_text("View name")
            .text(&v.name)
            .build();
        let query = gtk::Entry::builder()
            .placeholder_text("Search within this view")
            .text(&v.query)
            .build();
        let m = w.model();
        let mut scopes: Vec<_> = VIEWS
            .iter()
            .filter(|&&s| s != "Review")
            .map(|&s| (s.to_string(), s.to_string()))
            .collect();
        scopes.extend(
            m.lists
                .iter()
                .enumerate()
                .map(|(i, l)| (l.task_list_id().id.to_string(), m.labels[i].clone())),
        );
        let mut projects = m
            .items
            .iter()
            .enumerate()
            .filter(|(_, r)| r.workflow.project)
            .map(|(i, r)| (format!("project:{}", r.id()), m.path(i)))
            .collect::<Vec<_>>();
        projects.sort_by_cached_key(|(_, path)| path.to_lowercase());
        scopes.extend(projects);
        if !scopes.iter().any(|(s, _)| *s == v.scope) {
            scopes.push((
                v.scope.clone(),
                m.project(&v.scope)
                    .map(|i| m.path(i))
                    .or_else(|| w.prefs.borrow().organize.folder_label(&v.scope))
                    .unwrap_or_else(|| v.scope.clone()),
            ));
        }
        let scope = choices(&scopes.iter().map(|(_, label)| label.clone()).collect::<Vec<_>>());
        scope.set_enable_search(true);
        scope.set_selected(scopes.iter().position(|(s, _)| *s == v.scope).unwrap() as u32);
        let group = gtk::DropDown::from_strings(&GROUPS);
        group.set_selected(v.group);
        group.set_tooltip_text(Some(
            "Task outline keeps the project hierarchy. Choose any other layout to drag tasks into a personal order.",
        ));
        let sort = gtk::DropDown::from_strings(&["Manual order", "Deadline", "Priority"]);
        sort.set_selected(v.sort);
        for (caption, widget) in [
            ("Name", name.upcast_ref::<gtk::Widget>()),
            ("Search", query.upcast_ref()),
        ] {
            let row = line();
            let l = label(caption);
            l.set_width_chars(8);
            row.append(&l);
            widget.set_hexpand(true);
            row.append(widget);
            body.append(&row);
        }
        let row = line();
        for (tip, b) in [("Source", &scope), ("Group by", &group), ("Sort by", &sort)] {
            let col = column();
            col.append(&label(tip));
            col.append(b);
            row.append(&col);
        }
        body.append(&row);
        body.append(&label(
            "Rules use search terms such as is:flagged, tag:Work or due:week.",
        ));
        let rules = column();
        body.append(&scrolled(&rules));
        let preview = label("");
        preview.set_lines(4);
        preview.set_wrap(true);
        preview.set_height_request(84);
        body.append(&preview);
        let buttons = line();
        buttons.set_halign(gtk::Align::End);
        let cancel = button("Cancel", "Discard changes");
        let save = button("Save Changes", "Update this view");
        let copy = button(
            if original.is_some() { "Save As…" } else { "Save" },
            "Create a new saved view",
        );
        save.set_visible(original.is_some());
        if original.is_some() {
            save.add_css_class("suggested-action")
        } else {
            copy.add_css_class("suggested-action")
        }
        for b in [&cancel, &copy, &save] {
            buttons.append(b);
        }
        body.append(&buttons);
        let editor = Rc::new(Self {
            owner: Rc::downgrade(w),
            dialog: d.downgrade(),
            draft: RefCell::new(v),
            original,
            name: name.clone(),
            rules,
            preview,
            save,
            copy,
        });
        macro_rules! watch {
            ($widget:expr,$method:ident,$field:ident,$value:expr) => {{
                let weak = Rc::downgrade(&editor);
                $widget.$method(move |b| {
                    if let Some(e) = weak.upgrade() {
                        e.draft.borrow_mut().$field = ($value)(b);
                        e.preview();
                    }
                });
            }};
        }
        watch!(name, connect_changed, name, |b: &gtk::Entry| b.text().to_string());
        watch!(query, connect_changed, query, |b: &gtk::Entry| b.text().to_string());
        watch!(scope, connect_selected_notify, scope, |b: &gtk::DropDown| scopes
            [b.selected() as usize]
            .0
            .clone());
        watch!(sort, connect_selected_notify, sort, gtk::DropDown::selected);
        watch!(group, connect_selected_notify, group, gtk::DropDown::selected);
        let dialog = d.downgrade();
        cancel.connect_clicked(move |_| {
            if let Some(d) = dialog.upgrade() {
                d.close()
            }
        });
        for (b, copy) in [(&editor.save, false), (&editor.copy, true)] {
            let weak = Rc::downgrade(&editor);
            b.connect_clicked(move |_| {
                if let Some(e) = weak.upgrade() {
                    e.commit(copy)
                }
            });
        }
        editor.render();
        d.connect_close_request(move |_| {
            let _ = &editor;
            glib::Propagation::Proceed
        });
        d.present();
        name.grab_focus();
    }
    fn preview(&self) {
        let Some(w) = self.owner.upgrade() else { return };
        let m = w.model();
        let p = w.prefs.borrow();
        let v = self.draft.borrow();
        let ok = v.rules.valid() && v.available(&m, &p);
        let named = !v.name.trim().is_empty();
        self.save.set_sensitive(ok && named);
        self.copy.set_sensitive(ok && named);
        if !ok {
            return self.preview.set_text(if !v.rules.valid() {
                "Fill or remove empty rules and groups."
            } else {
                "Source unavailable. Choose another list."
            });
        }
        let hits = v.hits(&m, &p, jiff::Zoned::now().date(), &v.query.to_lowercase());
        let mut lines = vec![format!("{} matching tasks", hits.len())];
        for (_, title, rows) in v.groups(&m, &p, &hits, v.sort) {
            for i in rows {
                let name = &m.items[i].task.summary;
                lines.push(if title.is_empty() {
                    name.clone()
                } else {
                    format!("{title} · {name}")
                });
                if lines.len() == 4 {
                    break;
                }
            }
            if lines.len() == 4 {
                break;
            }
        }
        self.preview.set_text(&lines.join("\n"));
    }
    fn commit(&self, copy: bool) {
        let (Some(w), Some(d)) = (self.owner.upgrade(), self.dialog.upgrade()) else {
            return;
        };
        if !w.ready() {
            return;
        }
        let mut v = self.draft.borrow().clone();
        v.name = v.name.trim().to_owned();
        let mut p = w.prefs.borrow_mut();
        let existing = self.original.as_ref().map(|(i, _)| *i).filter(|_| !copy);
        if p.saved
            .iter()
            .enumerate()
            .any(|(i, s)| Some(i) != existing && s.name.eq_ignore_ascii_case(&v.name))
        {
            self.preview.set_text("Enter a different name to save a copy.");
            self.name.grab_focus();
            self.name.select_region(0, -1);
            return;
        }
        let i = if let Some((i, old)) = self.original.as_ref().filter(|_| !copy) {
            if p.saved.get(*i) != Some(old) {
                return self.preview.set_text("View changed. Reopen it to edit.");
            }
            p.saved[*i] = v;
            *i
        } else {
            p.saved.push(v);
            p.saved.len() - 1
        };
        drop(p);
        d.close();
        w.apply_view(i);
    }
    fn render(self: &Rc<Self>) {
        dialogs::clear_box(&self.rules);
        self.draw_group(&self.rules, &self.draft.borrow().rules, &[]);
        self.preview();
    }
    fn change(self: &Rc<Self>, path: &[usize], f: impl FnOnce(&mut Group)) {
        f(self.draft.borrow_mut().rules.at(path));
        self.render();
    }
    fn draw_group(self: &Rc<Self>, body: &gtk::Box, g: &Group, path: &[usize]) {
        let bar = line();
        let mode = gtk::DropDown::from_strings(&MODES);
        mode.set_selected(g.mode);
        bar.append(&mode);
        let weak = Rc::downgrade(self);
        let dest = path.to_vec();
        mode.connect_selected_notify(move |b| {
            if let Some(e) = weak.upgrade() {
                e.draft.borrow_mut().rules.at(&dest).mode = b.selected();
                e.preview();
            }
        });
        for (label, group) in [("+ Rule", false), ("+ Group", true)] {
            let b = button(label, label);
            bar.append(&b);
            b.set_sensitive(!group || path.len() < 6);
            let weak = Rc::downgrade(self);
            let dest = path.to_vec();
            b.connect_clicked(move |_| {
                if let Some(e) = weak.upgrade() {
                    e.change(&dest, |g| {
                        g.children.push(if group {
                            Rule::Group(Group {
                                mode: 1,
                                children: vec![Rule::Term(String::new())],
                            })
                        } else {
                            Rule::Term(String::new())
                        })
                    });
                }
            });
        }
        body.append(&bar);
        for (i, r) in g.children.iter().enumerate() {
            let row = line();
            row.set_margin_start(14);
            let weak = Rc::downgrade(self);
            let dest = path.to_vec();
            match r {
                Rule::Term(text) => {
                    let input = gtk::Entry::builder()
                        .text(text)
                        .placeholder_text("Search condition")
                        .hexpand(true)
                        .build();
                    input.connect_changed(move |b| {
                        if let Some(e) = weak.upgrade() {
                            e.draft.borrow_mut().rules.at(&dest).children[i] = Rule::Term(b.text().to_string());
                            e.preview();
                        }
                    });
                    row.append(&input);
                    if text.is_empty() {
                        input.grab_focus();
                    }
                }
                Rule::Group(nested) => {
                    let inner = column();
                    inner.set_hexpand(true);
                    row.append(&inner);
                    self.draw_group(&inner, nested, &[path, &[i]].concat());
                }
            }
            let remove = widgets::icon("list-remove-symbolic", "Remove condition");
            remove.set_valign(gtk::Align::Start);
            row.append(&remove);
            let weak = Rc::downgrade(self);
            let dest = path.to_vec();
            remove.connect_clicked(move |_| {
                if let Some(e) = weak.upgrade() {
                    e.change(&dest, |g| {
                        g.children.remove(i);
                    });
                }
            });
            body.append(&row);
        }
    }
}

#[cfg(test)]
impl From<(String, String, String, u32)> for Saved {
    fn from((name, scope, query, sort): (String, String, String, u32)) -> Self {
        Self {
            name,
            scope,
            query,
            sort,
            group: outline_group(),
            ..Self::default()
        }
    }
}

#[test]
fn old_views_keep_their_source() {
    let saved: Saved = serde_json::from_str(r#"["Mail","Inbox","has:mail",1]"#).unwrap();
    assert_eq!(saved.scope, "Inbox");
    assert_eq!(saved.sort, 1);
    assert!(saved.outline());
    assert!(saved.orders.is_empty() && saved.rules.children.is_empty());
}

#[test]
#[ignore = "requires isolated GTK"]
fn personal_order_rules_and_repeats() -> Result<()> {
    use crate::{
        live::tests::{test_mailboxes, wait},
        local_pim_test::find,
    };
    let (_app, g, db, ..) = test_mailboxes()?;
    let cfg = g.cfg();
    let acct = cfg.pim_account(thurn_core::config::LOCAL_PIM)?;
    thurn_core::send::block_on(cal::create_collection(
        &acct,
        &g.paths,
        cal::CollectionKind::Tasks,
        None,
        "Work",
        "",
    ))?;
    let lists = cal::calendars(&db)?;
    let list = lists[0].task_list_id();
    let create = |title: &str, parent, order, flow| {
        cal::save_tasks(
            &g.paths,
            &cfg,
            &[TaskAction::Create(
                list,
                TaskEdit {
                    title: Some(title.into()),
                    order: Some(order),
                    parent: Some(parent),
                    priority: Some(order as u8),
                    planned: Some(Some("2024-01-01".parse()?)),
                    ..Default::default()
                },
                flow,
            )],
        )
    };
    create(
        "Trip",
        None,
        1,
        cal::Workflow {
            flagged: true,
            project: true,
            sequential: true,
            repeat_days: 7,
            ..Default::default()
        },
    )?;
    let root = cal::task_items(&db, &lists)?.remove(0);
    for (n, name) in ["Tickets", "Pack", "Taxi"].iter().enumerate() {
        create(
            name,
            Some(root.task.binding.clone()),
            n as i64 + 1,
            cal::Workflow::default(),
        )?;
    }
    let w = g.tasks_window();
    wait(|| w.window.is_mapped());
    let term = |s: &str| Rule::Term(s.into());
    let v = Saved {
        name: "Travel".into(),
        scope: "Flagged".into(),
        group: 1,
        rules: Group {
            mode: 0,
            children: vec![
                Rule::Group(Group {
                    mode: 1,
                    children: vec![term("tickets"), term("pack"), term("taxi")],
                }),
                Rule::Group(Group {
                    mode: 2,
                    children: vec![term("taxi")],
                }),
            ],
        },
        ..Default::default()
    };
    w.prefs.borrow_mut().saved.push(v);
    w.apply_view(0);
    let order = |w: &TaskWindow| {
        w.positions
            .rows
            .borrow()
            .iter()
            .flatten()
            .map(|p| {
                w.model()
                    .items
                    .iter()
                    .find(|r| p.id == r.id())
                    .unwrap()
                    .task
                    .summary
                    .clone()
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(order(&w), ["Tickets", "Pack"]);
    w.list.unselect_all();
    w.list.select_row(w.list.row_at_index(1).as_ref());
    w.arrange("down");
    assert_eq!(order(&w), ["Pack", "Tickets"]);
    w.sort.set_selected(2);
    assert_eq!(order(&w), ["Tickets", "Pack"]);
    w.sort.set_selected(0);
    assert_eq!(order(&w), ["Pack", "Tickets"]);
    assert_eq!(cal::task_items(&db, &lists)?[1].task.summary, "Tickets");
    w.window.close();
    wait(|| g.windows.tasks.borrow().is_none());
    let w = g.tasks_window();
    wait(|| w.window.is_mapped());
    w.apply_view(0);
    assert_eq!(order(&w), ["Pack", "Tickets"]);
    let original = w.prefs.borrow().saved[0].clone();
    let edit_rule = |button: &str| {
        w.save_view();
        let dialog = gtk::Window::list_toplevels()
            .into_iter()
            .filter_map(|w| w.downcast::<gtk::Window>().ok())
            .find(|w| w.is_visible() && w.title().as_deref() == Some("Task View"))
            .unwrap();
        find(dialog.upcast_ref(), &|e: &gtk::Entry| {
            e.placeholder_text().as_deref() == Some("Search condition")
        })
        .unwrap()
        .set_text("Taxi");
        if button == "Save As…" {
            find(dialog.upcast_ref(), &|e: &gtk::Entry| {
                e.placeholder_text().as_deref() == Some("View name")
            })
            .unwrap()
            .set_text("Packing");
        }
        find(dialog.upcast_ref(), &|b: &gtk::Button| {
            b.label().as_deref() == Some(button)
        })
        .unwrap()
        .emit_clicked();
        assert!(!dialog.is_visible());
    };
    edit_rule("Cancel");
    assert!(original == w.prefs.borrow().saved[0]);
    edit_rule("Save As…");
    assert!(original == w.prefs.borrow().saved[0]);
    assert_eq!(order(&w), ["Pack"]);
    w.apply_view(0);
    edit_rule("Save Changes");
    assert_eq!(order(&w), ["Pack"]);
    assert_eq!(w.prefs.borrow().saved.len(), 2);
    w.jump("All Tasks".into(), &root.id());
    let action = |name: &str| {
        find(w.form.upcast_ref(), &|b: &gtk::Button| {
            b.label().as_deref() == Some(name)
        })
        .unwrap()
        .emit_clicked();
        wait(|| !w.busy.get());
    };
    action("Skip This Occurrence");
    assert_eq!(
        w.model().items[0].planned().unwrap().to_string(),
        "2024-01-08",
        "{}",
        w.status.text()
    );
    w.undo();
    wait(|| !w.busy.get());
    assert_eq!(w.model().items[0].planned(), root.planned());
    w.jump("All Tasks".into(), &root.id());
    action("Stop Repeating");
    assert_eq!(w.model().items[0].workflow.repeat_days, 0);
    w.undo();
    wait(|| !w.busy.get());
    assert_eq!(w.model().items[0].workflow.repeat_days, 7);
    w.complete(&[0], true, true);
    wait(|| !w.busy.get());
    w.jump("Completed".into(), &root.id());
    assert_eq!(order(&w).len(), 4, "{}", w.status.text());
    w.jump("Changed".into(), &root.id());
    assert_eq!(order(&w).len(), 8);
    w.window.close();
    Ok(())
}

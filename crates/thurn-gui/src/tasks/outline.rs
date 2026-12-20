use super::*;
use std::collections::HashMap;

fn matches_view(view: &str, r: &TaskItem, context: &TaskContext, day: Date) -> bool {
    let due = r.task.due().map(|d| d.date());
    match view {
        "Completed" => r.task.done,
        "All Tasks" => true,
        "Projects" => r.workflow.project && !r.finished(),
        "Inbox" => !r.finished() && r.workflow.inbox,
        "Today" => !r.finished() && (r.planned().is_some_and(|d| d <= day) || due.is_some_and(|d| d < day)),
        "Upcoming" => !r.finished() && (r.planned().is_some_and(|d| d > day) || due.is_some_and(|d| d >= day)),
        "Review" => {
            r.workflow.project
                && !r.finished()
                && r.workflow
                    .review
                    .as_ref()
                    .and_then(|s| s.parse::<Date>().ok())
                    .is_some_and(|d| d <= day)
        }
        "Available" => context.available,
        other => r.task.binding.list.id.to_string() == other,
    }
}
fn outline(m: &Model, view: &str, query: &str, sort: u32, closed: &HashSet<String>, today: Date) -> Vec<(usize, bool)> {
    let mut hit = Vec::new();
    let mut children: HashMap<Option<usize>, Vec<usize>> = HashMap::new();
    let words: Vec<_> = query.split_whitespace().collect();
    for (i, r) in m.items.iter().enumerate() {
        let t = &r.task;
        let matches = matches_view(view, r, &m.context[i], today)
            && (words.is_empty() || {
                let hay = format!(
                    "{} {} {} {}",
                    t.summary,
                    t.description,
                    t.categories.join(" "),
                    m.labels[m.index(t.calendar)]
                )
                .to_lowercase();
                words.iter().all(|q| hay.contains(q))
            });
        hit.push(matches);
        children.entry(m.context[i].parent).or_default().push(i);
    }
    let mut show = hit.clone();
    for i in (0..m.items.len()).rev() {
        if show[i]
            && let Some(p) = m.context[i].parent
        {
            show[p] = true;
        }
    }
    let filtered = !query.is_empty() || VIEWS.contains(&view) && view != "All Tasks";
    let mut stack = vec![None::<usize>];
    let mut rows = vec![];
    while let Some(parent) = stack.pop() {
        if let Some(i) = parent {
            if !show[i] {
                continue;
            }
            rows.push((i, hit[i]));
            if !filtered && closed.contains(&m.items[i].id()) {
                continue;
            }
        }
        if let Some(mut group) = children.remove(&parent) {
            match sort {
                1 => group.sort_by_key(|&i| m.items[i].task.due().map(|d| d.instant.as_second()).unwrap_or(i64::MAX)),
                2 => group.sort_by_key(|&i| match m.items[i].task.priority {
                    0 => 10,
                    p => p,
                }),
                _ if view == "Today" => {
                    group.sort_by_key(|&i| !m.items[i].task.due().is_some_and(|d| d.date() < today))
                }
                _ => {}
            }
            stack.extend(group.into_iter().rev().map(Some));
        }
    }
    rows
}

impl TaskWindow {
    pub(super) fn selected(&self) -> Vec<usize> {
        let visible = self.visible.borrow();
        let mut ids: Vec<_> = self
            .list
            .selected_rows()
            .iter()
            .filter_map(|r| visible.get(r.index() as usize).copied())
            .collect();
        ids.sort_unstable();
        ids
    }
    pub(super) fn selected_ids(&self) -> Vec<String> {
        let model = self.model();
        self.selected().iter().map(|&i| model.items[i].id()).collect()
    }
    pub(super) fn single(&self) -> Option<usize> {
        let s = self.selected();
        if s.len() == 1 {
            Some(s[0])
        } else {
            self.say("Select one task.");
            None
        }
    }
    fn nav_row(self: &Rc<Self>, text: &str, view: &str, saved: Option<usize>) {
        let l = label(text);
        l.set_hexpand(true);
        pad(&l, 6);
        l.set_tooltip_text(Some(text));
        let b = line();
        b.append(&l);
        if let Some(i) = saved {
            let del = gtk::Button::builder()
                .icon_name("window-close-symbolic")
                .css_classes(["flat"])
                .tooltip_text("Remove saved view")
                .build();
            self.click(&del, move |w| {
                w.prefs.borrow_mut().saved.remove(i);
                w.navigation();
                w.persist()
            });
            b.append(&del);
        }
        let row = gtk::ListBoxRow::new();
        row.set_child(Some(&b));
        self.nav.append(&row);
        if saved.is_none() && self.prefs.borrow().view == view {
            self.nav.select_row(Some(&row));
        }
        self.targets.borrow_mut().insert(row.index(), (view.into(), saved));
    }
    pub(super) fn navigation(self: &Rc<Self>) {
        self.targets.borrow_mut().clear();
        self.nav.remove_all();
        for v in VIEWS {
            self.nav_row(v, v, None);
        }
        let saved = self.prefs.borrow().saved.clone();
        let heading = |text: &str| {
            let l = label(text);
            l.add_css_class("heading");
            pad(&l, 6);
            let r = gtk::ListBoxRow::builder()
                .selectable(false)
                .activatable(false)
                .child(&l)
                .build();
            self.nav.append(&r);
        };
        if !saved.is_empty() {
            heading("Saved Views");
        }
        for (i, (name, v, _, _)) in saved.iter().enumerate() {
            self.nav_row(name, v, Some(i));
        }
        let m = self.model();
        let mut seen = HashSet::new();
        for (i, c) in m.lists.iter().enumerate() {
            if !seen.insert(&c.account) {
                continue;
            }
            heading(m.labels[i].split_once(" · ").map_or("Lists", |v| v.1));
            for list in m.lists.iter().filter(|l| l.account == c.account) {
                let mut name = list.display_label();
                if !list.can_create_task() {
                    name.push_str(" · Read only");
                }
                self.nav_row(&name, &list.task_list_id().id.to_string(), None);
            }
        }
    }
    pub(super) fn save_view(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        dialogs::ask_text(&self.window, "Save Task View", "Name", "", "Save", move |name| {
            if let Some(w) = weak.upgrade()
                && !name.trim().is_empty()
            {
                let view = w.prefs.borrow().view.clone();
                w.prefs
                    .borrow_mut()
                    .saved
                    .push((name, view, w.search.text().to_string(), w.sort.selected()));
                w.navigation();
                w.persist();
            }
        });
    }
    pub(crate) fn reveal(self: &Rc<Self>, id: &str) {
        if !self.ready() {
            return;
        }
        let m = self.model();
        if let Some(i) = m.items.iter().position(|r| r.id() == id) {
            self.prefs.borrow_mut().view = m.items[i].task.binding.list.id.to_string();
            let mut parent = m.context[i].parent;
            while let Some(p) = parent {
                self.prefs.borrow_mut().collapsed.remove(&m.items[p].id());
                parent = m.context[p].parent;
            }
            self.search.set_text("");
            self.navigation();
            self.redraw(&[id.to_string()]);
            if let Some(row) = self.list.selected_rows().first() {
                row.grab_focus();
            }
            self.show_details();
        } else {
            self.say("Task unavailable. Check list visibility and refresh.")
        }
    }
    pub(super) fn manual(&self) -> bool {
        let v = self.prefs.borrow().view.clone();
        self.search.text().trim().is_empty()
            && self.sort.selected() == 0
            && (v == "All Tasks" || !VIEWS.contains(&v.as_str()))
    }
    pub(super) fn draw(self: &Rc<Self>) {
        self.redraw(&self.selected_ids());
    }
    pub(super) fn redraw(self: &Rc<Self>, ids: &[String]) {
        self.render(ids, None);
    }
    pub(super) fn render(self: &Rc<Self>, ids: &[String], replacement: Option<Model>) {
        if self.inline_edit.get() {
            return;
        }
        self.rebuilding.set(true);
        let scroll = self.scroll.vadjustment().value();
        // Resolve the old row indices before replacing the model. A new or
        // completed task above the viewport can change every subsequent index.
        let old = self.model();
        let key = |r: &gtk::ListBoxRow| {
            self.visible
                .borrow()
                .get(r.index() as usize)
                .map(|&i| old.items[i].id())
        };
        let focus = gtk::prelude::GtkWindowExt::focus(&self.window);
        let focused = self
            .list
            .focus_child()
            .and_downcast::<gtk::ListBoxRow>()
            .filter(|_| focus.as_ref().is_some_and(|f| f.is_ancestor(&self.list)))
            .and_then(|r| key(&r));
        let anchor = replacement.as_ref().and_then(|_| {
            let r = self.list.row_at_y(scroll as i32)?;
            Some((key(&r)?, scroll - f64::from(r.compute_bounds(&self.list)?.y())))
        });
        if let Some(model) = replacement {
            self.model.replace(Rc::new(model));
            self.navigation();
        }
        let selected: HashSet<_> = ids.iter().collect();
        let mut restore = None;
        let mut focus_row = None;
        self.list.remove_all();
        let m = self.model();
        let view = self.prefs.borrow().view.clone();
        let day = jiff::Zoned::now().date();
        let query = self.search.text().trim().to_lowercase();
        let shown = outline(
            &m,
            &view,
            &query,
            self.sort.selected(),
            &self.prefs.borrow().collapsed,
            day,
        );
        let name = m
            .lists
            .iter()
            .position(|c| c.task_list_id().id.to_string() == view)
            .map(|i| m.labels[i].as_str())
            .or_else(|| VIEWS.iter().copied().find(|&v| v == view))
            .unwrap_or("List unavailable");
        self.header
            .set_text(&format!("{}   ·   {}", name, shown.iter().filter(|(_, h)| *h).count()));
        self.visible.replace(shown.iter().map(|p| p.0).collect());
        let empty = if m.lists.is_empty() {
            "No task lists. Open Manage Lists to create or enable one."
        } else {
            "No matching tasks"
        };
        if shown.is_empty() {
            let l = label(empty);
            pad(&l, 12);
            self.list.set_placeholder(Some(&l));
        }
        for (i, hit) in shown {
            let item = &m.items[i];
            let t = &item.task;
            let id = item.id();
            let ctx = &m.context[i];
            let c = &m.lists[m.index(t.calendar)];
            let row = gtk::ListBoxRow::new();
            let b = line();
            pad(&b, 4);
            b.set_margin_start(4 + (t.depth.min(12) * 16) as i32);
            let has_children = ctx.end > i + 1;
            let can_collapse = query.is_empty() && (!VIEWS.contains(&view.as_str()) || view == "All Tasks");
            let collapsed = can_collapse && self.prefs.borrow().collapsed.contains(&id);
            let chevron = gtk::Button::builder()
                .icon_name(if collapsed {
                    "pan-end-symbolic"
                } else {
                    "pan-down-symbolic"
                })
                .css_classes(["flat"])
                .build();
            chevron.set_opacity(if has_children { 1. } else { 0. });
            chevron.set_sensitive(has_children && can_collapse);
            chevron.set_tooltip_text(Some(if collapsed {
                "Expand subtasks"
            } else {
                "Collapse subtasks"
            }));
            if has_children {
                let key = id.clone();
                self.click(&chevron, move |w| {
                    let mut p = w.prefs.borrow_mut();
                    if !p.collapsed.remove(&key) {
                        p.collapsed.insert(key.clone());
                    }
                    drop(p);
                    let selected = w.selected();
                    let model = w.model();
                    let selected = selected
                        .into_iter()
                        .map(|j| {
                            if j > i && j < model.context[i].end {
                                key.clone()
                            } else {
                                model.items[j].id()
                            }
                        })
                        .collect::<Vec<_>>();
                    w.redraw(&selected);
                });
            }
            b.append(&chevron);
            let check = gtk::CheckButton::new();
            check.set_active(t.done);
            check.update_property(&[gtk::accessible::Property::Label(&format!("Complete {}", t.summary))]);
            if let Err(e) = t.check_change(c, TaskChange::SetDone(!t.done)) {
                check.set_sensitive(false);
                check.set_tooltip_text(Some(&e.to_string()));
            }
            let weak = Rc::downgrade(self);
            check.connect_toggled(move |b| {
                if let Some(w) = weak.upgrade() {
                    w.complete(&[i], b.is_active(), false);
                }
            });
            b.append(&check);
            let text = gtk::Box::new(gtk::Orientation::Vertical, 1);
            text.set_hexpand(true);
            let title = label(&t.summary);
            title.set_tooltip_text(Some(&t.summary));
            if item.workflow.project {
                title.add_css_class("heading");
            }
            text.append(&title);
            let mut parts = Vec::new();
            if let Some(action) = t.pending_action() {
                parts.push(format!("Pending {action}"));
            }
            if !hit {
                parts.push("Parent".into());
            }
            if let Some(issue) = t.hierarchy_issue {
                parts.push(issue.into());
            }
            if t.cancelled {
                parts.push("Cancelled".into());
            }
            if item.workflow.paused {
                parts.push("Paused".into());
            }
            if item.workflow.inbox {
                parts.push("Inbox".into());
            }
            if item.workflow.project {
                parts.push(format!(
                    "{} · {}/{}",
                    if item.workflow.sequential {
                        "Sequential"
                    } else {
                        "Parallel"
                    },
                    ctx.completed,
                    ctx.end - i - 1
                ));
            }
            if t.priority > 0 {
                parts.push(format!("P{}", t.priority));
            }
            if let Some(d) = item.planned() {
                parts.push(format!("Planned {d}"));
            }
            if let Some(d) = t.due() {
                parts.push(format!(
                    "{} {}",
                    if d.date() < day && !t.done { "Overdue" } else { "Due" },
                    d.date()
                ));
            }
            if !t.categories.is_empty() {
                parts.push(t.categories.join(", "));
            }
            if item.workflow.source.is_some() {
                parts.push("Linked email".into());
            }
            if VIEWS.contains(&view.as_str()) {
                parts.push(m.labels[m.index(t.calendar)].clone());
            }
            if !parts.is_empty() {
                let l = label(&parts.join(" · "));
                l.add_css_class("caption");
                l.add_css_class("dim-label");
                text.append(&l);
            }
            if t.done || !hit {
                text.add_css_class("dim-label");
            }
            b.append(&text);
            row.update_property(&[
                gtk::accessible::Property::Level((t.depth + 1) as i32),
                gtk::accessible::Property::Label(&format!(
                    "{}, level {}, {}",
                    t.summary,
                    t.depth + 1,
                    parts.join(", ")
                )),
            ]);
            if has_children {
                row.update_state(&[gtk::accessible::State::Expanded(Some(!collapsed))]);
            }
            row.set_child(Some(&b));
            self.drag(&row, i);
            self.list.append(&row);
            if let Some((key, offset)) = &anchor
                && key == &id
            {
                restore = Some((row.clone(), *offset));
            }
            if focused.as_ref() == Some(&id) {
                focus_row = Some(
                    if check.is_sensitive() && focus.as_ref().is_some_and(|f| f.is::<gtk::CheckButton>()) {
                        check.upcast::<gtk::Widget>()
                    } else if chevron.is_sensitive() && focus.as_ref().is_some_and(|f| f.is::<gtk::Button>()) {
                        chevron.upcast()
                    } else {
                        row.clone().upcast()
                    },
                );
            }
            if selected.contains(&id) {
                self.list.select_row(Some(&row));
            }
        }
        if let Some(widget) = focus_row {
            widget.grab_focus();
        } else if focused.is_some() {
            self.list.grab_focus();
        }
        self.rebuilding.set(false);
        self.inspect();
        if let Some((row, offset)) = restore {
            let weak = row.downgrade();
            self.scroll.add_tick_callback(move |scroll, _| {
                let Some(row) = weak.upgrade().filter(|r| r.parent().is_some()) else {
                    return glib::ControlFlow::Break;
                };
                if row.height() == 0 {
                    return glib::ControlFlow::Continue;
                }
                if let Some(bounds) = row.parent().and_then(|list| row.compute_bounds(&list)) {
                    scroll.vadjustment().set_value(f64::from(bounds.y()) + offset);
                }
                glib::ControlFlow::Break
            });
        }
    }
}

#[cfg(test)]
#[test]
fn filters_keep_context_and_separate_deadlines_from_planned_work() -> Result<()> {
    use thurn_core::{Paths, config::Config, store::Store};
    let dir = std::env::temp_dir().join(format!("thurn-view-{}", glib::uuid_string_random()));
    let p = Paths {
        data_dir: dir.clone(),
        config_file: dir.join("config.toml"),
    };
    let cfg: Config = Config::load_for_setup(&p.config_file)?;
    let db = Store::open(&p)?;
    let acct = cfg.pim_account(thurn_core::config::LOCAL_PIM)?;
    thurn_core::send::block_on(cal::create_collection(
        &acct,
        &p,
        cal::CollectionKind::Tasks,
        None,
        "Work",
        "",
    ))?;
    let lists = cal::calendars(&db)?;
    let id = lists[0].task_list_id();
    let today = jiff::Zoned::now().date();
    let tomorrow = today.checked_add(1.day())?;
    let parent = cal::Workflow {
        project: true,
        review: Some(today.to_string()),
        ..Default::default()
    };
    cal::save_tasks(
        &p,
        &cfg,
        &[TaskAction::Create(
            id,
            TaskEdit {
                title: Some("Project".into()),
                ..Default::default()
            },
            parent,
        )],
    )?;
    let parent = cal::task_items(&db, &lists)?.remove(0);
    let mut actions = vec![];
    for (index, (title, planned, due)) in [
        ("Planned", Some(today), None),
        ("Future", Some(tomorrow), None),
        ("Due", None, Some(today)),
        ("Late", None, Some(today.checked_sub(1.day())?)),
        ("Missed plan", Some(today.checked_sub(1.day())?), None),
    ]
    .into_iter()
    .enumerate()
    {
        let edit = TaskEdit {
            title: Some(title.into()),
            order: Some(index as i64),
            planned: Some(planned),
            deadline: Some(due.map(TaskDate::Day)),
            parent: Some(Some(parent.task.binding.clone())),
            ..Default::default()
        };
        actions.push(TaskAction::Create(
            id,
            edit,
            cal::Workflow {
                inbox: index == 2,
                ..Default::default()
            },
        ));
    }
    cal::save_tasks(&p, &cfg, &actions)?;
    let items = cal::task_items(&db, &lists)?;
    let context = cal::task_context(&items, Timestamp::now());
    let m = Model {
        items,
        context,
        lists,
        labels: vec!["Work".into()],
    };
    let closed = HashSet::from([parent.id()]);
    let view = |v| outline(&m, v, "", 0, &closed, today);
    assert_eq!(view("Review"), [(0, true)]);
    assert_eq!(view("Inbox"), [(0, false), (3, true)]);
    assert_eq!(view("Today"), [(0, false), (4, true), (1, true), (5, true)]);
    assert_eq!(view("Upcoming"), [(0, false), (2, true), (3, true)]);
    assert_eq!(view("All Tasks"), [(0, true)]);
    assert_eq!(view("Available").len(), 6);
    assert!(view("Completed").is_empty());
    drop(db);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

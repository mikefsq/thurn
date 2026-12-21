use super::*;
use std::collections::HashMap;

impl Model {
    pub(super) fn project(&self, scope: &str) -> Option<usize> {
        let id = scope.strip_prefix("project:")?;
        self.items.iter().position(|r| r.workflow.project && r.id() == id)
    }
}
#[derive(Default, Clone, Copy)]
struct Count {
    total: usize,
    late: usize,
}
impl Count {
    fn add(&mut self, overdue: bool) {
        self.total += 1;
        self.late += usize::from(overdue);
    }
    fn append(self, b: &gtk::Box) {
        if self.late > 0 {
            let late = label(&format!("{} late", self.late));
            late.add_css_class("error");
            late.set_tooltip_text(Some(&format!("{} overdue", self.late)));
            b.append(&late);
            b.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        }
        if self.total > 0 {
            let total = label(&self.total.to_string());
            total.add_css_class("dim-label");
            total.set_tooltip_text(Some(&format!("{} tasks", self.total)));
            b.append(&total);
        }
    }
}

impl TaskWindow {
    pub(super) fn new_list(&self) {
        if let Some(g) = self.gui.upgrade() {
            g.calendar_window().calendar_dialog(false, cal::CollectionKind::Tasks);
        }
    }
    pub(super) fn connect_mini(self: &Rc<Self>, toggle: &gtk::ToggleButton) {
        let weak = Rc::downgrade(self);
        toggle.connect_toggled(move |b| {
            if let Some(w) = weak.upgrade() {
                w.mini.set_visible(b.is_active());
                w.prefs.borrow_mut().mini_calendar = b.is_active();
                if !b.is_active() {
                    w.deadline_drop.set(false)
                }
                w.month_grid();
            }
        });
    }

    fn disclosure(self: &Rc<Self>, key: String, account: bool, open: bool) -> gtk::Button {
        let b = widgets::icon(
            if open { "pan-down-symbolic" } else { "pan-end-symbolic" },
            if open { "Collapse" } else { "Expand" },
        );
        self.click(&b, move |w| {
            let mut prefs = w.prefs.borrow_mut();
            let set = if account {
                &mut prefs.nav_closed
            } else {
                &mut prefs.nav_open
            };
            if !set.remove(&key) {
                set.insert(key.clone());
            }
            drop(prefs);
            w.navigation();
        });
        b
    }
    fn nav_row(self: &Rc<Self>, b: &gtk::Box, text: &str, view: &str, count: Count, saved: Option<usize>) {
        let title = label(text);
        title.set_hexpand(true);
        title.set_tooltip_text(Some(text));
        b.append(&title);
        count.append(b);
        let row = gtk::ListBoxRow::new();
        row.set_child(Some(b));
        pad(b, 3);
        self.nav.append(&row);
        if (saved == self.saved_view.get() && self.prefs.borrow().view == view)
            || view
                .strip_prefix("review:")
                .is_some_and(|s| self.reviewing.borrow().as_deref() == Some(s))
        {
            self.nav.select_row(Some(&row));
        }
        self.targets.borrow_mut().insert(row.index(), (view.into(), saved));
        let weak = Rc::downgrade(self);
        let target = view.to_string();
        widgets::context(&row, move |_, menu| {
            let Some(w) = weak.upgrade() else { return };
            if let Some(i) = saved {
                w.command(menu, "Rename…", move |w| w.rename_view(i));
                w.command(menu, "Update from Current View", move |w| {
                    let mut p = w.prefs.borrow_mut();
                    let view = p.view.clone();
                    let Some(saved) = p.saved.get_mut(i) else { return };
                    *saved = (saved.0.clone(), view, w.search.text().to_string(), w.sort.selected());
                    drop(p);
                    w.saved_view.set(Some(i));
                    w.navigation();
                    w.persist();
                });
                w.command(menu, "Remove Saved View", move |w| {
                    if i >= w.prefs.borrow().saved.len() {
                        return;
                    }
                    w.prefs.borrow_mut().saved.remove(i);
                    w.saved_view.set(
                        w.saved_view
                            .get()
                            .filter(|&n| n != i)
                            .map(|n| if n > i { n - 1 } else { n }),
                    );
                    w.navigation();
                    w.persist();
                });
                return;
            }
            if w.organization_menu(menu, &target) {
                return;
            }
            if target.starts_with("review:") {
                return;
            }
            let dest = target.clone();
            w.command(menu, "New Task…", move |w| {
                if !w.ready() {
                    return;
                }
                w.saved_view.set(None);
                w.prefs.borrow_mut().view = dest.clone();
                w.navigation();
                w.redraw(&[]);
                w.capture(false, None, None);
            });
            if !VIEWS.contains(&target.as_str()) && !target.contains(':') {
                for view in ["All Tasks", "Today"] {
                    let key = target.clone();
                    let hidden = if view == "Today" {
                        w.prefs.borrow().exclude_today.contains(&key)
                    } else {
                        w.prefs.borrow().exclude_all.contains(&key)
                    };
                    let label = if hidden {
                        format!("Include in {view}")
                    } else {
                        format!("Exclude from {view}")
                    };
                    w.command(menu, &label, move |w| {
                        if !w.ready() {
                            return;
                        }
                        let mut prefs = w.prefs.borrow_mut();
                        let set = if view == "Today" {
                            &mut prefs.exclude_today
                        } else {
                            &mut prefs.exclude_all
                        };
                        if !set.remove(&key) {
                            set.insert(key.clone());
                        }
                        drop(prefs);
                        w.navigation();
                        w.draw();
                        w.persist();
                    });
                }
            }
            w.command(menu, "New Task List…", |w| w.new_list());
            w.command(menu, "Manage Lists…", |w| {
                if let Some(g) = w.gui.upgrade() {
                    g.calendar_window().manage_collections();
                }
            });
        });
        if view.starts_with("review:")
            || saved.is_some()
            || VIEWS.contains(&view) && !matches!(view, "Today" | "Inbox" | "Flagged" | "Completed" | "Review")
        {
            return;
        }
        self.drop_target(&row, dragging::Target::Scope(view.to_owned()));
    }

    pub(super) fn navigation(self: &Rc<Self>) {
        self.targets.borrow_mut().clear();
        self.nav.remove_all();
        let m = self.model();
        let Some(g) = self.gui.upgrade() else { return };
        let cfg = g.cfg();
        let today = jiff::Zoned::now().date();
        let mut counts = [Count::default(); VIEWS.len()];
        let mut lists = HashMap::<i64, Count>::new();
        let mut projects = HashMap::<i64, Vec<usize>>::new();
        for (i, r) in m.items.iter().enumerate() {
            let late = !r.finished() && m.context[i].dates.due().is_some_and(|v| v.date() < today);
            for (n, view) in VIEWS.iter().enumerate() {
                if (*view == "Completed" || !r.finished())
                    && self.prefs.borrow().includes(view, r)
                    && outline::matches_view(view, r, &m.context[i], today)
                {
                    counts[n].add(late);
                }
            }
            if !r.finished() {
                lists.entry(r.task.calendar).or_default().add(late);
            }
            if r.workflow.project && (!r.finished() || self.prefs.borrow().view == "Projects") {
                projects.entry(r.task.calendar).or_default().push(i);
            }
        }
        let icons = [
            "mail-unread-symbolic",
            "weather-clear-symbolic",
            "x-office-calendar-symbolic",
            "media-playback-start-symbolic",
            "view-list-symbolic",
            "folder-symbolic",
            "view-refresh-symbolic",
            "object-select-symbolic",
            "starred-symbolic",
            "bookmark-new-symbolic",
            "edit-clear-symbolic",
        ];
        for ((view, icon), count) in VIEWS.into_iter().zip(icons).zip(counts) {
            let b = line();
            b.append(&gtk::Image::from_icon_name(icon));
            self.nav_row(&b, view, view, count, None);
            if view == "Review" && self.prefs.borrow().view == "Review" {
                for i in self.review_queue(today) {
                    let b = line();
                    let icon = gtk::Image::from_icon_name("folder-symbolic");
                    icon.set_margin_start(16);
                    b.append(&icon);
                    self.nav_row(
                        &b,
                        &m.items[i].task.summary,
                        &format!("review:{}", m.items[i].id()),
                        Count::default(),
                        None,
                    );
                }
            }
        }
        let heading = |b: &gtk::Box, text: &str| {
            let l = label(text);
            l.add_css_class("heading");
            l.set_hexpand(true);
            l.set_tooltip_text(Some(text));
            b.append(&l);
            b.set_margin_top(8);
            let row = gtk::ListBoxRow::builder()
                .selectable(false)
                .activatable(false)
                .child(b)
                .build();
            self.nav.append(&row);
        };
        let saved = self.prefs.borrow().saved.clone();
        if !saved.is_empty() {
            heading(&line(), "Saved Views");
        }
        for (i, (name, v, _, _)) in saved.iter().enumerate() {
            let b = line();
            b.append(&gtk::Image::from_icon_name("system-search-symbolic"));
            self.nav_row(&b, name, v, Count::default(), Some(i));
        }
        let view = self.prefs.borrow().view.clone();
        let project_view = view == "Projects" || view.starts_with("folder:") || view.starts_with("project:");
        self.positions
            .workspace
            .set(project_view || view == "Tags" || view == "Untagged" || view.starts_with("tag:"));
        let cat = self.prefs.borrow().organize.clone();
        if view == "Tags" || view == "Untagged" || view.starts_with("tag:") {
            self.tag_tree(&m, true);
            if !cat.tags.is_empty() {
                heading(&line(), "Task lists");
            }
        }
        if project_view {
            if !cat.folders.is_empty() {
                heading(&line(), "Project folders");
            }
            for (key, name) in &cat.folders {
                let b = line();
                let folder = format!("folder:{key}");
                let open = !self.prefs.borrow().nav_closed.contains(&folder);
                b.append(&self.disclosure(folder.clone(), true, open));
                b.append(&gtk::Image::from_icon_name("folder-symbolic"));
                self.nav_row(&b, name, &folder, Count::default(), None);
                if open {
                    for (i, r) in m
                        .items
                        .iter()
                        .enumerate()
                        .filter(|(_, r)| r.workflow.project && cat.filing.get(&r.id()) == Some(key))
                    {
                        let b = line();
                        self.scope_check(&b, r.id(), true);
                        b.append(&gtk::Image::from_icon_name("folder-symbolic"));
                        self.nav_row(
                            &b,
                            &r.task.summary,
                            &format!("project:{}", r.id()),
                            Count {
                                total: m.context[i].end - i - 1 - m.context[i].completed,
                                late: 0,
                            },
                            None,
                        );
                    }
                }
            }
        }
        let mut seen = HashSet::new();
        for c in &m.lists {
            if !seen.insert(&c.account) {
                continue;
            }
            let open = !self.prefs.borrow().nav_closed.contains(&c.account);
            let b = line();
            b.append(&self.disclosure(c.account.clone(), true, open));
            let color = cfg.account_color(&c.account);
            b.append(&widgets::stripe(&color));
            heading(
                &b,
                if c.is_local() {
                    "On this computer"
                } else {
                    cfg.account_label(&c.account)
                },
            );
            if !open {
                continue;
            }
            for list in m.lists.iter().filter(|l| l.account == c.account) {
                let key = list.task_list_id().id.to_string();
                let open = if project_view {
                    !self.prefs.borrow().nav_closed.contains(&key)
                } else {
                    self.prefs.borrow().nav_open.contains(&key)
                };
                let b = line();
                let arrow = self.disclosure(key.clone(), project_view, open);
                if !projects.contains_key(&list.id) {
                    arrow.set_opacity(0.);
                    arrow.set_sensitive(false);
                }
                b.append(&arrow);
                if !list.can_create_task() {
                    let lock = gtk::Image::from_icon_name("changes-prevent-symbolic");
                    lock.set_tooltip_text(Some("Read only"));
                    b.append(&lock);
                }
                self.nav_row(
                    &b,
                    &list.display_label(),
                    &key,
                    lists.get(&list.id).copied().unwrap_or_default(),
                    None,
                );
                if !open {
                    continue;
                }
                for &i in projects.get(&list.id).into_iter().flatten() {
                    if project_view
                        && cat
                            .filing
                            .get(&m.items[i].id())
                            .is_some_and(|k| cat.folders.contains_key(k))
                    {
                        continue;
                    }
                    let b = line();
                    if project_view {
                        self.scope_check(&b, m.items[i].id(), true);
                    }
                    let folder = gtk::Image::from_icon_name("folder-symbolic");
                    folder.set_margin_start(22 + m.items[i].task.depth.min(5) as i32 * 10);
                    b.append(&folder);
                    let item = &m.items[i];
                    let name = if let Some(name) = cat.filing.get(&item.id()).and_then(|key| cat.folders.get(key)) {
                        format!("{name} › {}", item.task.summary)
                    } else {
                        item.task.summary.clone()
                    };
                    if item.workflow.paused || item.finished() {
                        b.add_css_class("dim-label");
                    }
                    self.nav_row(
                        &b,
                        &name,
                        &format!("project:{}", m.items[i].id()),
                        Count {
                            total: m.context[i].end - i - 1 - m.context[i].completed,
                            late: 0,
                        },
                        None,
                    );
                }
            }
        }

        if view != "Tags" && view != "Untagged" && !view.starts_with("tag:") {
            self.tag_tree(&m, false);
        }
    }
    fn tag_tree(self: &Rc<Self>, m: &Model, active: bool) {
        let today = jiff::Zoned::now().date();
        let p = self.prefs.borrow();
        let cat = &p.organize;
        let mut counts = HashMap::<String, Count>::new();
        for (i, r) in m.items.iter().enumerate().filter(|(_, r)| !r.finished()) {
            for tag in &r.task.categories {
                counts
                    .entry(tag.to_lowercase())
                    .or_default()
                    .add(m.context[i].dates.due().is_some_and(|d| d.date() < today));
            }
        }
        if cat.tags.is_empty() {
            return;
        }
        let title = label("Tags");
        title.add_css_class("heading");
        title.set_margin_top(8);
        self.nav.append(
            &gtk::ListBoxRow::builder()
                .child(&title)
                .selectable(false)
                .activatable(false)
                .build(),
        );
        let parents: HashSet<_> = cat.tags.values().map(|t| t.parent.as_str()).collect();
        for id in cat.ordered() {
            let tag = &cat.tags[&id];
            let b = line();
            let mut next = tag.parent.as_str();
            let mut depth = 0;
            let mut hidden = false;
            while let Some(t) = cat.tags.get(next) {
                if p.nav_closed.contains(&format!("tag-group:{next}")) || depth >= cat.tags.len() {
                    hidden = true;
                    break;
                }
                next = &t.parent;
                depth += 1;
            }
            if hidden {
                continue;
            }
            if active {
                self.scope_check(&b, id.clone(), false);
            }
            if parents.contains(id.as_str()) {
                let k = format!("tag-group:{id}");
                b.append(&self.disclosure(k.clone(), true, !p.nav_closed.contains(&k)));
            }
            b.append(&gtk::Image::from_icon_name("bookmark-new-symbolic"));
            let path = if active {
                format!("{}{}", "   ".repeat(depth.min(8)), tag.name)
            } else {
                cat.path(&id)
            };
            let title = if tag.dropped {
                format!("{path} · dropped")
            } else {
                path
            };
            self.nav_row(
                &b,
                &title,
                &format!("tag:{}", tag.name),
                counts.get(&tag.name.to_lowercase()).copied().unwrap_or_default(),
                None,
            );
        }
    }
    fn scope_check(self: &Rc<Self>, b: &gtk::Box, key: String, project: bool) {
        let c = gtk::CheckButton::new();
        c.set_tooltip_text(Some(if project {
            "Include in Projects"
        } else {
            "Include in Tags"
        }));
        let prefs = self.prefs.borrow();
        let cat = &prefs.organize;
        c.set_active(if project {
            cat.projects.contains(&key)
        } else {
            cat.selected.contains(&key)
        });
        let weak = Rc::downgrade(self);
        c.connect_toggled(move |c| {
            if let Some(w) = weak.upgrade()
                && w.ready()
            {
                w.saved_view.set(None);
                w.prefs.borrow_mut().view = if project { "Projects" } else { "Tags" }.into();
                w.reorganize(|cat| {
                    let set = if project { &mut cat.projects } else { &mut cat.selected };
                    if c.is_active() {
                        set.insert(key.clone());
                    } else {
                        set.remove(&key);
                    }
                });
            }
        });
        b.append(&c);
    }
}

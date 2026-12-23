use super::*;
pub(super) use thurn_app::tasks::outline::*;
use std::collections::HashMap;

pub(super) struct Layout<'a> {
    pub day: Date,
    pub project: Option<usize>,
    pub aggregate: bool,
    pub compact: bool,
    pub planning: bool,
    pub tagged: bool,
    pub view: &'a str,
    pub query: &'a str,
    pub cfg: Option<&'a thurn_core::config::Config>,
}

impl TaskWindow {
    pub(super) fn task_row(
        self: &Rc<Self>,
        i: usize,
        hit: bool,
        place: &position::Place,
        layout: &Layout<'_>,
    ) -> (gtk::ListBoxRow, gtk::CheckButton, gtk::Button) {
        let Layout {
            day,
            project,
            aggregate,
            compact,
            planning,
            tagged,
            view,
            query,
            cfg,
        } = *layout;
        let m = self.model();
        let item = &m.items[i];
        let t = &item.task;
        let id = item.id();
        let ctx = &m.context[i];
        let c = &m.lists[m.index(t.calendar)];
        let row = gtk::ListBoxRow::new();
        let b = line();
        pad(&b, if compact { 1 } else { 5 });
        b.set_margin_start(
            4 + (t
                .depth
                .saturating_sub(project.map_or(0, |p| m.items[p].task.depth))
                .min(12)
                * 16) as i32,
        );
        if planning || tagged {
            b.set_margin_start(8)
        }
        let has_children = !planning && !tagged && ctx.end > i + 1;
        let can_collapse = query.is_empty()
            && !planning
            && !view.starts_with("tag:")
            && (!VIEWS.contains(&view) || matches!(view, "All Tasks" | "Projects"));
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
                if !w.ready() {
                    return;
                }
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
        chevron.add_css_class("task-control");
        if !planning && !tagged {
            b.append(&chevron);
        }
        let check = gtk::CheckButton::new();
        check.add_css_class("task-complete");
        check.set_active(t.done);
        if view == "Today" {
            self.positions
                .today_checks
                .borrow_mut()
                .insert(id.clone(), check.downgrade());
        }
        if t.done {
            check.set_tooltip_text(Some("Completed · click to reopen"));
        }
        check.update_property(&[gtk::accessible::Property::Label(&format!(
            "{} {}",
            if t.done { "Reopen" } else { "Complete" },
            t.summary
        ))]);
        if let Err(e) = t.check_change(c, TaskChange::SetDone(!t.done)) {
            check.set_sensitive(false);
            check.set_tooltip_text(Some(&e.to_string()));
        }
        let weak = Rc::downgrade(self);
        let done = t.done;
        check.connect_toggled(move |b| {
            if let Some(w) = weak.upgrade()
                && !w.busy.get()
                && b.is_active() != done
            {
                if !w.ready() {
                    b.set_active(done);
                    return;
                }
                w.complete(&[i], b.is_active(), false);
            }
        });
        b.append(&check);
        if planning && let Ok(date) = place.group.parse::<Date>() {
            let due = m.context[i].dates.due().is_some_and(|d| d.date() == date);
            let planned = m.context[i].dates.planned() == Some(date);
            let badge = label(match (planned, due) {
                (true, true) => "Plan + due",
                (_, true) => "Due",
                _ => "Plan",
            });
            badge.add_css_class("caption");
            b.append(&badge);
        }
        let parts = self.row_contents(&b, i, hit, day, aggregate);
        row.update_property(&[
            gtk::accessible::Property::Level((t.depth + 1) as i32),
            gtk::accessible::Property::Label(&format!("{}, level {}, {}", t.summary, t.depth + 1, parts.join(", "))),
        ]);
        if has_children {
            row.update_state(&[gtk::accessible::State::Expanded(Some(!collapsed))]);
        }
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        if aggregate && let Some(cfg) = &cfg {
            content.append(&widgets::stripe(&cfg.account_color(&c.account)));
        }
        b.set_hexpand(true);
        content.append(&b);
        let overlay = gtk::Overlay::new();
        overlay.set_child(Some(&content));
        row.set_child(Some(&overlay));
        self.drag(&row, i);

        (row, check, chevron)
    }

    pub(super) fn selected(&self) -> Vec<usize> {
        let visible = self.visible.borrow();
        let mut ids: Vec<_> = self
            .list
            .selected_rows()
            .iter()
            .filter_map(|r| visible.get(r.index() as usize).copied().flatten())
            .collect();
        ids.sort_unstable();
        ids.dedup();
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
    pub(crate) fn reveal(self: &Rc<Self>, id: &str) {
        if !self.ready() {
            return;
        }
        let m = self.model();
        if let Some(i) = m.items.iter().position(|r| r.id() == id) {
            self.saved_view.set(None);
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
        self.saved_view.get().is_none()
            && self.search.text().trim().is_empty()
            && self.sort.selected() == 0
            && (matches!(v.as_str(), "All Tasks" | "Projects")
                || !VIEWS.contains(&v.as_str()) && !v.starts_with("day:") && !v.starts_with("tag:"))
    }
    pub(super) fn draw(self: &Rc<Self>) {
        self.redraw(&self.selected_ids());
    }
    pub(super) fn redraw(self: &Rc<Self>, ids: &[String]) {
        self.render(ids, None);
    }
    pub(super) fn render(self: &Rc<Self>, ids: &[String], replacement: Option<Model>) {
        if self.drag_state.active() || self.inline_edit.get() || self.dirty.get() || self.busy.get() {
            self.refresh_deferred.set(true);
            return;
        }
        let old_query = self.positions.query.replace(self.search.text().into());
        if self.prefs.borrow().view != "Today" || old_query != self.search.text() {
            self.positions.acknowledged.borrow_mut().clear();
        }
        let previous = self.selected_places();
        let old_index = self.list.selected_rows().first().map(|r| r.index());
        self.rebuilding.set(true);
        let scroll = self.scroll.vadjustment().value();
        // Resolve the old row indices before replacing the model. A new or
        // completed task above the viewport can change every subsequent index.
        let key = |r: &gtk::ListBoxRow| self.place(r);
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
            self.invalidate_events();
            self.prefs.borrow_mut().organize.import(&model);
            self.model.replace(Rc::new(model));
            self.navigation();
        }
        let selected: HashSet<_> = ids.iter().collect();
        let mut restore = None;
        let mut focus_row = None;
        self.positions.today_checks.borrow_mut().clear();
        self.list.remove_all();
        let m = self.model();
        let view = self.prefs.borrow().view.clone();
        let day = jiff::Zoned::now().date();
        let query = self.search.text().trim().to_lowercase();
        dialogs::clear_box(&self.planner);
        self.month_grid();
        let date_range = planner::range(&view);
        let saved = self
            .saved_view
            .get()
            .and_then(|i| self.prefs.borrow().saved.get(i).cloned());
        let planning = saved.is_none() && (matches!(view.as_str(), "Today" | "Upcoming") || date_range.is_some());
        let review = saved.is_none() && view == "Review";
        let project = if review {
            self.review_panel(day)
        } else {
            m.project(&view)
        };
        let history = saved.is_none() && view == "Changed";
        let mut shown = if history {
            let prefs = self.prefs.borrow();
            let matches = scope(&m, &view, &prefs, day, &query);
            let mut rows = (0..m.items.len())
                .filter(|&i| matches(i))
                .map(|i| (i, true))
                .collect::<Vec<_>>();
            rows.sort_by_key(|&(i, _)| std::cmp::Reverse(m.items[i].task.changed()));
            rows
        } else if let Some(v) = &saved {
            let prefs = self.prefs.borrow();
            let hits = v.hits(&m, &prefs, day, &query);
            if v.outline() {
                let mut matched = vec![false; m.items.len()];
                for (i, _) in hits {
                    matched[i] = true;
                }
                hierarchy(
                    &m,
                    &view,
                    !query.is_empty() || v.filtered(),
                    self.sort.selected(),
                    &prefs,
                    day,
                    matched,
                )
            } else {
                hits
            }
        } else if review {
            project
                .map(|root| (root..m.context[root].end).map(|i| (i, true)).collect())
                .unwrap_or_default()
        } else {
            outline(&m, &view, &query, self.sort.selected(), &self.prefs.borrow(), day)
        };
        if saved.is_none() && view == "Today" && !self.positions.acknowledged.borrow().is_empty() {
            // Completion can move a task to the end of the provider list. Keep
            // the same row and order until cleanup, including across refreshes.
            let previous: HashMap<_, _> = self
                .positions
                .rows
                .borrow()
                .iter()
                .enumerate()
                .filter_map(|(n, place)| Some((place.as_ref()?.id.clone(), n)))
                .collect();
            let mut held = self.positions.acknowledged.borrow_mut();
            let mut keep = HashSet::new();
            for (i, r) in m.items.iter().enumerate() {
                if r.task.done
                    && held.contains(&r.id())
                    && self.prefs.borrow().includes("Today", r)
                    && previous.contains_key(&r.id())
                {
                    keep.insert(r.id());
                    shown.push((i, true));
                }
            }
            *held = keep;
            shown.sort_by_cached_key(|&(i, _)| previous.get(&m.items[i].id()).copied().unwrap_or(usize::MAX));
        }
        self.clear_done
            .set_visible(!self.positions.acknowledged.borrow().is_empty());
        let day_name = date_range.map(|(a, z)| {
            if a == z {
                a.strftime("%A, %b %-d").to_string()
            } else {
                format!("{} – {}", dates::relative(a, day), dates::relative(z, day))
            }
        });
        let folder_name = self.prefs.borrow().organize.folder_label(&view);
        let name = m
            .lists
            .iter()
            .position(|c| c.task_list_id().id.to_string() == view)
            .map(|i| m.labels[i].as_str())
            .or_else(|| VIEWS.iter().copied().find(|&v| v == view))
            .or(day_name.as_deref())
            .or(folder_name.as_deref())
            .or_else(|| view.strip_prefix("tag:"))
            .or_else(|| project.map(|i| m.items[i].task.summary.as_str()))
            .unwrap_or("List unavailable");
        let count = shown
            .iter()
            .filter(|(i, hit)| *hit && (view != "Today" || !m.items[*i].finished()))
            .count();
        self.header.set_text(&format!("{name}   ·   {count}"));
        if review && let Some(i) = project {
            self.header.set_text(&format!("Review · {}", m.items[i].task.summary));
        }
        self.search.set_sensitive(!review);
        self.sort.set_sensitive(!review && !history);
        self.sort.set_visible(!history);
        if let Some(v) = &saved {
            let suffix = if !v.available(&m, &self.prefs.borrow()) {
                " · Source unavailable"
            } else if self.sort.selected() != v.sort || self.search.text() != v.query {
                " · Modified"
            } else {
                ""
            };
            self.header.set_text(&format!("{} · {count}{suffix}", v.name));
        }
        let tagged = history
            || saved
                .as_ref()
                .map_or_else(|| view == "Tags" || view.starts_with("tag:"), |v| !v.outline());
        if saved.is_none()
            && self.tag_ordering()
            && let Some(tag) = view.strip_prefix("tag:")
        {
            let p = self.prefs.borrow();
            if let Some(key) = p.organize.find(tag)
                && !p.organize.tags[&key].order.is_empty()
            {
                shown.retain(|(_, hit)| *hit);
                p.organize.sort(&key, &m, &mut shown);
            }
        }
        let shown = if let Some(v) = &saved {
            self.view_rows(v, &shown)
        } else if view == "Tags" {
            self.tag_rows(shown)
        } else if planning {
            self.plan(&view, day, shown)
        } else {
            shown.into_iter().map(|(i, h)| planner::Row::Task(i, h)).collect()
        };
        if saved.is_none() {
            self.organization_bar(&view);
        }
        self.planner.set_visible(self.planner.first_child().is_some());
        self.visible.replace(
            shown
                .iter()
                .map(|r| match r {
                    planner::Row::Task(i, _) => Some(*i),
                    _ => None,
                })
                .collect(),
        );
        let empty = if review {
            "All caught up. Set a next review date in project details."
        } else if m.lists.is_empty() {
            "No task lists. Open Manage Lists to create or enable one."
        } else {
            "No matching tasks"
        };
        if shown.is_empty() {
            let message = if let Some(tag) = view.strip_prefix("tag:").filter(|_| query.is_empty()) {
                let hidden = m.items.iter().filter(|r| r.finished() && organize::has(r, tag)).count();
                if hidden > 0 {
                    format!("{hidden} finished tasks hidden · See Completed")
                } else {
                    "No tasks yet · Choose New Task to use this tag".to_owned()
                }
            } else {
                empty.to_owned()
            };
            let l = label(&message);
            pad(&l, 12);
            self.list.set_placeholder(Some(&l));
        }
        let aggregate =
            VIEWS.contains(&view.as_str()) || planning || view.starts_with("tag:") || view.starts_with("folder:");
        let cfg = self.gui.upgrade().map(|g| g.cfg());
        let compact = self.prefs.borrow().compact;
        let mut group = String::new();
        let mut places = vec![];
        for item in &shown {
            if let planner::Row::Section(_, key) = item {
                group = key.clone();
            }
            places.push(if let planner::Row::Task(i, _) = item {
                Some(position::Place {
                    id: m.items[*i].id(),
                    group: group.clone(),
                })
            } else {
                None
            });
        }
        let existing: HashSet<_> = places.iter().flatten().collect();
        let mut wanted: HashSet<_> = previous
            .iter()
            .filter(|key| selected.contains(&key.id) && existing.contains(key))
            .cloned()
            .collect();
        let mut found: HashSet<_> = wanted.iter().map(|k| k.id.clone()).collect();
        // Losing one tag assignment should advance in that section rather
        // than jumping to a different appearance under another tag.
        for place in places.iter().flatten() {
            if view == "Tags"
                && previous
                    .iter()
                    .any(|old| old.id == place.id && old.group != place.group)
            {
                continue;
            }
            if selected.contains(&place.id) && found.insert(place.id.clone()) {
                wanted.insert(place.clone());
            }
        }
        let missing = !ids.is_empty()
            && wanted.is_empty()
            && old_index.is_some()
            && !previous.is_empty()
            && self.search.text().is_empty();
        if missing
            && let Some((_, Some(place))) =
                places
                    .iter()
                    .enumerate()
                    .filter(|(_, p)| p.is_some())
                    .min_by_key(|(n, p)| {
                        (
                            p.as_ref().unwrap().group != previous[0].group,
                            (*n as i32 - old_index.unwrap()).abs(),
                        )
                    })
        {
            wanted.insert(place.clone());
        }
        let layout = Layout {
            day,
            project,
            aggregate,
            compact,
            planning,
            tagged,
            view: &view,
            query: &query,
            cfg: cfg.as_deref(),
        };
        self.positions.rows.replace(places);
        for (index, item) in shown.into_iter().enumerate() {
            let (i, hit) = match item {
                planner::Row::Task(i, hit) => (i, hit),
                planner::Row::Extra(widget) | planner::Row::Section(widget, _) => {
                    self.list.append(
                        &gtk::ListBoxRow::builder()
                            .child(&widget)
                            .selectable(false)
                            .activatable(false)
                            .focusable(false)
                            .build(),
                    );
                    continue;
                }
            };
            let place = self.positions.rows.borrow()[index].clone().unwrap();
            let (row, check, chevron) = self.task_row(i, hit, &place, &layout);
            self.list.append(&row);
            if let Some((key, offset)) = &anchor
                && key == &place
            {
                restore = Some((row.clone(), *offset));
            }
            if focused.as_ref() == Some(&place) || (missing && focused.is_some() && wanted.contains(&place)) {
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
            if wanted.contains(&place) {
                self.list.select_row(Some(&row));
            }
        }
        if let Some(widget) = focus_row {
            widget.grab_focus();
        } else if focused.is_some() {
            self.list.grab_focus();
        }
        self.remember_selection();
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

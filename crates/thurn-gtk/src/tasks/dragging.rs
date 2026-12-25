// Use the same destination checks for motion, release and keyboard moves.
use super::*;
use thurn_app::tasks::{drag::{self, Action}, moving::Zone};
use std::time::Duration;

pub(super) enum Target {
    Row(usize),
    Scope(String),
    Day(Date),
}

struct DropPlan {
    message: String,
    zone: Zone,
    indent: i32,
    action: Action,
}

#[derive(Default)]
pub(super) struct State {
    source: RefCell<Option<gtk::DragSource>>,
    ids: RefCell<Vec<String>>,
    icon: RefCell<Option<gtk::Label>>,
    hover: RefCell<Option<gtk::Widget>>,
    line: RefCell<Option<gtk::Widget>>,
    expand: RefCell<Option<glib::SourceId>>,
    scroll: RefCell<Option<glib::SourceId>>,
    expanded: RefCell<Vec<String>>,
}

impl State {
    pub(super) fn active(&self) -> bool {
        self.source.borrow().is_some()
    }
    fn clear(&self) {
        if let Some(w) = self.hover.take() {
            w.remove_css_class("task-destination");
        }
        if let Some(line) = self.line.take()
            && let Some(overlay) = line.parent().and_downcast::<gtk::Overlay>()
        {
            overlay.remove_overlay(&line);
        }
        for timer in [self.expand.take(), self.scroll.take()].into_iter().flatten() {
            timer.remove();
        }
    }
}

impl TaskWindow {
    pub(super) fn arrange(self: &Rc<Self>, direction: &str) {
        if !self.ready() {
            return;
        }
        if self.tag_ordering() {
            self.order_tag(direction, None);
            return;
        }
        if !self.manual() {
            return self.say("Choose manual order outside a filtered outline to reorder tasks.");
        }
        match self.model().arrange(&self.selected(), direction) {
            Ok((actions, j, zone)) => self.save_move(actions, j, zone),
            Err(e) => self.say(&e.to_string()),
        }
    }

    fn save_move(self: &Rc<Self>, actions: Vec<TaskAction>, j: usize, zone: Zone) {
        let m = self.model();
        let open = (zone == Zone::Inside).then(|| m.items[j].id());
        self.save_at(actions, false, None, Some(m.items[j].clone()), move |w| {
            if let Some(id) = open {
                w.prefs.borrow_mut().collapsed.remove(&id);
            }
        });
    }

    fn plan_drop(&self, target: &Target, widget: &gtk::Widget, y: f64) -> Result<DropPlan> {
        ensure!(!self.dirty.get() && !self.busy.get(), "Finish editing first.");
        let ids = self.selected();
        ensure!(!ids.is_empty(), "Select tasks to move.");
        ensure!(
            !self.drag_state.active() || self.selected_ids() == *self.drag_state.ids.borrow(),
            "Selection changed. Drag again."
        );
        let m = self.model();
        let mut zone = Zone::Inside;
        let mut indent = 4;
        let fraction = y / f64::from(widget.height().max(1));
        let tag_order = matches!(target, Target::Row(_)) && self.tag_ordering();
        if !tag_order {
            m.check_drag(&ids)?;
        }
        let (message, action) = match target {
            Target::Day(d) => drag::day(ids.len(), *d, self.deadline_drop.get()),
            Target::Row(j) if tag_order => {
                let from = self.selected_places();
                let row = widget.downcast_ref::<gtk::ListBoxRow>().context("Choose a task")?;
                let to = self.place(row).context("Choose a task")?;
                ensure!(
                    from.len() == 1 && from[0].group == to.group && from[0] != to,
                    "Choose one other row in the same group."
                );
                zone = if fraction < 0.5 { Zone::Before } else { Zone::After };
                (
                    format!(
                        "{} {} · this view only",
                        if zone == Zone::Before { "Before" } else { "After" },
                        m.items[*j].task.summary
                    ),
                    Action::OrderTag(*j),
                )
            }
            Target::Row(j) => {
                ensure!(
                    self.manual(),
                    "Choose manual order and clear the filter to move branches."
                );
                zone = if fraction < 0.25 {
                    Zone::Before
                } else if fraction > 0.75 {
                    Zone::After
                } else {
                    Zone::Inside
                };
                let (message, action, depth) = m.row_drop(&ids, *j, zone, &self.prefs.borrow().view)?;
                indent += depth.min(12) as i32 * 16;
                (message, action)
            }
            Target::Scope(view) => m.scope_drop(&ids, view, jiff::Zoned::now().date())?,
        };
        Ok(DropPlan {
            message,
            zone,
            indent,
            action,
        })
    }

    fn commit_drop(self: &Rc<Self>, plan: DropPlan, widget: &gtk::Widget) -> bool {
        match plan.action {
            Action::Branches(j, roots) => match self.model().move_actions(&roots, j, plan.zone) {
                Ok(actions) => self.save_move(actions, j, plan.zone),
                Err(e) => self.say(&e.to_string()),
            },
            Action::List(j, roots) => {
                let m = self.model();
                self.submit(m.move_list_actions(&roots, m.lists[j].task_list_id()), false);
            }
            Action::Tag(tag) => self.add_tag(&tag),
            Action::OrderTag(_) => {
                return self.order_tag("drop", widget.downcast_ref().map(|r| (r, plan.zone == Zone::After)));
            }
            Action::Adjust(kind) => self.adjust(kind),
            Action::Complete => self.complete(&self.selected(), true, false),
            Action::Date(day, deadline) => self.schedule(day, deadline),
            Action::Review => {
                let actions = self.model().review_today_actions(&self.selected(), jiff::Zoned::now().date());
                self.submit(actions, false);
            }
        }
        self.busy.get()
    }

    pub(super) fn drag_feedback(self: &Rc<Self>, source: &gtk::DragSource) {
        let weak = Rc::downgrade(self);
        source.connect_drag_begin(move |s, drag| {
            let Some(w) = weak.upgrade() else { return };
            w.drag_state.ids.replace(w.selected_ids());
            w.drag_state.source.replace(Some(s.clone()));
            let text = label("Move tasks");
            pad(&text, 6);
            text.set_max_width_chars(56);
            let icon = gtk::DragIcon::for_drag(drag);
            icon.add_css_class("background");
            icon.set_child(Some(&text));
            drag.set_hotspot(-12, -16);
            w.drag_state.icon.replace(Some(text));
        });
        let weak = Rc::downgrade(self);
        source.connect_drag_end(move |_, _, _| {
            if let Some(w) = weak.upgrade()
                && w.drag_state.active()
            {
                w.finish_drag(false);
            }
        });
    }

    pub(super) fn cancel_drag(self: &Rc<Self>) -> bool {
        let Some(source) = self.drag_state.source.borrow().clone() else {
            return false;
        };
        self.finish_drag(false);
        source.drag_cancel();
        true
    }
    fn finish_drag(self: &Rc<Self>, accepted: bool) {
        let state = &self.drag_state;
        state.clear();
        state.source.take();
        state.icon.take();
        state.ids.take();
        let opened = state.expanded.take();
        if !accepted {
            if !opened.is_empty() {
                self.prefs.borrow_mut().collapsed.extend(opened);
                self.draw();
            }
            self.say("Move cancelled.");
        }
    }

    // Insert just the newly exposed children. Removing the source row during
    // a native drag cancels it, so a full redraw waits until the drag ends.
    fn expand_for_drag(self: &Rc<Self>, i: usize, row: &gtk::ListBoxRow) {
        let m = self.model();
        if !self.drag_state.active()
            || row.parent().as_ref() != Some(self.list.upcast_ref())
            || !self.prefs.borrow_mut().collapsed.remove(&m.items[i].id())
        {
            return;
        }
        self.drag_state.expanded.borrow_mut().push(m.items[i].id());
        let view = self.prefs.borrow().view.clone();
        let cfg = self.gui.upgrade().map(|g| g.cfg());
        let layout = outline::Layout {
            day: jiff::Zoned::now().date(),
            project: m.project(&view),
            aggregate: VIEWS.contains(&view.as_str()) || view.starts_with("folder:"),
            compact: self.prefs.borrow().compact,
            planning: false,
            tagged: false,
            view: &view,
            query: "",
            cfg: cfg.as_deref(),
        };
        let mut j = i + 1;
        let mut index = row.index() as usize + 1;
        while j < m.context[i].end {
            let place = position::Place {
                id: m.items[j].id(),
                group: String::new(),
            };
            let (child, ..) = self.task_row(j, true, &place, &layout);
            self.visible.borrow_mut().insert(index, Some(j));
            self.positions.rows.borrow_mut().insert(index, Some(place));
            self.list.insert(&child, index as i32);
            index += 1;
            j = if self.prefs.borrow().collapsed.contains(&m.items[j].id()) {
                m.context[j].end
            } else {
                j + 1
            };
        }
        if let Some(chevron) = row
            .child()
            .and_downcast::<gtk::Overlay>()
            .and_then(|overlay| overlay.child())
            .and_then(|content| content.last_child())
            .and_then(|line| line.first_child())
            .and_downcast::<gtk::Button>()
        {
            chevron.set_icon_name("pan-down-symbolic");
            chevron.set_tooltip_text(Some("Collapse subtasks"));
        }
        row.update_state(&[gtk::accessible::State::Expanded(Some(true))]);
        self.remember_selection();
    }

    fn preview_drop(self: &Rc<Self>, target: &Target, widget: &gtk::Widget, y: f64) -> gdk::DragAction {
        let state = &self.drag_state;
        let plan = self.plan_drop(target, widget, y);
        let message = match &plan {
            Ok(p) => p.message.clone(),
            Err(e) => e.to_string(),
        };
        if let Some(label) = state.icon.borrow().as_ref() {
            label.set_text(&message);
        }
        let same = state.hover.borrow().as_ref() == Some(widget) && self.status.text() == message;
        if !same {
            state.clear();
            self.say(&message);
            state.hover.replace(Some(widget.clone()));
            if let Ok(p) = &plan {
                if p.zone == Zone::Inside {
                    widget.add_css_class("task-destination");
                    if let Target::Row(i) = *target
                        && self.prefs.borrow().collapsed.contains(&self.model().items[i].id())
                    {
                        let weak = Rc::downgrade(self);
                        state.expand.replace(Some(glib::timeout_add_local_once(
                            Duration::from_millis(650),
                            move || {
                                if let Some(w) = weak.upgrade() {
                                    w.drag_state.expand.take();
                                    let row = w.drag_state.hover.borrow().clone().and_downcast::<gtk::ListBoxRow>();
                                    if let Some(row) = row {
                                        w.expand_for_drag(i, &row);
                                    }
                                }
                            },
                        )));
                    }
                } else if let Some(row) = widget.downcast_ref::<gtk::ListBoxRow>() {
                    let mut index = row.index();
                    if let Target::Row(i) = *target
                        && p.zone == Zone::After
                        && !self.tag_ordering()
                    {
                        let end = self.model().context[i].end;
                        while self
                            .visible
                            .borrow()
                            .get(index as usize + 1)
                            .is_some_and(|k| k.is_some_and(|j| j > i && j < end))
                        {
                            index += 1;
                        }
                    }
                    if let Some(overlay) = self
                        .list
                        .row_at_index(index)
                        .and_then(|r| r.child())
                        .and_downcast::<gtk::Overlay>()
                    {
                        let mark = gtk::Box::new(gtk::Orientation::Horizontal, 0);
                        mark.add_css_class("task-insertion");
                        mark.set_can_target(false);
                        mark.set_margin_start(p.indent);
                        mark.set_valign(if p.zone == Zone::Before {
                            gtk::Align::Start
                        } else {
                            gtk::Align::End
                        });
                        overlay.add_overlay(&mark);
                        state.line.replace(Some(mark.upcast()));
                    }
                }
            }
        }
        if let Some(scroll) = widget
            .ancestor(gtk::ScrolledWindow::static_type())
            .and_downcast::<gtk::ScrolledWindow>()
            && let Some(bounds) = widget.compute_bounds(&scroll)
        {
            let pos = f64::from(bounds.y()) + y;
            let step = if pos < 32. {
                -12.
            } else if pos > f64::from(scroll.height()) - 32. {
                12.
            } else {
                0.
            };
            if step == 0. {
                if let Some(timer) = state.scroll.take() {
                    timer.remove();
                }
            } else if state.scroll.borrow().is_none() {
                let adj = scroll.vadjustment();
                state
                    .scroll
                    .replace(Some(glib::timeout_add_local(Duration::from_millis(30), move || {
                        adj.set_value(adj.value() + step);
                        glib::ControlFlow::Continue
                    })));
            }
        }
        if plan.is_ok() {
            gdk::DragAction::MOVE
        } else {
            gdk::DragAction::empty()
        }
    }

    pub(super) fn drop_target(self: &Rc<Self>, widget: &impl IsA<gtk::Widget>, target: Target) {
        let drop = gtk::DropTarget::new(gtk::ListBoxRow::static_type(), gdk::DragAction::MOVE);
        let target = Rc::new(target);
        let weak = Rc::downgrade(self);
        let hint = target.clone();
        let motion = move |d: &gtk::DropTarget, _: f64, y: f64| {
            let Some(w) = weak.upgrade() else {
                return gdk::DragAction::empty();
            };
            let Some(widget) = d.widget() else {
                return gdk::DragAction::empty();
            };
            if !w.drag_state.active() {
                return gdk::DragAction::empty();
            }
            w.preview_drop(&hint, &widget, y)
        };
        drop.connect_enter(motion.clone());
        drop.connect_motion(motion);
        let weak = Rc::downgrade(self);
        drop.connect_leave(move |d| {
            if let Some(w) = weak.upgrade() {
                if d.widget() != *w.drag_state.hover.borrow() {
                    return;
                }
                w.drag_state.clear();
                if let Some(icon) = w.drag_state.icon.borrow().as_ref() {
                    icon.set_text("Move tasks");
                }
                w.say("");
            }
        });
        let weak = Rc::downgrade(self);
        drop.connect_drop(move |d, v, _, y| {
            let Some(w) = weak.upgrade() else { return false };
            let Some(widget) = d.widget() else { return false };
            let Ok(src) = v.get::<gtk::ListBoxRow>() else {
                return false;
            };
            if src.parent().as_ref() != Some(w.list.upcast_ref())
                || !src.is_selected()
                || !widget.is_ancestor(&w.window)
            {
                return false;
            }
            let plan = w.plan_drop(&target, &widget, y);
            w.finish_drag(plan.is_ok());
            match plan {
                Ok(p) => w.commit_drop(p, &widget),
                Err(e) => {
                    w.say(&e.to_string());
                    false
                }
            }
        });
        widget.add_controller(drop);
    }
}

#[cfg(test)]
#[test]
#[ignore = "requires isolated GTK"]
fn branch_drop_feedback_and_undo() -> Result<()> {
    use crate::live::tests::{test_mailboxes, wait};
    let (_app, g, db, ..) = test_mailboxes()?;
    let cfg = g.cfg();
    let acct = cfg.pim_account(thurn_app::config::LOCAL_PIM)?;
    thurn_mail::send::block_on(cal::create_collection(
        &acct,
        &g.paths,
        cal::CollectionKind::Tasks,
        None,
        "Work",
        "",
    ))?;
    let c = cal::calendars(&db)?.remove(0);
    let put = |id: &str, parent: &str, n, rev: &str| {
        let link = if parent.is_empty() {
            String::new()
        } else {
            format!("RELATED-TO:{parent}\n")
        };
        db.put_event(c.id,&format!("local:{id}"),rev,&format!(
        "BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VTODO\nUID:{id}\nSUMMARY:{id}\nX-APPLE-SORT-ORDER:{n}\n{link}END:VTODO\nEND:VCALENDAR"))
    };
    for (n, (id, parent)) in [("A", ""), ("a1", "A"), ("B", ""), ("b1", "B"), ("C", ""), ("c1", "C")]
        .into_iter()
        .enumerate()
    {
        put(id, parent, n, "original")?;
    }
    for i in 6..60 {
        put(&format!("more{i}"), "", i, "original")?;
    }
    let w = g.tasks_window();
    let row = |n| w.list.row_at_index(n).unwrap();
    wait(|| w.window.is_mapped() && row(4).height() > 0);
    let initial = w.model();
    let select = || {
        w.list.unselect_all();
        for i in [0, 1, 2] {
            w.list.select_row(Some(&row(i)));
        }
        let source = row(0)
            .observe_controllers()
            .iter::<glib::Object>()
            .flatten()
            .find_map(|o| o.downcast::<gtk::DragSource>().ok())
            .unwrap();
        w.drag_state.ids.replace(w.selected_ids());
        w.drag_state.source.replace(Some(source));
    };
    let target = |r: &gtk::ListBoxRow| {
        r.observe_controllers()
            .iter::<glib::Object>()
            .flatten()
            .find_map(|o| o.downcast::<gtk::DropTarget>().ok())
            .unwrap()
    };
    let motion = |r: &gtk::ListBoxRow, y: f64| {
        target(r).emit_by_name::<gdk::DragAction>("motion", &[&0f64, &(y * f64::from(r.height()))])
    };
    let release = |r: &gtk::ListBoxRow, y: f64| {
        let data = glib::value::BoxedValue(row(0).to_value());
        assert!(
            target(r).emit_by_name::<bool>("drop", &[&data, &0f64, &(y * f64::from(r.height()))]),
            "{}",
            w.status.text()
        );
        wait(|| !w.busy.get() && row(4).height() > 0);
    };
    let parent = initial.items[4].id();
    w.prefs.borrow_mut().collapsed.insert(parent.clone());
    w.draw();
    wait(|| row(4).height() > 0);
    select();
    w.refresh();
    assert!(w.refresh_deferred.get());
    assert_eq!(motion(&row(4), 0.1), gdk::DragAction::MOVE);
    assert_eq!(w.drag_state.line.borrow().as_ref().unwrap().valign(), gtk::Align::Start);
    assert!(w.status.text().contains("Before C") && w.status.text().contains("2 selected"));
    target(&row(4)).emit_by_name::<()>("leave", &[]);
    assert!(w.drag_state.line.borrow().is_none());
    assert!(motion(&row(1), 0.5).is_empty());
    assert!(w.drag_state.line.borrow().is_none());
    assert!(w.status.text().contains("descendants"));
    assert_eq!(motion(&row(4), 0.5), gdk::DragAction::MOVE);
    assert!(row(4).has_css_class("task-destination"));
    wait(|| !w.prefs.borrow().collapsed.contains(&parent));
    assert_eq!(w.place(&row(5)).unwrap().id, initial.items[5].id());
    assert_eq!(motion(&row(5), 0.95), gdk::DragAction::MOVE);
    assert_eq!(w.drag_state.line.borrow().as_ref().unwrap().margin_start(), 20);
    assert!(w.cancel_drag());
    assert!(w.prefs.borrow().collapsed.contains(&parent));
    assert!(w.undo.is_empty());
    wait(|| row(4).height() > 0);
    select();
    let adj = w.scroll.vadjustment();
    let bottom = row(0).compute_bounds(&w.scroll).unwrap().y();
    w.preview_drop(
        &Target::Row(0),
        row(0).upcast_ref(),
        f64::from(w.scroll.height()) - f64::from(bottom) - 1.,
    );
    wait(|| adj.value() > 0.);
    w.drag_state.clear();
    adj.set_value(0.);
    let mut readonly = c.clone();
    readonly.id += 100;
    readonly.readonly = true;
    readonly.account = "first".into();
    readonly.details.service = cal::Service::CalDav;
    readonly.details.rights.add = Some(false);
    readonly.url.push_str("readonly");
    let mut model = Model::load(&db, &cfg)?;
    model.lists.push(readonly.clone());
    model.labels.push("Read-only".into());
    w.model.replace(Rc::new(model));
    let action = w.preview_drop(
        &Target::Scope(readonly.task_list_id().id.to_string()),
        row(4).upcast_ref(),
        10.,
    );
    assert!(
        action.is_empty() && w.status.text().contains("read only"),
        "{}",
        w.status.text()
    );
    assert!(w.drag_state.line.borrow().is_none());
    release(&row(4), 0.5);
    let after = w.model();
    assert_eq!(after.items[0].task.summary, "C", "{}", w.status.text());
    assert_eq!(after.items[1].task.summary, "c1");
    assert_eq!(after.items[2].task.summary, "A");
    assert_eq!(after.context[2].parent, Some(0));
    assert_eq!(after.context[3].parent, Some(2));
    assert_eq!(after.context[4].parent, Some(0));
    assert_eq!(after.context[5].parent, Some(4));
    assert_eq!(w.undo.len(), 1);
    w.undo();
    wait(|| !w.busy.get() && row(4).height() > 0);
    let snapshot = |m: &Model| {
        m.items
            .iter()
            .map(|r| (r.id(), r.task.parent.clone(), r.task.order))
            .collect::<Vec<_>>()
    };
    assert_eq!(snapshot(&w.model()), snapshot(&initial));
    select();
    assert_eq!(motion(&row(4), 0.5), gdk::DragAction::MOVE);
    put("C", "", 4, "newer")?;
    release(&row(4), 0.5);
    assert!(w.undo.is_empty(), "{}", w.status.text());
    assert_eq!(snapshot(&Model::load(&db, &cfg)?), snapshot(&initial));
    w.window.close();
    Ok(())
}

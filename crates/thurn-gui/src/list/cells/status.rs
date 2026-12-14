//! One stable allocation for the marker and both sent-copy targets. Rebinding
//! a row changes only the drawing, never the number or size of its children.
use super::{Arrow, ContextFn, Item, SentAction, bind_cell, store, with_context};
use SentAction::{Forward, Reply};
use gtk::{gdk, glib, prelude::*, subclass::prelude::*};
use std::cell::Cell;

#[derive(Clone, Copy, Default, PartialEq)]
struct Status {
    id: Option<i64>,
    marker: &'static str,
    reply: Arrow,
    forward: Arrow,
}

impl Status {
    fn from_item(item: Option<&Item>) -> Self {
        let Some(row) = item.map(|i| &i.row) else {
            return Self::default();
        };
        let reply = Arrow::for_row(Some(row), Reply);
        let forward = Arrow::for_row(Some(row), Forward);
        let marker = if row.flags & store::FLAGGED != 0 {
            "⚑"
        } else if row.flags & store::SEEN == 0 {
            "●"
        } else if reply == Arrow::Hidden && forward == Arrow::Hidden {
            "·"
        } else {
            ""
        };
        Self {
            id: Some(row.id),
            marker,
            reply,
            forward,
        }
    }

    fn tip(self, action: SentAction) -> Option<&'static str> {
        match (action, if action == Reply { self.reply } else { self.forward }) {
            (_, Arrow::Hidden) => None,
            (Reply, Arrow::Marked) => Some("Replied · sent copy unavailable"),
            (Forward, Arrow::Marked) => Some("Forwarded · sent copy unavailable"),
            (Reply, Arrow::Linked) => Some("Show sent replies"),
            (Forward, Arrow::Linked) => Some("Show sent forwards"),
        }
    }

    fn hit(self, width: i32, x: f64) -> Option<SentAction> {
        [Reply, Forward].into_iter().find(|&action| {
            let (start, end) = bounds(width, action);
            x >= start as f64 && x < end as f64 && self.tip(action).is_some()
        })
    }
}

// The marker takes the first quarter of the content width. Limit the
// spacing in wide columns while keeping all three slots centered.
fn bounds(width: i32, action: SentAction) -> (i32, i32) {
    let w = width.min(64);
    let left = (width - w) / 2;
    match action {
        Reply => (left + w / 4, left + w * 5 / 8),
        Forward => (left + w * 5 / 8, left + w),
    }
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct StatusCell {
        pub(super) state: Cell<Status>,
        pub(super) hover: Cell<Option<SentAction>>,
        pub(super) focus: Cell<Option<SentAction>>,
        pub(super) pressed: Cell<Option<(i64, SentAction)>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for StatusCell {
        const NAME: &'static str = "ThurnSentStatus";
        type Type = super::StatusCell;
        type ParentType = gtk::Widget;

        fn class_init(klass: &mut Self::Class) {
            klass.set_accessible_role(gtk::AccessibleRole::Button);
            klass.set_activate_signal_from_name("activate");
            for key in [gdk::Key::Return, gdk::Key::KP_Enter, gdk::Key::space] {
                klass.add_binding_signal(key, gdk::ModifierType::empty(), "activate");
            }
        }
    }

    impl ObjectImpl for StatusCell {
        fn signals() -> &'static [glib::subclass::Signal] {
            static SIGNALS: std::sync::LazyLock<Vec<glib::subclass::Signal>> =
                std::sync::LazyLock::new(|| vec![glib::subclass::Signal::builder("activate").action().build()]);
            &SIGNALS
        }
        fn dispose(&self) {
            if let Some(pop) = self.obj().first_child() {
                pop.unparent();
            }
        }
    }

    impl WidgetImpl for StatusCell {
        fn measure(&self, orientation: gtk::Orientation, _: i32) -> (i32, i32, i32, i32) {
            if orientation == gtk::Orientation::Horizontal {
                (0, 64, -1, -1)
            } else {
                (18, 18, -1, -1)
            }
        }

        fn size_allocate(&self, _: i32, _: i32, _: i32) {
            if let Some(pop) = self.obj().first_child().and_downcast::<gtk::Popover>() {
                pop.present();
            }
        }

        fn focus(&self, direction: gtk::DirectionType) -> bool {
            let obj = self.obj();
            let backwards = direction == gtk::DirectionType::TabBackward;
            if obj.is_focus() {
                if !matches!(
                    direction,
                    gtk::DirectionType::TabForward | gtk::DirectionType::TabBackward
                ) {
                    return false;
                }
                let next = if backwards { Reply } else { Forward };
                if self.focus.get() == Some(next) || self.state.get().tip(next).is_none() {
                    return false;
                }
                obj.choose(next);
                return true;
            }
            let preferred = if backwards { Forward } else { Reply };
            if self.state.get().tip(preferred).is_some() {
                obj.choose(preferred);
            }
            self.parent_focus(direction)
        }

        fn query_tooltip(&self, x: i32, _: i32, keyboard: bool, tooltip: &gtk::Tooltip) -> bool {
            let obj = self.obj();
            let action = if keyboard {
                self.focus.get()
            } else {
                self.state.get().hit(obj.width(), x as f64)
            };
            let Some(action) = action else { return false };
            let (x, end) = bounds(obj.width(), action);
            tooltip.set_tip_area(&gdk::Rectangle::new(x, 0, end - x, obj.height()));
            tooltip.set_text(self.state.get().tip(action));
            true
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            use gtk::graphene::{Point, Rect};
            let obj = self.obj();
            let state = self.state.get();
            let (w, h) = (obj.width(), obj.height());
            let fg = obj.color();
            let draw = |text: &str, x: i32, color: &gdk::RGBA| {
                let layout = obj.create_pango_layout(Some(text));
                let (tw, th) = layout.pixel_size();
                snapshot.save();
                snapshot.translate(&Point::new((x - tw / 2) as f32, ((h - th) / 2) as f32));
                snapshot.append_layout(&layout, color);
                snapshot.restore();
            };
            if !state.marker.is_empty() {
                let mut color = fg;
                if state.marker == "⚑" {
                    #[allow(deprecated)]
                    if !obj.state_flags().contains(gtk::StateFlags::SELECTED) {
                        color = obj.style_context().lookup_color("error_color").unwrap_or(fg);
                    }
                } else {
                    color.set_alpha(fg.alpha() * 0.6);
                }
                draw(state.marker, (w - w.min(64)) / 2 + w.min(64) / 8, &color);
            }
            for (action, glyph) in [(Reply, "↩"), (Forward, "↪")] {
                if state.tip(action).is_none() {
                    continue;
                }
                let (x, end) = bounds(w, action);
                let focus = obj.has_visible_focus() && self.focus.get() == Some(action);
                if focus || self.hover.get() == Some(action) {
                    let mut color = fg;
                    color.set_alpha(if focus { 0.28 } else { 0.15 });
                    snapshot.append_color(&color, &Rect::new(x as f32, 0., (end - x) as f32, h as f32));
                }
                draw(glyph, (x + end) / 2, &fg);
            }
        }
    }
}

glib::wrapper! {
    pub struct StatusCell(ObjectSubclass<imp::StatusCell>)
        @extends gtk::Widget, @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl StatusCell {
    fn new() -> Self {
        let cell: Self = glib::Object::new();
        cell.set_has_tooltip(true);
        cell.connect_local("activate", false, |args| {
            let cell = args[0].get::<Self>().unwrap();
            let state = cell.imp().state.get();
            if let (Some(id), Some(action)) = (state.id, cell.imp().focus.get())
                && state.tip(action).is_some()
                && let Some(gui) = crate::GUI.with(|g| g.borrow().clone())
            {
                let (x, end) = bounds(cell.width(), action);
                let rect = gdk::Rectangle::new(x, 0, end - x, cell.height());
                gui.show_sent_copies(id, action, cell.upcast_ref(), &rect);
            }
            None
        });
        let click = gtk::GestureClick::builder().button(1).build();
        click.connect_pressed(|gesture, _, x, _| {
            let Some(cell) = gesture.widget().and_downcast::<Self>() else {
                return;
            };
            let state = cell.imp().state.get();
            let target = state.id.zip(state.hit(cell.width(), x));
            cell.imp().pressed.set(target);
            if target.is_some() {
                gesture.set_state(gtk::EventSequenceState::Claimed);
            }
        });
        click.connect_released(|gesture, _, x, y| {
            let Some(cell) = gesture.widget().and_downcast::<Self>() else {
                return;
            };
            let state = cell.imp().state.get();
            if let Some((id, action)) = cell.imp().pressed.take()
                && state.id == Some(id)
                && y >= 0.
                && y < cell.height() as f64
                && state.hit(cell.width(), x) == Some(action)
            {
                cell.choose(action);
                cell.activate();
            }
        });
        cell.add_controller(click);
        let motion = gtk::EventControllerMotion::new();
        motion.connect_motion(|m, x, _| {
            if let Some(cell) = m.widget().and_downcast::<Self>() {
                cell.hover(cell.imp().state.get().hit(cell.width(), x));
            }
        });
        motion.connect_leave(|m| {
            if let Some(cell) = m.widget().and_downcast::<Self>() {
                cell.hover(None);
            }
        });
        cell.add_controller(motion);
        cell
    }

    fn hover(&self, action: Option<SentAction>) {
        if self.imp().hover.replace(action) != action {
            self.set_cursor_from_name(action.map(|_| "pointer"));
            self.queue_draw();
        }
    }

    fn choose(&self, action: SentAction) {
        let state = self.imp().state.get();
        self.imp().focus.set(Some(action));
        let description = match action {
            Reply if state.forward != Arrow::Hidden => "Tab for sent forwards",
            Forward if state.reply != Arrow::Hidden => "Shift+Tab for sent replies",
            _ => "",
        };
        self.update_property(&[
            gtk::accessible::Property::Label(state.tip(action).unwrap()),
            gtk::accessible::Property::Description(description),
        ]);
        self.queue_draw();
    }

    fn bind(&self, state: Status) {
        let imp = self.imp();
        let old = imp.state.replace(state);
        if old == state {
            return;
        }
        if old.id != state.id {
            imp.pressed.take();
            self.hover(None);
            if let Some(pop) = self.first_child().and_downcast::<gtk::Popover>() {
                pop.popdown();
            }
        }
        let target = imp
            .focus
            .get()
            .filter(|&a| old.id == state.id && state.tip(a).is_some())
            .or_else(|| [Reply, Forward].into_iter().find(|&a| state.tip(a).is_some()));
        self.set_focusable(target.is_some());
        self.update_state(&[gtk::accessible::State::Disabled(target.is_none())]);
        if let Some(action) = target {
            self.choose(action);
        } else {
            imp.focus.take();
            self.update_property(&[
                gtk::accessible::Property::Description(""),
                gtk::accessible::Property::Label(match state.marker {
                    "⚑" => "Flagged",
                    "●" => "Unread",
                    "·" => "Read",
                    _ => "",
                }),
            ]);
        }
        self.queue_draw();
    }
}

pub(super) fn column(ctx: &ContextFn) -> gtk::ColumnViewColumn {
    let factory = gtk::SignalListItemFactory::new();
    let ctx = ctx.clone();
    factory.connect_setup(move |_, li| {
        let li = li.downcast_ref::<gtk::ListItem>().unwrap();
        let cell = StatusCell::new();
        with_context(&cell, li, &ctx);
        li.set_child(Some(&cell));
        bind_cell(li, move |item| cell.bind(Status::from_item(item)));
    });
    gtk::ColumnViewColumn::new(Some("●"), Some(factory))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sent_targets_have_distinct_hit_areas() {
        let mut state = Status {
            id: Some(42),
            marker: "⚑",
            reply: Arrow::Marked,
            forward: Arrow::Linked,
        };
        for w in [32, 64, 120] {
            let (left, middle) = bounds(w, Reply);
            let (_, right) = bounds(w, Forward);
            assert_eq!(state.hit(w, (left - 1) as f64), None);
            assert_eq!(state.hit(w, left as f64), Some(Reply));
            assert_eq!(state.hit(w, middle as f64), Some(Forward));
            assert_eq!(state.hit(w, right as f64), None);
        }
        assert!(state.tip(Reply).unwrap().contains("unavailable"));
        state.reply = Arrow::Hidden;
        assert_eq!(state.hit(64, 28.), None);
        assert_eq!(state.hit(64, 52.), Some(Forward));
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn keyboard_targets_and_recycling() {
        gtk::init().unwrap();
        let cell = StatusCell::new();
        let window = gtk::Window::builder()
            .child(&cell)
            .default_width(76)
            .default_height(30)
            .build();
        let state = Status {
            id: Some(1),
            marker: "●",
            reply: Arrow::Linked,
            forward: Arrow::Marked,
        };
        cell.bind(state);
        window.present();
        let events = std::rc::Rc::new(std::cell::RefCell::new(vec![]));
        let captured = events.clone();
        cell.connect_local("activate", false, move |args| {
            let c = args[0].get::<StatusCell>().unwrap();
            captured
                .borrow_mut()
                .push((c.imp().state.get().id, c.imp().focus.get()));
            None
        });
        assert!(cell.grab_focus());
        assert!(cell.activate());
        assert!(cell.child_focus(gtk::DirectionType::TabForward));
        assert!(cell.activate());
        cell.bind(Status { marker: "⚑", ..state });
        assert_eq!(cell.imp().focus.get(), Some(Forward));
        assert!(cell.child_focus(gtk::DirectionType::TabBackward));
        assert_eq!(cell.imp().focus.get(), Some(Reply));
        cell.imp().pressed.set(Some((1, Reply)));
        cell.bind(Status {
            id: Some(2),
            reply: Arrow::Hidden,
            ..state
        });
        assert!(cell.imp().pressed.get().is_none());
        assert!(cell.activate());
        assert_eq!(
            *events.borrow(),
            [
                (Some(1), Some(Reply)),
                (Some(1), Some(Forward)),
                (Some(2), Some(Forward))
            ]
        );
        cell.bind(Status::default());
        assert!(!cell.is_focusable());
        assert!(cell.imp().focus.get().is_none());
        window.close();
    }
}

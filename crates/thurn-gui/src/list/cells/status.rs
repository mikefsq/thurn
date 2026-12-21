//! A single keyboard and pointer target opens the history for a message.
use super::{CellTargets, DOT_SIZE, Item, bind_cell, store, unread, with_context};
use gtk::{gdk, glib, prelude::*, subclass::prelude::*};
use std::cell::Cell;
use thurn_core::compose::SentAction::{self, Forward, Reply};

#[derive(Clone, Copy, Default, PartialEq)]
struct Status {
    id: Option<i64>,
    unread: bool,
    action: Option<SentAction>,
    linked: bool,
}

impl Status {
    fn from_item(item: Option<&Item>) -> Self {
        let Some(item) = item else {
            return Self::default();
        };
        let row = &item.row;
        let style = unread(item);
        // Flags have no chronology. Prefer a dated copy, then reply if both flags are set.
        let action = row.latest_sent_action.or_else(|| {
            if row.sent_actions & Reply as u8 != 0 || row.flags & store::ANSWERED != 0 {
                Some(Reply)
            } else if row.sent_actions & Forward as u8 != 0
                || row.flags & store::FORWARDED != 0
                || row
                    .keywords
                    .split_whitespace()
                    .any(|k| k.eq_ignore_ascii_case("$forwarded"))
            {
                Some(Forward)
            } else {
                None
            }
        });
        Self {
            id: Some(row.id),
            unread: style.unread,
            action,
            linked: row.sent_actions != 0,
        }
    }

    fn tip(self) -> Option<&'static str> {
        match (self.action?, self.linked) {
            (Reply, true) => Some("Replied · Show replies and forwards"),
            (Forward, true) => Some("Forwarded · Show replies and forwards"),
            (Reply, false) => Some("Replied · Sent copy unavailable"),
            (Forward, false) => Some("Forwarded · Sent copy unavailable"),
        }
    }
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct StatusCell {
        pub(super) state: Cell<Status>,
        pub(super) pressed: Cell<Option<i64>>,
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
                std::sync::LazyLock::new(|| {
                    vec![glib::subclass::Signal::builder("activate").action().build()]
                });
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
                (0, 26, -1, -1)
            } else {
                (18, 18, -1, -1)
            }
        }

        fn size_allocate(&self, _: i32, _: i32, _: i32) {
            if let Some(pop) = self.obj().first_child().and_downcast::<gtk::Popover>() {
                pop.present();
            }
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            use gtk::graphene::Rect;
            let obj = self.obj();
            let state = self.state.get();
            let (w, h) = (obj.width(), obj.height());
            let fg = obj.color();
            let selected = obj.state_flags().contains(gtk::StateFlags::SELECTED);
            let bounds = Rect::new(0., 0., w as f32, h as f32);
            if state.action.is_some()
                && (obj.has_visible_focus()
                    || obj.state_flags().contains(gtk::StateFlags::PRELIGHT))
            {
                let mut highlight = fg;
                highlight.set_alpha(if obj.has_visible_focus() { 0.28 } else { 0.12 });
                snapshot.append_color(&highlight, &bounds);
            }
            // Center single indicators. Leave room for the arrow if a message is marked unread again.
            let paired = state.unread && state.action.is_some() && w >= 22;
            let (x, y) = (w / 2, h / 2);
            let marker_x = if paired { x - 7 } else { x };
            if state.unread {
                let cr = snapshot.append_cairo(&bounds);
                cr.arc(marker_x as f64, y as f64, DOT_SIZE as f64 / 2., 0., std::f64::consts::TAU);
                cr.set_source_rgb(0.24, 0.56, 0.98);
                let _ = cr.fill_preserve();
                if selected {
                    cr.set_source_rgba(1., 1., 1., 0.8);
                    cr.set_line_width(1.);
                    let _ = cr.stroke();
                }
            }
            let Some(action) = state.action else { return };
            if state.unread && !paired {
                return;
            }
            let cr = snapshot.append_cairo(&bounds);
            cr.translate((if paired { x + 5 } else { x }) as f64, y as f64);
            if action == Forward {
                cr.scale(-1., 1.);
            }
            cr.set_source_rgba(
                fg.red().into(),
                fg.green().into(),
                fg.blue().into(),
                if selected { 0.95 } else { 0.58 },
            );
            // A filled, curved arrow, mirrored for forwards.
            cr.move_to(-5.5, -0.8);
            cr.line_to(-1.2, -5.);
            cr.curve_to(-0.6, -5.6, 0., -5.3, 0., -4.6);
            cr.line_to(0., -2.5);
            cr.curve_to(4., -2.3, 5.5, 0.3, 5.5, 4.1);
            cr.curve_to(5.5, 4.8, 5., 5., 4.6, 4.4);
            cr.curve_to(3.3, 2.5, 2., 1.8, 0., 1.8);
            cr.line_to(0., 4.);
            cr.curve_to(0., 4.7, -0.6, 5., -1.2, 4.4);
            cr.line_to(-5.5, 0.2);
            cr.close_path();
            let _ = cr.fill();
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
        cell.connect_local("activate", false, |args| {
            let cell = args[0].get::<Self>().unwrap();
            let state = cell.imp().state.get();
            if let Some(id) = state.id
                && state.action.is_some()
                && cell.first_child().is_none()
                && let Some(gui) = crate::GUI.with(|g| g.borrow().clone())
            {
                gui.show_sent_copies(id, cell.upcast_ref());
            }
            None
        });
        let click = gtk::GestureClick::builder().button(1).build();
        click.connect_pressed(|gesture, _, _, _| {
            let Some(cell) = gesture.widget().and_downcast::<Self>() else {
                return;
            };
            let state = cell.imp().state.get();
            let target = state.id.filter(|_| state.action.is_some());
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
            if let Some(id) = cell.imp().pressed.take()
                && state.id == Some(id)
                && y >= 0.
                && y < cell.height() as f64
                && state.action.is_some()
                && x >= 0.
                && x < cell.width() as f64
            {
                cell.activate();
            }
        });
        cell.add_controller(click);
        cell
    }

    fn bind(&self, state: Status) {
        let imp = self.imp();
        let old = imp.state.replace(state);
        if old == state {
            return;
        }
        if old.id != state.id {
            imp.pressed.take();
            if let Some(pop) = self.first_child().and_downcast::<gtk::Popover>() {
                pop.popdown();
            }
        }
        let active = state.action.is_some();
        self.set_focusable(active);
        self.set_cursor_from_name(active.then_some("pointer"));
        self.set_tooltip_text(state.tip());
        self.update_state(&[gtk::accessible::State::Disabled(!active)]);
        let label = if state.unread { "Unread" } else { "Read" };
        self.update_property(&[
            gtk::accessible::Property::Label(label),
            gtk::accessible::Property::Description(state.tip().unwrap_or("")),
        ]);
        self.queue_draw();
    }
}

pub(super) fn column(ctx: &CellTargets) -> gtk::ColumnViewColumn {
    let factory = gtk::SignalListItemFactory::new();
    let ctx = ctx.clone();
    factory.connect_setup(move |_, li| {
        let li = li.downcast_ref::<gtk::ListItem>().unwrap();
        let cell = StatusCell::new();
        with_context(&cell, li, &ctx);
        li.set_child(Some(&cell));
        // GTK marks the row selected, but custom children don't inherit that state.
        li.connect_selected_notify(|li| {
            if let Some(cell) = li.child() {
                if li.is_selected() {
                    cell.set_state_flags(gtk::StateFlags::SELECTED, false);
                } else {
                    cell.unset_state_flags(gtk::StateFlags::SELECTED);
                }
            }
        });
        bind_cell(li, move |item| cell.bind(Status::from_item(item)));
    });
    gtk::ColumnViewColumn::new(Some("○"), Some(factory))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_uses_thread_unread_and_prefers_dated_actions() {
        let mut item = Item::new(crate::list::tests::row(7), 0);
        let status = |item: &Item| Status::from_item(Some(item));
        assert!(status(&item).unread);
        assert_eq!(status(&item).action, None);
        item.row.flags = store::SEEN;
        assert!(!status(&item).unread);
        item.count = 3;
        item.thread_unread = true;
        item.row.keywords = "$Forwarded".into();
        assert!(status(&item).unread);
        assert_eq!(status(&item).action, Some(Forward));
        assert!(status(&item).tip().unwrap().contains("unavailable"));
        item.row.flags |= store::ANSWERED;
        assert_eq!(status(&item).action, Some(Reply));
        item.row.sent_actions = Reply as u8 | Forward as u8;
        item.row.latest_sent_action = Some(Forward);
        assert_eq!(status(&item).action, Some(Forward));
        assert!(
            status(&item)
                .tip()
                .unwrap()
                .contains("replies and forwards")
        );
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn keyboard_targets_and_recycling() {
        gtk::init().unwrap();
        let cell = StatusCell::new();
        let window = gtk::Window::builder()
            .child(&cell)
            .default_width(38)
            .default_height(30)
            .build();
        let state = Status {
            id: Some(1),
            action: Some(Reply),
            linked: true,
            ..Default::default()
        };
        cell.bind(state);
        window.present();
        let events = std::rc::Rc::new(std::cell::RefCell::new(vec![]));
        let captured = events.clone();
        cell.connect_local("activate", false, move |args| {
            let c = args[0].get::<StatusCell>().unwrap();
            captured.borrow_mut().push(c.imp().state.get().id);
            None
        });
        assert!(cell.grab_focus());
        assert!(cell.activate());
        assert!(!cell.child_focus(gtk::DirectionType::TabForward));
        cell.imp().pressed.set(Some(1));
        cell.bind(Status {
            id: Some(2),
            action: Some(Forward),
            ..state
        });
        assert!(cell.imp().pressed.get().is_none());
        assert!(cell.activate());
        assert_eq!(*events.borrow(), [Some(1), Some(2)]);
        cell.bind(Status::default());
        assert!(!cell.is_focusable());
        assert!(cell.tooltip_text().is_none());
        window.close();
    }
}

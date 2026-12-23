//! Share pointer controllers across the view. Cells register only weak references,
//! so recycling a row or dropping a folder cannot retain widgets or message data.
use super::{ContextFn, DragFn};
use gtk::{gdk, glib, graphene, prelude::*};
use std::{cell::RefCell, collections::HashMap, rc::Rc};

#[derive(Clone, Default)]
pub(super) struct CellTargets(
    Rc<RefCell<HashMap<usize, glib::WeakRef<gtk::ListItem>>>>,
    #[cfg(test)] Rc<std::cell::Cell<usize>>,
);

pub(super) fn register(widget: &impl IsA<gtk::Widget>, item: &gtk::ListItem, targets: &CellTargets) {
    #[cfg(test)]
    targets.1.set(targets.1.get() + 1);
    let key = widget.as_ref().as_ptr() as usize;
    targets.0.borrow_mut().insert(key, item.downgrade());
    let targets = Rc::downgrade(&targets.0);
    widget.add_weak_ref_notify_local(move || {
        if let Some(targets) = targets.upgrade() {
            targets.borrow_mut().remove(&key);
        }
    });
}

impl CellTargets {
    #[cfg(test)]
    pub(super) fn counts(&self) -> (usize, usize, usize) {
        let cells = self.0.borrow();
        let bound = cells.values().filter_map(glib::WeakRef::upgrade)
            .filter(|li| li.item().is_some()).count();
        (self.1.get(), cells.len(), bound)
    }

    fn at(&self, view: &gtk::Widget, x: f64, y: f64) -> Option<(u32, gtk::Widget)> {
        let mut widget = view.pick(x, y, gtk::PickFlags::DEFAULT)?;
        loop {
            if widget == *view { return None; }
            let item = self.0.borrow().get(&(widget.as_ptr() as usize)).and_then(|item| item.upgrade());
            if let Some(item) = item {
                // An unbound/recycled cell is not a drag or context-menu target.
                if item.item().is_none() || item.position() == gtk::INVALID_LIST_POSITION { return None; }
                return Some((item.position(), widget));
            }
            widget = widget.parent()?;
        }
    }
}

pub(super) fn install(view: &gtk::ColumnView, targets: &CellTargets, context: &ContextFn, drag: &DragFn) {
    let source = gtk::DragSource::new();
    source.set_actions(gdk::DragAction::COPY | gdk::DragAction::MOVE);
    let cells = targets.clone();
    let drag = drag.clone();
    source.connect_prepare(move |source, x, y| {
        let (position, _) = cells.at(&source.widget()?, x, y)?;
        let callback = drag.borrow().clone()?;
        callback(position)
    });
    view.add_controller(source);

    let click = gtk::GestureClick::builder().button(3).build();
    let cells = targets.clone();
    let context = context.clone();
    click.connect_pressed(move |gesture, _, x, y| {
        let Some(view) = gesture.widget() else { return };
        let Some((position, cell)) = cells.at(&view, x, y) else { return };
        let Some(point) = view.compute_point(&cell, &graphene::Point::new(x as f32, y as f32)) else { return };
        let callback = context.borrow().clone();
        if let Some(callback) = callback {
            callback(position, &cell, point.x() as f64, point.y() as f64);
        }
    });
    view.add_controller(click);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::list::{MessageList, PreparedRows};

    #[test]
    #[ignore = "requires a GTK display"]
    fn shared_pointer_targets_follow_recycling_and_release_cells() {
        gtk::init().unwrap();
        let list = MessageList::new();
        for (name, column) in &list.columns {
            column.set_visible(matches!(*name, "subject" | "from" | "account-color" | "flag"));
        }
        let mut first = crate::list::tests::row(1);
        first.subject = "First subject".into();
        first.sender = "First sender".into();
        list.install(PreparedRows::build(vec![first.clone()], false, None, &HashMap::new()), &[]).discard();
        let pane = list.scroller();
        let window = gtk::Window::builder().child(&pane).default_width(900).default_height(300).title("Thurn list input regression").build();
        window.present();
        crate::list::tests::wait_for_layout(&list.view, || list.view.width() > 0);
        let controllers = list.view.observe_controllers();
        let drag = (0..controllers.n_items()).filter_map(|i| controllers.item(i)?.downcast::<gtk::DragSource>().ok()).collect::<Vec<_>>();
        assert_eq!(drag.len(), 1);
        let context = (0..controllers.n_items()).filter_map(|i| controllers.item(i)?.downcast::<gtk::GestureClick>().ok())
            .find(|g| g.button() == 3).unwrap();
        let seen = Rc::new(RefCell::new(Vec::new()));
        let calls = seen.clone();
        *list.context.borrow_mut() = Some(Rc::new(move |pos, widget, x, y| {
            assert!(x >= 0. && y >= 0.);
            calls.borrow_mut().push((pos, widget.downgrade()));
        }));
        let dragged = Rc::new(RefCell::new(Vec::new()));
        let calls = dragged.clone();
        *list.drag.borrow_mut() = Some(Rc::new(move |pos| {
            calls.borrow_mut().push(pos);
            Some(gdk::ContentProvider::for_value(&"message".to_value()))
        }));
        fn text(widget: &gtk::Widget, value: &str) -> Option<gtk::Widget> {
            if widget.clone().downcast::<gtk::Inscription>().ok().is_some_and(|w| w.text().as_deref() == Some(value)) {
                return Some(widget.clone());
            }
            let mut child = widget.first_child();
            while let Some(w) = child {
                if let Some(found) = text(&w, value) { return Some(found); }
                child = w.next_sibling();
            }
            None
        }
        let view = list.view.upcast_ref::<gtk::Widget>();
        let cell = text(view, "First subject").unwrap();
        let point = cell.compute_point(view, &graphene::Point::new(4., 4.)).unwrap();
        let (x, y) = (point.x() as f64, point.y() as f64);
        context.emit_by_name::<()>("pressed", &[&1i32, &x, &y]);
        assert_eq!(seen.borrow().len(), 1);
        assert_eq!(seen.borrow()[0].0, 0);
        assert!(drag[0].emit_by_name::<Option<gdk::ContentProvider>>("prepare", &[&x, &y]).is_some());
        assert_eq!(&*dragged.borrow(), &[0]);
        // Optional native-event driver exercises GTK gesture arbitration too.
        // The driver runs only on a private test display and takes window-local coordinates.
        fn with_class(widget: &gtk::Widget, class: &str) -> Option<gtk::Widget> {
            if widget.has_css_class(class) { return Some(widget.clone()); }
            let mut child = widget.first_child();
            while let Some(w) = child {
                if let Some(found) = with_class(&w, class) { return Some(found); }
                child = w.next_sibling();
            }
            None
        }
        let stripe = with_class(view, "account-stripe").unwrap();
        assert!(stripe.is::<gtk::DrawingArea>());
        assert_eq!(stripe.accessible_role(), gtk::AccessibleRole::Img);
        assert!(stripe.first_child().is_none());
        if let Some(driver) = std::env::var_os("THURN_TEST_POINTER_DRIVER") {
            for target in [cell.clone(), with_class(view, "message-flag").unwrap(), stripe.clone()] {
                let point = target.compute_point(&window, &graphene::Point::new(
                    target.width() as f32 / 2., target.height() as f32 / 2.,
                )).unwrap();
                let contexts_before = seen.borrow().len();
                let drags_before = dragged.borrow().len();
                let mut child = std::process::Command::new(&driver)
                    .args([point.x().to_string(), point.y().to_string()]).spawn().unwrap();
                let start = std::time::Instant::now();
                loop {
                    while glib::MainContext::default().iteration(false) {}
                    if let Some(status) = child.try_wait().unwrap() { assert!(status.success()); break; }
                    assert!(start.elapsed() < std::time::Duration::from_secs(5));
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                while glib::MainContext::default().iteration(false) {}
                assert!(seen.borrow().len() > contexts_before, "native right click did not reach the context callback");
                assert!(dragged.borrow().len() > drags_before, "native drag did not reach the prepare callback");
            }
        }
        drop(stripe);
        // Header/empty-space hits must not accidentally drag the nearest message.
        assert!(drag[0].emit_by_name::<Option<gdk::ContentProvider>>("prepare", &[&(-5f64), &(-5f64)]).is_none());
        first.id = 2;
        first.subject = "Replacement subject".into();
        list.install(PreparedRows::build(vec![first], false, None, &HashMap::new()), &[]).discard();
        crate::list::tests::wait_for_layout(&list.view, || text(view, "Replacement subject").is_some());
        let replacement = text(view, "Replacement subject").unwrap();
        let point = replacement.compute_point(view, &graphene::Point::new(4., 4.)).unwrap();
        assert!(drag[0].emit_by_name::<Option<gdk::ContentProvider>>("prepare", &[&(point.x() as f64), &(point.y() as f64)]).is_some());
        assert_eq!(list.lines().line(0).unwrap().row.id, 2);
        // The registry owns neither a cell nor its current message/model.
        let weak = replacement.downgrade();
        drop(replacement);
        drop(cell);
        window.destroy();
        drop(window);
        drop(pane);
        drop(list);
        while glib::MainContext::default().iteration(false) {}
        assert!(weak.upgrade().is_none());
    }
}

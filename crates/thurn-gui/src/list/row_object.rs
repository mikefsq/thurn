//! A materialized list row keeps its GTK identity while its header changes.
use super::Item;
use gtk::{glib, prelude::*, subclass::prelude::*};
use std::cell::RefCell;
use std::rc::{Rc, Weak};

mod imp {
    use super::*;
    #[derive(Default)]
    pub struct RowObject {
        pub item: RefCell<Option<Rc<Item>>>,
        pub(super) cells: RefCell<Vec<Weak<CellBinding>>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for RowObject {
        const NAME: &'static str = "ThurnMessageRow";
        type Type = super::RowObject;
    }

    impl ObjectImpl for RowObject {}
}

glib::wrapper! {
    pub struct RowObject(ObjectSubclass<imp::RowObject>);
}

impl RowObject {
    pub fn new(item: Option<Item>) -> Self {
        let obj: Self = glib::Object::new();
        obj.imp().item.replace(item.map(Rc::new));
        obj
    }

    pub fn message_id(&self) -> Option<i64> {
        self.imp().item.borrow().as_ref().map(|item| item.row.id)
    }

    // A render can reenter GTK. Share the snapshot across columns without
    // holding a RefCell borrow while labels and buttons notify listeners.
    pub fn item(&self) -> Option<Rc<Item>> {
        self.imp().item.borrow().clone()
    }

    pub fn apply_header(&self, row: &thurn_core::store::Row, summary: Option<(i64, bool)>) {
        let changed = self
            .imp()
            .item
            .borrow_mut()
            .as_mut()
            .is_some_and(|i| Rc::make_mut(i).apply_header(row, summary));
        if changed {
            self.refresh();
        }
    }

    pub fn update(&self, item: Item) {
        if self.imp().item.borrow().as_deref() == Some(&item) {
            return;
        }
        self.imp().item.replace(Some(Rc::new(item)));
        self.refresh();
    }

    pub(super) fn refresh(&self) {
        // A render may recycle cells, destroy a view, or trigger another update.
        // Never hold the observer list or item borrow across GTK callbacks.
        let cells = self.imp().cells.borrow().clone();
        for cell in cells.into_iter().filter_map(|cell| cell.upgrade()) {
            if cell.row.upgrade().as_ref() == Some(self) {
                (cell.render)(self.item().as_deref());
            }
        }
    }
}

type Render = dyn Fn(Option<&Item>);

struct CellBinding {
    row: glib::WeakRef<RowObject>,
    render: Box<Render>,
}

impl CellBinding {
    fn detach(&self) {
        if let Some(row) = self.row.upgrade() {
            row.imp().cells.borrow_mut().retain(|cell| cell.as_ptr() != self as *const Self);
        }
        self.row.set(None);
    }

    fn bind(self: &Rc<Self>, row: Option<&RowObject>) {
        self.detach();
        self.row.set(row);
        if let Some(row) = row {
            row.imp().cells.borrow_mut().push(Rc::downgrade(self));
        }
        (self.render)(row.and_then(RowObject::item).as_deref());
    }
}

impl Drop for CellBinding {
    fn drop(&mut self) {
        self.detach();
    }
}

// One weak observer list per row replaces a GObject SignalGroup and a signal
// closure per cell. Only the ListItem owns its binding; rows cannot retain UI.
pub(super) fn bind_cell(li: &gtk::ListItem, render: impl Fn(Option<&Item>) + 'static) {
    let binding = Rc::new(CellBinding { row: glib::WeakRef::new(), render: Box::new(render) });
    li.connect_item_notify(move |li| {
        binding.bind(li.item().and_downcast::<RowObject>().as_ref());
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn observers_follow_recycling_and_release_widgets() {
        let a = RowObject::new(Some(Item::new(crate::list::tests::row(1), 0)));
        let b = RowObject::new(Some(Item::new(crate::list::tests::row(2), 0)));
        let values = Rc::new(RefCell::new(vec![]));
        let captured = values.clone();
        let binding = Rc::new(CellBinding {
            row: glib::WeakRef::new(),
            render: Box::new(move |item| captured.borrow_mut().push(item.map(|i| i.row.id))),
        });
        binding.bind(Some(&a));
        a.refresh();
        binding.bind(Some(&b));
        a.refresh(); // must not paint the recycled cell
        b.refresh();
        binding.bind(None); // clears stale labels, tooltips and snippet bindings
        b.refresh();
        assert_eq!(*values.borrow(), [Some(1), Some(1), Some(2), Some(2), None]);
        binding.bind(Some(&a));
        let weak = Rc::downgrade(&binding);
        drop(binding);
        assert!(weak.upgrade().is_none());
        assert!(a.imp().cells.borrow().is_empty());
        assert!(b.imp().cells.borrow().is_empty());
    }

    #[test]
    fn observer_dispatch_allows_reentrant_updates_and_unbinding() {
        let row = RowObject::new(Some(Item::new(crate::list::tests::row(1), 0)));
        let reenter = Rc::new(Cell::new(false));
        let armed = reenter.clone();
        let target = row.downgrade();
        let first = Rc::new(CellBinding {
            row: glib::WeakRef::new(),
            render: Box::new(move |_| {
                if armed.replace(false) {
                    target.upgrade().unwrap().update(Item::new(crate::list::tests::row(2), 0));
                }
            }),
        });
        first.bind(Some(&row));
        let value = Rc::new(Cell::new(None));
        let captured = value.clone();
        let second = Rc::new(CellBinding {
            row: glib::WeakRef::new(),
            render: Box::new(move |item| captured.set(item.map(|i| i.row.id))),
        });
        second.bind(Some(&row));
        reenter.set(true);
        row.refresh();
        assert_eq!(value.get(), Some(2)); // outer dispatch must not restore stale data
        let target = second.clone();
        let third = Rc::new(CellBinding {
            row: glib::WeakRef::new(),
            render: Box::new(move |_| target.bind(None)),
        });
        third.bind(Some(&row));
        row.refresh();
        assert_eq!(value.get(), None);
        let weak = row.downgrade();
        drop(row);
        assert!(weak.upgrade().is_none()); // bound cells cannot retain the model
    }
}

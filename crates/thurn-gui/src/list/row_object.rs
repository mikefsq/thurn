//! A materialized list row keeps its GTK identity while its header changes.
use super::Item;
use gtk::{glib, prelude::*, subclass::prelude::*};
use std::cell::RefCell;
use std::rc::Rc;

mod imp {
    use super::*;
    #[derive(Default)]
    pub struct RowObject {
        pub item: RefCell<Option<Rc<Item>>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for RowObject {
        const NAME: &'static str = "ThurnMessageRow";
        type Type = super::RowObject;
    }

    impl ObjectImpl for RowObject {
        fn signals() -> &'static [glib::subclass::Signal] {
            static SIGNALS: std::sync::LazyLock<Vec<glib::subclass::Signal>> =
                std::sync::LazyLock::new(|| vec![glib::subclass::Signal::builder("updated").build()]);
            &SIGNALS
        }
    }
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
            self.emit_by_name::<()>("updated", &[]);
        }
    }

    pub fn update(&self, item: Item) {
        if self.imp().item.borrow().as_deref() == Some(&item) {
            return;
        }
        self.imp().item.replace(Some(Rc::new(item)));
        self.emit_by_name::<()>("updated", &[]);
    }
}

// Each recycled cell listens only to the object currently bound to it.
pub(super) fn bind_cell(li: &gtk::ListItem, render: impl Fn(Option<&Item>) + 'static) {
    let render = Rc::new(render);
    let group = glib::SignalGroup::new::<RowObject>();
    let refresh = render.clone();
    group.connect_local("updated", false, move |args| {
        let row = args[0].get::<&RowObject>().unwrap();
        refresh(row.item().as_deref());
        None
    });
    li.connect_item_notify(move |li| {
        let obj = li.item().and_downcast::<RowObject>();
        group.set_target(obj.as_ref());
        if let Some(row) = obj {
            render(row.item().as_deref());
        }
    });
}

//! A materialized list row keeps its GTK identity while its header changes.
use super::Item;
use gtk::{glib, prelude::*, subclass::prelude::*};
use std::cell::RefCell;

mod imp {
    use super::*;
    #[derive(Default)]
    pub struct RowObject {
        pub item: RefCell<Option<Item>>,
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
        obj.imp().item.replace(item);
        obj
    }

    pub fn message_id(&self) -> Option<i64> {
        self.imp().item.borrow().as_ref().map(|item| item.row.id)
    }

    pub fn item(&self) -> Option<Item> {
        self.imp().item.borrow().clone()
    }

    pub fn apply_header(&self, row: &thurn_core::store::Row, summary: Option<(i64, bool)>) {
        let changed = self.imp().item.borrow_mut().as_mut().is_some_and(|i| i.apply_header(row, summary));
        if changed { self.emit_by_name::<()>("updated", &[]); }
    }

    pub fn update(&self, item: Item) {
        self.imp().item.replace(Some(item));
        self.emit_by_name::<()>("updated", &[]);
    }
}

// Each recycled cell listens only to the object currently bound to it.
pub(super) fn bind_cell(factory: &gtk::SignalListItemFactory, render: impl Fn(&gtk::ListItem) + 'static) {
    let render = std::rc::Rc::new(render);
    factory.connect_setup(move |_, li| {
        let li = li.downcast_ref::<gtk::ListItem>().unwrap();
        let group = glib::SignalGroup::new::<RowObject>();
        let weak = li.downgrade();
        let refresh = render.clone();
        group.connect_local("updated", false, move |_| {
            if let Some(li) = weak.upgrade() { refresh(&li); }
            None
        });
        let render = render.clone();
        li.connect_item_notify(move |li| {
            let obj = li.item();
            group.set_target(obj.as_ref());
            if obj.is_some() { render(li); }
        });
    });
}

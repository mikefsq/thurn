use super::*;

pub(super) fn item_of(obj: &glib::Object) -> Option<Rc<Item>> {
    obj.downcast_ref::<RowObject>()?.item()
}

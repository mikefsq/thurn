use super::{Item, Paged, PreparedRows, RowObject, paged::{ItemsChanged, Load, PAGE}};
use gtk::glib::subclass::prelude::*;
use gtk::prelude::*;
use gtk::{gio, glib};
use std::cell::RefCell;
use std::collections::HashMap;

mod imp {
    use super::*;
    use gtk::gio::subclass::prelude::*;

    #[derive(Default)]
    pub struct RowModel {
        pub(super) paged: RefCell<Option<Paged>>,
        pub(super) objects: RefCell<HashMap<u32, glib::WeakRef<RowObject>>>,
        pub lines: RefCell<Vec<Item>>,
        /// Reply rows keyed by the root message ID and stored in conversation order.
        pub kids: RefCell<HashMap<i64, Vec<Item>>>,
        /// Key objects by row role as well as ID because the newest message can appear twice.
        pub made: RefCell<HashMap<(i64, bool), RowObject>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for RowModel {
        const NAME: &'static str = "ThurnRowModel";
        type Type = super::RowModel;
        type Interfaces = (gio::ListModel,);
    }

    impl ObjectImpl for RowModel {
        fn dispose(&self) {
            // Closing an evicted view can remove a large temporary SQLite file.
            if let Some(page) = self.paged.take() {
                gio::spawn_blocking(move || drop(page));
            }
        }
    }

    impl ListModelImpl for RowModel {
        fn item_type(&self) -> glib::Type {
            RowObject::static_type()
        }
        fn n_items(&self) -> u32 {
            self.paged.borrow().as_ref().map_or_else(|| self.lines.borrow().len(), Paged::len) as u32
        }
        fn item(&self, position: u32) -> Option<glib::Object> {
            if let Some(page) = self.paged.borrow_mut().as_mut() {
                if position as usize >= page.len() {
                    return None;
                }
                let mut objects = self.objects.borrow_mut();
                if let Some(obj) = objects.get(&position).and_then(glib::WeakRef::upgrade) {
                    return Some(obj.upcast());
                }
                let pos = position as usize;
                let item = page.cached(pos);
                let load = if item.is_none() { page.request(pos / PAGE * PAGE) } else { page.read_ahead(pos) };
                if let Some(load) = load { self.obj().schedule(load, item.is_none()); }
                let obj = RowObject::new(item);
                if objects.len() >= 512 {
                    objects.retain(|_, r| r.upgrade().is_some());
                }
                objects.insert(position, obj.downgrade());
                return Some(obj.upcast());
            }
            let lines = self.lines.borrow();
            let it = lines.get(position as usize)?;
            let mut made = self.made.borrow_mut();
            Some(made.entry((it.row.id, it.depth == 0)).or_insert_with(|| RowObject::new(Some(it.clone()))).clone().upcast())
        }
    }
}

glib::wrapper! {
    pub struct RowModel(ObjectSubclass<imp::RowModel>) @implements gio::ListModel;
}

#[derive(Clone, Copy, Debug)]
pub enum Place {
    /// a thread's first line (or a flat line), at this line
    Root(usize),
    /// a reply: its thread's first message, its index among the replies,
    /// and its line if the thread is open
    Reply(i64, usize, Option<usize>),
}

impl Default for RowModel {
    fn default() -> Self {
        Self::new()
    }
}

impl RowModel {
    // A settings edit can change a label or color without changing any message.
    pub(super) fn refresh_labels(&self) {
        let imp = self.imp();
        let rows: Vec<_> = imp.objects.borrow().values().filter_map(glib::WeakRef::upgrade)
            .chain(imp.made.borrow().values().cloned()).collect();
        for row in rows { row.emit_by_name::<()>("updated", &[]); }
    }

    pub fn new() -> Self {
        glib::Object::new()
    }
    pub fn len(&self) -> usize {
        self.n_items() as usize
    }
    pub(super) fn paged(&self) -> std::cell::Ref<'_, Option<Paged>> {
        self.imp().paged.borrow()
    }
    fn selected_in(&self, base: usize) -> Option<std::rc::Rc<crate::Gui>> {
        let g = crate::GUI.with(|gui| gui.borrow().clone())?;
        if super::current_model(&g.list.selection) != *self {
            return None;
        }
        let selected = g.list.selection.selection();
        ((1..=2).contains(&selected.size())
            && !g.rows.refilling.get()
            && [selected.minimum(), selected.maximum()]
                .into_iter()
                .any(|p| p as usize / PAGE * PAGE == base))
        .then_some(g)
    }

    // Keep the same object throughout a cache miss. Rebinding a range with
    // items_changed would also change GTK selection and scroll anchoring.
    fn schedule(&self, load: Load, demand: bool) {
        use std::sync::atomic::Ordering;
        let weak = self.downgrade();
        let base = load.base;
        let flag = load.cancel.clone();
        glib::spawn_future_local(async move {
            let active = || !flag.load(Ordering::Acquire);
            if demand && active() {
                let Some(model) = weak.upgrade() else { return };
                // A scrollbar drag can jump across many pages in a frame.
                let visible = model
                    .imp()
                    .objects
                    .borrow()
                    .iter()
                    .any(|(&pos, r)| pos as usize / PAGE * PAGE == base && r.upgrade().is_some());
                if !visible && model.selected_in(base).is_none() {
                    if let Some(p) = model.imp().paged.borrow_mut().as_mut() {
                        p.abandon(base, &flag);
                    }
                    return;
                }
            }
            let result = if active() {
                gio::spawn_blocking(move || load.run())
                    .await
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("Header reader stopped")))
            } else {
                return Self::retry_missing(&weak);
            };
            let Some(model) = weak.upgrade() else { return };
            if !active() {
                return Self::retry_missing(&weak);
            }
            let (updates, next) = {
                let mut slot = model.imp().paged.borrow_mut();
                let Some(p) = slot.as_mut() else { return };
                if !p.finish(base, &flag, result) {
                    return;
                }
                let updates = model
                    .imp()
                    .objects
                    .borrow()
                    .iter()
                    .filter_map(|(&pos, weak)| {
                        if pos as usize / PAGE * PAGE != base {
                            return None;
                        }
                        let obj = weak.upgrade()?;
                        if obj.message_id().is_some() {
                            return None;
                        }
                        Some((obj, p.cached(pos as usize)?))
                    })
                    .collect::<Vec<_>>();
                let next = if demand && !updates.is_empty() {
                    p.read_ahead(base)
                } else {
                    None
                };
                (updates, next)
            };
            for (obj, item) in updates {
                obj.update(item);
            }
            if let Some(next) = next {
                model.schedule(next, false);
            }
            if let Some(g) = model.selected_in(base) {
                g.show_selected(false);
            }
        });
    }

    // A move, flag update or expansion can invalidate outstanding reads
    // while GTK still holds placeholders, possibly at shifted positions.
    fn retry_missing(weak: &glib::WeakRef<Self>) {
        let Some(model) = weak.upgrade() else { return };
        let gui = crate::GUI.with(|g| g.borrow().clone());
        if gui
            .as_ref()
            .is_some_and(|g| super::current_model(&g.list.selection) != model)
        {
            return;
        }
        let mut updates = Vec::new();
        let mut missing = std::collections::HashSet::new();
        {
            let mut pages = model.imp().paged.borrow_mut();
            let Some(p) = pages.as_mut() else { return };
            for (&pos, r) in model.imp().objects.borrow().iter() {
                let Some(obj) = r.upgrade().filter(|o| o.message_id().is_none()) else {
                    continue;
                };
                if let Some(item) = p.cached(pos as usize) {
                    updates.push((obj, item));
                } else {
                    missing.insert(pos as usize / PAGE * PAGE);
                }
            }
            for base in missing {
                if let Some(load) = p.request(base) {
                    model.schedule(load, true);
                }
            }
        }
        for (obj, item) in updates {
            obj.update(item);
        }
        if let Some(g) = gui
            && !g.rows.refilling.get()
            && g.shown.get().is_none()
            && (1..=2).contains(&g.list.selection.selection().size())
        {
            g.show_selected(false);
        }
    }
    pub(super) fn park(&self) {
        if let Some(page) = self.imp().paged.borrow_mut().as_mut() {
            page.park();
        }
    }
    pub(super) fn refresh_paged(&self, seq: i64, top: u32) -> anyhow::Result<Option<(i64, Option<i64>)>> {
        let delta = {
            let mut pages = self.imp().paged.borrow_mut();
            let Some(page) = pages.as_mut() else { return Ok(None) };
            // GTK can hold a row after the page that supplied it was evicted.
            let objects = self.imp().objects.borrow();
            let live = objects.values().filter_map(|weak| weak.upgrade()?.message_id());
            page.refresh_since(seq, live)?
        };
        let Some((next, rows, splice)) = delta else { return Ok(None) };
        // GTK preserves the scroll anchor outside a splice. If it falls
        // inside, remember the old visible object before items_changed.
        let mut anchor = None;
        if let Some(span @ (start, removed, _)) = splice {
            if (start..start + removed).contains(&top) {
                anchor = self.imp().objects.borrow().get(&top)
                    .and_then(glib::WeakRef::upgrade).and_then(|o| o.message_id());
            }
            self.splice(span);
        }
        for row in rows { self.update_paged(&row); }
        Ok(Some((next, anchor)))
    }

    pub(super) fn visibility(&self, ids: &[i64], hide: bool) -> anyhow::Result<bool> {
        let span = self.imp().paged.borrow_mut().as_mut().unwrap().visibility(ids, hide)?;
        let Some(span) = span else { return Ok(false) };
        self.splice(span);
        Ok(true)
    }

    // Retain materialized objects outside the changed range. GTK may
    // synchronously ask for the new positions from items_changed.
    fn splice(&self, (start, removed, added): ItemsChanged) {
        let old = self.imp().objects.take();
        *self.imp().objects.borrow_mut() = old.into_iter().filter_map(|(pos, obj)| {
            if pos < start { Some((pos, obj)) }
            else if pos >= start + removed { Some((pos - removed + added, obj)) }
            else { None }
        }).collect();
        self.items_changed(start, removed, added);
    }

    pub(super) fn update_paged(&self, row: &thurn_core::store::Row) -> bool {
        let summary = self.imp().paged.borrow_mut().as_mut().map(|p| p.update(row));
        let Some(summary) = summary else { return false };
        // GTK can still hold a row after its header page is evicted.
        let live: Vec<_> = self.imp().objects.borrow().values().filter_map(glib::WeakRef::upgrade).collect();
        for obj in live { obj.apply_header(row, summary); }
        true
    }
    pub(super) fn select_conversations(&self, selected: &gtk::Bitset) -> anyhow::Result<gtk::Bitset> {
        let old = self.n_items();
        let paged = self.imp().paged.borrow_mut().as_mut().map(|p| p.select_conversations(selected));
        if let Some(result) = paged {
            let result = result?;
            self.imp().objects.borrow_mut().clear();
            self.items_changed(0, old, self.n_items());
            return Ok(result);
        }
        let result = selected.copy();
        for pos in (0..old).rev() {
            let Some(item) = self.line(pos as usize).filter(|i| i.count > 1) else { continue };
            let n = item.count as u32;
            if selected.contains(pos) || (item.open && selected.size_in_range(pos + 1, pos + n) > 0) {
                if !item.open {
                    self.set_open(pos as usize, true);
                    result.splice(pos + 1, 0, n);
                }
                result.add_range(pos, n + 1);
            }
        }
        Ok(result)
    }

    pub(super) fn expand_paged(&self, open: bool) -> bool {
        let old = self.n_items();
        {
            let mut page = self.imp().paged.borrow_mut();
            let Some(p) = page.as_mut() else { return false };
            p.set_all_open(open);
        }
        self.imp().objects.borrow_mut().clear();
        self.items_changed(0, old, self.n_items());
        true
    }
    pub fn lines(&self) -> std::cell::Ref<'_, Vec<Item>> {
        self.imp().lines.borrow()
    }
    pub fn kids(&self) -> std::cell::Ref<'_, HashMap<i64, Vec<Item>>> {
        self.imp().kids.borrow()
    }
    pub fn line(&self, pos: usize) -> Option<Item> {
        // Explicit actions (for example a bulk selection) need every row.
        // GTK binding and preview selection use the asynchronous item path.
        if let Some(item)=self.imp().objects.borrow().get(&(pos as u32)).and_then(glib::WeakRef::upgrade).and_then(|o|o.item()) {
            return Some((*item).clone());
        }
        if let Some(p) = self.imp().paged.borrow_mut().as_mut() {
            return p.line(pos);
        }
        self.imp().lines.borrow().get(pos).cloned()
    }
    pub fn line_of(&self, id: i64) -> Option<usize> {
        if let Some(p) = self.paged().as_ref() {
            return match p.place(id)? {
                Place::Root(i) => Some(i),
                _ => None,
            };
        }
        self.imp().lines.borrow().iter().position(|i| i.row.id == id && i.depth == 0)
    }
    /// Prefer the summary row when the same message also appears inside an expanded thread.
    pub fn place(&self, id: i64) -> Option<Place> {
        if let Some(p) = self.paged().as_ref() {
            return p.place(id);
        }
        if let Some(p) = self.line_of(id) {
            return Some(Place::Root(p));
        }
        let kids = self.imp().kids.borrow();
        if let Some((root, idx)) = kids.iter().find_map(|(r, v)| v.iter().position(|i| i.row.id == id).map(|p| (*r, p))) {
            drop(kids);
            let root_line = self.line_of(root);
            let open = root_line.and_then(|p| self.line(p)).is_some_and(|i| i.open);
            return Some(Place::Reply(root, idx, if open { root_line.map(|p| p + 1 + idx) } else { None }));
        }
        None
    }

    // Promote the opening list on the existing model. All of these
    // headers are in the two prepared pages. Folding conversations can
    // remove some preview rows or change their unread summaries.
    pub(super) fn promote(&self, mut page: Paged) -> PreparedRows {
        let start = std::time::Instant::now();
        let len = page.len();
        let positions: HashMap<_, _> = self.lines().iter().enumerate()
            .map(|(i, item)| (item.row.id, i)).collect();
        let mut headers = Vec::new();
        let mut edits = Vec::new();
        let (mut before, mut prefix) = (0, 0);
        // Date ordering of surviving messages is stable. Splice out folded
        // replies (or splice in new arrivals) while the model is still
        // small, so GTK never has to reconcile the entire mailbox.
        for pos in 0..positions.len().min(len) {
            let Some(item) = page.cached(pos) else { break };
            if let Some(&i) = positions.get(&item.row.id).filter(|&&i| i >= before) {
                if before != i || prefix != pos {
                    edits.push((before..i, prefix..pos));
                }
                before = i + 1;
                prefix = pos + 1;
            }
            headers.push(item);
        }
        for (removed, added) in edits.into_iter().rev() {
            let change = (removed.start as u32, removed.len() as u32, added.len() as u32);
            self.imp().lines.borrow_mut().splice(removed, headers[added].iter().cloned());
            self.items_changed(change.0, change.1, change.2);
        }
        let old = self.imp().lines.take();
        let made = self.imp().made.take();
        let mut objects = HashMap::new();
        let mut updates = Vec::new();
        for (pos, item) in headers.into_iter().enumerate() {
            if let Some(obj) = made.get(&(item.row.id, true)) {
                objects.insert(pos as u32, obj.downgrade());
                if obj.item().as_deref() != Some(&item) {
                    updates.push((obj.clone(), item));
                }
            }
        }
        self.imp().objects.replace(objects);
        self.imp().paged.replace(Some(page));
        if old.len() != prefix || len != prefix {
            self.items_changed(prefix as u32, (old.len()-prefix) as u32, (len-prefix) as u32);
        }
        for (obj, item) in updates { obj.update(item); }
        log::debug!("Promoted {prefix} opening rows in place to {len} rows in {:?}", start.elapsed());
        PreparedRows { roots: old, ..Default::default() }
    }

    /// Replacing the model collapses all threads.
    pub(super) fn set_all(&self, lines: Vec<Item>, kids: HashMap<i64, Vec<Item>>, page: Option<Paged>) -> PreparedRows {
        let old_len = self.n_items();
        let old_page = self.imp().paged.take();
        self.imp().objects.borrow_mut().clear();
        let old_kids = self.imp().kids.replace(kids);
        let t = std::time::Instant::now();
        // GTK handles clearing and refilling large lists faster than replacing every row at
        // once.
        let old = self.imp().lines.replace(vec![]);
        self.imp().made.borrow_mut().clear();
        self.items_changed(0, old_len, 0);
        *self.imp().paged.borrow_mut() = page;
        let new = self.paged().as_ref().map_or(lines.len(), Paged::len) as u32;
        *self.imp().lines.borrow_mut() = lines;
        self.items_changed(0, 0, new);
        log::debug!("items_changed {old_len} -> {new}: {:?}", t.elapsed());
        // Release large lists off the UI thread to avoid blocking the window.
        PreparedRows { roots: old, kids: old_kids, page: old_page }
    }
    pub fn replace(&self, pos: usize, item: Item) {
        let obj = self.imp().made.borrow().get(&(item.row.id, item.depth == 0)).cloned();
        self.imp().lines.borrow_mut()[pos] = item.clone();
        if let Some(obj) = obj { obj.update(item); }
    }
    pub fn remove(&self, pos: usize) {
        let old = self.imp().lines.borrow_mut().remove(pos);
        self.imp().made.borrow_mut().remove(&(old.row.id, old.depth == 0));
        self.items_changed(pos as u32, 1, 0);
    }
    pub fn insert(&self, pos: usize, item: Item) {
        self.imp().lines.borrow_mut().insert(pos, item);
        self.items_changed(pos as u32, 0, 1);
    }
    pub fn kids_mut(&self) -> std::cell::RefMut<'_, HashMap<i64, Vec<Item>>> {
        self.imp().kids.borrow_mut()
    }

    /// Open or close the thread whose first line is at `pos`.
    pub fn set_open(&self, pos: usize, open: bool) {
        let Some(mut root) = self.line(pos) else { return };
        if root.depth != 0 || root.open == open {
            return;
        }
        if self.paged().is_some() {
            if root.count <= 1 {
                return;
            }
            self.imp().paged.borrow_mut().as_mut().unwrap().set_open(&root, open);
            let n = root.count as u32;
            let old_objects = self.imp().objects.take();
            *self.imp().objects.borrow_mut() = old_objects
                .into_iter()
                .filter_map(|(line, object)| {
                    let root_line = pos as u32;
                    if line < root_line {
                        Some((line, object))
                    } else if line == root_line {
                        None
                    } else if open {
                        Some((line + n, object))
                    } else if line > root_line + n {
                        Some((line - n, object))
                    } else {
                        None
                    }
                })
                .collect();
            self.items_changed(pos as u32 + 1, if open { 0 } else { n }, if open { n } else { 0 });
            self.items_changed(pos as u32, 1, 1);
            return;
        }
        let replies: Vec<Item> = self.imp().kids.borrow().get(&root.row.id).cloned().unwrap_or_default();
        if replies.is_empty() {
            return;
        }
        root.open = open;
        self.replace(pos, root);
        let n = replies.len();
        if open {
            self.imp().lines.borrow_mut().splice(pos + 1..pos + 1, replies);
            self.items_changed(pos as u32 + 1, 0, n as u32);
        } else {
            let gone: Vec<Item> = self.imp().lines.borrow_mut().drain(pos + 1..pos + 1 + n).collect();
            let mut made = self.imp().made.borrow_mut();
            for g in &gone {
                made.remove(&(g.row.id, false));
            }
            drop(made);
            self.items_changed(pos as u32 + 1, n as u32, 0);
        }
    }

    /// Open or close the thread of the line with this message id.
    pub fn toggle(&self, id: i64) {
        if let Some(p) = self.line_of(id)
            && let Some(i) = self.line(p)
        {
            self.set_open(p, !i.open);
        }
    }

    /// New order for the threads (open ones stay open).
    pub fn reorder(&self, sort: impl FnOnce(&mut Vec<Item>)) {
        let mut roots: Vec<Item> = self.imp().lines.borrow().iter().filter(|i| i.depth == 0).cloned().collect();
        sort(&mut roots);
        let kids = self.imp().kids.borrow();
        let mut lines = Vec::with_capacity(self.len());
        for r in roots {
            let open = r.open;
            let id = r.row.id;
            lines.push(r);
            if open && let Some(k) = kids.get(&id) {
                lines.extend(k.iter().cloned());
            }
        }
        drop(kids);
        let n = lines.len() as u32;
        let old = self.imp().lines.replace(lines);
        self.imp().made.borrow_mut().clear();
        self.items_changed(0, old.len() as u32, n);
    }
}

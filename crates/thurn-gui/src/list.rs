//! Message list with sortable columns, saved column widths, threaded and flat views, and
//! multiple selection.

use gtk::prelude::*;
use gtk::glib;
use thurn_core::store::{self, Row};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub row: Row,
    /// Thread size on the summary row. Individual messages have a count of one.
    pub count: usize,
    /// Reply depth inside the thread (0 for the first line).
    pub depth: u16,
    /// Thread summaries use their newest member's date. Reply rows retain their own date.
    pub date: i64,
    /// Anything unread in the thread (bold when folded).
    pub thread_unread: bool,
    pub open: bool,
}

impl Item {
    fn new(row: Row, depth: u16) -> Self {
        Item { date: row.date, count: 1, depth, thread_unread: false, open: false, row }
    }

    fn apply_header(&mut self, row: &Row, summary: Option<(i64, bool)>) -> bool {
        let header_changed = self.row.id == row.id && self.row != *row;
        if header_changed { self.row = row.clone(); }
        if let Some((root, unread)) = summary
            && self.depth == 0 && root == self.row.id && unread != self.thread_unread
        {
            self.thread_unread = unread;
            return true;
        }
        header_changed
    }

}

/// Right click on a line: (its position, the widget clicked, x, y).
pub type ContextFn = Rc<RefCell<Option<Rc<dyn Fn(u32, &gtk::Widget, f64, f64)>>>>;

/// Dragging lines: given the dragged line's position, what to drag.
pub type DragFn = Rc<RefCell<Option<Rc<dyn Fn(u32) -> Option<gtk::gdk::ContentProvider>>>>>;

thread_local! {
    /// All recycled cells use the same drag callback.
    static DRAG: RefCell<Option<DragFn>> = const { RefCell::new(None) };
}

fn with_drag(w: &impl IsA<gtk::Widget>, li: &gtk::ListItem) {
    let src = gtk::DragSource::new();
    src.set_actions(gtk::gdk::DragAction::COPY | gtk::gdk::DragAction::MOVE);
    let li = li.downgrade();
    src.connect_prepare(move |_, _, _| {
        let li = li.upgrade()?;
        let f = DRAG.with(|d| d.borrow().clone())?.borrow().clone()?;
        f(li.position())
    });
    w.add_controller(src);
}

/// Bind the context menu to each cell because GTK's column view does not report the row under the
/// pointer.
fn with_context(w: &impl IsA<gtk::Widget>, li: &gtk::ListItem, ctx: &ContextFn) {
    with_drag(w, li);
    let click = gtk::GestureClick::builder().button(3).build();
    let (li, ctx) = (li.downgrade(), ctx.clone());
    // The cell owns its controller. Capturing the cell here would keep it alive after unbind.
    click.connect_pressed(move |gesture, _, x, y| {
        let (Some(li), Some(f), Some(cell)) = (li.upgrade(), ctx.borrow().clone(), gesture.widget()) else { return };
        f(li.position(), &cell, x, y);
    });
    w.add_controller(click);
}

pub struct MessageList {
    pub view: gtk::ColumnView,
    pub context: ContextFn,
    pub drag: DragFn,
    pub selection: gtk::MultiSelection,
    /// The column sorted by, and ascending.
    sort: Rc<std::cell::Cell<Option<(SortKey, bool)>>>,
    /// (key, column) in display order.
    pub columns: Vec<(&'static str, gtk::ColumnViewColumn)>,
    /// User's preferred split before fitting the visible columns to the pane.
    text_widths: Rc<std::cell::Cell<[i32; 2]>>,
    /// Folder names and account colors for the Mailbox column.
    pub mailboxes: Rc<RefCell<HashMap<i64, (String, String)>>>,
    /// The tags: (keyword, color, name) in order (set by the window).
    pub tags: Tags,
    /// Folders of mail you sent (Sent, Drafts): Correspondents shows the recipients.
    pub sent_folders: Rc<RefCell<std::collections::HashSet<i64>>>,
}

/// The tags: (keyword, color, name).
pub type Tags = Rc<RefCell<Vec<(String, String, String)>>>;

/// "Ann Example <ann@x.example>, bob@y.example" → "Ann Example, bob@y.example"
fn names_only(list: &str) -> String {
    list.split(',')
        .map(|a| {
            let a = a.trim();
            match a.split_once('<') {
                Some((n, _)) if !n.trim().is_empty() => n.trim().trim_matches('"').to_string(),
                Some((_, addr)) => addr.trim_end_matches('>').to_string(),
                None => a.to_string(),
            }
        })
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

/// 1234 → "1.2 KB"
fn human_size(n: i64) -> String {
    match n {
        n if n < 1024 => format!("{n} B"),
        n if n < 1024 * 1024 => format!("{:.0} KB", n as f64 / 1024.0),
        n => format!("{:.1} MB", n as f64 / 1048576.0),
    }
}

mod cells;
mod resize;
use cells::{Style, dim, label_column, mailbox_column, status_column, subject_column, unread};
mod row_object;
use row_object::{RowObject, bind_cell};
mod paged;
use paged::Paged;
use thurn_core::store::browse::{Browse, SortKey};

fn sort_key(key: &str) -> Option<SortKey> {
    Some(match key {
        "flag" => SortKey::Flag,
        "priority" => SortKey::Priority,
        "attach" => SortKey::Attach,
        "subject" => SortKey::Subject,
        "status" => SortKey::Status,
        "from" => SortKey::From,
        "to" => SortKey::To,
        "date" => SortKey::Date,
        "size" => SortKey::Size,
        "tags" => SortKey::Tags,
        "account" => SortKey::Account,
        "mailbox" => SortKey::Mailbox,
        _ => return None,
    })
}

fn compare(key: SortKey, a: &Item, b: &Item, names: &HashMap<i64, (String, String)>) -> std::cmp::Ordering {
    match key {
        SortKey::Flag => (a.row.flags & store::FLAGGED).cmp(&(b.row.flags & store::FLAGGED)),
        SortKey::Priority => a.row.priority.cmp(&b.row.priority),
        SortKey::Attach => a.row.attachment.cmp(&b.row.attachment),
        SortKey::Subject => thurn_core::threads::base_subject(&a.row.subject).cmp(&thurn_core::threads::base_subject(&b.row.subject)),
        SortKey::Status => (a.row.flags & store::SEEN).cmp(&(b.row.flags & store::SEEN)),
        SortKey::From => a.row.sender.to_lowercase().cmp(&b.row.sender.to_lowercase()),
        SortKey::Date => a.date.cmp(&b.date).then(a.row.id.cmp(&b.row.id)),
        SortKey::To => a.row.recipients.to_lowercase().cmp(&b.row.recipients.to_lowercase()),
        SortKey::Size => a.row.size.cmp(&b.row.size),
        SortKey::Tags => a.row.keywords.cmp(&b.row.keywords),
        SortKey::Account => names.get(&a.row.folder_id).map(|x| x.0.split('/').next()).cmp(&names.get(&b.row.folder_id).map(|x| x.0.split('/').next())),
        SortKey::Mailbox => names.get(&a.row.folder_id).map(|x| &x.0).cmp(&names.get(&b.row.folder_id).map(|x| &x.0)),
    }
    .then(b.date.cmp(&a.date))  // Break sort ties by newest message first.
}

/// Summarize the thread by its newest member, total size and whether any member is unread.
fn summarize(root: &mut Item, kids: &[Item]) {
    root.count = kids.len();
    root.date = kids.iter().map(|k| k.row.date).chain([root.row.date]).max().unwrap_or(root.row.date);
    root.thread_unread = kids.iter().any(|k| k.row.flags & store::SEEN == 0);
}

/// Materialize GTK objects on demand for visible rows. Replies occupy positions only while their
/// thread is expanded.
mod model {
    use super::{Item, Paged, PreparedRows, RowObject, paged::{Load, PAGE}};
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
                && !g.refilling.get()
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
                && !g.refilling.get()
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
        fn splice(&self, (start, removed, added): (u32, u32, u32)) {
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
}

fn item_of(obj: &glib::Object) -> Option<Rc<Item>> {
    obj.downcast_ref::<RowObject>()?.item()
}

/// Conversation summaries use just the time for today's messages.
pub fn short_date(ts: i64) -> String {
    format_short_date(ts, true)
}

fn column_date(ts: i64) -> String {
    format_short_date(ts, false)
}

fn format_short_date(ts: i64, time_only_today: bool) -> String {
    let Ok(t) = jiff::Timestamp::from_second(ts) else { return String::new() };
    let zone = jiff::tz::TimeZone::system();
    let t = zone.to_datetime(t);
    let today = zone.to_datetime(jiff::Timestamp::now()).date();
    let format = if time_only_today && t.date() == today { "%H:%M" } else if t.year() == today.year() { "%b %d  %H:%M" } else { "%Y-%m-%d" };
    t.strftime(format).to_string()
}

fn sorter(key: impl Fn(&Item, &Item) -> std::cmp::Ordering + 'static) -> gtk::CustomSorter {
    gtk::CustomSorter::new(move |a, b| match (item_of(a), item_of(b)) {
        (Some(a), Some(b)) => key(&a, &b).into(),
        _ => gtk::Ordering::Equal,
    })
}

/// The GTK selection controller and cell callbacks outlive individual folders.
/// Always resolve their current model, including after a cached folder swap.
fn current_model(selection: &gtk::MultiSelection) -> model::RowModel {
    selection.model().unwrap().downcast().unwrap()
}

pub(super) struct SavedView {
    model: model::RowModel,
    selected: gtk::Bitset,
    scroll: f64,
}

impl SavedView {
    pub(super) fn available(&self) -> bool {
        self.model.paged().as_ref().is_none_or(|page| page.index.order_available())
    }
}

impl MessageList {
    fn lines(&self) -> model::RowModel {
        current_model(&self.selection)
    }

    pub(super) fn save_view(&self) -> SavedView {
        let model = self.lines();
        model.park();
        SavedView {
            model,
            selected: self.selection.selection().copy(),
            scroll: self.view.vadjustment().map_or(0.0, |a| a.value()),
        }
    }

    pub(super) fn switch_view(&self, saved: Option<SavedView>, restore_position: bool) {
        // Replacing two nonempty models in one signal makes GTK look for
        // relocated objects across the entire new folder. Detaching first
        // keeps materialization limited to the visible rows.
        self.selection.set_model(Some(&model::RowModel::new()));
        let Some(saved) = saved else { return };
        self.selection.set_model(Some(&saved.model));
        if !restore_position { return; }
        self.selection.set_selection(&saved.selected, &saved.selected);
        self.restore_scroll(&saved.model, saved.scroll);
    }

    // Wait for the new adjustment bounds and ignore superseded switches.
    fn restore_scroll(&self, model: &model::RowModel, offset: f64) {
        let view = self.view.downgrade();
        let selection = self.selection.downgrade();
        let model = model.downgrade();
        // Tick callbacks run before layout. Wait for one allocation with
        // this model so the new upper bound doesn't clamp the value to zero.
        let allocated = std::cell::Cell::new(false);
        self.view.add_tick_callback(move |_, _| {
            if !allocated.replace(true) { return glib::ControlFlow::Continue; }
            if let (Some(v), Some(sel), Some(m)) = (view.upgrade(), selection.upgrade(), model.upgrade())
                && current_model(&sel) == m
                && let Some(a) = v.vadjustment()
            {
                a.set_value(offset);
            }
            glib::ControlFlow::Break
        });
    }

    pub fn new() -> Self {
        let mailboxes: Rc<RefCell<HashMap<i64, (String, String)>>> = Default::default();
        let ctx: ContextFn = Default::default();
        use thurn_core::compose::Priority;
        let flag = cells::flag_column(&ctx);
        flag.set_sorter(Some(&sorter(|a, b| (a.row.flags & store::FLAGGED).cmp(&(b.row.flags & store::FLAGGED)))));
        let priority = label_column(&ctx, "!!", 0.5, |i| match i.row.priority {
            Priority::High => "!!",
            Priority::Low => "↓",
            Priority::Normal => "",
        }.into(), |i| Style {
            accent: match i.row.priority {
                Priority::High => Some("priority-high"),
                Priority::Low => Some("dim"),
                Priority::Normal => None,
            },
            ..Style::default()
        });
        priority.set_sorter(Some(&sorter(|a, b| a.row.priority.cmp(&b.row.priority))));
        let attach = label_column(&ctx, "📎", 0.5, |i| if i.row.attachment { "📎".into() } else { "".into() }, dim);
        attach.set_sorter(Some(&sorter(|a, b| a.row.attachment.cmp(&b.row.attachment))));

        let selection = gtk::MultiSelection::new(Some(model::RowModel::new()));
        let tags: Tags = Default::default();
        let subject = subject_column(&ctx, &selection, &tags);
        subject.set_sorter(Some(&sorter(|a, b| {
            thurn_core::threads::base_subject(&a.row.subject).cmp(&thurn_core::threads::base_subject(&b.row.subject))
        })));
        let status = status_column(&ctx);
        status.set_sorter(Some(&sorter(|a, b| (a.row.flags & store::SEEN).cmp(&(b.row.flags & store::SEEN)))));
        let sent_folders: Rc<RefCell<std::collections::HashSet<i64>>> = Default::default();
        let sf = sent_folders.clone();
        let from = label_column(
            &ctx,
            "Correspondents",
            0.0,
            move |i| {
                let r = &i.row;
                // Show recipients in outgoing folders so the correspondent remains identifiable.
                if sf.borrow().contains(&r.folder_id) {
                    return format!("→ {}", names_only(&r.recipients)).into();
                }
                if r.check >= 2 {
                    format!("⚠ {}", r.sender).into()
                } else if r.new_sender {
                    format!("✱ {}", r.sender).into()
                } else {
                    r.sender.as_str().into()
                }
            },
            |i| Style {
                accent: match (i.row.check, i.row.new_sender) {
                    (3, _) => Some("bad"),
                    (2, _) => Some("warn"),
                    (_, true) => Some("newsender"),
                    _ => None,
                },
                ..unread(i)
            },
        );
        from.set_sorter(Some(&sorter(|a, b| a.row.sender.to_lowercase().cmp(&b.row.sender.to_lowercase()))));
        let to = label_column(&ctx, "Recipients", 0.0, |i| names_only(&i.row.recipients).into(), unread);
        to.set_sorter(Some(&sorter(|a, b| a.row.recipients.to_lowercase().cmp(&b.row.recipients.to_lowercase()))));
        let size = label_column(&ctx, "Size", 1.0, |i| human_size(i.row.size).into(), dim);
        size.set_sorter(Some(&sorter(|a, b| a.row.size.cmp(&b.row.size))));
        let tag_names = tags.clone();
        let tagcol = label_column(
            &ctx,
            "Tags",
            0.0,
            move |i| {
                tag_names.borrow().iter()
                    .filter(|(key, _, _)| i.row.keywords.split_whitespace().any(|k| k == key))
                    .map(|(_, _, name)| name.as_str()).collect::<Vec<_>>().join(", ").into()
            },
            |_| Style::default(),
        );
        tagcol.set_sorter(Some(&sorter(|a, b| a.row.keywords.cmp(&b.row.keywords))));
        let acct_names = mailboxes.clone();
        let account = label_column(
            &ctx,
            "Account",
            0.0,
            move |i| acct_names.borrow().get(&i.row.folder_id).map(|(n, _)| n.split('/').next().unwrap_or("").to_string()).unwrap_or_default().into(),
            dim,
        );
        account.set_sorter(Some(&sorter(|a, b| a.row.folder_id.cmp(&b.row.folder_id))));
        let date = label_column(&ctx, "Date", 0.0, |i| column_date(i.date).into(), unread);
        date.set_sorter(Some(&sorter(|a, b| a.date.cmp(&b.date).then(a.row.id.cmp(&b.row.id)))));

        let names2 = mailboxes.clone();
        let mailbox = mailbox_column(&ctx, &mailboxes);
        mailbox.set_sorter(Some(&sorter(move |a, b| {
            let n = names2.borrow();
            n.get(&a.row.folder_id).map(|x| &x.0).cmp(&n.get(&b.row.folder_id).map(|x| &x.0))
        })));

        let columns = vec![
            ("flag", flag.clone()),
            ("status", status),
            ("subject", subject),
            ("from", from),
            ("to", to),
            ("date", date),
            ("size", size),
            ("tags", tagcol),
            ("account", account),
            ("mailbox", mailbox),
            ("attach", attach),
            ("priority", priority),
        ];
        let view = gtk::ColumnView::new(None::<gtk::MultiSelection>);
        view.set_show_column_separators(true);
        view.set_reorderable(true);
        // Use the old text highlight only when the colored flag itself is hidden.
        let weak = view.downgrade();
        flag.connect_visible_notify(move |column| {
            if let Some(view) = weak.upgrade() {
                if column.is_visible() { view.remove_css_class("flags-hidden"); }
                else { view.add_css_class("flags-hidden"); }
            }
        });
        let header_menu = crate::menus::column_menu();
        for (key, c) in &columns {
            c.set_header_menu(Some(&header_menu));
            c.set_resizable(true);
            c.set_fixed_width(match *key {
                "flag" | "priority" | "attach" => 34,
                "subject" => 420,
                "status" => 38,
                "from" => 240,
                "to" => 200,
                "date" => 130,
                "size" => 70,
                "tags" => 120,
                "account" => 110,
                _ => 140,
            });
            view.append_column(c);
            // Center icon-only titles over their indicators, keeping the full resize target.
            if matches!(*key, "flag" | "status" | "attach" | "priority")
                && let Some((_, label)) = crate::menus::COLUMNS.iter().find(|(k, _)| k == key)
                && let Some(title) = view.first_child().and_then(|header| header.last_child())
                && let Some(content) = title.first_child()
            {
                title.add_css_class("icon-column");
                if *key == "flag" { title.add_css_class("flag-title"); }
                if *key == "status" { cells::status_title(&content); }
                content.set_halign(gtk::Align::Center);
                title.set_tooltip_text(Some(label));
            }
        }

        // Build thread rows on demand. GTK sorting and tree models would materialize the entire
        // folder.
        view.set_model(Some(&selection));
        view.add_css_class("messages");
        let drag: DragFn = Default::default();
        DRAG.with(|d| *d.borrow_mut() = Some(drag.clone()));
        let list = Self { view, context: ctx, drag, selection, sort: Default::default(), columns, text_widths: Default::default(), mailboxes, tags, sent_folders };
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let sel = list.selection.clone();
        keys.connect_key_pressed(move |_, k, _, mods| {
            if !mods.is_empty() && mods != gtk::gdk::ModifierType::SHIFT_MASK {
                return glib::Propagation::Proceed;
            }
            let Some((_, p)) = gtk::BitsetIter::init_first(&sel.selection()) else { return glib::Propagation::Proceed };
            let m = current_model(&sel);
            let Some(i) = m.line(p as usize) else { return glib::Propagation::Proceed };
            match k {
                gtk::gdk::Key::Right | gtk::gdk::Key::plus | gtk::gdk::Key::KP_Add if i.depth == 0 && i.count > 1 => {
                    m.set_open(p as usize, true);
                    glib::Propagation::Stop
                }
                gtk::gdk::Key::Left | gtk::gdk::Key::minus | gtk::gdk::Key::KP_Subtract => {
                    if i.depth == 0 && i.open {
                        m.set_open(p as usize, false);
                    } else if i.depth > 0
                        && let Some(first) = (0..p as usize).rev().find(|&q| m.line(q).is_some_and(|x| x.depth == 0))
                    {
                        sel.select_item(first as u32, true);
                    }
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            }
        });
        list.view.add_controller(keys);
        list
    }

    /// The header was clicked: sort by that column (or back to newest first).
    pub fn sort_changed(&self) {
        let key = self.view.sorter().and_downcast::<gtk::ColumnViewSorter>().and_then(|s| {
            let col = s.primary_sort_column()?;
            let key = self.columns.iter().find(|(_, c)| *c == col).and_then(|(k, _)| sort_key(k))?;
            Some((key, s.primary_sort_order() == gtk::SortType::Ascending))
        });
        if self.sort.get() == key {
            return;
        }
        self.sort.set(key);
        if self.is_paged() {
            return;
        }
        let keep = self.selection_ids(false).unwrap_or_default();
        self.sort_roots();
        self.select_ids(&keep);
    }

    fn sort_roots(&self) {
        let names = self.mailboxes.borrow();
        let sort = self.sort.get();
        self.lines().reorder(|v| match sort {
            Some((key, asc)) => v.sort_by(|a, b| {
                let o = compare(key, a, b, &names);
                if asc { o } else { o.reverse() }
            }),
            None => v.sort_by(|a, b| b.date.cmp(&a.date)),
        });
    }

    fn sorted_position(&self, item: &Item) -> usize {
        let names = self.mailboxes.borrow();
        let (key, asc) = self.sort.get().unwrap_or((SortKey::Date, false));
        // Keep replies attached to their parent when reordering thread summaries.
        let model = self.lines();
        let lines = model.lines();
        let mut p = lines.partition_point(|x| {
            let o = compare(key, x, item, &names);
            x.depth > 0 || (if asc { o } else { o.reverse() }) != std::cmp::Ordering::Greater
        });
        while lines.get(p).is_some_and(|x| x.depth > 0) {
            p += 1;
        }
        p
    }

    pub fn column(&self, key: &str) -> Option<&gtk::ColumnViewColumn> {
        self.columns.iter().find(|(k, _)| *k == key).map(|(_, c)| c)
    }

    pub(super) fn sort_order(&self) -> Option<(SortKey, bool)> {
        self.sort.get()
    }

    pub(super) fn finish_opening(&self, mut rows: PreparedRows, keep: &[i64]) -> PreparedRows {
        let model = self.lines();
        if !self.is_paged() && model.kids().is_empty()
            && model.len() <= thurn_core::store::browse::OPENING_SIZE
            && let Some(page) = rows.page.take()
        {
            let old = model.promote(page);
            if !self.selected_all().iter().map(|row| row.id).eq(keep.iter().copied()) {
                self.select_ids(keep);
            }
            return old;
        }
        self.install(rows, keep)
    }

    pub(super) fn install(&self, rows: PreparedRows, keep: &[i64]) -> PreparedRows {
        // Searches are re-evaluated against SQLite. A flag change often leaves the
        // exact same result set, so keep the live GTK rows and scroll adjustment.
        if rows.page.is_none() && rows.kids.is_empty() && !self.is_paged() && self.lines().kids().is_empty() {
            let model = self.lines();
            let old = model.lines();
            if old.len() == rows.roots.len() && old.iter().zip(&rows.roots).all(|(a, b)| a.row.id == b.row.id) {
                let changed: Vec<_> = old.iter().zip(rows.roots).enumerate()
                    .filter_map(|(pos, (a, b))| (a != &b).then_some((pos, b))).collect();
                drop(old);
                for (pos, item) in changed { self.lines().replace(pos, item); }
                return PreparedRows::default();
            }
        }
        let mut page = rows.page;
        if let Some(next) = page.as_mut()
            && let Some(previous) = self.lines().paged().as_ref()
        {
            next.restore_open(previous);
        }
        // The opening list can already be scrolled when the full index arrives.
        let anchor = self.view.vadjustment()
            .filter(|a| a.value() > 0.0 && a.upper() > 0.0)
            .and_then(|a| self.lines().line((a.value() / a.upper() * self.len() as f64) as usize))
            .map(|item| item.row.id);
        let old = self.lines().set_all(rows.roots, rows.kids, page);
        self.select_ids(keep);
        if let Some(pos) = anchor.and_then(|id| match self.lines().place(id)? {
            model::Place::Reply(root, _, None) => self.lines().line_of(root).map(|p| p as u32),
            _ => self.line_for(id, false),
        }) {
            self.view.scroll_to(pos, None, gtk::ListScrollFlags::empty(), None);
        }
        old
    }

    /// The line a message is on now (its thread opened if `open`).
    fn line_for(&self, id: i64, open: bool) -> Option<u32> {
        match self.lines().place(id)? {
            model::Place::Root(p) => Some(p as u32),
            model::Place::Reply(_, _, Some(p)) => Some(p as u32),
            model::Place::Reply(root, idx, None) => {
                if !open {
                    return None;
                }
                let rp = self.lines().line_of(root)?;
                self.lines().set_open(rp, true);
                Some((rp + 1 + idx) as u32)
            }
        }
    }

    /// Select these messages, opening the threads they're in.
    pub fn select_ids(&self, ids: &[i64]) {
        self.selection.unselect_all();
        for &id in ids {
            if let Some(p) = self.line_for(id, true) {
                self.selection.select_item(p, false);
            }
        }
    }

    /// Refresh the thread summary after a member changes.
    fn refresh_root(&self, root: i64, row: Option<Row>) {
        let Some(p) = self.lines().line_of(root) else { return };
        let Some(mut item) = self.lines().line(p) else { return };
        if let Some(r) = row {
            item.row = r;
        }
        let kids = self.lines().kids().get(&root).cloned().unwrap_or_default();
        if kids.is_empty() {
            item.count = 1;
            item.date = item.row.date;
            item.thread_unread = false;
            item.open = false;
        } else {
            summarize(&mut item, &kids);
        }
        self.lines().replace(p, item);
    }

    /// Update or remove a reply and its visible row if the thread is expanded.
    fn set_reply(&self, root: i64, idx: usize, row: Option<Row>) {
        let line = match self.lines().place(root) {
            Some(model::Place::Root(p)) if self.lines().line(p).is_some_and(|i| i.open) => Some(p + 1 + idx),
            _ => None,
        };
        let changed = {
            let model = self.lines();
            let mut kids = model.kids_mut();
            let Some(v) = kids.get_mut(&root) else { return };
            match row {
                Some(r) => {
                    v[idx].row = r;
                    Some(v[idx].clone())
                }
                None => {
                    v.remove(idx);
                    if v.is_empty() {
                        kids.remove(&root);
                    }
                    None
                }
            }
        };
        if let Some(l) = line {
            match changed {
                Some(it) => self.lines().replace(l, it),
                None => self.lines().remove(l),
            }
        }
    }

    pub(super) fn refresh_paged(&self, seq: i64) -> anyhow::Result<Option<i64>> {
        // GTK shifts selections outside the splice automatically. A thread
        // that gained a reply can have a new representative inside the splice.
        let keep = (self.selection.selection().size() <= 128).then(|| self.selected_items());
        let model = self.lines();
        let (offset, height) = self.view.vadjustment()
            .filter(|a| a.value() > 0.0 && a.upper() > 0.0 && model.len() > 0)
            .map_or((0.0, 1.0), |a| (a.value(), a.upper() / model.len() as f64));
        let top = (offset / height) as u32;
        let Some((next, anchor)) = model.refresh_paged(seq, top)? else { return Ok(None) };
        if let Some(keep) = keep && self.selection.selection().size() < keep.len() as u64 {
            for item in keep {
                if let Some(pos) = self.line_for(item.row.id, true) {
                    self.selection.select_item(pos, false);
                }
            }
        }
        if offset > 0.0 && let Some(id) = anchor {
            let pos = match model.place(id) {
                Some(model::Place::Reply(root, _, None)) => model.line_of(root).map(|p| p as u32),
                _ => self.line_for(id, false),
            };
            self.restore_scroll(&model, offset + (pos.unwrap_or(top) as f64 - top as f64) * height);
        }
        Ok(Some(next))
    }

    pub(super) fn unhide(&self, ids: &[i64]) -> bool {
        self.is_paged() && self.lines().visibility(ids, false).unwrap_or(false)
    }

    /// Apply small-list updates or an optimistic removal before a move completes.
    pub fn apply(&self, rows: Vec<Row>, gone: &[i64], threaded: bool) -> bool {
        if self.is_paged() {
            return rows.is_empty() && (gone.is_empty() || self.lines().visibility(gone, true)
                .inspect_err(|e| log::warn!("Updating message positions: {e:#}")).unwrap_or(false));
        }
        let in_thread = |id: i64| self.lines().kids().values().any(|v| v.iter().any(|k| k.row.id == id));
        let mut new = vec![];
        for row in rows {
            if self.lines().place(row.id).is_none() {
                new.push(row);
                continue;
            }
            // A changed parent reference requires rebuilding the thread structure.
            if threaded && self.find_row(row.id).is_some_and(|r| r.refs != row.refs) {
                return false;
            }
            self.update(row);
        }
        for &id in gone {
            if threaded && in_thread(id) {
                return false;  // Removing a member can change the representative row.
            }
            if let Some(model::Place::Root(p)) = self.lines().place(id) {
                self.lines().remove(p);
            }
        }
        if new.is_empty() {
            return true;
        }
        if !threaded {
            for row in new {
                let item = Item::new(row, 0);
                let p = self.sorted_position(&item);
                self.lines().insert(p, item);
            }
            return true;
        }
        // Reload off-thread when an edit would require rebuilding the References index.
        if self.len() > 25_000 {
            return false;
        }
        let mut by_id: HashMap<String, (i64, u16)> = HashMap::new();
        let mut by_ref: HashMap<String, i64> = HashMap::new();
        {
            let mut index = |root: i64, it: &Item| {
                if let Some(m) = &it.row.message_id {
                    by_id.insert(m.clone(), (root, it.depth));
                }
                for r in it.row.refs.split_whitespace() {
                    by_ref.insert(r.to_string(), root);
                }
            };
            for it in self.lines().lines().iter().filter(|i| i.depth == 0) {
                index(it.row.id, it);
            }
            for (root, v) in self.lines().kids().iter() {
                v.iter().for_each(|it| index(*root, it));
            }
        }
        for row in new {
            if row.message_id.as_deref().is_some_and(|m| by_ref.contains_key(m)) {
                return false;
            }
            let mut thread: Option<(i64, u16)> = None;
            for r in row.refs.split_whitespace() {
                let hit = by_id.get(r).map(|&(t, d)| (t, d + 1)).or_else(|| by_ref.get(r).map(|&t| (t, 1)));
                if let Some((t, d)) = hit {
                    if thread.is_some_and(|(x, _)| x != t) {
                        return false;
                    }
                    thread = Some((t, thread.map_or(d, |(_, e)| e.max(d))));
                }
            }
            let (id, mid, refs) = (row.id, row.message_id.clone(), row.refs.clone());
            let root = match thread {
                None => {
                    let item = Item::new(row, 0);
                    let p = self.sorted_position(&item);
                    self.lines().insert(p, item);
                    id
                }
                Some(_) => return false,
            };
            if let Some(m) = mid {
                by_id.insert(m, (root, thread.map_or(0, |(_, d)| d.max(1))));
            }
            for r in refs.split_whitespace() {
                by_ref.insert(r.to_string(), root);
            }
        }
        true
    }

    pub(super) fn uses_shared_order(&self) -> bool {
        self.lines().paged().as_ref().is_some_and(|p| p.index.uses_shared_order())
    }

    pub(super) fn is_paged(&self) -> bool {
        self.lines().paged().is_some()
    }
    pub(super) fn contains_id(&self, id: i64) -> bool {
        self.lines().place(id).is_some()
    }
    /// Take an immutable ID snapshot before any work can move a row. Walk
    /// compact slots a page at a time, without populating the header cache.
    pub(super) fn selection_ids(&self, threads: bool) -> anyhow::Result<Vec<i64>> {
        let set = self.selection.selection();
        let Some((rest, first)) = gtk::BitsetIter::init_first(&set) else { return Ok(vec![]) };
        let model = self.lines();
        let pages = model.paged();
        let Some(page) = pages.as_ref() else {
            let lines = model.lines();
            let kids = model.kids();
            let mut seen = HashSet::new();
            let mut ids = Vec::new();
            for pos in std::iter::once(first).chain(rest) {
                let item = &lines[pos as usize];
                if threads && item.count > 1 && let Some(children) = kids.get(&item.row.id) {
                    ids.extend(children.iter().map(|i| i.row.id).filter(|id| seen.insert(*id)));
                } else if seen.insert(item.row.id) {
                    ids.push(item.row.id);
                }
            }
            return Ok(ids);
        };
        if set.size() as usize == page.len() && (threads || page.index.roots == page.index.messages) {
            return page.index.message_ids();
        }
        let mut ids = Vec::with_capacity(set.size() as usize);
        let mut seen = HashSet::new();
        let mut base = usize::MAX;
        let mut slots = Vec::new();
        for pos in std::iter::once(first).chain(rest) {
            let pos = pos as usize;
            let start = pos / paged::PAGE * paged::PAGE;
            if start != base {
                slots = page.slots(start)?;
                base = start;
            }
            let slot = slots.get(pos-base).ok_or_else(|| anyhow::anyhow!("The selection changed. Try again."))?;
            if threads && slot.count > 1 {
                for offset in (0..slot.count).step_by(128) {
                    let children = page.index.replies(slot.id, offset, 128)?;
                    anyhow::ensure!(children.len() == (slot.count-offset).min(128), "Conversation changed during selection");
                    ids.extend(children.into_iter().map(|s| s.id).filter(|id| seen.insert(*id)));
                }
            } else if seen.insert(slot.id) {
                ids.push(slot.id);
            }
        }
        Ok(ids)
    }

    pub(super) fn all_ids(&self) -> Vec<i64> {
        if let Some(p) = self.lines().paged().as_ref() {
            return p.index.message_ids().unwrap_or_default();
        }
        self.ordered().into_iter().map(|r| r.id).collect()
    }
    pub(super) fn paged_neighbor(&self, id: Option<i64>, forward: bool, unread: bool, thread: bool) -> Option<Option<i64>> {
        self.lines().paged().as_ref().map(|p| p.index.neighbor(id, forward, unread, thread).ok().flatten())
    }

    /// Every message in list order, including those in folded threads.
    pub fn ordered(&self) -> Vec<Row> {
        let model = self.lines();
        let kids = model.kids();
        let mut out = Vec::with_capacity(self.total());
        // Include the newest message inside the thread as well as in its summary.
        for it in self.lines().lines().iter().filter(|i| i.depth == 0) {
            match kids.get(&it.row.id) {
                Some(k) => out.extend(k.iter().map(|i| i.row.clone())),
                None => out.push(it.row.clone()),
            }
        }
        out
    }

    /// Select one message (opening its thread) and scroll to it.
    pub fn go_to(&self, id: i64) {
        self.select_ids(&[id]);
        if let Some(p) = self.first_selected_pos() {
            self.view.scroll_to(p, None, gtk::ListScrollFlags::FOCUS | gtk::ListScrollFlags::SELECT, None);
        }
    }

    fn selected_items(&self) -> Vec<Item> {
        let set = self.selection.selection();
        let mut out = vec![];
        if let Some((it, first)) = gtk::BitsetIter::init_first(&set) {
            for pos in std::iter::once(first).chain(it) {
                if let Some(item) = self.lines().line(pos as usize) { out.push(item); }
            }
        }
        out
    }

    /// The selected messages, in list order.
    pub fn selected_all(&self) -> Vec<Row> {
        let mut seen = HashSet::new();
        self.selected_items().into_iter().map(|i| i.row).filter(|r| seen.insert(r.id)).collect()
    }

    pub fn read_menu_action(&self) -> (&'static str, bool) {
        let set = self.selection.selection();
        let mut read = false;
        let mut thread = false;
        if let Some((rest, first)) = gtk::BitsetIter::init_first(&set) {
            let model = self.lines();
            for pos in std::iter::once(first).chain(rest) {
                if let Some(i) = model.line(pos as usize) {
                    read |= i.row.flags & store::SEEN == 0 || i.thread_unread;
                    thread |= i.count > 1;
                    if read && (thread || set.size() > 1) { break; }
                }
            }
        }
        let label = match (thread, set.size(), read) {
            (true, 1, true) => "Mark Thread Read",
            (true, 1, false) => "Mark Thread Unread",
            (_, 1, true) => "Mark Read",
            (_, 1, false) => "Mark Unread",
            (_, _, true) => "Mark Selection Read",
            (_, _, false) => "Mark Selection Unread",
        };
        (label, read)
    }

    pub(super) fn large_thread_selected(&self) -> bool {
        self.selected_items().iter().map(|i| i.count).sum::<usize>() > crate::bulk::BATCH
    }

    pub fn selected_read_targets(&self) -> Vec<Row> {
        let mut seen = HashSet::new();
        self.selected_items().into_iter().flat_map(|item| {
            if item.count > 1 { self.thread_of(item.row.id) } else { vec![item.row] }
        }).filter(|r| seen.insert(r.id)).collect()
    }

    /// Request missing headers without blocking GTK. Completion rechecks the
    /// active selection before it asks the preview to display the message.
    pub(super) fn preview_selection(&self) -> Option<Row> {
        let selected = self.selection.selection();
        if !(1..=2).contains(&selected.size()) { return None; }
        let model = self.lines();
        let item = item_of(&model.item(selected.minimum())?)?;
        if selected.size()==2 && item_of(&model.item(selected.maximum())?)?.row.id != item.row.id {return None;}
        Some(item.row.clone())
    }

    pub(super) fn row_at(&self, pos: u32) -> Option<Row> {
        self.lines().line(pos as usize).map(|i| i.row)
    }

    /// Return a message only for a single-row selection.
    pub fn selected(&self) -> Option<Row> {
        let set = self.selection.selection();
        if set.size() == 1 {
            return self.row_at(set.minimum());
        }
        if set.size() != 2 {
            return None;
        }
        let all = self.selected_all();
        if all.len() == 1 { all.into_iter().next() } else { None }
    }

    /// The position of the first selected line (for moving on after a delete).
    pub fn first_selected_pos(&self) -> Option<u32> {
        gtk::BitsetIter::init_first(&self.selection.selection()).map(|(_, p)| p)
    }

    pub fn neighbor_after_removal(&self, gone: &HashSet<i64>) -> Option<i64> {
        if self.is_paged() {
            let p = self.first_selected_pos()? as usize;
            return (p..self.lines().len()).chain((0..p).rev()).filter_map(|i| self.lines().line(i)).map(|i| i.row.id).find(|id| !gone.contains(id));
        }
        let model = self.lines();
        let lines = model.lines();
        let pos = (self.first_selected_pos()? as usize).min(lines.len());
        lines[pos..].iter().chain(lines[..pos].iter().rev()).map(|item| item.row.id).find(|id| !gone.contains(id))
    }

    /// Messages in the list, in folded threads too.
    pub fn total(&self) -> usize {
        if let Some(p) = self.lines().paged().as_ref() {
            return p.index.messages;
        }
        let model = self.lines();
        let kids = model.kids();
        let alone = self.lines().lines().iter().filter(|i| i.depth == 0 && !kids.contains_key(&i.row.id)).count();
        alone + kids.values().map(Vec::len).sum::<usize>()
    }

    /// Lines showing (open threads' replies included).
    pub fn len(&self) -> u32 {
        self.lines().len() as u32
    }

    /// Expand or collapse all threads in the current view.
    pub fn set_all_open(&self, open: bool) {
        if self.lines().expand_paged(open) {
            return;
        }
        for pos in (0..self.lines().len()).rev() {
            self.lines().set_open(pos, open);
        }
    }

    pub fn thread_summary(&self, id: i64) -> Option<(i64, usize)> {
        let model = self.lines();
        if let Some(p) = model.paged().as_ref() {
            return p.index.thread_summary(id).ok().flatten();
        }
        let root = match model.place(id)? {
            model::Place::Root(_) => id,
            model::Place::Reply(root, _, _) => root,
        };
        model.kids().get(&root).map(|kids| (root, kids.len()))
    }

    pub fn thread_of(&self, id: i64) -> Vec<Row> {
        if let Some(p) = self.lines().paged().as_ref() {
            return p.thread(id);
        }
        let root = match self.lines().place(id) {
            Some(model::Place::Root(_)) => id,
            Some(model::Place::Reply(r, _, _)) => r,
            None => return vec![],
        };
        let mut out: Vec<Row> = match self.lines().kids().get(&root) {
            Some(k) => k.iter().map(|i| i.row.clone()).collect(),
            None => self.lines().line_of(root).and_then(|p| self.lines().line(p)).map(|i| vec![i.row]).unwrap_or_default(),
        };
        out.sort_by_key(|r| (r.date, r.id));
        out
    }

    /// Update both appearances of a thread's newest message when its summary and reply are
    /// visible.
    pub fn update(&self, row: Row) {
        if self.lines().update_paged(&row) { return; }
        let id = row.id;
        let spot = self.lines().kids().iter().find_map(|(root, kids)|
            kids.iter().position(|k| k.row.id == id).map(|idx| (*root, idx)));
        if let Some((root, idx)) = spot {
            self.set_reply(root, idx, Some(row.clone()));
            self.refresh_root(root, (root == id).then_some(row));
        } else {
            self.refresh_root(id, Some(row));
        }
    }

    /// The listed row of a message (wherever it is).
    fn find_row(&self, id: i64) -> Option<Row> {
        if let Some(p) = self.lines().line_of(id) {
            return self.lines().line(p).map(|i| i.row);
        }
        self.lines().kids().values().flat_map(|v| v.iter()).find(|k| k.row.id == id).map(|k| k.row.clone())
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_column_includes_today_without_changing_conversation_times() {
        let now = jiff::Zoned::now();
        let ts = now.timestamp().as_second();
        assert_eq!(column_date(ts), now.strftime("%b %d  %H:%M").to_string());
        assert_eq!(short_date(ts), now.strftime("%H:%M").to_string());
    }

    pub(super) fn row(id: i64) -> Row {
        Row {
            id,
            folder_id: 1,
            date: id,
            sender: String::new(),
            subject: String::new(),
            flags: 0,
            draft_schedule: None,
            sent_actions: 0,
            latest_sent_action: None,
            has_body: false,
            message_id: None,
            refs: String::new(),
            check: 0,
            new_sender: false,
            attachment: false,
            flag_color: Default::default(),
            priority: Default::default(),
            keywords: String::new(),
            recipients: String::new(),
            size: 0,
        }
    }

    fn init_list_test() {
        gtk::init().unwrap();
        gtk::style_context_add_provider_for_display(
            &gtk::gdk::Display::default().unwrap(), &crate::application_style(), gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }

    // A folder switch restores the adjustment on a later GTK frame. Let
    // layout run and require the requested state on two consecutive frames.
    #[track_caller]
    fn wait_for_layout(view: &gtk::ColumnView, ready: impl Fn() -> bool) {
        use std::time::{Duration, Instant};
        let adj = view.vadjustment().unwrap();
        let frames = Rc::new(std::cell::Cell::new(0));
        let counter = frames.clone();
        let tick = view.add_tick_callback(move |_, _| {
            counter.set(counter.get() + 1);
            glib::ControlFlow::Continue
        });
        let ctx = glib::MainContext::default();
        let start = Instant::now();
        let mut seen = 0;
        let mut previous = None;
        loop {
            if !ctx.iteration(false) {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(start.elapsed() < Duration::from_secs(5),
                "layout timed out after {seen} frames: offset {}, upper {}, page {}",
                adj.value(), adj.upper(), adj.page_size());
            if frames.get() == seen { continue; }
            seen = frames.get();
            let state = (adj.value(), adj.upper(), adj.page_size());
            if adj.page_size() > 0.0 && ready() {
                if previous == Some(state) { break; }
                previous = Some(state);
            } else {
                previous = None;
            }
        }
        tick.remove();
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn flexible_columns_fit_the_visible_pane() {
        init_list_test();
        let list = MessageList::new();
        for (key, column) in &list.columns {
            column.set_visible(!crate::OPTIONAL_COLUMNS.contains(key));
        }
        let mut message = row(1);
        message.subject = "A very long subject ".repeat(40);
        message.sender = "A very long name ".repeat(40);
        list.install(PreparedRows::build(vec![message], false, None, &HashMap::new()), &[]).discard();
        let pane = list.scroller();
        let win = gtk::Window::builder().child(&pane).default_width(1100).default_height(300).build();
        let subject = list.column("subject").unwrap();
        let from = list.column("from").unwrap();
        let mailbox = list.column("mailbox").unwrap();
        let adj = list.view.hadjustment().unwrap();
        // Column fitting runs on idle after GTK allocates the viewport.
        let settle = |ready: &dyn Fn() -> bool| {
            let ctx = glib::MainContext::default();
            let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                ctx.iteration(false);
                let total: i32 = list.columns.iter().filter(|(_, c)| c.is_visible()).map(|(_, c)| c.fixed_width()).sum();
                let width = list.view.width();
                if width > 0 && total == width && adj.page_size() > 0.0 && adj.upper() == adj.page_size() && ready() {
                    break;
                }
                assert!(std::time::Instant::now() < end,
                    "columns {total}, view {width}, adjustment {}/{}, subject {}, from {}",
                    adj.page_size(), adj.upper(), subject.fixed_width(), from.fixed_width());
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        };
        win.present();
        settle(&|| true);
        let wide = [subject.fixed_width(), from.fixed_width()];
        // Shrink the pane directly. Windows can ignore a change to the
        // default window size after the window has been presented.
        pane.set_margin_end(290);
        settle(&|| subject.fixed_width() < wide[0] && from.fixed_width() < wide[1]);
        let narrow = subject.fixed_width();
        mailbox.set_visible(false);
        settle(&|| subject.fixed_width() > narrow);
        mailbox.set_fixed_width(110);
        mailbox.set_visible(true);
        settle(&|| true);
        subject.set_fixed_width(170);
        settle(&|| subject.fixed_width() == 170);
        let other = from.fixed_width();
        from.set_visible(false);
        settle(&|| subject.fixed_width() == 170 + other);
        assert_eq!(list.preferred_width("subject", subject), 170);
        from.set_visible(true);
        settle(&|| subject.fixed_width() == 170 && from.fixed_width() == other);

        // Keep the divider at the last column while the header spans the
        // scrollbar. A non-overlay scrollbar guarantees a gutter on any theme.
        let scroll = pane.child().unwrap().downcast::<gtk::ScrolledWindow>().unwrap();
        scroll.set_overlay_scrolling(false);
        scroll.set_vscrollbar_policy(gtk::PolicyType::Always);
        wait_for_layout(&list.view, || list.view.width() < pane.width());
        settle(&|| true);
        let grip = pane.last_child().unwrap();
        let gutter = grip.prev_sibling().unwrap();
        assert!(!gutter.can_target());
        let cap = gutter.compute_bounds(&pane).unwrap();
        let header = list.view.first_child().unwrap().compute_bounds(&pane).unwrap();
        let divider = grip.compute_bounds(&pane).unwrap();
        assert_eq!(cap.y(), header.y());
        assert_eq!(cap.height(), header.height());
        assert_eq!(cap.x(), header.x() + header.width());
        assert_eq!(cap.x(), divider.x() + divider.width());
        assert_eq!(cap.x() + cap.width(), pane.width() as f32);
        win.close();
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn scroll_recycled_rows() {
        init_list_test();
        let list = MessageList::new();
        for (key, column) in &list.columns {
            column.set_visible(!crate::OPTIONAL_COLUMNS.contains(key));
        }
        list.tags.borrow_mut().push(("work".into(), "#3070cc".into(), "Work".into()));
        list.mailboxes.borrow_mut().insert(1, ("Example/INBOX".into(), "#118855".into()));
        let rows = (1..=4096).rev().map(|id| {
            let mut r = row(id);
            r.date = 1_800_000_000 + id * 60;
            r.subject = format!("Project {id} — schedule, budget & notes for the weekly meeting");
            r.sender = format!("Sender {}", id % 11);
            r.recipients = "Example <reader@example.org>".into();
            r.flags = if id % 5 == 0 { 0 } else { store::SEEN };
            if id % 13 == 0 { r.flags |= store::ANSWERED; }
            if id % 19 == 0 { r.flags |= store::FORWARDED; }
            if id % 7 == 0 { r.keywords = "work".into(); }
            r.attachment = id % 3 == 0;
            r
        }).collect();
        list.install(PreparedRows::build(rows, false, None, &HashMap::new()), &[]).discard();
        let scroll = gtk::ScrolledWindow::builder().child(&list.view).build();
        let window = gtk::Window::builder().child(&scroll).default_width(1120).default_height(500)
            .focusable(false).opacity(0.0).build();
        window.present();
        let ctx = glib::MainContext::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let adj = scroll.vadjustment();
        while adj.upper() < 4096.0 && std::time::Instant::now() < deadline {
            ctx.iteration(false);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(adj.upper() >= 4096.0);
        let step = adj.upper() / 4096.0 * 5.0;
        let start = std::time::Instant::now();
        for i in 1..=400 {
            adj.set_value(step * i as f64);
            scroll.allocate(scroll.width(), scroll.height(), -1, None);
        }
        eprintln!("400 scroll steps: {:?}", start.elapsed());
        assert!(adj.value() > adj.upper() * 0.4);
        window.close();
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn read_updates_preserve_scroll_selection_and_thread_scope() {
        init_list_test();
        fn label_with_text(widget: &gtk::Widget, text: &str) -> Option<gtk::Inscription> {
            if let Some(label) = widget.downcast_ref::<gtk::Inscription>() && label.text().as_deref() == Some(text) {
                return Some(label.clone());
            }
            let mut child = widget.first_child();
            while let Some(w) = child {
                if let Some(label) = label_with_text(&w, text) { return Some(label); }
                child = w.next_sibling();
            }
            None
        }
        let list = MessageList::new();
        let rows = (1..=300).rev().map(|id| {
            let mut r = row(id);
            r.subject = format!("Message {id}");
            r.message_id = Some(format!("id{id}"));
            if id == 201 { r.refs = "id101".into(); }
            r
        }).collect();
        list.install(PreparedRows::build(rows, true, None, &HashMap::new()), &[]).discard();
        let scroll = gtk::ScrolledWindow::builder().child(&list.view).build();
        let window = gtk::Window::builder().child(&scroll).default_width(600).default_height(320)
            .focusable(false).opacity(0.0).build();
        let adj = scroll.vadjustment();
        window.present();
        wait_for_layout(&list.view, || adj.upper() > adj.page_size());
        let pos = list.lines().line_of(201).unwrap();
        list.lines().set_open(pos, true);
        list.go_to(201);
        wait_for_layout(&list.view, || adj.value() > 0.0);
        // The newest message also appears as the last child in the expanded conversation.
        let child = (pos + 2) as u32;
        list.selection.select_item(child, true);
        assert_eq!(list.read_menu_action(), ("Mark Read", true));
        assert_eq!(list.selected_read_targets().len(), 1);
        let before = adj.value();
        assert!(before > 0.0);
        let label = label_with_text(list.view.upcast_ref(), "Message 201").unwrap();
        assert!(label.has_css_class("unread"));
        let unchanged = list.lines().item(child).unwrap();
        let mut newest = list.selected().unwrap();
        newest.flags |= store::SEEN;
        list.update(newest);
        wait_for_layout(&list.view, || !label.has_css_class("unread"));
        assert!(!label.has_css_class("unread"));
        assert_eq!(list.lines().item(child).unwrap(), unchanged);
        assert!(list.selection.is_selected(child));
        assert_eq!(adj.value(), before);

        let saved = list.save_view();
        let previous = list.lines();
        list.switch_view(None, false);
        assert_eq!(list.len(), 0);
        wait_for_layout(&list.view, || adj.value() == 0.0);
        list.switch_view(Some(saved), true);
        wait_for_layout(&list.view, || adj.value() == before);
        assert_eq!(list.lines(), previous);
        assert_eq!(list.lines().item(child).unwrap(), unchanged);
        assert!(list.selection.is_selected(child));
        assert_eq!(adj.value(), before);
        list.selection.select_item(pos as u32, true);
        assert_eq!(list.read_menu_action(), ("Mark Thread Read", true));
        for mut member in list.selected_read_targets() {
            member.flags |= store::SEEN;
            list.update(member);
        }
        assert_eq!(list.read_menu_action(), ("Mark Thread Unread", false));
        list.lines().set_open(pos, false);
        assert_eq!(list.selected_read_targets().len(), 2);
        assert!(list.selected_read_targets().iter().all(|r| r.flags & store::SEEN != 0));
        window.close();
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn paged_swaps_and_deltas_keep_live_rows() -> anyhow::Result<()> {
        init_list_test();
        for threaded in [true, false] {
            check_paged_swaps(threaded)?;
        }
        Ok(())
    }

    fn check_paged_swaps(threaded: bool) -> anyhow::Result<()> {
        use thurn_core::{Paths, store::{Store, parse_header, browse::Browse}};
        let dir = std::env::temp_dir().join(format!("thurn-swap-test-{}", std::process::id()));
        let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
        let mut writer = Store::open(&paths)?;
        let folder = writer.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
        let raw = b"Subject: Test\r\n\r\n";
        writer.insert_headers(folder, &(1..=1024).map(|uid| {
            parse_header(uid, raw, Some(uid as i64), 100, 0)
        }).collect::<Vec<_>>())?;
        let mut seq = writer.change_seq()?;
        let index = Browse::new(Store::open_browser(&paths)?, &[folder], threaded, None, &[])?;
        let list = MessageList::new();
        let opening = store::browse::OpeningCache::default().read(&writer, &[folder], false)?.rows;
        let headers = PreparedRows::build(opening.clone(), false, None, &HashMap::new());
        list.install(headers, &[]).discard();
        let scroll = gtk::ScrolledWindow::builder().child(&list.view).build();
        let win = gtk::Window::builder().child(&scroll).default_width(600).default_height(320)
            .focusable(false).opacity(0.0).build();
        let adj = scroll.vadjustment();
        win.present();
        wait_for_layout(&list.view, || adj.upper() > adj.page_size());
        let opening_height = adj.upper();
        let first = list.lines().item(0).unwrap();
        list.selection.select_item(2, true);
        let additions = Rc::new(RefCell::new(Vec::new()));
        let capture = additions.clone();
        let signal = list.lines().connect_items_changed(move |_, pos, removed, added| {
            capture.borrow_mut().push((pos, removed, added));
        });
        list.finish_opening(PreparedRows::paged(index, paths.clone(), &opening)?, &[1022]).discard();
        wait_for_layout(&list.view, || adj.upper() > opening_height);
        list.lines().disconnect(signal);
        assert_eq!(*additions.borrow(), [(100, 0, 924)]);
        assert_eq!(list.lines().item(0).unwrap(), first);
        assert_eq!(list.selected().unwrap().id, 1022);
        list.selection.select_all();
        let ids = list.selection_ids(false)?;
        assert_eq!(ids.len(), 1024);
        assert_eq!((ids[0], ids[1023]), (1024, 1));
        list.selection.unselect_all();
        // A distant GTK row is delivered immediately and filled in place.
        let placeholder = list.lines().item(640).unwrap();
        assert!(item_of(&placeholder).is_none());
        assert_eq!(list.lines().item(640).unwrap(), placeholder);
        wait_for_layout(&list.view, || item_of(&placeholder).is_some());
        assert_eq!(item_of(&placeholder).unwrap().row.id, 384);
        drop(placeholder);
        list.go_to(824);
        wait_for_layout(&list.view, || adj.value() > 0.0);
        let before = adj.value();
        assert!(before > 0.0);
        let live = list.lines().item(200).unwrap();
        let parked = list.save_view();
        list.switch_view(None, false);
        wait_for_layout(&list.view, || adj.value() == 0.0);
        writer.set_flag(824, store::SEEN, true)?;
        list.switch_view(Some(parked), true);
        seq = list.refresh_paged(seq)?.unwrap();
        wait_for_layout(&list.view, || adj.value() == before);
        assert_eq!(list.lines().item(200).unwrap(), live);
        assert_eq!(adj.value(), before);
        assert!(list.selected().unwrap().flags & store::SEEN != 0);
        assert_eq!(item_of(&live).unwrap().row.flags & store::SEEN, store::SEEN);

        let signals = Rc::new(RefCell::new(Vec::new()));
        let record = signals.clone();
        list.lines().connect_items_changed(move |_, at, removed, added| record.borrow_mut().push((at, removed, added)));
        // A new arrival moves this unfilled row before its worker starts.
        let shifted = list.lines().item(896).unwrap();
        assert!(item_of(&shifted).is_none());
        writer.insert_headers(folder, &[parse_header(1025, raw, Some(1025), 100, 0)])?;
        seq = list.refresh_paged(seq)?.unwrap();
        wait_for_layout(&list.view, || item_of(&shifted).is_some() && adj.value() > 0.0);
        assert_eq!(list.selected().unwrap().id, 824);
        assert_eq!(list.lines().item(897).unwrap(), shifted);
        assert_eq!(item_of(&shifted).unwrap().row.id, 128);
        assert_eq!(list.lines().item(201).unwrap(), live);
        assert!(adj.value() > 0.0);
        assert!(list.apply(vec![], &[1025], true));
        writer.discard(1025)?;
        assert!(list.refresh_paged(seq)?.is_some());
        wait_for_layout(&list.view, || list.total() == 1024);
        assert_eq!(list.selected().unwrap().id, 824);
        assert_eq!(list.lines().item(200).unwrap(), live);
        assert_eq!(list.total(), 1024);
        assert_eq!(*signals.borrow(), [(0,0,1), (0,1,0)]);
        if !threaded {
            // The worker rejected the move without writing to the change log.
            assert!(list.apply(vec![], &[1024], false));
            assert_eq!(list.total(), 1023);
            assert!(list.unhide(&[1024]));
            assert_eq!(list.total(), 1024);
            assert_eq!(list.selected().unwrap().id, 824);
            assert_eq!(list.lines().item(200).unwrap(), live);
            assert_eq!(&signals.borrow()[2..], [(0,1,0), (0,0,1)]);
        }
        if threaded {
            // A reply near the top folds into the first row. A new message
            // arrives after the opening rows were read. Keep the row below
            // both changes and open the folded selection.
            let other = writer.upsert_folder("a", "Threaded", None, None, true)?;
            let mut rows: Vec<_> = (1..=150).map(|uid| {
                parse_header(uid, raw, Some(uid as i64), 100, 0)
            }).collect();
            rows[39].message_id = Some("far".into());
            rows[148].message_id = Some("older".into());
            rows[149].message_id = Some("newer".into());
            rows[149].refs = "older".into();
            writer.insert_headers(other, &rows)?;
            let sample = store::browse::OpeningCache::default().read(&writer, &[other], false)?.rows;
            let selected = sample[1].id;
            let below = sample[4].id;
            list.install(PreparedRows::build(sample, false, None, &HashMap::new()), &[]).discard();
            let retained = list.lines().item(4).unwrap();
            list.selection.select_item(1, true);
            writer.insert_headers(other, &[parse_header(151, raw, Some(151), 100, 0)])?;
            let index = Browse::new(Store::open_browser(&paths)?, &[other], true, None, &[])?;
            assert_eq!(index.roots, 150);
            drop(index);
            let index = Browse::new(Store::open_browser(&paths)?, &[other], true, None, &[])?;
            assert!(index.uses_shared_order());
            let seq = index.snapshot().0;
            list.finish_opening(PreparedRows::paged(index, paths.clone(), &[])?, &[selected]).discard();
            wait_for_layout(&list.view, || list.selected().is_some_and(|row| row.id == selected));
            assert_eq!(list.selected().unwrap().id, selected);
            assert_eq!(list.lines().item(6).unwrap(), retained);
            assert_eq!(item_of(&retained).unwrap().row.id, below);

            // Regroup the open conversation in the published order while the
            // reader is scrolled down. Only its summary and children change.
            let distant = list.lines().line(90).unwrap().row.id;
            list.go_to(distant);
            wait_for_layout(&list.view, || adj.value() > 0.0);
            let before = adj.value();
            assert!(before > 0.0);
            let height = adj.upper() / list.len() as f64;
            signals.borrow_mut().clear();
            let mut reply = parse_header(152, raw, Some(152), 100, 0);
            reply.refs = "older newer".into();
            // Message 151 still precedes the thread until the patch commits.
            let thread = list.lines().line(1).unwrap();
            assert!(thread.open);
            writer.insert_headers(other, &[reply])?;
            writer.transaction(|_| {
                let err = list.refresh_paged(seq).expect_err("active writer");
                assert!(store::browse::thread_patch_retry(&err, 0).is_some());
                wait_for_layout(&list.view, || adj.value() == before);
                assert!(signals.borrow().is_empty());
                assert_eq!(list.selected().unwrap().id, distant);
                let retained_thread = list.lines().line(1).unwrap();
                assert_eq!(retained_thread.row.id, thread.row.id);
                assert!(retained_thread.open);
                assert_eq!(adj.value(), before);
                Ok(())
            })?;
            let seq = list.refresh_paged(seq)?.expect("live shared order");
            wait_for_layout(&list.view, || (adj.value() - before - height).abs() < 2.0);
            assert!(list.uses_shared_order());
            assert_eq!(*signals.borrow(), [(0, 4, 5)]);
            assert!(list.lines().line(0).unwrap().open);
            assert_eq!(list.selected().unwrap().id, distant);
            assert_eq!(list.lines().item(7).unwrap(), retained);
            assert!((adj.value() - before - height).abs() < 2.0, "{before} + {height} vs {}", adj.value());

            // The selected reply is inside the replaced range this time.
            list.go_to(selected);
            wait_for_layout(&list.view, || adj.value() < before);
            let mut reply = parse_header(153, raw, Some(153), 100, 0);
            reply.refs = "older".into();
            writer.insert_headers(other, &[reply])?;
            let seq = list.refresh_paged(seq)?.unwrap();
            wait_for_layout(&list.view, || list.selected().is_some_and(|row| row.id == selected));
            assert_eq!(list.selected().unwrap().id, selected);
            assert!(list.lines().line(0).unwrap().open);
            assert_eq!(list.lines().line(0).unwrap().count, 4);

            list.go_to(distant);
            wait_for_layout(&list.view, || adj.value() > 0.0);
            writer.discard(list.lines().line(0).unwrap().row.id)?;
            let seq = list.refresh_paged(seq)?.unwrap();
            wait_for_layout(&list.view, || list.selected().is_some_and(|row| row.id == distant));
            assert!(list.lines().line(0).unwrap().open);
            assert_eq!(list.lines().line(0).unwrap().count, 3);
            let before = adj.value();
            let mut reply = parse_header(154, raw, Some(154), 100, 0);
            reply.refs = "far".into();
            writer.insert_headers(other, &[reply])?;
            assert!(list.refresh_paged(seq)?.is_some());
            wait_for_layout(&list.view, || (adj.value() - before - height).abs() < 2.0);
            assert_eq!(list.selected().unwrap().id, distant);
            assert!(list.lines().line(1).unwrap().open);
            assert!((adj.value() - before - height).abs() < 2.0, "{before} + {height} vs {}", adj.value());
        }
        // Detach the paged model before deleting its SQLite files. GTK can
        // keep the view alive after close, and Windows locks open files.
        list.switch_view(None, false);
        win.close();
        scroll.set_child(gtk::Widget::NONE);
        drop((writer, list, win, scroll));
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn expanding_an_open_thread_skips_its_child_with_the_same_id() {
        let model = model::RowModel::new();
        let root = Item::new(row(2), 0);
        let replies = vec![Item::new(row(1), 1), Item::new(row(2), 1)];
        model.set_all(vec![root], HashMap::from([(2, replies)]), None);
        model.set_open(0, true);
        for pos in (0..model.len()).rev() {
            model.set_open(pos, true);
        }
        assert_eq!(model.len(), 3);
        model.set_open(0, false);
        assert_eq!(model.len(), 1);
    }
}

#[derive(Default)]
pub(super) struct PreparedRows {
    page: Option<Paged>,
    roots: Vec<Item>,
    kids: HashMap<i64, Vec<Item>>,
}

impl PreparedRows {
    pub(super) fn paged(index: Browse, paths: thurn_core::Paths, known: &[Row]) -> anyhow::Result<Self> {
        let mut page = Paged::new(index);
        page.prepare(paths, known)?;
        Ok(Self { page: Some(page), ..Default::default() })
    }

    pub(super) fn discard(self) {
        if self.page.is_some() || self.roots.len() > 128 {
            std::thread::spawn(move || drop(self));
        }
    }
    pub(super) fn build(rows: Vec<Row>, threaded: bool, sort: Option<(SortKey, bool)>, names: &HashMap<i64, (String, String)>) -> Self {
        let mut kids: HashMap<i64, Vec<Item>> = HashMap::new();
        let mut roots = Vec::with_capacity(rows.len());
        if threaded {
            // Input is newest first, so the first member sets each thread's position.
            let lines = thurn_core::threads::build(&rows);
            let mut rows: Vec<Option<Row>> = rows.into_iter().map(Some).collect();
            let mut i = 0;
            while i < lines.len() {
                let start = i;
                while i < lines.len() && lines[i].thread == lines[start].thread {
                    i += 1;
                }
                let group = &lines[start..i];
                if group.len() == 1 {
                    if let Some(only) = rows[group[0].row].take() {
                        roots.push(Item::new(only, 0));
                    }
                    continue;
                }
                // Expanded threads repeat the summary message in chronological conversation order.
                let list: Vec<Item> = group.iter().filter_map(|l| Some(Item::new(rows[l.row].take()?, l.depth + 1))).collect();
                let Some(newest) = list.iter().max_by_key(|k| (k.row.date, k.row.id)).map(|k| k.row.clone()) else { continue };
                let mut root = Item::new(newest, 0);
                summarize(&mut root, &list);
                kids.insert(root.row.id, list);
                roots.push(root);
            }
        } else {
            roots = rows.into_iter().map(|r| Item::new(r, 0)).collect();
        }
        if let Some((key, asc)) = sort
            && (key != SortKey::Date || asc)
        {
            roots.sort_by(|a, b| {
                let o = compare(key, a, b, names);
                if asc { o } else { o.reverse() }
            });
        }
        Self { roots, kids, page: None }
    }
}

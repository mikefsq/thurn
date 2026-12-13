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
    let (li, ctx, w2) = (li.downgrade(), ctx.clone(), w.clone().upcast::<gtk::Widget>());
    click.connect_pressed(move |_, _, x, y| {
        let (Some(li), Some(f)) = (li.upgrade(), ctx.borrow().clone()) else { return };
        f(li.position(), &w2, x, y);
    });
    w.add_controller(click);
}

pub struct MessageList {
    pub view: gtk::ColumnView,
    pub context: ContextFn,
    pub drag: DragFn,
    pub selection: gtk::MultiSelection,
    /// Store visible rows as plain data and create GTK objects only when requested.
    lines: model::RowModel,
    /// The column sorted by, and ascending.
    sort: Rc<std::cell::Cell<Option<(SortKey, bool)>>>,
    /// (key, column) in display order.
    pub columns: Vec<(&'static str, gtk::ColumnViewColumn)>,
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

/// The tags a line has, in the configured order: (index, color).
fn tags_of(item: &Item, tags: &[(String, String, String)]) -> Vec<(usize, String)> {
    let mine: Vec<&str> = item.row.keywords.split_whitespace().collect();
    tags.iter().enumerate().filter(|(_, (k, _, _))| mine.contains(&k.as_str())).map(|(i, (_, c, _))| (i, c.clone())).collect()
}

mod row_object;
use row_object::{RowObject, bind_cell};
mod paged;
use paged::Paged;
use thurn_core::store::browse::{Browse, SortKey};

fn sort_key(key: &str) -> Option<SortKey> {
    Some(match key {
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
    use super::{Item, Paged, PreparedRows, RowObject};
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

        impl ObjectImpl for RowModel {}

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
                    let obj = RowObject::new(page.line(position as usize));
                    page.read_ahead(position as usize);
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

fn item_of(obj: &glib::Object) -> Option<Item> {
    obj.downcast_ref::<RowObject>()?.item()
}

/// Show the time for today's mail, the day and time within the current year, and the date
/// otherwise.
pub fn short_date(ts: i64) -> String {
    use chrono::{Datelike, Local, TimeZone};
    let Some(t) = Local.timestamp_opt(ts, 0).single() else { return String::new() };
    let now = Local::now();
    if t.date_naive() == now.date_naive() {
        t.format("%H:%M").to_string()
    } else if t.year() == now.year() {
        t.format("%b %d  %H:%M").to_string()
    } else {
        t.format("%Y-%m-%d").to_string()
    }
}

const CLASSES: [&str; 6] = ["unread", "warn", "bad", "newsender", "flagged", "dim"];

fn set_classes(l: &gtk::Label, want: &[&str]) {
    for c in CLASSES {
        if want.contains(&c) {
            l.add_css_class(c);
        } else {
            l.remove_css_class(c);
        }
    }
}

fn unread_classes(i: &Item) -> Vec<&'static str> {
    let mut v = vec![];
    let folded_unread = i.count > 1 && i.thread_unread;
    if i.row.flags & store::SEEN == 0 || folded_unread {
        v.push("unread");
    }
    if i.row.flags & store::FLAGGED != 0 {
        v.push("flagged");
    }
    v
}

/// A label cell; `text` and `classes` decide what it shows for an item.
fn label_column(
    ctx: &ContextFn,
    title: &str,
    xalign: f32,
    text: impl Fn(&Item) -> String + 'static,
    classes: impl Fn(&Item) -> Vec<&'static str> + 'static,
) -> gtk::ColumnViewColumn {
    let factory = gtk::SignalListItemFactory::new();
    let ctx = ctx.clone();
    factory.connect_setup(move |_, li| {
        let li = li.downcast_ref::<gtk::ListItem>().unwrap();
        let l = gtk::Label::builder().xalign(xalign).ellipsize(gtk::pango::EllipsizeMode::End).build();
        with_context(&l, li, &ctx);
        li.set_child(Some(&l));
    });
    bind_cell(&factory, move |li| {
        let (Some(obj), Some(l)) = (li.item(), li.child().and_downcast::<gtk::Label>()) else { return };
        let Some(i) = item_of(&obj) else {
            l.set_text("");
            return;
        };
        l.set_text(&text(&i));
        set_classes(&l, &classes(&i));
    });
    gtk::ColumnViewColumn::new(Some(title), Some(factory))
}

fn status_column(ctx: &ContextFn) -> gtk::ColumnViewColumn {
    use thurn_core::compose::SentAction;
    let factory = gtk::SignalListItemFactory::new();
    let ctx = ctx.clone();
    factory.connect_setup(move |_, li| {
        let li = li.downcast_ref::<gtk::ListItem>().unwrap();
        let cell = gtk::Box::new(gtk::Orientation::Horizontal, 1);
        cell.set_halign(gtk::Align::Center);
        with_context(&cell, li, &ctx);
        cell.append(&gtk::Label::new(None));
        for (action, glyph, tip) in [(SentAction::Reply, "↩", "Show sent replies"), (SentAction::Forward, "↪", "Show sent forwards")] {
            let button = gtk::Button::builder().label(glyph).tooltip_text(tip).css_classes(["flat", "sent-arrow"]).build();
            button.update_property(&[gtk::accessible::Property::Label(tip)]);
            let item = li.downgrade();
            button.connect_clicked(move |b| {
                let Some(i) = item.upgrade().and_then(|li| li.item()).and_then(|o| item_of(&o)) else { return };
                if let Some(gui) = crate::GUI.with(|g| g.borrow().clone()) {
                    gui.show_sent_copies(i.row.id, action, b);
                }
            });
            cell.append(&button);
        }
        li.set_child(Some(&cell));
    });
    bind_cell(&factory, |li| {
        let cell = li.child().unwrap();
        let status = cell.first_child().unwrap().downcast::<gtk::Label>().unwrap();
        let reply = status.next_sibling().unwrap();
        let forward = reply.next_sibling().unwrap();
        let item = li.item().and_then(|o| item_of(&o));
        let row = item.as_ref().map(|i| &i.row);
        for (button, action, flag) in [(&reply, SentAction::Reply, store::ANSWERED), (&forward, SentAction::Forward, store::FORWARDED)] {
            let linked = row.is_some_and(|r| r.sent_actions & action as u8 != 0);
            let marked = row.is_some_and(|r| r.flags & flag != 0 || (action == SentAction::Forward
                && r.keywords.split_whitespace().any(|k| k.eq_ignore_ascii_case("$forwarded"))));
            button.set_visible(linked || marked);
            button.set_tooltip_text(Some(match (action, linked) {
                (SentAction::Reply, true) => "Show sent replies",
                (SentAction::Reply, false) => "Replied · sent copy unavailable",
                (SentAction::Forward, true) => "Show sent forwards",
                (SentAction::Forward, false) => "Forwarded · sent copy unavailable",
            }));
        }
        let flags = row.map_or(0, |r| r.flags);
        let glyph = if row.is_none() { "" } else if flags & store::FLAGGED != 0 { "⚑" }
            else if flags & store::SEEN == 0 { "●" } else if reply.is_visible() || forward.is_visible() { "" } else { "·" };
        status.set_text(glyph);
        status.set_visible(!glyph.is_empty());
        set_classes(&status, if flags & store::FLAGGED != 0 { &["flagged"] } else { &["dim"] });
    });
    gtk::ColumnViewColumn::new(Some("●"), Some(factory))
}

fn sorter(key: impl Fn(&Item, &Item) -> std::cmp::Ordering + 'static) -> gtk::CustomSorter {
    gtk::CustomSorter::new(move |a, b| match (item_of(a), item_of(b)) {
        (Some(a), Some(b)) => key(&a, &b).into(),
        _ => gtk::Ordering::Equal,
    })
}

impl MessageList {
    pub fn new() -> Self {
        let mailboxes: Rc<RefCell<HashMap<i64, (String, String)>>> = Default::default();
        let ctx: ContextFn = Default::default();
        let attach = label_column(&ctx, "📎", 0.5, |i| if i.row.attachment { "📎".into() } else { String::new() }, |_| vec!["dim"]);
        attach.set_sorter(Some(&sorter(|a, b| a.row.attachment.cmp(&b.row.attachment))));

        let lines = model::RowModel::new();
        let tags: Tags = Default::default();
        let tags2 = tags.clone();
        let factory = gtk::SignalListItemFactory::new();
        let c2 = ctx.clone();
        let m2 = lines.clone();
        factory.connect_setup(move |_, li| {
            let li = li.downcast_ref::<gtk::ListItem>().unwrap();
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 2);
            let arrow = gtk::Label::builder().width_chars(2).css_classes(["thread-arrow"]).build();
            let click = gtk::GestureClick::new();
            let (m, a) = (m2.clone(), arrow.clone());
            click.connect_pressed(move |g, _, _, _| {
                if let Ok(id) = a.widget_name().parse::<i64>() {
                    g.set_state(gtk::EventSequenceState::Claimed);  // Expanding a thread should preserve the current message selection.
                    m.toggle(id);
                }
            });
            arrow.add_controller(click);
            row.append(&arrow);
            row.append(&gtk::Label::builder().xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).build());
            with_context(&row, li, &c2);
            li.set_child(Some(&row));
        });
        bind_cell(&factory, move |li| {
            let (Some(obj), Some(row)) = (li.item(), li.child().and_downcast::<gtk::Box>()) else { return };
            let arrow = row.first_child().and_downcast::<gtk::Label>().unwrap();
            let l = arrow.next_sibling().and_downcast::<gtk::Label>().unwrap();
            let Some(i) = item_of(&obj) else {
                arrow.set_text("");
                arrow.set_widget_name("");
                l.set_text("");
                return;
            };
            let thread = i.depth == 0 && i.count > 1;
            arrow.set_text(if !thread { "" } else if i.open { "▾" } else { "▸" });
            arrow.set_widget_name(&if thread { i.row.id.to_string() } else { String::new() });
            arrow.set_margin_start(if i.depth > 0 { 14 + 10 * (i.depth.min(6) as i32 - 1) } else { 0 });
            let count = if i.count > 1 { format!("  ({})", i.count) } else { String::new() };
            let t = tags_of(&i, &tags2.borrow());
            let subject = format!("{}{count}", i.row.display_subject());
            match t.first() {
                None => l.set_text(&subject),
                Some((_, first)) => {
                    let esc = glib::markup_escape_text(&subject);
                    let dots: String = t.iter().map(|(_, c)| format!("<span foreground=\"{c}\">●</span>")).collect();
                    l.set_markup(&format!("<span foreground=\"{first}\">{esc}</span>  {dots}"));
                }
            }
            set_classes(&l, &unread_classes(&i));
        });
        let subject = gtk::ColumnViewColumn::new(Some("Subject"), Some(factory));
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
                    return format!("→ {}", names_only(&r.recipients));
                }
                if r.check >= 2 {
                    format!("⚠ {}", r.sender)
                } else if r.new_sender {
                    format!("✱ {}", r.sender)
                } else {
                    r.sender.clone()
                }
            },
            |i| {
                let mut v = unread_classes(i);
                v.push(match (i.row.check, i.row.new_sender) {
                    (3, _) => "bad",
                    (2, _) => "warn",
                    (_, true) => "newsender",
                    _ => "",
                });
                v
            },
        );
        from.set_sorter(Some(&sorter(|a, b| a.row.sender.to_lowercase().cmp(&b.row.sender.to_lowercase()))));
        let to = label_column(&ctx, "Recipients", 0.0, |i| names_only(&i.row.recipients), unread_classes);
        to.set_sorter(Some(&sorter(|a, b| a.row.recipients.to_lowercase().cmp(&b.row.recipients.to_lowercase()))));
        let size = label_column(&ctx, "Size", 1.0, |i| human_size(i.row.size), |_| vec!["dim"]);
        size.set_sorter(Some(&sorter(|a, b| a.row.size.cmp(&b.row.size))));
        let tag_names = tags.clone();
        let tagcol = label_column(
            &ctx,
            "Tags",
            0.0,
            move |i| {
                let mine: Vec<&str> = i.row.keywords.split_whitespace().collect();
                tag_names.borrow().iter().filter(|(k, _, _)| mine.contains(&k.as_str())).map(|(_, _, n)| n.clone()).collect::<Vec<_>>().join(", ")
            },
            |_| vec![],
        );
        tagcol.set_sorter(Some(&sorter(|a, b| a.row.keywords.cmp(&b.row.keywords))));
        let acct_names = mailboxes.clone();
        let account = label_column(
            &ctx,
            "Account",
            0.0,
            move |i| acct_names.borrow().get(&i.row.folder_id).map(|(n, _)| n.split('/').next().unwrap_or("").to_string()).unwrap_or_default(),
            |_| vec!["dim"],
        );
        account.set_sorter(Some(&sorter(|a, b| a.row.folder_id.cmp(&b.row.folder_id))));
        let date = label_column(&ctx, "Date", 1.0, |i| short_date(i.date), unread_classes);
        date.set_sorter(Some(&sorter(|a, b| a.date.cmp(&b.date).then(a.row.id.cmp(&b.row.id)))));

        let names = mailboxes.clone();
        let names2 = mailboxes.clone();
        let factory = gtk::SignalListItemFactory::new();
        let c3 = ctx.clone();
        factory.connect_setup(move |_, li| {
            let li = li.downcast_ref::<gtk::ListItem>().unwrap();
            let l = gtk::Label::builder().xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).build();
            with_context(&l, li, &c3);
            li.set_child(Some(&l));
        });
        bind_cell(&factory, move |li| {
            let (Some(obj), Some(l)) = (li.item(), li.child().and_downcast::<gtk::Label>()) else { return };
            let Some(i) = item_of(&obj) else {
                l.set_text("");
                return;
            };
            match names.borrow().get(&i.row.folder_id) {
                Some((name, color)) => {
                    l.set_markup(&format!("<span foreground=\"{color}\">●</span> {}", glib::markup_escape_text(name)))
                }
                None => l.set_text(""),
            }
        });
        let mailbox = gtk::ColumnViewColumn::new(Some("Mailbox"), Some(factory));
        mailbox.set_sorter(Some(&sorter(move |a, b| {
            let n = names2.borrow();
            n.get(&a.row.folder_id).map(|x| &x.0).cmp(&n.get(&b.row.folder_id).map(|x| &x.0))
        })));

        let columns = vec![
            ("attach", attach),
            ("subject", subject),
            ("status", status),
            ("from", from),
            ("to", to),
            ("date", date),
            ("size", size),
            ("tags", tagcol),
            ("account", account),
            ("mailbox", mailbox),
        ];
        let view = gtk::ColumnView::new(None::<gtk::MultiSelection>);
        view.set_show_column_separators(true);
        view.set_reorderable(true);
        for (key, c) in &columns {
            c.set_resizable(true);
            c.set_fixed_width(match *key {
                "attach" => 34,
                "subject" => 420,
                "status" => 76,
                "from" => 240,
                "to" => 200,
                "date" => 130,
                "size" => 70,
                "tags" => 120,
                "account" => 110,
                _ => 140,
            });
            view.append_column(c);
        }
        // Stretch the final column so dragging a divider moves the edge under the pointer.
        let fill = {
            let view = view.clone();
            move || {
                let cols = view.columns();
                let all: Vec<gtk::ColumnViewColumn> = (0..cols.n_items()).filter_map(|i| cols.item(i).and_downcast()).collect();
                let last = all.iter().rposition(|c| c.is_visible());
                for (i, c) in all.iter().enumerate() {
                    c.set_expand(Some(i) == last);
                }
            }
        };
        fill();
        let f2 = fill.clone();
        view.columns().connect_items_changed(move |_, _, _, _| f2());
        for (_, c) in &columns {
            let f3 = fill.clone();
            c.connect_visible_notify(move |_| f3());
        }

        // Build thread rows on demand. GTK sorting and tree models would materialize the entire
        // folder.
        let selection = gtk::MultiSelection::new(Some(lines.clone()));
        view.set_model(Some(&selection));
        view.add_css_class("messages");
        let drag: DragFn = Default::default();
        DRAG.with(|d| *d.borrow_mut() = Some(drag.clone()));
        let list = Self { view, context: ctx, drag, selection, lines, sort: Default::default(), columns, mailboxes, tags, sent_folders };
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let (m, sel) = (list.lines.clone(), list.selection.clone());
        keys.connect_key_pressed(move |_, k, _, mods| {
            if !mods.is_empty() && mods != gtk::gdk::ModifierType::SHIFT_MASK {
                return glib::Propagation::Proceed;
            }
            let Some((_, p)) = gtk::BitsetIter::init_first(&sel.selection()) else { return glib::Propagation::Proceed };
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
        let keep: Vec<i64> = self.selected_all().iter().map(|r| r.id).collect();
        self.sort_roots();
        self.select_ids(&keep);
    }

    fn sort_roots(&self) {
        let names = self.mailboxes.borrow();
        let sort = self.sort.get();
        self.lines.reorder(|v| match sort {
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
        let lines = self.lines.lines();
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

    pub(super) fn install(&self, rows: PreparedRows, keep: &[i64]) -> PreparedRows {
        // Searches are re-evaluated against SQLite. A flag change often leaves the
        // exact same result set, so keep the live GTK rows and scroll adjustment.
        if rows.page.is_none() && rows.kids.is_empty() && !self.is_paged() && self.lines.kids().is_empty() {
            let old = self.lines.lines();
            if old.len() == rows.roots.len() && old.iter().zip(&rows.roots).all(|(a, b)| a.row.id == b.row.id) {
                let changed: Vec<_> = old.iter().zip(rows.roots).enumerate()
                    .filter_map(|(pos, (a, b))| (a != &b).then_some((pos, b))).collect();
                drop(old);
                for (pos, item) in changed { self.lines.replace(pos, item); }
                return PreparedRows::default();
            }
        }
        let mut page = rows.page;
        if let Some(next) = page.as_mut()
            && let Some(previous) = self.lines.paged().as_ref()
        {
            next.restore_open(previous);
        }
        // The opening list can already be scrolled when the full index arrives.
        let anchor = self.view.vadjustment()
            .filter(|a| a.value() > 0.0 && a.upper() > 0.0)
            .and_then(|a| self.lines.line((a.value() / a.upper() * self.len() as f64) as usize))
            .map(|item| item.row.id);
        let old = self.lines.set_all(rows.roots, rows.kids, page);
        self.select_ids(keep);
        if let Some(pos) = anchor.and_then(|id| match self.lines.place(id)? {
            model::Place::Reply(root, _, None) => self.lines.line_of(root).map(|p| p as u32),
            _ => self.line_for(id, false),
        }) {
            self.view.scroll_to(pos, None, gtk::ListScrollFlags::empty(), None);
        }
        old
    }

    /// The line a message is on now (its thread opened if `open`).
    fn line_for(&self, id: i64, open: bool) -> Option<u32> {
        match self.lines.place(id)? {
            model::Place::Root(p) => Some(p as u32),
            model::Place::Reply(_, _, Some(p)) => Some(p as u32),
            model::Place::Reply(root, idx, None) => {
                if !open {
                    return None;
                }
                let rp = self.lines.line_of(root)?;
                self.lines.set_open(rp, true);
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
        let Some(p) = self.lines.line_of(root) else { return };
        let Some(mut item) = self.lines.line(p) else { return };
        if let Some(r) = row {
            item.row = r;
        }
        let kids = self.lines.kids().get(&root).cloned().unwrap_or_default();
        if kids.is_empty() {
            item.count = 1;
            item.date = item.row.date;
            item.thread_unread = false;
            item.open = false;
        } else {
            summarize(&mut item, &kids);
        }
        self.lines.replace(p, item);
    }

    /// Update or remove a reply and its visible row if the thread is expanded.
    fn set_reply(&self, root: i64, idx: usize, row: Option<Row>) {
        let line = match self.lines.place(root) {
            Some(model::Place::Root(p)) if self.lines.line(p).is_some_and(|i| i.open) => Some(p + 1 + idx),
            _ => None,
        };
        let changed = {
            let mut kids = self.lines.kids_mut();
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
                Some(it) => self.lines.replace(l, it),
                None => self.lines.remove(l),
            }
        }
    }

    /// Apply changed and removed rows in place. Return false when a thread changes shape and the
    /// caller must reload.
    pub fn apply(&self, rows: Vec<Row>, gone: &[i64], threaded: bool) -> bool {
        if self.is_paged() {
            if gone.iter().any(|&id| self.contains_id(id)) { return false; }
            {
                let pages = self.lines.paged();
                let page = pages.as_ref().unwrap();
                let sort = self.sort.get().map(|(key, _)| key);
                if !rows.iter().all(|r| page.cached_row(r.id).is_some_and(|old| {
                    old.date == r.date && old.message_id == r.message_id && old.refs == r.refs && old.folder_id == r.folder_id
                        && match sort {
                            Some(SortKey::Status | SortKey::Tags) => false,
                            Some(SortKey::Subject) => old.subject == r.subject,
                            Some(SortKey::From) => old.sender == r.sender,
                            Some(SortKey::To) => old.recipients == r.recipients,
                            Some(SortKey::Attach) => old.attachment == r.attachment,
                            Some(SortKey::Size) => old.size == r.size,
                            _ => true,
                        }
                })) { return false; }
            }
            for row in rows { self.update(row); }
            return true;
        }
        let in_thread = |id: i64| self.lines.kids().values().any(|v| v.iter().any(|k| k.row.id == id));
        let mut new = vec![];
        for row in rows {
            if self.lines.place(row.id).is_none() {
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
            if let Some(model::Place::Root(p)) = self.lines.place(id) {
                self.lines.remove(p);
            }
        }
        if new.is_empty() {
            return true;
        }
        if !threaded {
            for row in new {
                let item = Item::new(row, 0);
                let p = self.sorted_position(&item);
                self.lines.insert(p, item);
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
            for it in self.lines.lines().iter().filter(|i| i.depth == 0) {
                index(it.row.id, it);
            }
            for (root, v) in self.lines.kids().iter() {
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
                    self.lines.insert(p, item);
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

    pub(super) fn is_paged(&self) -> bool {
        self.lines.paged().is_some()
    }
    pub(super) fn contains_id(&self, id: i64) -> bool {
        self.lines.place(id).is_some()
    }
    pub(super) fn all_ids(&self) -> Vec<i64> {
        if let Some(p) = self.lines.paged().as_ref() {
            return p.index.message_ids().unwrap_or_default();
        }
        self.ordered().into_iter().map(|r| r.id).collect()
    }
    pub(super) fn paged_neighbor(&self, id: Option<i64>, forward: bool, unread: bool, thread: bool) -> Option<Option<i64>> {
        self.lines.paged().as_ref().map(|p| p.index.neighbor(id, forward, unread, thread).ok().flatten())
    }

    /// Every message in list order, including those in folded threads.
    pub fn ordered(&self) -> Vec<Row> {
        let kids = self.lines.kids();
        let mut out = Vec::with_capacity(self.total());
        // Include the newest message inside the thread as well as in its summary.
        for it in self.lines.lines().iter().filter(|i| i.depth == 0) {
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
                if let Some(item) = self.lines.line(pos as usize) { out.push(item); }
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
        let items = self.selected_items();
        let read = items.iter().any(|i| i.row.flags & store::SEEN == 0 || i.thread_unread);
        let thread = items.iter().any(|i| i.count > 1);
        let label = match (thread, items.len(), read) {
            (true, 1, true) => "Mark Thread Read",
            (true, 1, false) => "Mark Thread Unread",
            (_, 1, true) => "Mark Read",
            (_, 1, false) => "Mark Unread",
            (_, _, true) => "Mark Selection Read",
            (_, _, false) => "Mark Selection Unread",
        };
        (label, read)
    }

    pub fn selected_read_targets(&self) -> Vec<Row> {
        let mut seen = HashSet::new();
        self.selected_items().into_iter().flat_map(|item| {
            if item.count > 1 { self.thread_of(item.row.id) } else { vec![item.row] }
        }).filter(|r| seen.insert(r.id)).collect()
    }

    /// Return a message only for a single-row selection.
    pub fn selected(&self) -> Option<Row> {
        let set = self.selection.selection();
        if set.size() == 1 {
            return self.lines.line(set.minimum() as usize).map(|i| i.row);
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
            return (p..self.lines.len()).chain((0..p).rev()).filter_map(|i| self.lines.line(i)).map(|i| i.row.id).find(|id| !gone.contains(id));
        }
        let lines = self.lines.lines();
        let pos = (self.first_selected_pos()? as usize).min(lines.len());
        lines[pos..].iter().chain(lines[..pos].iter().rev()).map(|item| item.row.id).find(|id| !gone.contains(id))
    }

    /// Messages in the list, in folded threads too.
    pub fn total(&self) -> usize {
        if let Some(p) = self.lines.paged().as_ref() {
            return p.index.messages;
        }
        let kids = self.lines.kids();
        let alone = self.lines.lines().iter().filter(|i| i.depth == 0 && !kids.contains_key(&i.row.id)).count();
        alone + kids.values().map(Vec::len).sum::<usize>()
    }

    /// Lines showing (open threads' replies included).
    pub fn len(&self) -> u32 {
        self.lines.len() as u32
    }

    /// Expand or collapse all threads in the current view.
    pub fn set_all_open(&self, open: bool) {
        if self.lines.expand_paged(open) {
            return;
        }
        for pos in (0..self.lines.len()).rev() {
            self.lines.set_open(pos, open);
        }
    }

    pub fn thread_of(&self, id: i64) -> Vec<Row> {
        if let Some(p) = self.lines.paged().as_ref() {
            return p.thread(id);
        }
        let root = match self.lines.place(id) {
            Some(model::Place::Root(_)) => id,
            Some(model::Place::Reply(r, _, _)) => r,
            None => return vec![],
        };
        let mut out: Vec<Row> = match self.lines.kids().get(&root) {
            Some(k) => k.iter().map(|i| i.row.clone()).collect(),
            None => self.lines.line_of(root).and_then(|p| self.lines.line(p)).map(|i| vec![i.row]).unwrap_or_default(),
        };
        out.sort_by_key(|r| (r.date, r.id));
        out
    }

    /// Update both appearances of a thread's newest message when its summary and reply are
    /// visible.
    pub fn update(&self, row: Row) {
        if self.lines.update_paged(&row) { return; }
        let id = row.id;
        let spot = self.lines.kids().iter().find_map(|(root, kids)|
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
        if let Some(p) = self.lines.line_of(id) {
            return self.lines.line(p).map(|i| i.row);
        }
        self.lines.kids().values().flat_map(|v| v.iter()).find(|k| k.row.id == id).map(|k| k.row.clone())
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: i64) -> Row {
        Row {
            id,
            folder_id: 1,
            date: id,
            sender: String::new(),
            subject: String::new(),
            flags: 0,
            draft_schedule: None,
            sent_actions: 0,
            has_body: false,
            message_id: None,
            refs: String::new(),
            check: 0,
            new_sender: false,
            attachment: false,
            keywords: String::new(),
            recipients: String::new(),
            size: 0,
        }
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn read_updates_preserve_scroll_selection_and_thread_scope() {
        gtk::init().unwrap();
        fn label_with_text(widget: &gtk::Widget, text: &str) -> Option<gtk::Label> {
            if let Some(label) = widget.downcast_ref::<gtk::Label>() && label.text() == text {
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
        let settle = || {
            let end = std::time::Instant::now() + std::time::Duration::from_millis(180);
            while std::time::Instant::now() < end {
                glib::MainContext::default().iteration(false);
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        };
        window.present();
        settle();
        let pos = list.lines.line_of(201).unwrap();
        list.lines.set_open(pos, true);
        list.go_to(201);
        settle();
        // The newest message also appears as the last child in the expanded conversation.
        let child = (pos + 2) as u32;
        list.selection.select_item(child, true);
        assert_eq!(list.read_menu_action(), ("Mark Read", true));
        assert_eq!(list.selected_read_targets().len(), 1);
        let before = scroll.vadjustment().value();
        assert!(before > 0.0);
        let label = label_with_text(list.view.upcast_ref(), "Message 201").unwrap();
        assert!(label.has_css_class("unread"));
        let unchanged = list.lines.item(child).unwrap();
        let mut newest = list.selected().unwrap();
        newest.flags |= store::SEEN;
        list.update(newest);
        settle();
        assert!(!label.has_css_class("unread"));
        assert_eq!(list.lines.item(child).unwrap(), unchanged);
        assert!(list.selection.is_selected(child));
        assert_eq!(scroll.vadjustment().value(), before);

        list.selection.select_item(pos as u32, true);
        assert_eq!(list.read_menu_action(), ("Mark Thread Read", true));
        for mut member in list.selected_read_targets() {
            member.flags |= store::SEEN;
            list.update(member);
        }
        assert_eq!(list.read_menu_action(), ("Mark Thread Unread", false));
        list.lines.set_open(pos, false);
        assert_eq!(list.selected_read_targets().len(), 2);
        assert!(list.selected_read_targets().iter().all(|r| r.flags & store::SEEN != 0));
        window.close();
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

    pub(super) fn park(&mut self) {
        // Small models include the children of expanded threads in both vectors.
        self.roots.retain(|r| r.depth == 0);
        for root in &mut self.roots { root.open = false; }
        if let Some(page) = &mut self.page { page.park(); }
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

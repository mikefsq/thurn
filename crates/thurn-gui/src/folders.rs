//! Display smart mailboxes, searches and each account's folders with icons and counts.

use gtk::prelude::*;
use gtk::{gio, glib};
use thurn_core::folder_tree::Node;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

mod account_order;
pub(crate) use account_order::Destination;

pub const ROLE_CSS: &str = "
.role-inbox { color: #0a84ff; }
.role-drafts { color: #9059ff; }
.role-sent { color: #2ac3a2; }
.role-archive { color: #c45a27; }
.role-junk { color: #ff6000; }
.role-trash { color: #8f8f9d; }
.acct-bar { min-width: 3px; margin-right: 2px; }
";

const ROLES: [&str; 6] = ["inbox", "drafts", "sent", "archive", "junk", "trash"];

type HoverFn = Rc<RefCell<Option<Rc<dyn Fn(i64)>>>>;
pub type FolderMenuFn = Rc<RefCell<Option<Rc<dyn Fn(u32, &gtk::Widget, f64, f64)>>>>;
/// The negotiated drag action distinguishes Copy from Move.
pub type DropFn = Rc<RefCell<Option<Rc<dyn Fn(i64, Vec<i64>, bool)>>>>;

/// What thurn puts on a drag of messages (besides .eml files for other programs).
pub const DRAG_PREFIX: &str = "thurn-messages:";

struct CountLabels {
    item: glib::WeakRef<gtk::ListItem>,
    name: gtk::Label,
    count: gtk::Label,
}

fn set_count(name: &gtk::Label, count: &gtk::Label, unread: i64) {
    count.set_text(&if unread > 0 { unread.to_string() } else { String::new() });
    for w in [name, count] {
        if unread > 0 { w.add_css_class("unread"); } else { w.remove_css_class("unread"); }
    }
}

pub struct FolderPane {
    pub view: gtk::ListView,
    pub on_drop: DropFn,
    pub on_hover: HoverFn,
    /// Report widget-relative click coordinates and the folder ID. All Inboxes has no ID.
    pub context: FolderMenuFn,
    pub selection: gtk::SingleSelection,
    tree: gtk::TreeListModel,
    root: gio::ListStore,
    pub account_order: RefCell<Vec<String>>,
    structure: RefCell<Vec<Node>>,
    counts: Rc<RefCell<HashMap<Vec<String>, i64>>>,
    labels: Rc<RefCell<Vec<CountLabels>>>,
    /// Children of each node, by key (the tree model asks for them lazily).
    children: Rc<RefCell<HashMap<Vec<String>, Vec<Node>>>>,
}

fn icon_for(n: &Node) -> &'static str {
    if n.key.is_empty() {
        return "folder-download-symbolic";
    }
    if crate::vip::node(&n.key).is_some() { return "starred-symbolic"; }
    if crate::searches::tree::is_search(&n.key) {
        return match n.special.as_deref() {
            Some("search-folder") => "folder-symbolic",
            Some("query") => "system-search-symbolic",
            _ => "folder-saved-search-symbolic",
        };
    }
    if n.depth == 0 {
        return "folder-remote-symbolic";
    }
    match n.special.as_deref() {
        Some("inbox") => "folder-download-symbolic",
        Some("drafts") => "document-edit-symbolic",
        Some("templates") => "document-new-symbolic",
        Some("sent") => "mail-send-symbolic",
        Some("archive") => "folder-documents-symbolic",
        Some("junk") => "mail-mark-junk-symbolic",
        Some("trash") => "user-trash-symbolic",
        _ => "folder-symbolic",
    }
}

/// CSS class for an account's color (names made safe for CSS).
pub fn acct_class(account: &str) -> String {
    format!("acct-{}", account.bytes().map(|b| format!("{b:02x}")).collect::<String>())
}

/// Keep the folder stripe and the reader's account label in sync.
pub fn account_css(cfg: &thurn_core::config::Config) -> String {
    cfg.mailbox_names().map(|key| {
        let class = acct_class(key);
        let color = cfg.account_color(key);
        format!(".acct-bar.{class} {{ background: {color}; }}\n.msg-header .{class} {{ border-left: 4px solid {color}; padding-left: 6px; }}\n")
    }).collect()
}

fn node_of(obj: &glib::Object) -> Option<Node> {
    let row = obj.downcast_ref::<gtk::TreeListRow>()?;
    let item = row.item()?;
    let boxed = item.downcast_ref::<glib::BoxedAnyObject>()?;
    Some(boxed.borrow::<Node>().clone())
}

impl FolderPane {
    pub fn new() -> Self {
        let root = gio::ListStore::new::<glib::BoxedAnyObject>();
        let children: Rc<RefCell<HashMap<Vec<String>, Vec<Node>>>> = Default::default();
        let kids = children.clone();
        let tree = gtk::TreeListModel::new(root.clone(), false, true, move |item| {
            let node = item.downcast_ref::<glib::BoxedAnyObject>()?.borrow::<Node>().clone();
            let list = kids.borrow().get(&node.key).cloned()?;
            let store = gio::ListStore::new::<glib::BoxedAnyObject>();
            for n in list {
                store.append(&glib::BoxedAnyObject::new(n));
            }
            Some(store.upcast())
        });
        let selection = gtk::SingleSelection::new(Some(tree.clone()));
        selection.set_autoselect(false);
        selection.set_can_unselect(false);

        let on_drop: DropFn = Default::default();
        let context: FolderMenuFn = Default::default();
        let cx = context.clone();
        let factory = gtk::SignalListItemFactory::new();
        let od = on_drop.clone();
        let on_hover: HoverFn = Default::default();
        let hover = on_hover.clone();
        let labels = Rc::new(RefCell::new(Vec::new()));
        let setup_labels = labels.clone();
        // Separate Searches and the first account from the preceding group. Apply
        // the margin outside the selection, once GTK has installed the row.
        let roots = root.clone();
        let space_account = move |expander: &gtk::TreeExpander| {
            if expander.is_mapped() && let Some(row) = expander.parent() {
                let first = expander.list_row().is_some_and(|r| {
                    if r.depth() != 0 { return false; }
                    let first_account = roots.iter::<glib::BoxedAnyObject>().flatten()
                        .find(|item| item.borrow::<Node>().key.first().is_some_and(|k| !k.is_empty()));
                    node_of(r.upcast_ref()).is_some_and(|n| crate::searches::tree::is_search(&n.key))
                        || r.item() == first_account.map(|item| item.upcast())
                });
                row.set_margin_top(if first { 8 } else { 0 });
            }
        };
        factory.connect_setup(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            let bar = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            bar.add_css_class("acct-bar");
            row.append(&bar);
            let icon = gtk::Image::new();
            let name = gtk::Label::builder().xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).build();
            let count = gtk::Label::builder().xalign(1.0).css_classes(["count"]).build();
            row.append(&icon);
            row.append(&gtk::Label::new(None)); // Colored flag glyph
            setup_labels.borrow_mut().push(CountLabels { item: item.downgrade(), name: name.clone(), count: count.clone() });
            row.append(&name);
            row.append(&count);
            let expander = gtk::TreeExpander::new();
            expander.set_child(Some(&row));
            expander.connect_map(space_account.clone());
            expander.connect_list_row_notify(space_account.clone());
            let target = gtk::DropTarget::new(glib::types::Type::STRING, gtk::gdk::DragAction::MOVE | gtk::gdk::DragAction::COPY);
            let od = od.clone();
            let preferred = |target: &gtk::DropTarget, _: f64, _: f64| {
                if target.current_event_state().contains(gtk::gdk::ModifierType::CONTROL_MASK) {
                    gtk::gdk::DragAction::COPY
                } else {
                    gtk::gdk::DragAction::MOVE
                }
            };
            target.connect_enter(preferred);
            target.connect_motion(preferred);
            target.connect_drop(move |target, value, _, _| {
                let Some(drag) = target.current_drop().and_then(|drop| drop.drag()) else { return false };
                let moving = drag.selected_action() == gtk::gdk::DragAction::MOVE;
                let Some(row) = target.widget() else { return false };
                let (Ok(text), Ok(folder)) = (value.get::<String>(), row.widget_name().parse::<i64>()) else { return false };
                let Some(ids) = text.strip_prefix(DRAG_PREFIX) else { return false };
                let Ok(ids) = ids.split(',').map(str::parse).collect::<Result<Vec<i64>, _>>() else { return false };
                if let Some(f) = od.borrow().clone() {
                    f(folder, ids, moving);
                }
                true
            });
            row.add_controller(target);
            // Ignore motion across rows and ListItems rebound while scrolling.
            let motion = gtk::EventControllerMotion::new();
            let hover = hover.clone();
            let timer = Rc::new(RefCell::new(None::<glib::SourceId>));
            let pending = timer.clone();
            motion.connect_enter(move |motion, _, _| {
                if let Some(timer) = pending.take() { timer.remove(); }
                let Some(row) = motion.widget() else { return };
                let Ok(folder) = row.widget_name().parse::<i64>() else { return };
                let (weak, hover, handle) = (row.downgrade(), hover.clone(), pending.clone());
                pending.replace(Some(glib::timeout_add_local_once(std::time::Duration::from_millis(150), move || {
                    handle.take();
                    if let Some(row) = weak.upgrade() && row.is_mapped()
                        && row.widget_name().parse::<i64>() == Ok(folder)
                        && let Some(callback) = hover.borrow().clone()
                    {
                        callback(folder);
                    }
                })));
            });
            motion.connect_leave(move |_| {
                if let Some(timer) = timer.take() { timer.remove(); }
            });
            row.add_controller(motion);
            let click = gtk::GestureClick::new();
            click.set_button(3);
            let cx = cx.clone();
            let clicked = item.downgrade();
            click.connect_pressed(move |gesture, _, x, y| {
                if let (Some(f), Some(row), Some(item)) = (cx.borrow().clone(), gesture.widget(), clicked.upgrade()) {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                    f(item.position(), &row, x, y);
                }
            });
            row.add_controller(click);
            item.set_child(Some(&expander));
        });
        let counts = Rc::new(RefCell::new(HashMap::new()));
        let bind_counts = counts.clone();
        factory.connect_bind(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            let Some(obj) = item.item() else { return };
            let Some(node) = node_of(&obj) else { return };
            let expander = item.child().and_downcast::<gtk::TreeExpander>().unwrap();
            expander.set_list_row(obj.downcast_ref::<gtk::TreeListRow>());
            let row = expander.child().and_downcast::<gtk::Box>().unwrap();
            // Synthetic rows use an empty path because they have no folder drop target.
            row.set_widget_name(&node.folder.map(|f| f.to_string()).unwrap_or_default());
            let bar = row.first_child().and_downcast::<gtk::Box>().unwrap();
            let is_account = node.depth == 0 && node.key.first().is_some_and(|k| !k.is_empty());
            bar.set_visible(is_account);
            for c in bar.css_classes() {
                if c.starts_with("acct-") && c != "acct-bar" {
                    bar.remove_css_class(&c);
                }
            }
            if is_account {
                bar.add_css_class(&acct_class(&node.key[0]));
            }
            let icon = bar.next_sibling().and_downcast::<gtk::Image>().unwrap();
            let flag = icon.next_sibling().and_downcast::<gtk::Label>().unwrap();
            let name = flag.next_sibling().and_downcast::<gtk::Label>().unwrap();
            let flagged = crate::flagged::node(&node.key);
            icon.set_visible(flagged.is_none());
            flag.set_visible(flagged.is_some());
            if let Some(crate::View::Flagged(color)) = flagged {
                flag.set_markup(&format!(r#"<span foreground="{}" size="larger">⚑</span>"#,
                    crate::marks::color_hex(color.unwrap_or_default())));
            }
            let count = name.next_sibling().and_downcast::<gtk::Label>().unwrap();
            icon.set_icon_name(Some(icon_for(&node)));
            let role = if node.key.is_empty() { Some("inbox") } else if node.depth == 0 { None } else { node.special.as_deref() };
            for r in ROLES {
                if role == Some(r) {
                    icon.add_css_class(&format!("role-{r}"));
                } else {
                    icon.remove_css_class(&format!("role-{r}"));
                }
            }
            name.set_text(&node.label);
            set_count(&name, &count, bind_counts.borrow().get(&node.key).copied().unwrap_or(0));
            if node.depth == 0 && !node.key.is_empty() {
                name.add_css_class("account");
            } else {
                name.remove_css_class("account");
            }
        });
        let view = gtk::ListView::new(Some(selection.clone()), Some(factory));
        view.add_css_class("folders");
        Self {
            view, on_drop, on_hover, context, selection, tree, root, children, structure: RefCell::default(), counts, labels,
            account_order: RefCell::default(),
        }
    }

    pub fn has_children(&self, key: &[String]) -> bool {
        self.children.borrow().contains_key(key)
    }

    /// Keys of folded nodes, to remember them.
    pub fn collapsed(&self) -> HashSet<Vec<String>> {
        let mut out = HashSet::new();
        for i in 0..self.tree.n_items() {
            if let Some(row) = self.tree.row(i)
                && row.is_expandable()
                && !row.is_expanded()
                && let Some(n) = node_of(row.upcast_ref())
            {
                out.insert(n.key);
            }
        }
        out
    }

    pub fn inbox_unread(&self) -> i64 {
        // The empty key identifies the All Inboxes row, even when off screen.
        self.counts.borrow().get(&[] as &[String]).copied().unwrap_or(0)
    }

    /// Rebuild the tree from depth-ordered nodes while preserving expansion and selection.
    pub fn set(&self, mut nodes: Vec<Node>, collapsed: &HashSet<Vec<String>>, select: Option<&Vec<String>>) {
        // Keep row widgets, keyboard focus and in-progress clicks when only badges change.
        let counts = nodes.iter_mut().map(|n| (n.key.clone(), std::mem::take(&mut n.unread))).collect();
        let previous = self.counts.replace(counts);
        let current = self.counts.borrow();
        self.labels.borrow_mut().retain(|labels| {
            let Some(item) = labels.item.upgrade() else { return false };
            if let Some(node) = item.item().as_ref().and_then(node_of)
                && current.get(&node.key) != previous.get(&node.key) {
                set_count(&labels.name, &labels.count, current.get(&node.key).copied().unwrap_or(0));
            }
            true
        });
        drop(current);
        if *self.structure.borrow() == nodes { return; }
        let mut kids: HashMap<Vec<String>, Vec<Node>> = HashMap::new();
        for n in &nodes {
            // Combined roles have the empty All Inboxes key as their parent.
            if n.depth > 0 {
                let parent = if crate::Unified::from_node(n).is_some() { vec![] }
                    else { n.key[..n.key.len() - 1].to_vec() };
                kids.entry(parent).or_default().push(n.clone());
            }
        }
        *self.structure.borrow_mut() = nodes;
        *self.children.borrow_mut() = kids;
        self.rebuild_roots(collapsed, select);
    }

    fn rebuild_roots(&self, collapsed: &HashSet<Vec<String>>, select: Option<&Vec<String>>) {
        let top: Vec<_> = self.structure.borrow().iter().filter(|n| n.depth == 0).cloned().collect();
        let top = account_order::sorted_roots(top, &self.account_order.borrow());
        let objs: Vec<glib::BoxedAnyObject> = top.into_iter().map(glib::BoxedAnyObject::new).collect();
        self.root.splice(0, self.root.n_items(), &objs);
        // Collapse descendants first so remaining row indices stay valid.
        for i in (0..self.tree.n_items()).rev() {
            if let Some(row) = self.tree.row(i)
                && let Some(n) = node_of(row.upcast_ref())
                && collapsed.contains(&n.key)
            {
                row.set_expanded(false);
            }
        }
        if let Some(key) = select {
            self.select_visible(key);
        }
    }

    pub fn select_visible(&self, key: &[String]) {
        for i in 0..self.tree.n_items() {
            if let Some(row) = self.tree.row(i)
                && node_of(row.upcast_ref()).is_some_and(|n| n.key == key)
            {
                self.selection.set_selected(i);
                break;
            }
        }
    }

    pub fn expand_all(&self, expand: bool) {
        if expand {
            // The model grows as children are inserted after their parent.
            let mut i = 0;
            while i < self.tree.n_items() {
                if let Some(row) = self.tree.row(i) { row.set_expanded(true); }
                i += 1;
            }
        } else {
            // Removing a subtree must not invalidate the remaining indices.
            for i in (0..self.tree.n_items()).rev() {
                if let Some(row) = self.tree.row(i) { row.set_expanded(false); }
            }
        }
    }

    /// Reveal the actual sidebar row, including account rows that act as inboxes.
    pub fn select_folder(&self, id: i64) -> bool {
        let key = self.structure.borrow().iter().find(|n| n.folder == Some(id)).map(|n| n.key.clone());
        let Some(key) = key else { return false };
        self.select_key(&key);
        if !self.selected().is_some_and(|node| node.folder == Some(id)) {
            return false;
        }
        self.view.scroll_to(self.selection.selected(), gtk::ListScrollFlags::empty(), None);
        true
    }

    /// Expand ancestor nodes before selecting the target folder.
    pub fn select_key(&self, key: &[String]) {
        self.reveal_key(key, true);
    }

    pub fn reveal_key(&self, key: &[String], select: bool) {
        loop {
            let mut opened = false;
            for i in 0..self.tree.n_items() {
                let Some(row) = self.tree.row(i) else { continue };
                let Some(n) = node_of(row.upcast_ref()) else { continue };
                if n.key == key {
                    if select { self.selection.set_selected(i); }
                    return;
                }
                let ancestor = if n.key.is_empty() {
                    matches!(key, [a, role] if a.is_empty() && crate::Unified::child(role).is_some())
                } else { key.starts_with(&n.key) };
                if ancestor && n.has_children && !row.is_expanded() {
                    row.set_expanded(true);
                    opened = true;
                    break;
                }
            }
            if !opened {
                return;
            }
        }
    }

    pub fn step(&self, forward: bool) {
        let n = self.tree.n_items();
        let cur = self.selection.selected();
        let next = if cur == gtk::INVALID_LIST_POSITION { 0 } else if forward { (cur + 1).min(n.saturating_sub(1)) } else { cur.saturating_sub(1) };
        self.selection.set_selected(next);
    }

    pub fn node_at(&self, pos: u32) -> Option<Node> {
        self.tree.item(pos).and_then(|o| node_of(&o))
    }

    pub fn selected(&self) -> Option<Node> {
        self.selection.selected_item().and_then(|o| node_of(&o))
    }
}

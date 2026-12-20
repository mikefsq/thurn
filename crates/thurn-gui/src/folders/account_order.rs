//! Local sidebar drags for account order and saved search organization.
use super::{FolderPane, Node, node_of};
use crate::searches::tree::is_search;
use gtk::{glib, prelude::*};
use std::{cell::RefCell, rc::Rc};

pub(super) fn sorted_roots(mut roots: Vec<Node>, order: &[String]) -> Vec<Node> {
    // Stable sort keeps new accounts in configuration order after saved ones.
    roots.sort_by_key(|node| {
        node.key
            .first()
            .filter(|name| !name.is_empty())
            .map(|name| order.iter().position(|n| n == name).unwrap_or(usize::MAX))
    });
    roots
}

fn relocate(order: &mut Vec<String>, source: &str, target: &str, after: bool) -> bool {
    let Some(from) = order.iter().position(|s| s == source) else {
        return false;
    };
    let Some(to) = order.iter().position(|s| s == target) else {
        return false;
    };
    let slot = to + usize::from(after);
    let index = slot - usize::from(from < slot);
    if index == from {
        return false;
    }
    let account = order.remove(from);
    order.insert(index, account);
    true
}

// Skip expanded children and the pinned unified and saved-search roots.
fn adjacent_account(selection: &gtk::SingleSelection, down: bool) -> Option<Destination> {
    let account = |pos| {
        let node = node_of(&selection.item(pos)?)?;
        if node.depth != 0 {
            return None;
        }
        node.key.first().filter(|s| !s.is_empty()).cloned()
    };
    let pos = selection.selected();
    let source = account(pos)?;
    let target = if down {
        (pos + 1..selection.n_items()).find_map(account)
    } else {
        (0..pos).rev().find_map(account)
    }?;
    Some(Destination::Account {
        source,
        target,
        after: down,
    })
}

impl FolderPane {
    pub fn move_account(&self, source: &str, target: &str, after: bool) -> bool {
        let mut order: Vec<_> = self
            .root
            .iter::<glib::BoxedAnyObject>()
            .filter_map(|item| {
                item.ok()?
                    .borrow::<Node>()
                    .key
                    .first()
                    .filter(|k| !k.is_empty())
                    .cloned()
            })
            .collect();
        if !relocate(&mut order, source, target, after) {
            return false;
        }
        self.account_order.replace(order);
        let selected = self.selected().map(|node| node.key);
        self.rebuild_roots(&self.collapsed(), selected.as_ref());
        true
    }

    // Use a local gesture so account and search names never become drag payloads for
    // other apps or for the message filing targets on these same rows.
    pub(crate) fn enable_sidebar_drag(&self, on_move: impl Fn(Destination) + 'static) {
        let on_move = Rc::new(on_move);
        let via_keys = on_move.clone();
        let selection = self.selection.clone();
        let keys = gtk::EventControllerKey::new();
        keys.set_name(Some("reorder-account"));
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.connect_key_pressed(move |controller, key, _, state| {
            use gtk::gdk::{Key, ModifierType};
            if state & gtk::accelerator_get_default_mod_mask() != ModifierType::ALT_MASK
                || !matches!(key, Key::Up | Key::Down)
            {
                return glib::Propagation::Proceed;
            }
            let down = key == Key::Down;
            let Some(dest) = adjacent_account(&selection, down) else {
                return glib::Propagation::Proceed;
            };
            via_keys(dest);
            if let Some(view) = controller.widget().and_downcast::<gtk::ListView>()
                && selection.selected() != gtk::INVALID_LIST_POSITION
            {
                view.scroll_to(selection.selected(), gtk::ListScrollFlags::FOCUS, None);
            }
            glib::Propagation::Stop
        });
        self.view.add_controller(keys);
        let gesture = gtk::GestureDrag::new();
        gesture.set_name(Some("sidebar-drag"));
        gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
        let state = Rc::new(RefCell::new(None));
        let pending = state.clone();
        gesture.connect_drag_begin(move |g, x, y| {
            let Some(view) = g.widget().and_downcast::<gtk::ListView>() else {
                return;
            };
            // Let clicks on disclosure arrows pass through to TreeExpander.
            let source = rows(&view).find_map(|(row, expander, item)| {
                if x < f64::from(expander.child()?.compute_bounds(&view)?.x()) {
                    return None;
                }
                let bounds = row.compute_bounds(&view)?;
                if !bounds.contains_point(&gtk::graphene::Point::new(x as f32, y as f32)) {
                    return None;
                }
                let node = node_of(item.upcast_ref())?;
                let account = node.depth == 0 && node.key.first().is_some_and(|s| !s.is_empty());
                let search = is_search(&node.key) && node.special.as_deref() == Some("query");
                (account || search).then_some(node)
            });
            if let Some(source) = source {
                pending.replace(Some(Drag {
                    source,
                    x,
                    y,
                    active: false,
                    marker: None,
                }));
            } else {
                g.set_state(gtk::EventSequenceState::Denied);
            }
        });
        let moving = state.clone();
        gesture.connect_drag_update(move |g, dx, dy| {
            let Some(view) = g.widget().and_downcast::<gtk::ListView>() else {
                return;
            };
            let mut current = moving.borrow_mut();
            let Some(drag) = current.as_mut() else { return };
            if drag.active || !view.drag_check_threshold(0, 0, dx as i32, dy as i32) {
                return;
            }
            drag.active = true;
            drop(current);
            g.set_state(gtk::EventSequenceState::Claimed);
            view.set_cursor_from_name(Some("grabbing"));
            let weak = g.downgrade();
            let tracking = moving.clone();
            view.add_tick_callback(move |view, _| {
                let mut current = tracking.borrow_mut();
                let Some(drag) = current.as_mut().filter(|d| d.active) else {
                    return glib::ControlFlow::Break;
                };
                let Some((dx, dy)) = weak.upgrade().and_then(|g| g.offset()) else {
                    return glib::ControlFlow::Break;
                };
                let (x, y) = (drag.x + dx, drag.y + dy);
                let h = f64::from(view.height());
                if let Some(adj) = view.vadjustment()
                    && (0.0..view.width() as f64).contains(&x)
                {
                    let speed = (y - h + 24.0).max(0.0) + (y - 24.0).min(0.0);
                    adj.set_value(adj.value() + speed.clamp(-12.0, 12.0) * 0.5);
                }
                let marker =
                    destination(view, &drag.source, x, y).map(|(row, dest)| (row, dest.marker()));
                if marker != drag.marker {
                    drag.clear_marker();
                    if let Some((row, class)) = &marker {
                        row.add_css_class(class);
                    }
                    drag.marker = marker;
                }
                glib::ControlFlow::Continue
            });
        });
        let cancelled = state.clone();
        gesture.connect_cancel(move |g, _| {
            if let Some(mut drag) = cancelled.take() {
                drag.clear_marker();
                if let Some(w) = g.widget() {
                    w.set_cursor(None);
                }
            }
        });
        gesture.connect_drag_end(move |g, dx, dy| {
            let Some(mut drag) = state.take().filter(|d| d.active) else {
                return;
            };
            drag.clear_marker();
            let Some(view) = g.widget().and_downcast::<gtk::ListView>() else {
                return;
            };
            view.set_cursor(None);
            if let Some((_, dest)) = destination(&view, &drag.source, drag.x + dx, drag.y + dy) {
                on_move(dest);
            }
        });
        self.view.add_controller(gesture);
    }
}

pub(crate) enum Destination {
    Account {
        source: String,
        target: String,
        after: bool,
    },
    Search {
        name: String,
        folder: Option<String>,
    },
}

impl Destination {
    fn marker(&self) -> &'static str {
        match self {
            Self::Search { .. } => "search-target",
            Self::Account { after: true, .. } => "insert-after",
            Self::Account { after: false, .. } => "insert-before",
        }
    }
}

struct Drag {
    source: Node,
    x: f64,
    y: f64,
    active: bool,
    marker: Option<(gtk::Widget, &'static str)>,
}

impl Drag {
    fn clear_marker(&mut self) {
        if let Some((row, class)) = self.marker.take() {
            row.remove_css_class(class);
        }
    }
}

fn rows(
    view: &gtk::ListView,
) -> impl Iterator<Item = (gtk::Widget, gtk::TreeExpander, gtk::TreeListRow)> {
    std::iter::successors(view.first_child(), |row| row.next_sibling()).filter_map(move |row| {
        if !row.is_mapped() {
            return None;
        }
        let expander = row.first_child()?.downcast::<gtk::TreeExpander>().ok()?;
        let item = expander.list_row()?;
        Some((row, expander, item))
    })
}

fn destination(
    view: &gtk::ListView,
    source: &Node,
    x: f64,
    y: f64,
) -> Option<(gtk::Widget, Destination)> {
    if !view.contains(x, y) {
        return None;
    }
    if is_search(&source.key) {
        let point = gtk::graphene::Point::new(x as f32, y as f32);
        let (row, _, item) = rows(view).find(|(row, _, _)| {
            row.compute_bounds(view)
                .is_some_and(|bounds| bounds.contains_point(&point))
        })?;
        let target = node_of(item.upcast_ref())?;
        // Only a different parent can accept a shortcut. A drop on a
        // sibling search or anywhere in a mailbox is a no-op.
        if !is_search(&target.key) || source.key[..source.key.len() - 1] == target.key {
            return None;
        }
        let folder = match target.special.as_deref() {
            Some("searches") => None,
            Some("search-folder") => Some(target.label),
            _ => return None,
        };
        return Some((
            row,
            Destination::Search {
                name: source.label.clone(),
                folder,
            },
        ));
    }
    // The area below an account's midpoint includes its expanded folders.
    // Keep the insertion line at a group boundary, past both pinned groups.
    let first = view
        .model()
        .and_downcast::<gtk::SingleSelection>()?
        .model()
        .and_downcast::<gtk::TreeListModel>()?
        .child_row(2)?
        .position();
    let mut last = None;
    for (row, _, item) in rows(view).filter(|(_, _, item)| item.position() >= first) {
        if item.depth() == 0
            && let Some(bounds) = row.compute_bounds(view)
            && y < f64::from(bounds.y() + bounds.height() / 2.0)
        {
            last = Some((row, item, false));
            break;
        }
        last = Some((row, item, true));
    }
    let (row, item, after) = last?;
    let account = node_of(item.upcast_ref())?.key.into_iter().next()?;
    Some((
        row,
        Destination::Account {
            source: source.key.first()?.clone(),
            target: account,
            after,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_order_pins_all_inboxes_and_appends_new_accounts_in_config_order() {
        let roots = ["", "new2", "a", "new1", "b"].map(|name| Node {
            key: if name.is_empty() {
                vec![]
            } else {
                vec![name.to_owned()]
            },
            label: name.to_owned(),
            depth: 0,
            folder: None,
            has_children: false,
            unread: 0,
            special: None,
        });
        let sorted = sorted_roots(roots.into(), &["b".into(), "removed".into(), "a".into()]);
        assert_eq!(
            sorted.iter().map(|n| n.label.as_str()).collect::<Vec<_>>(),
            ["", "b", "a", "new2", "new1"]
        );
    }

    #[test]
    fn move_in_both_directions_and_ignore_unchanged_or_missing_rows() {
        let mut order = vec!["a".into(), "b".into(), "c".into(), "d".into()];
        assert!(relocate(&mut order, "a", "c", true));
        assert_eq!(order, ["b", "c", "a", "d"]);
        assert!(relocate(&mut order, "d", "b", false));
        assert_eq!(order, ["d", "b", "c", "a"]);
        assert!(!relocate(&mut order, "d", "b", false));
        assert!(!relocate(&mut order, "c", "b", true));
        assert!(!relocate(&mut order, "a", "a", true));
        assert!(!relocate(&mut order, "a", "missing", false));
        assert!(!relocate(&mut order, "missing", "a", false));
        assert_eq!(order, ["d", "b", "c", "a"]);
    }
}

//! Sidebar ordering is a per-profile display preference.
use super::{FolderPane, Node, node_of};
use gtk::{glib, prelude::*};
use std::{cell::RefCell, rc::Rc};

pub(super) fn sorted_roots(mut roots: Vec<Node>, order: &[String]) -> Vec<Node> {
    // Stable sort keeps new accounts in configuration order after saved ones.
    roots.sort_by_key(|node| {
        node.key
            .first()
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

impl FolderPane {
    pub fn move_account(&self, source: &str, target: &str, after: bool) -> bool {
        let mut order: Vec<_> = self
            .root
            .iter::<glib::BoxedAnyObject>()
            .filter_map(|item| item.ok()?.borrow::<Node>().key.first().cloned())
            .collect();
        if !relocate(&mut order, source, target, after) {
            return false;
        }
        self.account_order.replace(order);
        let selected = self.selected().map(|node| node.key);
        self.rebuild_roots(&self.collapsed(), selected.as_ref());
        true
    }

    // Use a local gesture so account names never become drag payloads for
    // other apps or for the message filing targets on these same rows.
    pub fn enable_account_drag(&self, on_move: impl Fn(&str, &str, bool) + 'static) {
        let gesture = gtk::GestureDrag::new();
        gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
        let state = Rc::new(RefCell::new(None));
        let pending = state.clone();
        gesture.connect_drag_begin(move |g, x, y| {
            let Some(view) = g.widget().and_downcast::<gtk::ListView>() else {
                return;
            };
            // Let clicks on disclosure arrows pass through to TreeExpander.
            let source = rows(&view).find_map(|(row, expander, item)| {
                if item.depth() != 0 || x < f64::from(expander.child()?.compute_bounds(&view)?.x())
                {
                    return None;
                }
                let bounds = row.compute_bounds(&view)?;
                if !bounds.contains_point(&gtk::graphene::Point::new(x as f32, y as f32)) {
                    return None;
                }
                node_of(item.upcast_ref())?.key.into_iter().next()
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
                let marker = destination(view, x, y).map(|(row, _, after)| (row, after));
                if marker != drag.marker {
                    drag.clear_marker();
                    if let Some((row, after)) = &marker {
                        row.add_css_class(if *after {
                            "insert-after"
                        } else {
                            "insert-before"
                        });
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
            if let Some((_, target, after)) = destination(&view, drag.x + dx, drag.y + dy) {
                on_move(&drag.source, &target, after);
            }
        });
        self.view.add_controller(gesture);
    }
}

struct Drag {
    source: String,
    x: f64,
    y: f64,
    active: bool,
    marker: Option<(gtk::Widget, bool)>,
}

impl Drag {
    fn clear_marker(&mut self) {
        if let Some((row, _)) = self.marker.take() {
            row.remove_css_class("insert-before");
            row.remove_css_class("insert-after");
        }
    }
}

fn rows(
    view: &gtk::ListView,
) -> impl Iterator<Item = (gtk::Widget, gtk::TreeExpander, gtk::TreeListRow)> {
    std::iter::successors(view.first_child(), |row| row.next_sibling()).filter_map(|row| {
        if !row.is_mapped() {
            return None;
        }
        let expander = row.first_child()?.downcast::<gtk::TreeExpander>().ok()?;
        let item = expander.list_row()?;
        // Position zero is always All Inboxes. Avoid cloning every folder's
        // path and label on each frame of a drag.
        (item.position() != 0).then_some((row, expander, item))
    })
}

// The area below an account's midpoint includes its expanded folders. Show
// the insertion line at the boundary of the whole group, never inside it.
fn destination(view: &gtk::ListView, x: f64, y: f64) -> Option<(gtk::Widget, String, bool)> {
    if !view.contains(x, y) {
        return None;
    }
    let mut last = None;
    for (row, _, item) in rows(view) {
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
    Some((row, account, after))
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

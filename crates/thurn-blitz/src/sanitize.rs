//! Blitz-specific mail compatibility fixes. Work on the worker's parsed
//! document so CSS rules and inline declarations get the same treatment.
use super::colors::{Palette, Surface};
use blitz_dom::{Document, NodeId, QualName};
use blitz_html::HtmlDocument;
use blitz_traits::{shell::Viewport, time::Timestamp};
use style::values::specified::box_::Display;

#[derive(Default)]
pub(super) struct Sanitizer {
    originals: Vec<(NodeId, Option<String>)>,
}

impl Sanitizer {
    pub fn layout(&mut self, doc: &mut HtmlDocument, viewport: Viewport, palette: Option<Palette>) {
        let style = QualName::new(None, Default::default(), "style".into());
        // Re-evaluate responsive styles from the sender on resize or zoom.
        if !self.originals.is_empty() {
            let mut dom = doc.mutate();
            for (id, original) in self.originals.drain(..) {
                match original {
                    Some(s) => dom.set_attribute(id, style.clone(), &s),
                    None => dom.clear_attribute(id, style.clone()),
                }
            }
        }
        doc.set_viewport(viewport);
        super::profile::timed("sanitize_resolve", || doc.resolve_and_settle(Timestamp::ZERO, None));

        if !self.adapt(doc, palette) { return; }
        // Incremental layout leaves nested blocks out of the rebuilt grid.
        // Reconstruct it once. Scrolling needs no layout pass.
        let incremental = doc.incremental_layout();
        doc.set_incremental_layout(false);
        super::profile::timed("sanitize_rebuild", || doc.resolve_and_settle(Timestamp::ZERO, None));
        doc.set_incremental_layout(incremental);
    }

    /// A fresh Clean/Quote document has its final viewport in DocumentConfig.
    /// Resolve the cascade before layout so table repair does not discard an
    /// already-shaped and laid-out tree. Original mode still restores sender
    /// styles and re-evaluates them on every viewport change via `layout`.
    pub fn initial_layout(&mut self, doc: &mut HtmlDocument) -> bool {
        doc.handle_messages();
        super::profile::timed("sanitize_styles", || doc.resolve_stylist(0.));
        if self.adapt(doc, None) {
            super::profile::timed("sanitize_restyle", || doc.resolve_stylist(0.));
        }
        let needed = super::clean::needs_layout(doc);
        if needed {
            super::profile::timed("sanitize_resolve", || doc.resolve_and_settle(Timestamp::ZERO, None));
        }
        needed
    }

    fn adapt(&mut self, doc: &mut HtmlDocument, palette: Option<Palette>) -> bool {
        let style = QualName::new(None, Default::default(), "style".into());
        let mut changes = Vec::new();
        let mut stack = vec![(doc.root_element(), Surface::default())];
        while let Some((node, parent)) = stack.pop() {
            let mut css = String::new();
            let surface = palette.map_or(parent, |p| parent.adapt(node, p, &mut css));
            stack.extend(
                node.children.iter().map(|&id| node.with(id)).filter(|n| n.is_element()).map(|n| (n, surface)),
            );
            // Blitz skips block boxes under rows instead of generating anonymous cells.
            if node.element_data().is_some_and(|e| matches!(&*e.name.local, "td" | "th"))
                && matches!(node.display_style(), Some(Display::Block | Display::InlineBlock))
                && node.parent_node().and_then(|p| p.display_style()) == Some(Display::TableRow)
                && !node.position().is_absolutely_positioned()
            {
                css.push_str(";display:table-cell!important");
            }
            if !css.is_empty() {
                let original = node.attr(style.local.clone());
                changes.push((node.id, format!("{}{css}", original.unwrap_or_default())));
                self.originals.push((node.id, original.map(str::to_owned)));
            }
        }
        if changes.is_empty() {
            return false;
        }
        let mut dom = doc.mutate();
        for (id, css) in changes {
            dom.set_attribute(id, style.clone(), &css);
        }
        drop(dom);
        true
    }
}

//! Column factories. Keep the widgets and their display state with the
//! recycled cell, never with all the headers in a folder.
use super::{CellTargets, Item, Tags, bind_cell, current_model, with_context};
use gtk::{gdk, glib, prelude::*};
use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    rc::Rc,
};
use thurn_store::store;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Style {
    pub unread: bool,
    pub flagged: bool,
    pub accent: Option<&'static str>,
}

pub(super) fn unread(i: &Item) -> Style {
    Style {
        unread: i.row.flags & store::SEEN == 0 || (i.count > 1 && i.thread_unread),
        flagged: i.row.flags & store::FLAGGED != 0,
        accent: None,
    }
}

pub(super) fn dim(_: &Item) -> Style {
    Style {
        accent: Some("dim"),
        ..Style::default()
    }
}

struct TextCell {
    widget: gtk::Inscription,
    markup: RefCell<Option<String>>,
    style: Cell<Style>,
}

impl TextCell {
    fn new(xalign: f32) -> Self {
        // Column widths come from the view. Inscription sizes the cell by
        // font metrics without measuring each new string for a natural width.
        let widget = gtk::Inscription::builder()
            .min_lines(1)
            .nat_lines(1)
            .xalign(xalign)
            .text_overflow(gtk::InscriptionOverflow::EllipsizeEnd)
            .build();
        Self {
            widget,
            markup: RefCell::default(),
            style: Cell::default(),
        }
    }

    fn plain(&self, text: &str, style: Style) {
        let text = &*thurn_base::visible_text(text);
        if self.markup.take().is_some() {
            self.widget.set_attributes(None);
        }
        if self.widget.text().as_deref() != Some(text) {
            self.widget.set_text(Some(text));
        }
        self.apply_style(style);
    }

    fn with_vip(&self, text: &str, style: Style, vip: bool) {
        if vip { self.marked_up(crate::vip::starred(text), style); }
        else { self.plain(text, style); }
    }

    fn marked_up(&self, markup: String, style: Style) {
        // Inscription exposes the rendered text, not the original markup.
        // Changing just the tag or account color must still update the cell.
        if self.markup.borrow().as_ref() != Some(&markup) {
            self.widget.set_markup(Some(&markup));
            self.markup.replace(Some(markup));
        }
        self.apply_style(style);
    }

    fn apply_style(&self, style: Style) {
        let previous = self.style.replace(style);
        if previous == style {
            return;
        }
        for (old, new) in [
            (previous.unread.then_some("unread"), style.unread.then_some("unread")),
            (
                previous.flagged.then_some("flagged"),
                style.flagged.then_some("flagged"),
            ),
            (previous.accent, style.accent),
        ] {
            if old != new {
                if let Some(name) = old {
                    self.widget.remove_css_class(name);
                }
                if let Some(name) = new {
                    self.widget.add_css_class(name);
                }
            }
        }
    }

    fn clear(&self) {
        self.plain("", Style::default());
    }
}

fn date_tooltip(widget: &impl IsA<gtk::Widget>, li: &gtk::ListItem) {
    let weak = li.downgrade();
    widget.set_has_tooltip(true);
    widget.connect_query_tooltip(move |_, _, _, _, tooltip| {
        let Some(item) = weak.upgrade().and_then(|li| li.item()).and_then(|o| super::item_of(&o)) else { return false };
        tooltip.set_text(Some(&crate::full_date(item.date)));
        true
    });
}

pub(super) fn label_column(
    ctx: &CellTargets,
    title: &str,
    xalign: f32,
    text: impl Fn(&Item) -> Cow<'_, str> + 'static,
    classes: impl Fn(&Item) -> Style + 'static,
) -> gtk::ColumnViewColumn {
    let factory = gtk::SignalListItemFactory::new();
    let ctx = ctx.clone();
    let date = title == "Date";
    let sender = title == "Correspondents";
    let render = Rc::new(move |label: &TextCell, i: &Item| label.with_vip(&text(i), classes(i), sender && i.row.vip));
    factory.connect_setup(move |_, li| {
        let li = li.downcast_ref::<gtk::ListItem>().unwrap();
        let label = TextCell::new(xalign);
        if date { date_tooltip(&label.widget, li); }
        with_context(&label.widget, li, &ctx);
        li.set_child(Some(&label.widget));
        let render = render.clone();
        bind_cell(li, move |item| match item {
            Some(i) => render(&label, i),
            None => label.clear(),
        });
    });
    gtk::ColumnViewColumn::new(Some(title), Some(factory))
}

mod glyph;
use glyph::{Glyph, GlyphButton};

pub(super) fn flag_column(ctx: &CellTargets) -> gtk::ColumnViewColumn {
    let factory = gtk::SignalListItemFactory::new();
    let ctx = ctx.clone();
    factory.connect_setup(move |_, li| {
        let li = li.downcast_ref::<gtk::ListItem>().unwrap();
        let button = GlyphButton::new("message-flag");
        button.set_cursor_from_name(Some("pointer"));
        with_context(&button, li, &ctx);
        let weak = li.downgrade();
        button.connect_clicked(move |_| {
            let Some(item) = weak.upgrade().and_then(|li| li.item()).and_then(|o| super::item_of(&o)) else { return };
            if let Some(gui) = crate::GUI.with(|g| g.borrow().clone()) {
                gui.set_flags(vec![item.row.clone()], store::FLAGGED, item.row.flags & store::FLAGGED == 0);
            }
        });
        li.set_child(Some(&button));
        li.connect_selected_notify(|li| {
            if let Some(cell) = li.child() {
                if li.is_selected() { cell.set_state_flags(gtk::StateFlags::SELECTED, false); }
                else { cell.unset_state_flags(gtk::StateFlags::SELECTED); }
            }
        });
        bind_cell(li, move |item| {
            button.set_sensitive(item.is_some());
            let label = if let Some(i) = item.filter(|i| i.row.flags & store::FLAGGED != 0) {
                button.add_css_class("marked");
                let color = i.row.flag_color;
                button.set_glyph(Glyph::Flag(gdk::RGBA::parse(crate::marks::color_hex(color)).ok()));
                format!("Remove {} flag", color.name().to_lowercase())
            } else {
                button.remove_css_class("marked");
                button.set_glyph(Glyph::Flag(None));
                "Flag message".into()
            };
            button.set_tooltip_text(Some(&label));
            button.update_property(&[gtk::accessible::Property::Label(&label)]);
        });
    });
    gtk::ColumnViewColumn::new(Some("⚐"), Some(factory))
}

mod status;

// Keep the status ring, unread dots and mailbox colors independent of the UI font.
const DOT_SIZE: i32 = 8;

fn dot_area() -> gtk::DrawingArea {
    gtk::DrawingArea::builder()
        .content_width(DOT_SIZE)
        .content_height(DOT_SIZE)
        .valign(gtk::Align::Center)
        .can_target(false)
        .build()
}

pub(super) fn status_title(content: &gtk::Widget) {
    let Some(group) = content.downcast_ref::<gtk::Box>() else { return };
    let Some(label) = group.first_child().and_downcast::<gtk::Label>() else { return };
    let ring = dot_area();
    ring.set_draw_func(|area, cr, w, h| {
        cr.set_source_color(&area.color());
        cr.set_line_width(1.);
        // Inset the stroke so its outside edge matches the filled dots.
        cr.arc((w / 2) as f64, (h / 2) as f64, (DOT_SIZE - 1) as f64 / 2., 0., std::f64::consts::TAU);
        let _ = cr.stroke();
    });
    label.set_visible(false);
    group.insert_child_after(&ring, Some(&label));
}

pub(super) fn status_column(ctx: &CellTargets) -> gtk::ColumnViewColumn {
    status::column(ctx)
}

fn show_subject(label: &TextCell, i: &Item, tags: &Tags) {
    let mut subject = i.row.display_subject();
    if let std::borrow::Cow::Owned(clean) = thurn_base::visible_text(&subject) {
        subject = clean.into();
    }
    if !i.row.keywords.is_empty() {
        let tags = tags.borrow();
        let mut colors = tags
            .iter()
            .filter(|(key, _, _)| i.row.keywords.split_whitespace().any(|k| k == key))
            .map(|(_, c, _)| c);
        if let Some(first) = colors.next() {
            use std::fmt::Write;
            let mut markup = format!(
                "<span foreground=\"{first}\">{}</span>  ",
                glib::markup_escape_text(&subject)
            );
            for color in std::iter::once(first).chain(colors) {
                let _ = write!(markup, "<span foreground=\"{color}\">●</span>");
            }
            drop(tags);
            label.marked_up(markup, unread(i));
            return;
        }
    }
    label.plain(&subject, unread(i));
}

pub(super) fn correspondent<'a>(i: &'a Item, sent: &super::SentFolders) -> Cow<'a, str> {
    let r = &i.row;
    if sent.borrow().contains(&r.folder_id) {
        format!("→ {}", super::names_only(&r.recipients)).into()
    } else if r.check >= 2 {
        format!("⚠ {}", r.sender).into()
    } else if r.new_sender {
        format!("✱ {}", r.sender).into()
    } else {
        r.sender.as_str().into()
    }
}

pub(super) fn sender_style(i: &Item) -> Style {
    Style {
        accent: match (i.row.check, i.row.new_sender) {
            (3, _) => Some("bad"),
            (2, _) => Some("warn"),
            (_, true) => Some("newsender"),
            _ => None,
        },
        ..unread(i)
    }
}

pub(super) fn subject_column(ctx: &CellTargets, selection: &gtk::MultiSelection, tags: &Tags, sent: Option<(super::SentFolders, Rc<super::snippets::Snippets>)>) -> gtk::ColumnViewColumn {
    let factory = gtk::SignalListItemFactory::new();
    let (ctx, selection, tags) = (ctx.clone(), selection.clone(), tags.clone());
    factory.connect_setup(move |_, li| {
        let li = li.downcast_ref::<gtk::ListItem>().unwrap();
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        let arrow = GlyphButton::new("thread-arrow");
        arrow.set_sensitive(false);
        arrow.set_focusable(false);
        arrow.update_state(&[gtk::accessible::State::Hidden(true)]);
        let selection = selection.clone();
        let weak = li.downgrade();
        arrow.connect_clicked(move |_| {
            let Some(item) = weak.upgrade().and_then(|li| li.item()).and_then(|o| super::item_of(&o)) else {
                return;
            };
            if item.depth == 0 && item.count > 1 {
                current_model(&selection).toggle(item.row.id);
            }
        });
        row.append(&arrow);
        let label = TextCell::new(0.0);
        label.widget.set_hexpand(true);
        let heading = sent.as_ref().map(|(folders, snippets)| {
            let lines = gtk::Box::new(gtk::Orientation::Vertical, 1);
            let top = gtk::Box::new(gtk::Orientation::Horizontal, 5);
            let sender = TextCell::new(0.0);
            sender.widget.set_hexpand(true);
            let date = gtk::Label::builder().css_classes(["dim"]).build();
            date_tooltip(&date, li);
            top.append(&sender.widget);
            top.append(&date);
            lines.append(&top);
            lines.append(&label.widget);
            let excerpt = snippets.cell(li);
            lines.append(&excerpt.widget);
            row.append(&lines);
            (sender, date, folders.clone(), excerpt)
        });
        if heading.is_none() { row.append(&label.widget); }
        with_context(&row, li, &ctx);
        li.set_child(Some(&row));
        let tags = tags.clone();
        let previous = Cell::new((None, 0, 0));
        bind_cell(li, move |item| {
            if heading.is_some() { arrow.set_visible(item.is_some_and(|i| i.depth > 0 || i.count > 1)); }
            let glyph = item
                .filter(|i| i.depth == 0 && i.count > 1)
                .map(|i| if i.open { "pan-down-symbolic" } else { "pan-end-symbolic" });
            let margin = item
                .filter(|i| i.depth > 0)
                .map_or(0, |i| 4 + 10 * i.depth.min(6) as i32);
            let count = item.map_or(0, |i| i.count);
            let (old_glyph, old_margin, old_count) = previous.replace((glyph, margin, count));
            if glyph != old_glyph || count != old_count {
                let tip = glyph.map(|_| {
                    let verb = if item.is_some_and(|i| i.open) { "Collapse" } else { "Expand" };
                    format!("{verb} conversation ({count} messages)")
                });
                arrow.set_tooltip_text(tip.as_deref());
                arrow.update_property(&[gtk::accessible::Property::Label(tip.as_deref().unwrap_or("Conversation"))]);
            }
            if glyph != old_glyph {
                let active = glyph.is_some();
                arrow.set_sensitive(active);
                arrow.set_focusable(active);
                arrow.set_cursor_from_name(active.then_some("pointer"));
                arrow.update_state(&[
                    gtk::accessible::State::Hidden(!active),
                    gtk::accessible::State::Expanded(glyph.map(|_| item.is_some_and(|i| i.open))),
                ]);
                arrow.set_glyph(glyph.map_or(Glyph::Empty, |_| Glyph::Expander(item.is_some_and(|i| i.open))));
            }
            if margin != old_margin {
                arrow.set_margin_start(margin);
            }
            if let Some((sender, date, folders, excerpt)) = &heading {
                excerpt.bind(item.filter(|i| i.row.has_body).map(|i| i.row.id));
                if let Some(i) = item {
                    sender.with_vip(&correspondent(i, folders), sender_style(i), i.row.vip);
                    let flag = if unread(i).flagged { "⚑ " } else { "" };
                    let clip = if i.row.attachment { "📎 " } else { "" };
                    date.set_text(&format!("{flag}{clip}{}", super::short_date(i.date)));
                } else {
                    sender.clear();
                    date.set_text("");
                }
            }
            match item {
                Some(i) => show_subject(&label, i, &tags),
                None => label.clear(),
            }
        });
    });
    gtk::ColumnViewColumn::new(Some("Subject"), Some(factory))
}

pub(super) fn mailbox_column(
    ctx: &CellTargets,
    names: &Rc<RefCell<super::Mailboxes>>,
    stripe: bool,
) -> gtk::ColumnViewColumn {
    let factory = gtk::SignalListItemFactory::new();
    let (ctx, names) = (ctx.clone(), names.clone());
    factory.connect_setup(move |_, li| {
        let li = li.downcast_ref::<gtk::ListItem>().unwrap();
        let dot = if stripe {
            let dot = gtk::DrawingArea::builder().hexpand(true).build();
            dot.add_css_class("account-stripe");
            dot.set_accessible_role(gtk::AccessibleRole::Img);
            dot
        } else { dot_area() };
        let color = Rc::new(Cell::new(None::<gdk::RGBA>));
        let paint = color.clone();
        dot.set_draw_func(move |_, cr, w, h| {
            if let Some(color) = paint.get() {
                cr.set_source_color(&color);
                if stripe {
                    cr.rectangle(f64::from((w - 4) / 2), 0., 4., f64::from(h));
                } else {
                    cr.arc((w / 2) as f64, (h / 2) as f64, DOT_SIZE as f64 / 2., 0., std::f64::consts::TAU);
                }
                let _ = cr.fill();
            }
        });
        // The stripe itself is the cell: no box/layout manager or second
        // accessibility/CSS node is needed for a single painted child.
        let (row, label): (gtk::Widget, _) = if stripe {
            (dot.clone().upcast(), None)
        } else {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 5);
            let label = TextCell::new(0.0);
            label.widget.set_hexpand(true);
            row.append(&dot);
            row.append(&label.widget);
            (row.upcast(), Some(label))
        };
        with_context(&row, li, &ctx);
        li.set_child(Some(&row));
        let names = names.clone();
        bind_cell(li, move |item| {
            let names = names.borrow();
            let mailbox = item.and_then(|i| names.get(&i.row.folder_id));
            let next = mailbox.and_then(|m| gtk::gdk::RGBA::parse(&m.color).ok());
            if color.replace(next) != next {
                dot.queue_draw();
            }
            if let Some(label) = &label {
                label.plain(mailbox.map_or("", |m| m.name.as_str()), Style::default());
            } else {
                let account = mailbox.map(|m| m.account.as_str());
                row.set_tooltip_text(account);
                row.update_property(&[gtk::accessible::Property::Label(account.unwrap_or(""))]);
            }
        });
    });
    gtk::ColumnViewColumn::new(Some(if stripe { "" } else { "Mailbox" }), Some(factory))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a GTK display"]
    fn reused_cells_clear_formatting() {
        gtk::init().unwrap();
        let text = TextCell::new(0.0);
        let notifications = Rc::new(Cell::new(0));
        let count = notifications.clone();
        text.widget
            .connect_notify_local(None, move |_, _| count.set(count.get() + 1));
        let warning = Style {
            unread: true,
            flagged: true,
            accent: Some("warn"),
        };
        let markup = "<span foreground=\"red\">A &amp; B</span>";
        text.marked_up(markup.into(), warning);
        assert_eq!(text.widget.text().as_deref(), Some("A & B"));
        assert!(text.widget.attributes().is_some());
        assert!(text.widget.has_css_class("warn"));
        let n = notifications.get();
        text.marked_up(markup.into(), warning);
        assert_eq!(notifications.get(), n);
        text.marked_up(markup.replace("red", "blue"), warning);
        assert!(notifications.get() > n);
        text.plain("A & B", Style::default());
        assert!(text.widget.attributes().is_none());
        for class in ["unread", "flagged", "warn"] {
            assert!(!text.widget.has_css_class(class));
        }
        text.clear();
        assert_eq!(text.widget.text().as_deref(), Some(""));
    }
}

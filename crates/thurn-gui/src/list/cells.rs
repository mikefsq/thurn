//! Column factories. Keep the widgets and their display state with the
//! recycled cell, never with all the headers in a folder.
use super::{ContextFn, Item, Tags, bind_cell, current_model, with_context};
use gtk::{gdk, glib, prelude::*};
use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
};
use thurn_core::store;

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
        let text = &*thurn_core::visible_text(text);
        if self.markup.take().is_some() {
            self.widget.set_attributes(None);
        }
        if self.widget.text().as_deref() != Some(text) {
            self.widget.set_text(Some(text));
        }
        self.apply_style(style);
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

pub(super) fn label_column(
    ctx: &ContextFn,
    title: &str,
    xalign: f32,
    text: impl Fn(&Item) -> Cow<'_, str> + 'static,
    classes: impl Fn(&Item) -> Style + 'static,
) -> gtk::ColumnViewColumn {
    let factory = gtk::SignalListItemFactory::new();
    let ctx = ctx.clone();
    let render = Rc::new(move |label: &TextCell, i: &Item| label.plain(&text(i), classes(i)));
    factory.connect_setup(move |_, li| {
        let li = li.downcast_ref::<gtk::ListItem>().unwrap();
        let label = TextCell::new(xalign);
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

pub(super) fn flag_column(ctx: &ContextFn) -> gtk::ColumnViewColumn {
    let factory = gtk::SignalListItemFactory::new();
    let ctx = ctx.clone();
    factory.connect_setup(move |_, li| {
        let li = li.downcast_ref::<gtk::ListItem>().unwrap();
        let button = gtk::Button::builder().css_classes(["flat", "message-flag"]).build();
        let icon = gtk::Label::new(None);
        button.set_child(Some(&icon));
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
        bind_cell(li, move |item| {
            let label = if let Some(i) = item.filter(|i| i.row.flags & store::FLAGGED != 0) {
                button.add_css_class("marked");
                let color = i.row.flag_color;
                icon.set_markup(&format!(r#"<span foreground="{}">⚑</span>"#, crate::marks::color_hex(color)));
                format!("Remove {} flag", color.name().to_lowercase())
            } else {
                button.remove_css_class("marked");
                icon.set_text("⚐");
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

pub(super) fn status_column(ctx: &ContextFn) -> gtk::ColumnViewColumn {
    status::column(ctx)
}

fn show_subject(label: &TextCell, i: &Item, tags: &Tags) {
    let mut subject = i.row.display_subject();
    if let std::borrow::Cow::Owned(clean) = thurn_core::visible_text(&subject) {
        subject = clean.into();
    }
    if i.count > 1 {
        use std::fmt::Write;
        let _ = write!(subject.to_mut(), "  ({})", i.count);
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

pub(super) fn subject_column(ctx: &ContextFn, selection: &gtk::MultiSelection, tags: &Tags) -> gtk::ColumnViewColumn {
    let factory = gtk::SignalListItemFactory::new();
    let (ctx, selection, tags) = (ctx.clone(), selection.clone(), tags.clone());
    factory.connect_setup(move |_, li| {
        let li = li.downcast_ref::<gtk::ListItem>().unwrap();
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        let arrow = gtk::Image::new();
        arrow.add_css_class("thread-arrow");
        let click = gtk::GestureClick::new();
        let selection = selection.clone();
        let weak = li.downgrade();
        click.connect_pressed(move |g, _, _, _| {
            let Some(item) = weak.upgrade().and_then(|li| li.item()).and_then(|o| super::item_of(&o)) else {
                return;
            };
            if item.depth == 0 && item.count > 1 {
                g.set_state(gtk::EventSequenceState::Claimed);
                current_model(&selection).toggle(item.row.id);
            }
        });
        arrow.add_controller(click);
        row.append(&arrow);
        let label = TextCell::new(0.0);
        label.widget.set_hexpand(true);
        row.append(&label.widget);
        with_context(&row, li, &ctx);
        li.set_child(Some(&row));
        let tags = tags.clone();
        let previous = Cell::new((None, 0));
        bind_cell(li, move |item| {
            let glyph = item
                .filter(|i| i.depth == 0 && i.count > 1)
                .map(|i| if i.open { "pan-down-symbolic" } else { "pan-end-symbolic" });
            let margin = item
                .filter(|i| i.depth > 0)
                .map_or(0, |i| 4 + 10 * i.depth.min(6) as i32);
            let (old_glyph, old_margin) = previous.replace((glyph, margin));
            if glyph != old_glyph {
                arrow.set_icon_name(glyph);
            }
            if margin != old_margin {
                arrow.set_margin_start(margin);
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
    ctx: &ContextFn,
    names: &Rc<RefCell<HashMap<i64, (String, String)>>>,
) -> gtk::ColumnViewColumn {
    let factory = gtk::SignalListItemFactory::new();
    let (ctx, names) = (ctx.clone(), names.clone());
    factory.connect_setup(move |_, li| {
        let li = li.downcast_ref::<gtk::ListItem>().unwrap();
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 5);
        let dot = dot_area();
        let color = Rc::new(Cell::new(None::<gdk::RGBA>));
        let paint = color.clone();
        dot.set_draw_func(move |_, cr, w, h| {
            if let Some(color) = paint.get() {
                cr.set_source_color(&color);
                cr.arc((w / 2) as f64, (h / 2) as f64, DOT_SIZE as f64 / 2., 0., std::f64::consts::TAU);
                let _ = cr.fill();
            }
        });
        let label = TextCell::new(0.0);
        label.widget.set_hexpand(true);
        row.append(&dot);
        row.append(&label.widget);
        with_context(&row, li, &ctx);
        li.set_child(Some(&row));
        let names = names.clone();
        bind_cell(li, move |item| {
            let names = names.borrow();
            let mailbox = item.and_then(|i| names.get(&i.row.folder_id));
            let next = mailbox.and_then(|(_, value)| gdk::RGBA::parse(value).ok());
            if color.replace(next) != next {
                dot.queue_draw();
            }
            label.plain(mailbox.map_or("", |(name, _)| name.as_str()), Style::default());
        });
    });
    gtk::ColumnViewColumn::new(Some("Mailbox"), Some(factory))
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

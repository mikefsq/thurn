//! Column factories. Keep the widgets and their display state with the
//! recycled cell, never with all the headers in a folder.
use super::{ContextFn, Item, Tags, bind_cell, current_model, with_context};
use gtk::{glib, prelude::*};
use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
};
use thurn_core::{compose::SentAction, store};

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

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Arrow {
    #[default]
    Hidden,
    Marked,
    Linked,
}

impl Arrow {
    fn for_row(row: Option<&store::Row>, action: SentAction) -> Self {
        let Some(r) = row else { return Self::Hidden };
        if r.sent_actions & action as u8 != 0 {
            return Self::Linked;
        }
        let marked = match action {
            SentAction::Reply => r.flags & store::ANSWERED != 0,
            SentAction::Forward => {
                r.flags & store::FORWARDED != 0
                    || r.keywords
                        .split_whitespace()
                        .any(|k| k.eq_ignore_ascii_case("$forwarded"))
            }
        };
        if marked { Self::Marked } else { Self::Hidden }
    }
}

mod status;

pub(super) fn status_column(ctx: &ContextFn) -> gtk::ColumnViewColumn {
    status::column(ctx)
}

fn show_subject(label: &TextCell, i: &Item, tags: &Tags) {
    let mut subject = i.row.display_subject();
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
        let arrow = gtk::Label::builder()
            .single_line_mode(true)
            .width_chars(2)
            .css_classes(["thread-arrow"])
            .build();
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
        let previous = Cell::new(("", 0));
        bind_cell(li, move |item| {
            let glyph = match item {
                Some(i) if i.depth == 0 && i.count > 1 => {
                    if i.open {
                        "▾"
                    } else {
                        "▸"
                    }
                }
                _ => "",
            };
            let margin = item
                .filter(|i| i.depth > 0)
                .map_or(0, |i| 4 + 10 * i.depth.min(6) as i32);
            let (old_glyph, old_margin) = previous.replace((glyph, margin));
            if glyph != old_glyph {
                arrow.set_text(glyph);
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
        let label = TextCell::new(0.0);
        with_context(&label.widget, li, &ctx);
        li.set_child(Some(&label.widget));
        let names = names.clone();
        bind_cell(li, move |item| {
            let markup = item.and_then(|i| {
                names.borrow().get(&i.row.folder_id).map(|(name, color)| {
                    format!(
                        "<span foreground=\"{color}\">●</span> {}",
                        glib::markup_escape_text(name)
                    )
                })
            });
            match markup {
                Some(text) => label.marked_up(text, Style::default()),
                None => label.clear(),
            }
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

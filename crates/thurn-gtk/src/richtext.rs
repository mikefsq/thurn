//! Compose plain or rich text in a GTK text view. Rich messages include HTML and a
//! plain-text alternative generated from the same content.

use gtk::prelude::*;
use gtk::{glib, pango};
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::rc::Rc;

pub struct RichEditor {
    pub view: gtk::TextView,
    /// Visible in rich-text mode.
    pub bar: gtk::ScrolledWindow,
    rich: Cell<bool>,
    /// Formatting to apply to the next insertion.
    pending: RefCell<BTreeSet<String>>,
    buttons: Vec<(&'static str, gtk::ToggleButton)>,
    size: gtk::DropDown,
    /// Suppress toggle handlers while synchronizing the toolbar with the cursor.
    syncing: Cell<bool>,
    /// Keep original image bytes alongside each displayed picture for MIME export.
    images: RefCell<Vec<(gtk::gdk::Texture, String, Vec<u8>)>>,
    /// Route clipboard files and plain-text-mode images to the attachment list.
    pub on_attach: RefCell<Option<AttachFn>>,
}

pub type AttachFn = Box<dyn Fn(Pasted)>;

pub enum Pasted {
    File(std::path::PathBuf),
    /// Clipboard image with its filename, MIME type and original bytes.
    Picture(String, String, Vec<u8>),
}

/// Prefer these clipboard formats in order to preserve encoded images. Fall back to PNG.
const CLIPBOARD_IMAGES: [&str; 4] = ["image/jpeg", "image/png", "image/gif", "image/webp"];

fn picture_name(mime: &str) -> String {
    let ext = match mime {
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "png",
    };
    format!("Pasted image.{ext}")
}

/// Recognized formats can be inserted inline in rich text.
fn image_type(name: &str) -> Option<&'static str> {
    let ext = name.rsplit('.').next()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => return None,
    })
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// Return the HTML list type and marker length in characters.
fn list_marker(line: &str) -> Option<(&'static str, usize)> {
    if line.starts_with("• ") {
        return Some(("ul", 2));
    }
    let digits = line.chars().take_while(|c| c.is_ascii_digit()).count();
    if line[digits..].starts_with(". ") && line[..digits].parse::<i32>().is_ok() {
        return Some(("ol", digits + 2));
    }
    None
}

fn html_line(block: Option<&str>, plain: &str, inner: &str) -> String {
    match block {
        Some("ul") => format!("<li>{inner}</li>"),
        Some("ol") => {
            let number = plain.split_once('.').expect("ordered list marker").0;
            format!("<li value=\"{number}\">{inner}</li>")
        }
        _ if inner.is_empty() => "<div><br></div>".into(),
        _ => format!("<div>{inner}</div>"),
    }
}

impl RichEditor {
    pub fn new() -> Rc<Self> {
        let view = gtk::TextView::builder()
            .wrap_mode(gtk::WrapMode::Word)
            .left_margin(10)
            .right_margin(10)
            .top_margin(8)
            .bottom_margin(8)
            .vexpand(true)
            .build();
        let buf = view.buffer();
        let table = buf.tag_table();
        for t in [
            gtk::TextTag::builder().name("b").weight(700).build(),
            gtk::TextTag::builder().name("i").style(pango::Style::Italic).build(),
            gtk::TextTag::builder().name("u").underline(pango::Underline::Single).build(),
            gtk::TextTag::builder().name("s").strikethrough(true).build(),
            gtk::TextTag::builder().name("big").scale(1.4).build(),
            gtk::TextTag::builder().name("small").scale(0.85).build(),
            gtk::TextTag::builder().name("quote").left_margin(28).foreground("#808080").build(),
        ] {
            table.add(&t);
        }

        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        bar.add_css_class("toolbar");
        let mut buttons = vec![];
        for (tag, label, tip) in [("b", "B", "Bold (Ctrl+B)"), ("i", "I", "Italic (Ctrl+I)"), ("u", "U", "Underline (Ctrl+U)"), ("s", "S", "Strikethrough")] {
            let t = gtk::ToggleButton::new();
            let l = gtk::Label::new(None);
            l.set_markup(&match tag {
                "b" => format!("<b>{label}</b>"),
                "i" => format!("<i>{label}</i>"),
                "u" => format!("<u>{label}</u>"),
                _ => format!("<s>{label}</s>"),
            });
            t.set_child(Some(&l));
            t.set_tooltip_text(Some(tip));
            bar.append(&t);
            buttons.push((tag, t));
        }
        let size = gtk::DropDown::from_strings(&["Normal", "Big", "Small"]);
        size.set_tooltip_text(Some("Text size"));
        bar.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        bar.append(&size);
        bar.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        let bullets = gtk::Button::with_label("• List");
        let numbers = gtk::Button::with_label("1. List");
        let quote = gtk::Button::with_label("❝ Quote");
        quote.set_tooltip_text(Some("Quote level: Ctrl+' more, Ctrl+Alt+' less"));
        let link = gtk::Button::with_label("Link…");
        let clear = gtk::Button::with_label("Clear Formatting");
        for b in [&bullets, &numbers, &quote, &link, &clear] {
            bar.append(b);
        }

        let ed = Rc::new(RichEditor {
            view,
            bar: crate::adaptive::toolbar(&bar, &[(&bullets, ""), (&numbers, ""), (&quote, ""), (&clear, "")]),
            rich: Cell::new(false),
            pending: RefCell::new(BTreeSet::new()),
            buttons,
            size,
            syncing: Cell::new(false),
            images: RefCell::new(vec![]),
            on_attach: RefCell::new(None),
        });

        for (tag, t) in &ed.buttons {
            let (w, tag) = (Rc::downgrade(&ed), *tag);
            t.connect_toggled(move |t| {
                if let Some(e) = w.upgrade()
                    && !e.syncing.get()
                {
                    e.style(tag, t.is_active());
                }
            });
        }
        let w = Rc::downgrade(&ed);
        ed.size.connect_selected_notify(move |d| {
            if let Some(e) = w.upgrade()
                && !e.syncing.get()
            {
                e.set_size(d.selected());
            }
        });
        let w = Rc::downgrade(&ed);
        bullets.connect_clicked(move |_| {
            if let Some(e) = w.upgrade() {
                e.list(false);
            }
        });
        let w = Rc::downgrade(&ed);
        numbers.connect_clicked(move |_| {
            if let Some(e) = w.upgrade() {
                e.list(true);
            }
        });
        let w = Rc::downgrade(&ed);
        quote.connect_clicked(move |_| {
            if let Some(e) = w.upgrade() {
                e.toggle_quote();
            }
        });
        let w = Rc::downgrade(&ed);
        link.connect_clicked(move |b| {
            if let Some(e) = w.upgrade() {
                e.link_dialog(b);
            }
        });
        let w = Rc::downgrade(&ed);
        clear.connect_clicked(move |_| {
            if let Some(e) = w.upgrade() {
                let buf = e.view.buffer();
                if let Some((a, b)) = buf.selection_bounds() {
                    buf.remove_all_tags(&a, &b);
                }
                e.pending.borrow_mut().clear();
                e.sync_buttons();
            }
        });

        let w = Rc::downgrade(&ed);
        ed.view.buffer().connect_local("insert-text", true, move |args| {
            let e = w.upgrade()?;
            if !e.rich.get() {
                return None;
            }
            let end = args.get(1)?.get::<gtk::TextIter>().ok()?;
            let len = args.get(2)?.get::<String>().ok()?.chars().count() as i32;
            let buf = e.view.buffer();
            let mut start = end;
            start.backward_chars(len);
            for t in e.pending.borrow().iter() {
                buf.apply_tag_by_name(t, &start, &end);
            }
            // Quote formatting applies to the entire paragraph.
            if start.starts_line() || end.has_tag(&buf.tag_table().lookup("quote")?) {
                let mut prev = start;
                if prev.backward_char() && prev.has_tag(&buf.tag_table().lookup("quote")?) {
                    buf.apply_tag_by_name("quote", &start, &end);
                }
            }
            None
        });
        let w = Rc::downgrade(&ed);
        ed.view.buffer().connect_mark_set(move |buf, iter, mark| {
            let Some(e) = w.upgrade() else { return };
            if mark.name().as_deref() != Some("insert") || !e.rich.get() {
                return;
            }
            let mut at = *iter;
            if !at.starts_line() {
                at.backward_char();  // Use the preceding character to determine formatting at the insertion point.
            }
            let names: BTreeSet<String> = at.tags().iter().filter_map(|t| t.name().map(|n| n.to_string())).filter(|n| !n.starts_with("link:") && n != "quote").collect();
            *e.pending.borrow_mut() = names;
            let _ = buf;
            e.sync_buttons();
        });
        let keys = gtk::EventControllerKey::new();
        let w = Rc::downgrade(&ed);
        keys.connect_key_pressed(move |_, key, _, mods| {
            let Some(e) = w.upgrade() else { return glib::Propagation::Proceed };
            if !mods.intersects(crate::SHORTCUT) {
                return glib::Propagation::Proceed;
            }
            if key == gtk::gdk::Key::apostrophe {
                e.quote_level(!mods.contains(gtk::gdk::ModifierType::ALT_MASK));
                return glib::Propagation::Stop;
            }
            if !e.rich.get() {
                return glib::Propagation::Proceed;
            }
            let tag = match key {
                gtk::gdk::Key::b | gtk::gdk::Key::B => "b",
                gtk::gdk::Key::i | gtk::gdk::Key::I => "i",
                gtk::gdk::Key::u | gtk::gdk::Key::U => "u",
                _ => return glib::Propagation::Proceed,
            };
            if let Some((_, t)) = e.buttons.iter().find(|(n, _)| *n == tag) {
                t.set_active(!t.is_active());
            }
            glib::Propagation::Stop
        });
        ed.view.add_controller(keys);
        // Paste images inline in rich text and attach them in plain text. Leave ordinary text to
        // GTK.
        let paste = gtk::EventControllerKey::new();
        paste.set_propagation_phase(gtk::PropagationPhase::Capture);
        let w = Rc::downgrade(&ed);
        paste.connect_key_pressed(move |_, key, _, mods| {
            let Some(e) = w.upgrade() else { return glib::Propagation::Proceed };
            if !mods.intersects(crate::SHORTCUT) || mods.contains(gtk::gdk::ModifierType::SHIFT_MASK) || !matches!(key, gtk::gdk::Key::v | gtk::gdk::Key::V) {
                return glib::Propagation::Proceed;
            }
            if e.paste_special() { glib::Propagation::Stop } else { glib::Propagation::Proceed }
        });
        ed.view.add_controller(paste);
        let drop = gtk::DropTarget::new(gtk::gdk::FileList::static_type(), gtk::gdk::DragAction::COPY);
        let w = Rc::downgrade(&ed);
        // Let the window handle drops that belong in the attachment list.
        drop.connect_accept(move |_, d| {
            w.upgrade().is_some_and(|e| e.rich.get()) && d.formats().contains_type(gtk::gdk::FileList::static_type())
        });
        let w = Rc::downgrade(&ed);
        drop.connect_drop(move |_, v, x, y| {
            let (Some(e), Ok(files)) = (w.upgrade(), v.get::<gtk::gdk::FileList>()) else { return false };
            let (bx, by) = e.view.window_to_buffer_coords(gtk::TextWindowType::Widget, x as i32, y as i32);
            if let Some(it) = e.view.iter_at_location(bx, by) {
                e.view.buffer().place_cursor(&it);
            }
            let mut any = false;
            for f in files.files() {
                let Some(p) = f.path() else { continue };
                let Some(mime) = image_type(&p.to_string_lossy()) else { continue };
                if let (Ok(bytes), Ok(t)) = (std::fs::read(&p), gtk::gdk::Texture::from_file(&f)) {
                    e.insert_image(t, mime, bytes);
                    any = true;
                }
            }
            any
        });
        ed.view.add_controller(drop);
        ed
    }

    pub fn is_rich(&self) -> bool {
        self.rich.get()
    }

    // Ignore spell checking, protected file placeholders and quote prefixes.
    // A pristine quoted message is restored from the original MIME alternative.
    pub(crate) fn loses_formatting(&self, intact: Option<(i32, i32)>) -> bool {
        let buf = self.view.buffer();
        (0..buf.line_count()).any(|line| {
            if intact.is_some_and(|(a, b)| (a..=b).contains(&line)) { return false; }
            self.runs(line).iter().any(|(_, tags)| tags.iter().any(|name| {
                matches!(name.as_str(), "b" | "i" | "u" | "s" | "big" | "small")
                    || name.starts_with("link:") || name.starts_with("img:")
            }))
        })
    }

    /// Plain mode preserves quote prefixes and list markers when discarding rich formatting.
    pub fn set_rich(&self, rich: bool) {
        if rich == self.rich.get() {
            return;
        }
        if !rich {
            let plain = self.to_plain();
            let buf = self.view.buffer();
            // set_text clears GTK's undo history. Leave unchanged text in place.
            if plain != self.text() || !self.images.borrow().is_empty() {
                buf.set_text(&plain);
            } else {
                buf.remove_all_tags(&buf.start_iter(), &buf.end_iter());
            }
            self.images.borrow_mut().clear();
            self.pending.borrow_mut().clear();
        } else {
            let text = self.text();
            self.rich.set(true);
            if text.lines().any(|line| line.starts_with('>')) { self.load_plain(&text); }
        }
        self.rich.set(rich);
        self.bar.set_visible(rich);
        self.view.remove_css_class(if rich { "body" } else { "rich" });
        self.view.add_css_class(if rich { "rich" } else { "body" });
    }

    fn text(&self) -> String {
        let buf = self.view.buffer();
        buf.text(&buf.start_iter(), &buf.end_iter(), false).to_string()
    }

    /// Convert plain-text quote prefixes to paragraph formatting in rich mode.
    pub fn load_plain(&self, text: &str) {
        let buf = self.view.buffer();
        buf.set_text("");
        let mut end = buf.end_iter();
        for (i, line) in text.split('\n').enumerate() {
            if i > 0 {
                buf.insert(&mut end, "\n");
            }
            if self.rich.get() && let Some(rest) = line.strip_prefix('>') {
                buf.insert_with_tags_by_name(&mut end, rest.strip_prefix(' ').unwrap_or(rest), &["quote"]);
            } else {
                buf.insert(&mut end, line);
            }
        }
        buf.place_cursor(&buf.start_iter());
    }

    fn sync_buttons(&self) {
        self.syncing.set(true);
        let p = self.pending.borrow();
        for (tag, t) in &self.buttons {
            t.set_active(p.contains(*tag));
        }
        self.size.set_selected(if p.contains("big") {
            1
        } else if p.contains("small") {
            2
        } else {
            0
        });
        self.syncing.set(false);
    }

    /// With no selection, update the style for subsequent typing.
    pub(crate) fn style(&self, tag: &str, on: bool) {
        let buf = self.view.buffer();
        if let Some((a, b)) = buf.selection_bounds() {
            if on {
                buf.apply_tag_by_name(tag, &a, &b);
            } else {
                buf.remove_tag_by_name(tag, &a, &b);
            }
        }
        let mut p = self.pending.borrow_mut();
        if on {
            p.insert(tag.to_string());
        } else {
            p.remove(tag);
        }
        drop(p);
        self.view.grab_focus();
    }

    fn set_size(&self, which: u32) {
        let buf = self.view.buffer();
        if let Some((a, b)) = buf.selection_bounds() {
            buf.remove_tag_by_name("big", &a, &b);
            buf.remove_tag_by_name("small", &a, &b);
        }
        let mut p = self.pending.borrow_mut();
        p.remove("big");
        p.remove("small");
        let tag = match which {
            1 => Some("big"),
            2 => Some("small"),
            _ => None,
        };
        if let Some(t) = tag {
            p.insert(t.to_string());
            if let Some((a, b)) = buf.selection_bounds() {
                buf.apply_tag_by_name(t, &a, &b);
            }
        }
        drop(p);
        self.view.grab_focus();
    }

    /// Include the cursor line when the selection is empty.
    fn lines(&self) -> (i32, i32) {
        let buf = self.view.buffer();
        match buf.selection_bounds() {
            Some((a, b)) => (a.line(), b.line()),
            None => {
                let l = buf.iter_at_mark(&buf.get_insert()).line();
                (l, l)
            }
        }
    }

    /// Applying the same list style twice removes the markers.
    pub(crate) fn list(&self, numbered: bool) {
        let buf = self.view.buffer();
        let (first, last) = self.lines();
        let line_text = |l: i32| -> String {
            let Some(s) = buf.iter_at_line(l) else { return String::new() };
            let mut e = s;
            e.forward_to_line_end();
            buf.text(&s, &e, false).to_string()
        };
        let all_marked = (first..=last).all(|l| list_marker(&line_text(l)).is_some_and(|(k, _)| (k == "ol") == numbered));
        for (n, l) in (first..=last).enumerate() {
            let text = line_text(l);
            let Some(mut s) = buf.iter_at_line(l) else { continue };
            if let Some((_, len)) = list_marker(&text) {
                let mut e = s;
                e.forward_chars(len as i32);
                buf.delete(&mut s, &mut e);
            }
            if !all_marked {
                let Some(mut s) = buf.iter_at_line(l) else { continue };
                let marker = if numbered { format!("{}. ", n + 1) } else { "• ".to_string() };
                buf.insert(&mut s, &marker);
            }
        }
        self.view.grab_focus();
    }

    /// Adjust quote depth by one level on every selected line.
    pub(crate) fn quote_level(&self, up: bool) {
        let buf = self.view.buffer();
        let (first, last) = self.lines();
        if self.rich.get() {
            let (Some(s), Some(mut e)) = (buf.iter_at_line(first), buf.iter_at_line(last)) else { return };
            e.forward_to_line_end();
            if up {
                buf.apply_tag_by_name("quote", &s, &e);
            } else {
                buf.remove_tag_by_name("quote", &s, &e);
            }
        } else {
            for l in first..=last {
                let Some(mut s) = buf.iter_at_line(l) else { continue };
                if up {
                    // Use compact nested quote prefixes such as “>> ”.
                    let mut next = s;
                    next.forward_char();
                    let quoted = buf.text(&s, &next, false) == ">";
                    buf.insert(&mut s, if quoted { ">" } else { "> " });
                } else {
                    let mut e = s;
                    e.forward_chars(2);
                    let head = buf.text(&s, &e, false).to_string();
                    let n = if head == "> " { 2 } else if head.starts_with('>') { 1 } else { 0 };
                    if n > 0 {
                        let mut e = s;
                        e.forward_chars(n);
                        buf.delete(&mut s, &mut e);
                    }
                }
            }
        }
        self.view.grab_focus();
    }

    pub(crate) fn toggle_quote(&self) {
        let buf = self.view.buffer();
        let (first, last) = self.lines();
        let (Some(s), Some(mut e)) = (buf.iter_at_line(first), buf.iter_at_line(last)) else { return };
        e.forward_to_line_end();
        let tag = buf.tag_table().lookup("quote").unwrap();
        if s.has_tag(&tag) {
            buf.remove_tag(&tag, &s, &e);
        } else {
            buf.apply_tag(&tag, &s, &e);
        }
        self.view.grab_focus();
    }

    fn link_dialog(self: &Rc<Self>, anchor: &gtk::Button) {
        let buf = self.view.buffer();
        let selected = buf.selection_bounds().map(|(a, b)| buf.text(&a, &b, false).to_string()).unwrap_or_default();
        let entry = gtk::Entry::builder()
            .placeholder_text("https://…")
            .text(if selected.starts_with("http") { selected.as_str() } else { "" })
            .width_chars(40)
            .build();
        let ok = gtk::Button::with_label("Link");
        let b = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        b.set_margin_start(6);
        b.set_margin_end(6);
        b.set_margin_top(6);
        b.set_margin_bottom(6);
        b.append(&entry);
        b.append(&ok);
        let pop = gtk::Popover::builder().child(&b).build();
        crate::dialogs::attach_popover(&pop, anchor, None);
        let (w, p2, e2) = (Rc::downgrade(self), pop.clone(), entry.clone());
        let apply = Rc::new(move || {
            let Some(ed) = w.upgrade() else { return };
            let url = e2.text().trim().to_string();
            p2.popdown();
            if !(url.starts_with("http://") || url.starts_with("https://") || url.starts_with("mailto:")) {
                return;
            }
            let buf = ed.view.buffer();
            let name = format!("link:{url}");
            let tag = buf.tag_table().lookup(&name).unwrap_or_else(|| {
                let t = gtk::TextTag::builder().name(&name).foreground("#3a7bd5").underline(pango::Underline::Single).build();
                buf.tag_table().add(&t);
                t
            });
            match buf.selection_bounds() {
                Some((a, b)) => buf.apply_tag(&tag, &a, &b),
                None => {
                    let mut at = buf.iter_at_mark(&buf.get_insert());
                    buf.insert_with_tags(&mut at, &url, &[&tag]);
                }
            }
            ed.view.grab_focus();
        });
        let a = apply.clone();
        ok.connect_clicked(move |_| a());
        entry.connect_activate(move |_| apply());
        pop.popup();
        entry.grab_focus();
    }

    fn runs(&self, line: i32) -> Vec<(String, BTreeSet<String>)> {
        let buf = self.view.buffer();
        let Some(mut at) = buf.iter_at_line(line) else { return vec![] };
        let mut end = at;
        end.forward_to_line_end();
        if at.ends_line() {
            return vec![];
        }
        let mut out = vec![];
        while at.offset() < end.offset() {
            let mut next = at;
            if !next.forward_to_tag_toggle(None::<&gtk::TextTag>) || next.offset() > end.offset() {
                next = end;
            }
            let mut tags: BTreeSet<String> = at.tags().iter().filter_map(|t| t.name().map(|n| n.to_string())).collect();
            // Keep the draft placeholder intact when a selection spanning it
            // is styled or linked. Its final link has its own formatting.
            if tags.contains("shared-file") {
                tags.clear();
            }
            // Keep images separate from adjacent text during serialization.
            let mut from = at;
            let mut it = at;
            while it.offset() < next.offset() {
                if let Some(n) = self.image_at(&it) {
                    if from.offset() < it.offset() {
                        out.push((buf.text(&from, &it, false).to_string(), tags.clone()));
                    }
                    let mut t = tags.clone();
                    t.insert(format!("img:{n}"));
                    out.push(("\u{fffc}".to_string(), t));
                    it.forward_char();
                    from = it;
                } else {
                    it.forward_char();
                }
            }
            if from.offset() < next.offset() {
                out.push((buf.text(&from, &next, false).to_string(), tags));
            }
            at = next;
        }
        out
    }

    fn line_is_quote(&self, line: i32) -> bool {
        let buf = self.view.buffer();
        let tag = buf.tag_table().lookup("quote").unwrap();
        buf.iter_at_line(line).is_some_and(|i| {
            let mut i = i;
            if i.ends_line() {
                return i.has_tag(&tag) || (i.backward_char() && i.has_tag(&tag));
            }
            i.has_tag(&tag) && !buf.tag_table().lookup("shared-file").is_some_and(|t| i.has_tag(&t))
        })
    }

    /// Handle clipboard files and images. Return false to let GTK paste ordinary text.
    fn paste_special(self: &Rc<Self>) -> bool {
        let cb = self.view.clipboard();
        let formats = cb.formats();
        let w = Rc::downgrade(self);
        if formats.contains_type(gtk::gdk::FileList::static_type()) {
            cb.read_value_async(gtk::gdk::FileList::static_type(), glib::Priority::DEFAULT, None::<&gtk::gio::Cancellable>, move |r| {
                let (Some(e), Ok(v)) = (w.upgrade(), r) else { return };
                let Ok(files) = v.get::<gtk::gdk::FileList>() else { return };
                for f in files.files() {
                    let Some(p) = f.path() else { continue };
                    if e.rich.get()
                        && let Some(mime) = image_type(&p.to_string_lossy())
                        && let (Ok(bytes), Ok(t)) = (std::fs::read(&p), gtk::gdk::Texture::from_file(&f))
                    {
                        e.insert_image(t, mime, bytes);
                        continue;
                    }
                    e.attach(Pasted::File(p));
                }
            });
            return true;
        }
        let as_is = CLIPBOARD_IMAGES.into_iter().find(|m| formats.contain_mime_type(m));
        if as_is.is_none() && !formats.contains_type(gtk::gdk::Texture::static_type()) {
            return false;
        }
        glib::spawn_future_local(async move {
            // Preserve the original image format when available to avoid re-encoding.
            let got: Option<(String, Vec<u8>)> = match as_is {
                Some(m) => async {
                    let (input, mime) = cb.read_future(&[m], glib::Priority::DEFAULT).await.ok()?;
                    let out = gtk::gio::MemoryOutputStream::new_resizable();
                    out.splice_future(&input, gtk::gio::OutputStreamSpliceFlags::CLOSE_SOURCE | gtk::gio::OutputStreamSpliceFlags::CLOSE_TARGET, glib::Priority::DEFAULT).await.ok()?;
                    Some((mime.to_string(), out.steal_as_bytes().to_vec()))
                }
                .await,
                None => None,
            };
            let got = match got {
                Some(g) => Some(g),
                None => cb.read_texture_future().await.ok().flatten().map(|t| ("image/png".to_string(), t.save_to_png_bytes().to_vec())),
            };
            let (Some(e), Some((mime, bytes))) = (w.upgrade(), got) else { return };
            if e.rich.get() {
                match gtk::gdk::Texture::from_bytes(&glib::Bytes::from(&bytes)) {
                    Ok(t) => e.insert_image(t, &mime, bytes),
                    Err(_) => e.attach(Pasted::Picture(picture_name(&mime), mime, bytes)),
                }
            } else {
                e.attach(Pasted::Picture(picture_name(&mime), mime, bytes));
            }
        });
        true
    }

    fn attach(&self, p: Pasted) {
        if let Some(f) = self.on_attach.borrow().as_ref() {
            f(p);
        }
    }

    pub fn insert_image(&self, texture: gtk::gdk::Texture, mime: &str, bytes: Vec<u8>) {
        if !self.rich.get() {
            return;
        }
        let buf = self.view.buffer();
        let mut at = buf.iter_at_mark(&buf.get_insert());
        buf.insert_paintable(&mut at, &texture);
        self.images.borrow_mut().push((texture, mime.to_string(), bytes));
    }

    /// Export MIME parts only for images still present in the document.
    pub fn inline_parts(&self) -> Vec<thurn_mail::compose::Carried> {
        let buf = self.view.buffer();
        let mut out = vec![];
        let mut it = buf.start_iter();
        loop {
            if let Some(p) = it.paintable()
                && let Some(i) = self.images.borrow().iter().position(|(t, _, _)| t.upcast_ref::<gtk::gdk::Paintable>() == &p)
            {
                let (_, mime, bytes) = &self.images.borrow()[i];
                let cid = format!("thurn-img-{i}@local");
                if !out.iter().any(|c: &thurn_mail::compose::Carried| c.name == cid) {
                    out.push(thurn_mail::compose::Carried { name: cid, content_type: mime.clone(), data: bytes.clone() });
                }
            }
            if !it.forward_char() {
                break;
            }
        }
        out
    }

    /// Map the embedded GTK image at this position back to its stored bytes.
    fn image_at(&self, it: &gtk::TextIter) -> Option<usize> {
        let p = it.paintable()?;
        self.images.borrow().iter().position(|(t, _, _)| t.upcast_ref::<gtk::gdk::Paintable>() == &p)
    }

    /// Insert the HTML subset produced by this editor, preserving supported formatting.
    pub fn insert_html(&self, at: &mut gtk::TextIter, html: &str) {
        self.insert_html_with(at, html, &[], false);
    }

    /// Clean HTML has no pictures or sender styles. Its nested block wrappers
    /// should not add empty lines each time the conversation is quoted.
    pub fn insert_clean_quote(&self, at: &mut gtk::TextIter, html: &str) {
        self.insert_html_with(at, html, &[], true);
    }

    /// Replace the draft body and resolve inline images by Content-ID.
    pub fn load_html(&self, html: &str, images: &[thurn_mail::compose::Carried]) {
        let buf = self.view.buffer();
        buf.set_text("");
        let mut at = buf.start_iter();
        self.insert_html_with(&mut at, html, images, false);
        buf.place_cursor(&buf.start_iter());
    }

    /// Resolve cid: references against the supplied message parts.
    fn insert_html_with(&self, at: &mut gtk::TextIter, html: &str, images: &[thurn_mail::compose::Carried], clean: bool) {
        let buf = self.view.buffer();
        // HTML5 parsing decodes both decimal and hexadecimal character references.
        let html = thurn_render::browser::for_editor(html);
        let body = html.as_str();
        let mut tags: Vec<String> = vec![];
        let mut list: Vec<(bool, usize)> = vec![];
        let mut first_line = true;
        let mut pre = false;
        let mut pictures = std::collections::HashMap::new();
        let mut rest = body;
        let unesc = |s: &str| s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&nbsp;", " ").replace("&amp;", "&");
        let newline = |at: &mut gtk::TextIter, first: &mut bool, tags: &[String]| {
            if !*first && (!clean || !at.starts_line()) {
                let names: Vec<&str> = tags.iter().filter(|t| *t == "quote").map(String::as_str).collect();
                buf.insert_with_tags_by_name(at, "\n", &names);
            }
            *first = false;
        };
        while !rest.is_empty() {
            match rest.find('<') {
                Some(0) => {
                    let Some(end) = rest.find('>') else { break };
                    let tag = &rest[1..end];
                    rest = &rest[end + 1..];
                    let closing = tag.starts_with('/');
                    let name = tag.trim_start_matches('/').split([' ', '/']).next().unwrap_or("").to_ascii_lowercase();
                    let mut pop = |n: &str| {
                        if let Some(i) = tags.iter().rposition(|t| t == n || (n == "a" && t.starts_with("link:"))) {
                            tags.remove(i);
                        }
                    };
                    match (name.as_str(), closing) {
                        ("b" | "strong", false) => tags.push("b".into()),
                        ("i" | "em", false) => tags.push("i".into()),
                        ("u", false) => tags.push("u".into()),
                        ("s" | "strike", false) => tags.push("s".into()),
                        ("b" | "strong", true) => pop("b"),
                        ("i" | "em", true) => pop("i"),
                        ("u", true) => pop("u"),
                        ("s" | "strike", true) => pop("s"),
                        ("span", false) => tags.push(if tag.contains("1.4em") { "big" } else if tag.contains(".85em") { "small" } else { "span" }.into()),
                        ("span", true) => {
                            if let Some(i) = tags.iter().rposition(|t| t == "big" || t == "small" || t == "span") {
                                tags.remove(i);
                            }
                        }
                        ("a", false) => {
                            let href = tag.split("href=\"").nth(1).and_then(|h| h.split('"').next()).unwrap_or("");
                            if !href.is_empty() { tags.push(format!("link:{}", unesc(href))); }
                        }
                        ("a", true) => pop("a"),
                        ("blockquote", false) => {
                            if clean { newline(at, &mut first_line, &tags); }
                            tags.push("quote".into());
                        }
                        ("pre", _) if clean => {
                            newline(at, &mut first_line, &tags);
                            pre = !closing;
                        }
                        ("blockquote", true) => pop("quote"),
                        ("ul", false) => list.push((false, 0)),
                        ("ol", false) => list.push((true, 0)),
                        ("ul" | "ol", true) => {
                            list.pop();
                        }
                        ("h1" | "h2" | "h3" | "h4" | "h5" | "h6", false) => {
                            newline(at, &mut first_line, &tags);
                            tags.push("b".into());
                            tags.push("big".into());
                        }
                        ("h1" | "h2" | "h3" | "h4" | "h5" | "h6", true) => {
                            pop("big");
                            pop("b");
                        }
                        ("div" | "p" | "tr", false) => newline(at, &mut first_line, &tags),
                        ("th" | "td", false) => {
                            if !at.starts_line() { buf.insert(at, "    "); }
                            if name == "th" { tags.push("b".into()); }
                        }
                        ("th", true) => pop("b"),
                        ("img", _) => {
                            let Some(cid) = tag.split("src=\"cid:").nth(1).and_then(|c| c.split('"').next()) else { continue };
                            let cid = unesc(cid);
                            // Multiple references must not decode or attach the same picture repeatedly.
                            let texture = pictures.entry(cid.clone()).or_insert_with(|| {
                                let p = images.iter().find(|p| p.name == cid)?;
                                let t = gtk::gdk::Texture::from_bytes(&glib::Bytes::from(&p.data)).ok()?;
                                self.images.borrow_mut().push((t.clone(), p.content_type.clone(), p.data.clone()));
                                Some(t)
                            });
                            if let Some(t) = texture.as_ref() {
                                buf.insert_paintable(at, t);
                                first_line = false;
                            }
                        }
                        ("br", _) if clean && at.starts_line() && !first_line => buf.insert(at, "\n"),
                        ("br", _) if !rest.starts_with("</div>") => newline(at, &mut first_line, &tags),
                        ("li", false) => {
                            newline(at, &mut first_line, &tags);
                            if let Some(l) = list.last_mut() {
                                let value = tag.split_once(" value=\"").and_then(|(_, s)| s.split_once('"')).and_then(|(n, _)| n.parse().ok());
                                l.1 = value.unwrap_or_else(|| l.1.saturating_add(1));
                                let marker = if l.0 { format!("{}. ", l.1) } else { "• ".into() };
                                buf.insert(at, &marker);
                            }
                        }
                        _ => {}
                    }
                }
                found => {
                    let n = found.unwrap_or(rest.len());
                    let mut text = unesc(&rest[..n]);
                    rest = &rest[n..];
                    if clean && !pre {
                        // Follow HTML whitespace rules rather than quoting source indentation.
                        let mut space = at.starts_line() || (at.offset() > 0 && {
                            let mut prev = *at;
                            prev.backward_char() && prev.char() == ' '
                        });
                        text = text.replace(['\n', '\r', '\t', '\x0c'], " ");
                        text.retain(|c| {
                            let duplicate = space && c == ' ';
                            space = c == ' ';
                            !duplicate
                        });
                        if text.is_empty() { continue; }
                    } else if !pre && text.trim().is_empty() && text.contains('\n') {
                        continue;  // Ignore indentation whitespace between HTML tags.
                    }
                    let start = at.offset();
                    buf.insert(at, &text);
                    first_line = false;
                    let s = buf.iter_at_offset(start);
                    for t in &tags {
                        if t == "span" {
                            continue;
                        }
                        if t.starts_with("link:") && buf.tag_table().lookup(t).is_none() {
                            buf.tag_table().add(&gtk::TextTag::builder().name(t).foreground("#3a7bd5").underline(pango::Underline::Single).build());
                        }
                        buf.apply_tag_by_name(t, &s, at);
                    }
                }
            }
        }
    }

    /// Serialize quotes with > prefixes and append destinations to link labels.
    pub fn to_plain(&self) -> String {
        if !self.rich.get() {
            return self.text();
        }
        let buf = self.view.buffer();
        let mut out = vec![];
        for l in 0..buf.line_count() {
            let mut line = String::new();
            for (text, tags) in self.runs(l) {
                if tags.iter().any(|t| t.starts_with("img:")) {
                    line.push_str("[image]");
                    continue;
                }
                line.push_str(&text);
                if let Some(url) = tags.iter().find_map(|t| t.strip_prefix("link:"))
                    && url != text
                {
                    line.push_str(&format!(" <{url}>"));
                }
            }
            out.push(if self.line_is_quote(l) { format!("> {line}") } else { line });
        }
        out.join("\n")
    }

    /// Use one div per editor line to preserve paragraph breaks in HTML mail.
    pub fn to_html(&self) -> String {
        self.html_lines(0..self.view.buffer().line_count())
    }

    pub(super) fn html_lines(&self, lines: std::ops::Range<i32>) -> String {
        let mut body = String::new();
        let mut open: Option<&'static str> = None;
        let close = |body: &mut String, open: &mut Option<&'static str>| {
            if let Some(t) = open.take() {
                body.push_str(&format!("</{t}>"));
            }
        };
        for l in lines {
            let runs = self.runs(l);
            let plain: String = runs.iter().map(|(t, _)| t.as_str()).collect();
            let quote = self.line_is_quote(l);
            let list = list_marker(&plain);
            let block = if quote {
                Some("blockquote")
            } else {
                list.map(|(k, _)| k)
            };
            if open != block {
                close(&mut body, &mut open);
                if let Some(b) = block {
                    body.push_str(match b {
                        "blockquote" => "<blockquote style=\"margin:0 0 0 .8ex;border-left:2px solid #ccc;padding-left:1ex;color:#555\">",
                        "ul" => "<ul>",
                        _ => "<ol>",
                    });
                    open = Some(b);
                }
            }
            // HTML list elements supply their own markers.
            let mut skip = list.filter(|_| !quote).map(|(_, n)| n).unwrap_or(0);
            let mut inner = String::new();
            for (text, tags) in &runs {
                let text: String = if skip > 0 {
                    let n = text.chars().count().min(skip);
                    skip -= n;
                    text.chars().skip(n).collect()
                } else {
                    text.clone()
                };
                if text.is_empty() {
                    continue;
                }
                if let Some(n) = tags.iter().find_map(|t| t.strip_prefix("img:")) {
                    inner.push_str(&format!("<img src=\"cid:thurn-img-{n}@local\" alt=\"\" style=\"max-width:100%\">"));
                    continue;
                }
                let mut s = esc(&text);
                if tags.contains("b") {
                    s = format!("<b>{s}</b>");
                }
                if tags.contains("i") {
                    s = format!("<i>{s}</i>");
                }
                if tags.contains("u") {
                    s = format!("<u>{s}</u>");
                }
                if tags.contains("s") {
                    s = format!("<s>{s}</s>");
                }
                if tags.contains("big") {
                    s = format!("<span style=\"font-size:1.4em\">{s}</span>");
                }
                if tags.contains("small") {
                    s = format!("<span style=\"font-size:.85em\">{s}</span>");
                }
                if let Some(url) = tags.iter().find_map(|t| t.strip_prefix("link:")) {
                    s = format!("<a href=\"{}\">{s}</a>", esc(url));
                }
                inner.push_str(&s);
            }
            body.push_str(&html_line(block, &plain, &inner));
        }
        close(&mut body, &mut open);
        format!(
            "<!DOCTYPE html><html><head><meta charset=\"utf-8\"></head><body style=\"font-family:sans-serif;font-size:14px\">{body}</body></html>"
        )
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn preserves_the_typed_list_number() {
        let line = "3. December";
        let (kind, marker) = super::list_marker(line).unwrap();
        assert_eq!(super::html_line(Some(kind), line, &line[marker..]), "<li value=\"3\">December</li>");
    }
}

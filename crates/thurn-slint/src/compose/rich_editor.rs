//! Message editor for plain and rich text. Rich messages carry HTML and a plain-text form of the same content.
use crate::{rich_doc::*, rich_view::{Look, View}};
use parley::Affinity;
use slint::{SharedString, platform::Key};
use std::{cell::{Cell, RefCell}, ops::Range, path::{Path, PathBuf}, rc::{Rc, Weak}, time::{Duration, Instant}};
use thurn_app::runtime;
use thurn_mail::{compose::{Carried, Draft, RichQuote}, sharing::Pending};

/// Clipboard content for the attachment list.
pub enum Pasted {
    File(PathBuf),
    /// File name, MIME type and bytes.
    Picture(String, String, Vec<u8>),
}

/// What the window shows. Lengths are logical.
#[derive(Default)]
pub struct Shown {
    pub picture: slint::Image,
    pub downloads: Vec<(kurbo::Rect, String)>,
    pub picture_size: (f32, f32),
    pub content_height: f32,
    pub scroll: f32,
    /// x, y and height in the visible part.
    pub caret: (f32, f32, f32),
    pub caret_width: f32,
    pub moving: bool,
    pub selected: bool,
    pub rich: bool,
    pub bits: u8,
    pub can_undo: bool,
    pub can_redo: bool,
    pub line: SharedString,
    pub line_caret: i32,
    pub word: SharedString,
    pub suggestions: Vec<SharedString>,
}

/// Window side of the editor. Implement it with `rich_host!`.
pub trait Host: 'static {
    fn look(&self) -> Option<Look>;
    fn scroll(&self) -> f32;
    fn show(&self, shown: Shown);
    fn focus(&self);
    /// Move the keyboard to the next or previous control.
    fn leave(&self, back: bool);
    fn connect(&self, editor: Weak<RichEditor>);
}

/// `rich_host!(crate::ui::compose => ComposeWindow);` for a window with a RichTextEditor inside.
/// The area's .slint file must export RichText, RichState and RichDownload.
#[macro_export]
macro_rules! rich_host {
    ($area:path => $window:ident) => {
        const _: () = {
            use $area as area;
            use slint::ComponentHandle as _;
            impl $crate::rich_editor::Host for slint::Weak<area::$window> {
                fn look(&self) -> Option<$crate::rich_view::Look> {
                    let w = self.upgrade()?;
                    let t = w.global::<area::RichText>();
                    let rgba = |c: slint::Color| [c.red(), c.green(), c.blue(), c.alpha()];
                    Some($crate::rich_view::Look { width: t.get_width(), height: t.get_height(), font: t.get_font(),
                        scale: w.window().scale_factor(), ink: rgba(t.get_ink()), selection: rgba(t.get_selection()) })
                }
                fn scroll(&self) -> f32 { self.upgrade().map_or(0., |w| -w.global::<area::RichText>().get_scroll()) }
                fn show(&self, s: $crate::rich_editor::Shown) {
                    use $crate::rich_doc::*;
                    let Some(w) = self.upgrade() else { return };
                    let t = w.global::<area::RichText>();
                    use slint::Model as _;
                    let old = t.get_state();
                    let rev = old.rev.wrapping_add(1);
                    let downloads: Vec<_> = s.downloads.into_iter().map(|(r, block)| area::RichDownload {
                        x: r.x0 as f32, y: r.y0 as f32, width: r.width() as f32, height: r.height() as f32, block: block.into(),
                    }).collect();
                    // A refresh between pointer down and up must keep the pressed button alive.
                    let downloads = if old.downloads.iter().eq(downloads.iter().cloned()) { old.downloads }
                        else { slint::ModelRc::new(slint::VecModel::from(downloads)) };
                    t.set_state(area::RichState {
                        downloads,
                        picture: s.picture, picture_width: s.picture_size.0, picture_height: s.picture_size.1, content_height: s.content_height,
                        caret_x: s.caret.0, caret_y: s.caret.1, caret_height: s.caret.2, caret_width: s.caret_width, moving: s.moving, selected: s.selected, rich: s.rich,
                        bold: s.bits & BOLD != 0, italic: s.bits & ITALIC != 0, underline: s.bits & UNDERLINE != 0, strike: s.bits & STRIKE != 0,
                        size: if s.bits & BIG != 0 { 1 } else if s.bits & SMALL != 0 { 2 } else { 0 },
                        can_undo: s.can_undo, can_redo: s.can_redo, line: s.line, line_caret: s.line_caret, word: s.word,
                        suggestions: slint::ModelRc::new(slint::VecModel::from(s.suggestions)), rev,
                    });
                    t.set_scroll(-s.scroll);
                }
                fn focus(&self) {
                    if let Some(w) = self.upgrade() { let t = w.global::<area::RichText>(); t.set_focus_ask(t.get_focus_ask() + 1); }
                }
                fn leave(&self, back: bool) {
                    use slint::platform::{Key, WindowEvent};
                    let Some(w) = self.upgrade() else { return };
                    // The window moves the focus only for a Tab without modifiers.
                    for text in [Key::Control, Key::Meta] { w.window().dispatch_event(WindowEvent::KeyReleased { text: text.into() }); }
                    w.window().dispatch_event(WindowEvent::KeyPressed { text: if back { Key::Backtab } else { Key::Tab }.into() });
                }
                fn connect(&self, editor: std::rc::Weak<$crate::rich_editor::RichEditor>) {
                    let Some(w) = self.upgrade() else { return };
                    let t = w.global::<area::RichText>();
                    let e = editor.clone();
                    t.on_resized(move || if let Some(e) = e.upgrade() { e.resized() });
                    let e = editor.clone();
                    t.on_scrolled(move || if let Some(e) = e.upgrade() { e.scrolled() });
                    let e = editor.clone();
                    t.on_key(move |text, control, alt, shift, meta| e.upgrade().is_some_and(|e| e.key(&text, $crate::rich_editor::Held { control, alt, shift, meta })));
                    let e = editor.clone();
                    t.on_edited(move |line| if let Some(e) = e.upgrade() { e.typed(&line) });
                    let e = editor.clone();
                    t.on_preedit(move |text| if let Some(e) = e.upgrade() { e.preedit(&text) });
                    let e = editor.clone();
                    t.on_pressed(move |x, y, shift| if let Some(e) = e.upgrade() { e.press(x, y, shift) });
                    let e = editor.clone();
                    t.on_dragged(move |x, y| if let Some(e) = e.upgrade() { e.drag(x, y) });
                    let e = editor.clone();
                    t.on_released(move |copy| if let Some(e) = e.upgrade() { e.release(copy) });
                    let e = editor.clone();
                    t.on_middle_pressed(move |x, y| if let Some(e) = e.upgrade() { e.middle_press(x, y) });
                    let e = editor.clone();
                    t.on_right_pressed(move |x, y| if let Some(e) = e.upgrade() { e.right_press(x, y) });
                    let e = editor.clone();
                    t.on_act(move |name, value| if let Some(e) = e.upgrade() { e.act(&name, &value) });
                    let e = editor.clone();
                    t.on_selected_text(move || e.upgrade().map(|e| e.selected_text().into()).unwrap_or_default());
                    let e = editor.clone();
                    t.on_value(move |_rev| e.upgrade().map(|e| e.text().into()).unwrap_or_default());
                    t.on_emojis(|group, search| $crate::rich_editor::emojis(group as usize, &search));
                    t.on_emoji_name(|emoji| emojis::get(&emoji).map(|e| e.name().into()).unwrap_or_default());
                    let e = editor.clone();
                    t.on_can_drop(move |data| e.upgrade().is_some_and(|e| e.can_drop(&data)));
                    let e = editor.clone();
                    t.on_dropped(move |data, x, y| if let Some(e) = e.upgrade() { e.drop_files(&data, x, y) });
                }
            }
        };
    };
}

#[derive(Clone, Copy, Default)]
pub struct Held { pub control: bool, pub alt: bool, pub shift: bool, pub meta: bool }

#[derive(Clone, Copy, PartialEq)]
enum Kind { Insert, Backspace, Delete, Other }

struct Op { at: Pos, old: Fragment, new: Fragment, kind: Kind }

struct Step { ops: Vec<Op>, before: (Pos, Pos), after: (Pos, Pos) }

/// Quoted message with both source forms. Tracked only while the user leaves it unedited.
struct Quote {
    source: Box<RichQuote>,
    reply: bool,
    start: Pos,
    end: Pos,
    rendered: String,
}

#[derive(Default)]
struct State {
    doc: Doc,
    view: View,
    caret: Pos,
    anchor: Pos,
    affinity: Affinity,
    /// Column that Up and Down keep.
    goal: Option<f32>,
    /// Styles of the next typed text.
    pending: u8,
    undo: Vec<Step>,
    redo: Vec<Step>,
    /// Edits of the current step.
    group: Option<Vec<Op>>,
    /// Next typing starts a new undo step.
    sealed: bool,
    quote: Option<Quote>,
    clicks: u8,
    last_click: Option<(Instant, f32, f32)>,
    /// Word or line first selected by a double or triple click.
    origin: (Pos, Pos),
    /// Mouse went down on the selection. Holds the drop place once it moves.
    moving: Option<Option<Pos>>,
    /// The Insert key makes typing replace the text after the caret.
    overwrite: bool,
    /// Misspelled word of the open menu.
    target: Option<(Pos, Pos)>,
    suggestions: Vec<SharedString>,
}

/// Copied text with its styles and pictures, for pasting inside this program.
struct Copied { text: String, fragment: Fragment, pictures: Vec<Rc<Picture>> }

thread_local! {
    static COPIED: RefCell<Option<Copied>> = const { RefCell::new(None) };
    /// Files and picture of the clipboard in tests.
    #[cfg(test)]
    pub static CLIPBOARD: RefCell<Option<Clip>> = const { RefCell::new(None) };
}

pub enum Clip { Files(Vec<PathBuf>), Picture(Vec<u8>) }

#[cfg(test)]
fn clipboard() -> Option<Clip> { CLIPBOARD.take() }

#[cfg(not(test))]
fn clipboard() -> Option<Clip> {
    let mut c = arboard::Clipboard::new().inspect_err(|e| log::warn!("cannot reach clipboard: {e}")).ok()?;
    if let Some(files) = c.get().file_list().ok().filter(|f| !f.is_empty()) { return Some(Clip::Files(files)); }
    // Spreadsheets and word processors add a picture of the text.
    if c.get_text().is_ok_and(|t| !t.is_empty()) { return None; }
    let image = c.get_image().ok()?;
    let rgba = image::RgbaImage::from_raw(image.width as u32, image.height as u32, image.bytes.into_owned())?;
    let mut png = std::io::Cursor::new(vec![]);
    rgba.write_to(&mut png, image::ImageFormat::Png).ok()?;
    Some(Clip::Picture(png.into_inner()))
}

/// MIME type of files that go into rich text.
const HAS_PRIMARY: bool = cfg!(any(test, target_os = "linux"));

#[cfg(test)]
thread_local! { static PRIMARY: RefCell<String> = const { RefCell::new(String::new()) }; }

#[cfg(test)]
fn set_primary(text: String) { PRIMARY.set(text); }

#[cfg(test)]
fn primary() -> String { PRIMARY.with_borrow(Clone::clone) }

// The owner must live as long as others may ask for the text.
#[cfg(all(not(test), target_os = "linux"))]
thread_local! { static PRIMARY: RefCell<Option<arboard::Clipboard>> = RefCell::new(arboard::Clipboard::new().ok()); }

#[cfg(all(not(test), target_os = "linux"))]
fn set_primary(text: String) {
    use arboard::SetExtLinux;
    PRIMARY.with_borrow_mut(|c| if let Some(c) = c && let Err(e) = c.set().clipboard(arboard::LinuxClipboardKind::Primary).text(text) {
        log::warn!("cannot share selection: {e}");
    });
}

#[cfg(all(not(test), target_os = "linux"))]
fn primary() -> String {
    use arboard::GetExtLinux;
    PRIMARY.with_borrow_mut(|c| c.as_mut().and_then(|c| c.get().clipboard(arboard::LinuxClipboardKind::Primary).text().ok()).unwrap_or_default())
}

#[cfg(not(any(test, target_os = "linux")))]
fn set_primary(_: String) {}

#[cfg(not(any(test, target_os = "linux")))]
fn primary() -> String { String::new() }

/// The search looks at names and shortcodes of all groups. Every word must occur.
pub fn emojis(group: usize, search: &str) -> slint::ModelRc<SharedString> {
    let search = search.to_lowercase();
    let words: Vec<_> = search.split_whitespace().collect();
    let fits = |e: &emojis::Emoji| if words.is_empty() { e.group() as usize == group }
        else { words.iter().all(|w| e.name().to_lowercase().contains(w) || e.shortcodes().any(|c| c.contains(w))) };
    // shortcut: fixed version so system fonts have the picture, raise it when they catch up.
    let known = |e: &&emojis::Emoji| e.unicode_version() <= emojis::UnicodeVersion::new(15, 1);
    slint::ModelRc::new(slint::VecModel::from_iter(emojis::iter().filter(known).filter(|e| fits(e)).map(|e| e.as_str().into())))
}

fn image_type(path: &Path) -> Option<&'static str> {
    Some(match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => return None,
    })
}

fn quote_style(style: &mut Style, on: bool) { if on { style.bits |= QUOTE } else { style.bits &= !QUOTE } }

/// Where a position goes when a..b becomes text that ends at `end`.
/// At an insertion point it goes after the new text if `after`.
fn moved(p: Pos, a: Pos, b: Pos, end: Pos, after: bool) -> Pos {
    if p < a { p }
    else if p <= b && !(p == b && after) { if after { end } else { a } }
    else { Pos { line: p.line - b.line + end.line, byte: if p.line == b.line { p.byte - b.byte + end.byte } else { p.byte } } }
}

fn word_char(c: char) -> bool { c.is_alphanumeric() || c == '_' }

fn is_word(text: &str, at: usize) -> bool {
    let c = text[at..].chars().next().unwrap_or(' ');
    word_char(c) || (matches!(c, '\'' | '’') && text[..at].chars().next_back().is_some_and(word_char)
        && text[at + c.len_utf8()..].chars().next().is_some_and(word_char))
}

impl State {
    fn selection(&self) -> Option<(Pos, Pos)> {
        (self.caret != self.anchor).then(|| (self.caret.min(self.anchor), self.caret.max(self.anchor)))
    }

    /// Lines of the selection, or the caret line.
    fn lines(&self) -> (usize, usize) { (self.caret.line.min(self.anchor.line), self.caret.line.max(self.anchor.line)) }

    /// Every edit goes through here. Positions move with the text around them.
    fn change(&mut self, a: Pos, b: Pos, new: Fragment, kind: Kind) -> Pos {
        let end = self.replace(a, b, new, kind);
        for p in [&mut self.caret, &mut self.anchor] { *p = moved(*p, a, b, end, true); }
        end
    }

    fn replace(&mut self, a: Pos, b: Pos, new: Fragment, kind: Kind) -> Pos {
        let count = new.len();
        let copy = new.clone();
        let (old, end) = self.doc.splice(a, b, new);
        self.view.splice(&self.doc, a.line, b.line - a.line + 1, count);
        if let Some(q) = &mut self.quote {
            q.start = moved(q.start, a, b, end, true);
            q.end = moved(q.end, a, b, end, false);
        }
        self.redo.clear();
        let op = Op { at: a, old, new: copy, kind };
        match &mut self.group {
            Some(ops) => ops.push(op),
            None => self.record(vec![op], (self.anchor, self.caret)),
        }
        end
    }

    fn record(&mut self, ops: Vec<Op>, before: (Pos, Pos)) {
        if ops.is_empty() { return; }
        self.undo.push(Step { ops, before, after: before });
        self.sealed = false;
    }

    /// Join typing with the step before it: words grow, spaces and line ends start a new step.
    fn chain(&mut self, sealed: bool) {
        let n = self.undo.len();
        if sealed || n < 2 { return; }
        let ([prev], [next]) = (&self.undo[n - 2].ops[..], &self.undo[n - 1].ops[..]) else { return };
        if prev.kind != next.kind { return; }
        let space = |s: &str| s.chars().all(char::is_whitespace);
        let joined = match next.kind {
            Kind::Insert => {
                let (p, t) = (fragment_text(&prev.new), fragment_text(&next.new));
                if next.at != after(prev.at, &prev.new) || t.chars().count() > 1000 || p.contains('\n') || t.contains('\n') { return; }
                if !(p.ends_with(char::is_whitespace) && space(&t)) && (t.starts_with(char::is_whitespace) || (t.chars().count() > 1 && t.contains(char::is_whitespace))) { return; }
                Op { at: prev.at, old: prev.old.clone(), new: concat(&prev.new, &next.new), kind: Kind::Insert }
            }
            Kind::Backspace if after(next.at, &next.old) == prev.at => Op { at: next.at, old: concat(&next.old, &prev.old), new: next.new.clone(), kind: Kind::Backspace },
            Kind::Delete if next.at == prev.at && (!fragment_text(&next.old).contains(char::is_whitespace) || space(&fragment_text(&prev.old))) =>
                Op { at: prev.at, old: concat(&prev.old, &next.old), new: next.new.clone(), kind: Kind::Delete },
            _ => return,
        };
        let step = self.undo.pop().unwrap();
        let last = self.undo.last_mut().unwrap();
        last.ops = vec![joined];
        last.after = step.after;
    }

    /// One undo step for all edits inside. Restores nothing by itself.
    fn step(&mut self, edit: impl FnOnce(&mut Self)) {
        let before = (self.anchor, self.caret);
        let sealed = self.sealed;
        self.group = Some(vec![]);
        edit(self);
        let ops = self.group.take().unwrap_or_default();
        if ops.is_empty() { return; }
        self.record(ops, before);
        self.undo.last_mut().unwrap().after = (self.anchor, self.caret);
        self.chain(sealed);
    }

    fn travel(&mut self, back: bool) {
        let Some(step) = (if back { &mut self.undo } else { &mut self.redo }).pop() else { return };
        let redo = std::mem::take(&mut self.redo);
        self.group = Some(vec![]);
        let mut go = |op: &Op, from: &Fragment, to: &Fragment| {
            let mut to = to.clone();
            // Styles from before a switch to plain text stay away.
            if !self.doc.rich { for p in &mut to { *p = fragment(&p.text, &Style::default()).remove(0); } }
            self.replace(op.at, after(op.at, from), to, Kind::Other);
        };
        if back { for op in step.ops.iter().rev() { go(op, &op.new, &op.old); } } else { for op in &step.ops { go(op, &op.old, &op.new); } }
        self.group = None;
        self.redo = redo;
        let (anchor, caret) = if back { step.before } else { step.after };
        (self.anchor, self.caret) = (self.doc.clamp(anchor), self.doc.clamp(caret));
        if back { self.redo.push(step) } else { self.undo.push(step) }
        self.sealed = true;
        self.goal = None;
    }

    fn forget_history(&mut self) {
        self.undo.clear();
        self.redo.clear();
        self.sealed = true;
    }

    fn restyle(&mut self, a: Pos, b: Pos, change: &dyn Fn(&mut Style)) {
        let mut part = Doc { paras: self.doc.slice(a, b), ..Doc::default() };
        let end = part.end();
        part.restyle(Pos::default(), end, change);
        self.replace(a, b, part.paras, Kind::Other);
    }

    /// Delete what the user may delete. Protected lines stay.
    fn delete(&mut self, a: Pos, b: Pos, kind: Kind) {
        let mut parts: Vec<(Pos, Pos)> = vec![];
        for line in a.line..=b.line {
            let from = if line == a.line { a.byte } else { 0 };
            let p = &self.doc.paras[line];
            let to = if line == b.line { b.byte } else { p.text.len() };
            let mut add = |x: Pos, y: Pos| match parts.last_mut() {
                Some(last) if last.1 == x => last.1 = y,
                _ => parts.push((x, y)),
            };
            for (r, s) in p.runs() {
                let (x, y) = (r.start.max(from), r.end.min(to));
                if x < y && !s.has(SHARED) { add(Pos { line, byte: x }, Pos { line, byte: y }); }
            }
            // Line ends inside a shared block stay.
            if line < b.line && !p.end.has(SHARED) { add(self.doc.line_end(line), Pos { line: line + 1, byte: 0 }); }
        }
        for (x, y) in parts.into_iter().rev() { self.change(x, y, fragment("", &Style::default()), kind); }
        self.anchor = self.caret;
    }

    /// Put text at the caret in place of the selection, as typing does.
    fn insert(&mut self, text: &str) {
        let kind = if self.selection().is_some() { Kind::Other } else { Kind::Insert };
        if let Some((a, b)) = self.selection() {
            self.delete(a, b, Kind::Other);
            self.caret = a.min(self.caret);
        }
        if !self.doc.editable(self.caret) { return; }
        let style = self.doc.inherit(self.caret, self.pending);
        self.anchor = self.change(self.caret, self.caret, fragment(text, &style), kind);
        self.caret = self.anchor;
    }

    /// Dragged selection lands at `to`.
    fn drop_selection(&mut self, to: Pos, copy: bool) {
        let Some((a, b)) = self.selection() else { return };
        if (a..=b).contains(&to) || !self.doc.editable(to) { return; }
        let mut f = self.doc.slice(a, b);
        for (_, style) in f.iter_mut().flat_map(|p| &mut p.spans) { style.bits &= !SHARED; }
        let end = self.change(to, to, f, Kind::Other);
        if !copy { self.delete(moved(a, to, to, end, true), moved(b, to, to, end, true), Kind::Other); }
    }

    fn insert_fragment(&mut self, new: Fragment) {
        if let Some((a, b)) = self.selection() { self.delete(a, b, Kind::Other); }
        if !self.doc.editable(self.caret) { return; }
        self.anchor = self.change(self.caret, self.caret, new, Kind::Other);
        self.caret = self.anchor;
    }

    /// Typing continues the style before the caret.
    fn learn_style(&mut self) {
        let next = Pos { line: self.caret.line, byte: self.caret.byte + 1 };
        let style = if self.caret.byte > 0 { self.doc.style_before(self.caret) }
            else if self.doc.paras[self.caret.line].text.is_empty() { self.doc.paras[self.caret.line].end.clone() }
            else { self.doc.style_before(next) };
        self.pending = style.bits & TYPED;
    }

    fn place(&mut self, to: Pos, affinity: Affinity, extend: bool) {
        self.caret = to;
        self.affinity = affinity;
        if !extend { self.anchor = to; }
        self.goal = None;
        self.learn_style();
    }

    fn word_step(&self, from: Pos, forward: bool) -> Pos {
        let text = &self.doc.paras[from.line].text;
        let mut at = from.byte;
        let next = |at: usize| text[at..].chars().next().map(char::len_utf8);
        let back = |at: usize| text[..at].chars().next_back().map(char::len_utf8);
        if forward {
            if at == text.len() { return if from.line + 1 < self.doc.paras.len() { Pos { line: from.line + 1, byte: 0 } } else { from }; }
            // Windows stops at the next word start, others at the word end.
            if cfg!(windows) {
                while let Some(n) = next(at) && is_word(text, at) { at += n; }
                while let Some(n) = next(at) && !is_word(text, at) { at += n; }
            } else {
                while let Some(n) = next(at) && !is_word(text, at) { at += n; }
                while let Some(n) = next(at) && is_word(text, at) { at += n; }
            }
        } else {
            if at == 0 { return if from.line > 0 { self.doc.line_end(from.line - 1) } else { from }; }
            while let Some(n) = back(at) && !is_word(text, at - n) { at -= n; }
            while let Some(n) = back(at) && is_word(text, at - n) { at -= n; }
        }
        Pos { line: from.line, byte: at }
    }

    /// Word, or run of other characters, around a position.
    fn word_at(&self, at: Pos) -> (Pos, Pos) {
        let text = &self.doc.paras[at.line].text;
        let class = |i: usize| (is_word(text, i), text[i..].starts_with(char::is_whitespace));
        let mut a = at.byte;
        if a == text.len() { a = text[..a].char_indices().next_back().map_or(a, |(i, _)| i); }
        if a == text.len() { return (at, at); }
        let mut b = a;
        let kind = class(a);
        while let Some((i, _)) = text[..a].char_indices().next_back() && class(i) == kind { a = i; }
        while b < text.len() && class(b) == kind { b += text[b..].chars().next().map_or(1, char::len_utf8); }
        (Pos { line: at.line, byte: a }, Pos { line: at.line, byte: b })
    }

    fn unit_at(&mut self, at: Pos, affinity: Affinity) -> (Pos, Pos) {
        match self.clicks {
            2 => self.word_at(at),
            3 => (self.view.line_edge(&self.doc, at, affinity, false).0, self.view.line_edge(&self.doc, at, affinity, true).0),
            _ => (at, at),
        }
    }

    /// Up or down by a distance from the caret line's edge.
    fn vertical(&mut self, by: f32, extend: bool) {
        let r = self.view.caret(&self.doc, self.caret, self.affinity);
        let goal = self.goal.unwrap_or(r.x0 as f32);
        let y = if by < 0. { r.y0 as f32 + by } else { r.y1 as f32 + by };
        let (to, affinity) = if by < 0. && y < 4. * self.view.look.scale { (Pos::default(), Affinity::Downstream) }
            else if by > 0. && self.last_line(r.y1 as f32) { (self.doc.end(), Affinity::Downstream) }
            else { self.view.hit(&self.doc, goal, y) };
        self.place(to, affinity, extend);
        self.goal = Some(goal);
    }

    fn last_line(&mut self, bottom: f32) -> bool {
        self.caret.line + 1 == self.doc.paras.len() && {
            let end = self.doc.end();
            self.view.caret(&self.doc, end, Affinity::Upstream).y1 as f32 <= bottom + 1.
        }
    }

    fn intact(&self) -> Option<Range<usize>> {
        let q = self.quote.as_ref()?;
        if q.start.byte != 0 || q.start > q.end || q.end != self.doc.line_end(q.end.line) { return None; }
        let lines = q.start.line..q.end.line + 1;
        let same = if self.doc.rich { self.doc.to_html(lines.clone()) == q.rendered }
            else { fragment_text(&self.doc.slice(q.start, q.end)) == q.source.plain };
        same.then_some(lines)
    }

    fn set_rich(&mut self, rich: bool) {
        if rich == self.doc.rich { return; }
        if rich {
            let text = self.doc.text();
            self.doc.rich = true;
            if text.lines().any(|line| line.starts_with('>')) {
                self.doc.load_plain(&text);
                self.forget_history();
            }
        } else {
            let plain = self.doc.to_plain();
            self.doc.rich = false;
            // Unchanged text keeps its history.
            if plain != self.doc.text() || !self.doc.pictures.is_empty() {
                self.doc.load_plain(&plain);
                self.forget_history();
            } else {
                let end = self.doc.end();
                self.doc.restyle(Pos::default(), end, &|s| *s = Style::default());
                for steps in [&mut self.undo, &mut self.redo] {
                    steps.retain(|s| s.ops.iter().any(|op| fragment_text(&op.old) != fragment_text(&op.new)));
                }
            }
            self.doc.pictures.clear();
            self.pending = 0;
        }
        (self.caret, self.anchor) = (self.doc.clamp(self.caret), self.doc.clamp(self.anchor));
        self.view.reset(&self.doc);
    }

    /// Put the source form for the current mode in place of the untouched quote.
    fn requote(&mut self, lines: Range<usize>) {
        let Some(mut q) = self.quote.take() else { return };
        let start = Pos { line: lines.start, byte: 0 };
        self.doc.splice(start, self.doc.line_end(lines.end - 1), fragment("", &Style::default()));
        let mut end;
        if self.doc.rich {
            end = self.doc.insert_html(start, &q.source.html, &[], true);
            // Trailing blank paragraphs of the sender would grow every reply.
            let mut last = end;
            while last > start && last.byte == 0 { last = self.doc.line_end(last.line - 1); }
            self.doc.splice(last, end, fragment("", &Style::default()));
            end = last;
            if fragment_text(&self.doc.slice(start, end)).trim().is_empty() {
                // HTML with only remote pictures may have a useful text form.
                let plain = &q.source.plain;
                let text = if q.reply { plain.lines().map(|s| s.strip_prefix("> ").unwrap_or(s)).collect::<Vec<_>>().join("\n") } else { plain.clone() };
                end = self.doc.splice(start, end, fragment(&text, &Style::default())).1;
            }
            if q.reply { self.doc.restyle(start, end, &|s| quote_style(s, true)); }
            q.rendered = self.doc.to_html(start.line..end.line + 1);
        } else {
            end = self.doc.splice(start, start, fragment(&q.source.plain, &Style::default())).1;
        }
        (q.start, q.end) = (start, end);
        self.quote = Some(q);
        self.forget_history();
        self.view.reset(&self.doc);
    }

    fn switch(&mut self, rich: bool) {
        if self.doc.rich == rich { return; }
        let lines = self.intact();
        self.set_rich(rich);
        // An edited quote stays as the user left it.
        match lines { Some(lines) => self.requote(lines), None => self.quote = None }
    }

    /// Give the signature its formatting.
    fn richen(&mut self, plain: &str, html: &str) {
        let Some((a, z)) = self.doc.find(&format!("-- \n{}", plain.trim_end())) else { return };
        let mut part = Doc { rich: true, pictures: std::mem::take(&mut self.doc.pictures), ..Doc::default() };
        part.insert_html(Pos::default(), html, &[], false);
        self.doc.pictures = std::mem::take(&mut part.pictures);
        part.paras.insert(0, Para::default());
        self.step(|s| { s.change(Pos { byte: a.byte + 3, ..a }, z, part.paras, Kind::Other); });
    }

    fn place_shares(&mut self, shared: &mut [Pending]) {
        for file in shared {
            let line = file.draft_block();
            if file.place_inline() {
                self.step(|s| {
                    let mut at = s.caret;
                    // Not into another shared line.
                    if !s.doc.editable(at) {
                        at = s.doc.line_end(at.line);
                        // Shared block spans lines. Go past its last line.
                        while !s.doc.editable(at) && at.line + 1 < s.doc.paras.len() { at = s.doc.line_end(at.line + 1); }
                    }
                    let plain = Style::default();
                    let mut new = if at.byte > 0 || at.line == 0 { fragment("\n", &plain) } else { vec![Para::default()] };
                    // Block spans lines. Inner line ends stay protected, the last one is plain.
                    let mut block = fragment(&line, &Style::of(SHARED));
                    block.last_mut().unwrap().end = plain.clone();
                    new.pop();
                    new.extend(block);
                    new.push(Para::default());
                    s.caret = s.change(at, at, new, Kind::Other);
                    s.anchor = s.caret;
                });
            } else if let Some((a, b)) = self.doc.find(&line) {
                // A switch or a reopened draft made the text new.
                self.doc.restyle(a, b, &|s| *s = Style::of(SHARED));
                for l in a.line..=b.line { self.view.touch(l); }
                self.view.measure_cards(&self.doc, a.line..b.line + 1);
            }
        }
    }

    fn list(&mut self, numbered: bool) {
        let (first, last) = self.lines();
        let kind = if numbered { "ol" } else { "ul" };
        let all = (first..=last).all(|l| list_marker(&self.doc.paras[l].text).is_some_and(|(k, _)| k == kind));
        self.step(|s| for (n, line) in (first..=last).enumerate() {
            let old = list_marker(&s.doc.paras[line].text).map_or(0, |(_, len)| len);
            let marker = if all { String::new() } else if numbered { format!("{}. ", n + 1) } else { "• ".into() };
            let at = Pos { line, byte: 0 };
            let style = s.doc.inherit(at, 0);
            s.change(at, Pos { line, byte: old }, fragment(&marker, &style), Kind::Other);
        });
    }

    /// Style whole lines. The newline of an empty line carries its quote.
    fn quote_lines(&mut self, on: bool) {
        let (first, last) = self.lines();
        self.step(|s| s.restyle(Pos { line: first, byte: 0 }, s.doc.line_end(last), &|style| quote_style(style, on)));
        if self.doc.paras[last].text.is_empty() { quote_style(&mut self.doc.paras[last].end, on); }
        self.view.touch(last);
        self.view.touch(last + 1);
    }

    fn quote_level(&mut self, up: bool) {
        if self.doc.rich { return self.quote_lines(up); }
        let (first, last) = self.lines();
        self.step(|s| for line in first..=last {
            let text = &s.doc.paras[line].text;
            // Nested prefixes stay compact, such as ">> ".
            let (cut, add) = match (up, text.starts_with('>')) {
                (true, quoted) => (0, if quoted { ">" } else { "> " }),
                (false, _) if text.starts_with("> ") => (2, ""),
                (false, quoted) => (usize::from(quoted), ""),
            };
            if cut > 0 || !add.is_empty() {
                s.change(Pos { line, byte: 0 }, Pos { line, byte: cut }, fragment(add, &Style::default()), Kind::Other);
            }
        });
    }
}

/// End of a fragment put at `at`.
fn after(at: Pos, f: &Fragment) -> Pos {
    let last = f.last().map_or(0, |p| p.text.len());
    if f.len() == 1 { Pos { line: at.line, byte: at.byte + last } } else { Pos { line: at.line + f.len() - 1, byte: last } }
}

fn concat(a: &Fragment, b: &Fragment) -> Fragment {
    let mut doc = Doc { paras: a.clone(), ..Doc::default() };
    let end = doc.end();
    doc.splice(end, end, b.clone());
    doc.paras
}

type AttachFn = Box<dyn Fn(Pasted)>;

pub struct RichEditor {
    me: Weak<Self>,
    host: Box<dyn Host>,
    state: RefCell<State>,
    /// Gets clipboard files, and pictures of a plain message.
    on_attach: RefCell<Option<AttachFn>>,
    speller: RefCell<Option<crate::spell::Dictionary>>,
    check: RefCell<Option<runtime::Timer>>,
    leaving: Cell<bool>,
}

impl RichEditor {
    /// `editor` is a window named in `rich_host!`: `RichEditor::new(window.as_weak())`.
    pub fn new(host: impl Host) -> Rc<Self> {
        let e = Rc::new_cyclic(|me| Self {
            me: me.clone(), host: Box::new(host), state: RefCell::default(), on_attach: RefCell::default(),
            speller: RefCell::default(), check: RefCell::default(), leaving: Cell::default(),
        });
        e.host.connect(e.me.clone());
        e.resized();
        e
    }

    pub fn on_attach(&self, attach: impl Fn(Pasted) + 'static) { *self.on_attach.borrow_mut() = Some(Box::new(attach)); }

    /// Underline unknown words. `setting` is compose.spell.
    pub fn check_spelling(&self, data_dir: &Path, setting: Option<&str>) {
        let (me, dir, setting) = (self.me.clone(), data_dir.to_owned(), setting.map(str::to_owned));
        runtime::spawn(async move {
            let found = crate::spell::dictionary(&dir, setting.as_deref()).await;
            if let (Some(e), Some(d)) = (me.upgrade(), found) {
                *e.speller.borrow_mut() = Some(d);
                e.recheck();
            }
        });
    }

    pub fn is_rich(&self) -> bool { self.state.borrow().doc.rich }

    /// Text as shown, without pictures.
    pub fn text(&self) -> String { self.state.borrow().doc.text() }

    pub fn to_plain(&self) -> String { self.state.borrow().doc.to_plain() }

    pub fn to_html(&self) -> String {
        let s = self.state.borrow();
        s.doc.to_html(0..s.doc.paras.len())
    }

    /// MIME parts of the pictures in the text.
    pub fn inline_parts(&self) -> Vec<Carried> { self.state.borrow().doc.inline_parts() }

    /// Would a switch to plain text drop something? An untouched quote comes back from its source.
    pub fn loses_formatting(&self) -> bool {
        let s = self.state.borrow();
        s.doc.loses_formatting(s.intact())
    }

    /// Replace everything and forget the undo history.
    fn load(&self, fill: impl FnOnce(&mut State)) {
        let mut s = self.state.borrow_mut();
        let rich = s.doc.rich;
        let view = std::mem::take(&mut s.view);
        *s = State { doc: Doc { rich, ..Doc::default() }, view, sealed: true, ..State::default() };
        fill(&mut s);
        let State { doc, view, .. } = &mut *s;
        view.scroll = 0.;
        view.reset(doc);
        drop(s);
        self.edited(false);
    }

    /// In rich mode "> " lines become quotes.
    pub fn load_plain(&self, text: &str) { self.load(|s| s.doc.load_plain(text)); }

    /// Pictures come from `images` by Content-ID. Only for rich mode.
    pub fn load_html(&self, html: &str, images: &[Carried]) { self.load(|s| { s.doc.insert_html(Pos::default(), html, images, false); }); }

    /// Fill in a draft. `quote` is its quoted message after the Clean pass, `reply` false for a forward.
    pub fn load_draft(&self, draft: &Draft, quote: Option<Box<RichQuote>>, reply: bool, rich: bool) {
        self.state.borrow_mut().doc.rich = draft.html.is_some();
        if let Some(html) = &draft.html { return self.load_html(html, &draft.inline); }
        self.load(|s| {
            s.doc.load_plain(&draft.body);
            if let Some(source) = quote && s.doc.paras.len() > 1 {
                // Drafts end with one newline after the quote.
                let end = s.doc.line_end(s.doc.paras.len() - 2);
                let start = Pos { line: (end.line + 1).saturating_sub(source.plain.split('\n').count()), byte: 0 };
                if s.doc.end().byte == 0 && fragment_text(&s.doc.slice(start, end)) == source.plain {
                    s.quote = Some(Quote { source, reply, start, end, rendered: String::new() });
                }
            }
            s.view.reset(&s.doc);
            s.switch(rich);
        });
    }

    /// Plain mode keeps quote prefixes and list markers.
    pub fn set_rich(&self, rich: bool) {
        self.state.borrow_mut().set_rich(rich);
        self.edited(false);
    }

    /// Switch a draft. `signature` is the plain and HTML form of the sender's.
    pub fn change_format(&self, rich: bool, reply_line: usize, signature: Option<(&str, &str)>, shared: &mut [Pending]) {
        {
            let s = &mut *self.state.borrow_mut();
            let below = s.caret == s.anchor && s.caret.byte == 0 && s.caret.line > 0 && s.caret.line == reply_line;
            let chars = |s: &State, p: Pos| s.doc.paras[p.line].text[..p.byte].chars().count();
            let (caret, anchor) = ((s.caret.line, chars(s, s.caret)), (s.anchor.line, chars(s, s.anchor)));
            let quoted = s.intact().map(|r| r.end);
            let count = s.doc.paras.len();
            s.switch(rich);
            if rich && let Some((plain, html)) = signature { s.richen(plain, html); }
            s.place_shares(shared);
            let locate = |(line, column): (usize, usize)| {
                let line = if quoted.is_some_and(|end| line >= end) { (line + s.doc.paras.len()).saturating_sub(count) } else { line };
                let Some(p) = s.doc.paras.get(line) else { return s.doc.end() };
                Pos { line, byte: p.text.char_indices().nth(column).map_or(p.text.len(), |(i, _)| i) }
            };
            let (caret, anchor) = if below { let p = s.doc.clamp(Pos { line: reply_line, byte: 0 }); (p, p) } else { (locate(caret), locate(anchor)) };
            s.place(caret, Affinity::Downstream, false);
            s.anchor = anchor;
        }
        self.edited(true);
    }

    /// Caret to the start of a line, for a reply below its quote.
    pub fn place_cursor(&self, line: usize) {
        {
            let s = &mut *self.state.borrow_mut();
            let at = if line < s.doc.paras.len() { Pos { line, byte: 0 } } else { Pos::default() };
            s.place(at, Affinity::Downstream, false);
        }
        self.refresh(true);
    }

    pub fn focus(&self) { self.host.focus(); }

    /// Change the signature block with the sender. `below` puts a first one at the end.
    pub fn swap_signature(&self, old: &str, new: &str, below: bool) {
        {
            let s = &mut *self.state.borrow_mut();
            let plain = |text: &str| fragment(text, &Style::default());
            let found = Some(old).filter(|o| !o.is_empty()).and_then(|o| s.doc.find(o));
            s.step(|s| if let Some((a, b)) = found {
                s.change(a, b, plain(new), Kind::Other);
            } else if !new.is_empty() && below {
                let end = s.doc.end();
                s.change(end, end, plain(&format!("\n\n{new}\n")), Kind::Other);
            } else if !new.is_empty() {
                let lead = s.doc.paras.iter().take_while(|p| p.text.is_empty()).count();
                let blank = lead == s.doc.paras.len();
                let lead = lead - usize::from(blank);
                let at = Pos { line: lead, byte: 0 };
                let text = if lead >= 2 { format!("{new}\n{}", if blank { "" } else { "\n" }) } else { format!("\n\n{new}\n\n") };
                s.change(at, at, plain(&text), Kind::Other);
            });
        }
        self.edited(false);
    }

    /// Put the formatted signature in place of its plain form. Rich mode only.
    pub fn richen_signature(&self, plain: &str, html: &str) {
        if !self.is_rich() { return; }
        self.state.borrow_mut().richen(plain, html);
        self.edited(false);
    }

    /// Give each shared file its protected line, new ones at the caret.
    pub fn place_shares(&self, shared: &mut [Pending]) {
        if shared.is_empty() { return; }
        self.state.borrow_mut().place_shares(shared);
        self.edited(true);
    }

    pub fn remove_share(&self, file: &Pending) {
        {
            let s = &mut *self.state.borrow_mut();
            if let Some((a, mut b)) = s.doc.find(&file.draft_block()) {
                if b == s.doc.line_end(b.line) && b.line + 1 < s.doc.paras.len() { b = Pos { line: b.line + 1, byte: 0 }; }
                s.step(|s| { s.change(a, b, vec![Para::default()], Kind::Other); });
            }
        }
        self.edited(false);
    }

    /// Clipboard text as a quote at the caret.
    pub fn paste_quoted(&self) {
        let text = crate::clipboard::text().replace("\r\n", "\n");
        if text.is_empty() { return; }
        {
            let s = &mut *self.state.borrow_mut();
            let mut at = s.caret;
            s.step(|s| {
                let plain = |text: &str| fragment(text, &Style::default());
                if at.byte > 0 { at = s.change(at, at, plain("\n"), Kind::Other); }
                let end = s.change(at, at, plain(text.trim_end()), Kind::Other);
                (s.anchor, s.caret) = (at, end);
                let ops = s.group.take();
                s.quote_level(true);
                // Two edits, one step.
                let quoted = s.undo.pop();
                s.group = ops;
                if let (Some(ops), Some(step)) = (&mut s.group, quoted) { ops.extend(step.ops); }
                s.anchor = s.caret;
            });
        }
        self.edited(true);
        self.host.focus();
    }

    /// Edit menu and toolbar: undo, redo, cut, copy, paste, delete, select-all, bold, italic, underline,
    /// strike, size, bullets, numbers, quote, link and clear. Also set, replace and learn for the editor itself.
    pub fn act(&self, name: &str, value: &str) {
        match name {
            "copy" => { self.copy(); return self.host.focus(); }
            "cut" => { self.copy(); return self.act("delete", ""); }
            "paste" => { self.paste(); return self.host.focus(); }
            "learn" => { self.learn(); return self.host.focus(); }
            _ => {}
        }
        {
            let s = &mut *self.state.borrow_mut();
            let on = !value.is_empty();
            match name {
                "undo" => s.travel(true),
                "redo" => s.travel(false),
                "delete" => s.step(|s| if let Some((a, b)) = s.selection() { s.delete(a, b, Kind::Other); }),
                "select-all" => (s.anchor, s.caret) = (Pos::default(), s.doc.end()),
                "bold" => s.style(BOLD, BOLD, on),
                "italic" => s.style(ITALIC, ITALIC, on),
                "underline" => s.style(UNDERLINE, UNDERLINE, on),
                "strike" => s.style(STRIKE, STRIKE, on),
                "size" => s.style(BIG | SMALL, match value { "1" => BIG, "2" => SMALL, _ => 0 }, true),
                "bullets" => s.list(false),
                "numbers" => s.list(true),
                "quote" => {
                    let p = &s.doc.paras[s.lines().0];
                    let quoted = p.spans.first().map_or(&p.end, |(_, style)| style).has(QUOTE);
                    s.quote_lines(!quoted);
                }
                "link" => s.link(value.trim()),
                "clear" => {
                    if let Some((a, b)) = s.selection() { s.step(|s| s.restyle(a, b, &|s| *s = Style { picture: s.picture, ..Style::default() })); }
                    s.pending = 0;
                }
                "set" => s.step(|s| { let end = s.doc.end(); (s.anchor, s.caret) = (Pos::default(), end); s.insert(value); }),
                "emoji" => {
                    s.sealed = true;
                    s.step(|s| s.insert(value));
                    s.sealed = true;
                }
                "replace" => if let Some((a, b)) = s.target.take() {
                    let style = s.doc.inherit(a, s.doc.style_before(b).bits & TYPED);
                    s.step(|s| { s.change(a, b, fragment(value, &style), Kind::Other); });
                },
                _ => log::warn!("unknown editor action {name}"),
            }
        }
        self.edited(!matches!(name, "clear" | "bold" | "italic" | "underline" | "strike" | "size"));
        self.host.focus();
    }

    /// Add the word of the open menu to the dictionary.
    fn learn(&self) {
        let word = {
            let s = &mut *self.state.borrow_mut();
            for p in &mut s.doc.paras { p.checked = false; }
            s.target.take().map(|(a, b)| fragment_text(&s.doc.slice(a, b)))
        };
        if let (Some(word), Some(d)) = (word, self.speller.borrow().as_ref()) { d.borrow_mut().add(&word); }
        self.recheck();
    }

    pub(crate) fn selected_text(&self) -> String {
        let s = self.state.borrow();
        s.selection().map(|(a, b)| fragment_text(&s.doc.slice(a, b)).replace('\u{fffc}', "")).unwrap_or_default()
    }

    fn copy(&self) {
        let text = self.selected_text();
        let s = self.state.borrow();
        let Some((a, b)) = s.selection() else { return };
        COPIED.set(Some(Copied { text: text.clone(), fragment: s.doc.slice(a, b), pictures: s.doc.pictures.clone() }));
        drop(s);
        crate::clipboard::copy_text(&text);
    }

    fn paste(&self) {
        match clipboard() {
            Some(Clip::Files(files)) => return self.take_files(files.iter().map(PathBuf::as_path)),
            Some(Clip::Picture(bytes)) => {
                let picture = self.is_rich().then(|| Picture::decode("image/png", bytes.clone())).flatten();
                match picture {
                    Some(p) => self.insert_picture(p),
                    None => self.attach(Pasted::Picture("Pasted image.png".into(), "image/png".into(), bytes)),
                }
                return;
            }
            None => {}
        }
        let text = crate::clipboard::text().replace("\r\n", "\n");
        {
            let s = &mut *self.state.borrow_mut();
            let own = COPIED.with_borrow(|c| c.as_ref().filter(|c| c.text == text && s.doc.rich).map(|c| (c.fragment.clone(), c.pictures.clone())));
            if let Some((mut f, pictures)) = own {
                for style in f.iter_mut().flat_map(|p| &mut p.spans).map(|(_, s)| s) {
                    style.bits &= !SHARED;
                    if let Some(i) = style.picture {
                        let known = s.doc.pictures.iter().position(|p| Rc::ptr_eq(p, &pictures[i]));
                        style.picture = Some(known.unwrap_or_else(|| { s.doc.pictures.push(pictures[i].clone()); s.doc.pictures.len() - 1 }));
                    }
                }
                s.step(|s| s.insert_fragment(f));
            } else if !text.is_empty() {
                s.step(|s| s.insert(&text));
            }
        }
        self.edited(true);
    }

    fn attach(&self, p: Pasted) { if let Some(f) = self.on_attach.borrow().as_ref() { f(p); } }

    pub(crate) fn take_files<'a>(&self, files: impl Iterator<Item = &'a Path>) {
        for path in files {
            let picture = image_type(path).filter(|_| self.is_rich()).and_then(|mime| Picture::decode(mime, std::fs::read(path).ok()?));
            match picture {
                Some(p) => self.insert_picture(p),
                None => self.attach(Pasted::File(path.into())),
            }
        }
    }

    fn insert_picture(&self, picture: Rc<Picture>) {
        {
            let s = &mut *self.state.borrow_mut();
            s.doc.pictures.push(picture);
            let new = s.doc.picture_fragment(s.caret, s.doc.pictures.len() - 1);
            // A picture never replaces the selection.
            s.anchor = s.caret;
            s.step(|s| s.insert_fragment(new));
        }
        self.edited(true);
    }

    /// Other files belong to the window's attachment list.
    pub(crate) fn can_drop(&self, data: &slint::DataTransfer) -> bool {
        self.is_rich() && data.file_paths().is_ok_and(|mut files| files.any(|p| image_type(p).is_some()))
    }

    pub(crate) fn drop_files(&self, data: &slint::DataTransfer, x: f32, y: f32) {
        self.place_at(x, y);
        if let Ok(files) = data.file_paths() { self.take_files(files); }
    }

    /// After a change of text. The spelling check waits for a pause in typing.
    fn edited(&self, reveal: bool) {
        self.refresh(reveal);
        if self.speller.borrow().is_none() { return; }
        let me = self.me.clone();
        *self.check.borrow_mut() = Some(runtime::after(Duration::from_millis(350), move || if let Some(e) = me.upgrade() { e.recheck(); }));
    }

    fn recheck(&self) {
        let Some(speller) = self.speller.borrow().clone() else { return };
        let begin = Instant::now();
        let mut left = false;
        {
            let s = &mut *self.state.borrow_mut();
            let speller = speller.borrow();
            let mut signature = false;
            for i in 0..s.doc.paras.len() {
                signature |= s.doc.paras[i].text.trim_end() == "--";
                let skip = signature || s.doc.paras[i].text.starts_with('>') || s.doc.line_is_quote(i);
                let p = &mut s.doc.paras[i];
                if skip { p.bad.clear(); p.checked = false; continue; }
                if p.checked { continue; }
                // Long drafts go in slices, so typing stays smooth.
                if begin.elapsed() > Duration::from_millis(10) { left = true; break; }
                p.bad = speller.misspelled(&p.text);
                p.checked = true;
            }
        }
        let me = self.me.clone();
        *self.check.borrow_mut() = left.then(|| runtime::after(Duration::from_millis(5), move || if let Some(e) = me.upgrade() { e.recheck(); }));
        self.refresh(false);
    }

    /// Paint and tell the window. `reveal` scrolls to the caret.
    fn refresh(&self, reveal: bool) {
        let timer = thurn_app::profile::Timer::start();
        let shown = {
            let s = &mut *self.state.borrow_mut();
            let landing = s.moving.flatten();
            let caret = landing.unwrap_or(s.caret);
            if reveal {
                let r = s.view.caret(&s.doc, caret, s.affinity);
                s.view.reveal(r);
            }
            let selection = s.selection();
            let mut downloads = Vec::new();
            let picture = s.view.paint(&s.doc, selection, &mut downloads);
            let r = s.view.caret(&s.doc, caret, s.affinity);
            let k = s.view.look.scale.max(0.01);
            let next = s.view.neighbour(&s.doc, caret, true);
            let caret_width = if !s.overwrite || landing.is_some() || next.line != caret.line { 1. }
                else { ((s.view.caret(&s.doc, next, Affinity::Upstream).x0 - r.x0) as f32 / k).max(1.) };
            let scroll = s.view.scroll;
            Shown {
                picture_size: (picture.size().width as f32 / k, picture.size().height as f32 / k),
                picture, downloads,
                content_height: s.view.content_height() / k,
                scroll: scroll / k,
                caret: ((r.x0 as f32).round() / k, (r.y0 as f32 - scroll).round() / k, r.height() as f32 / k),
                caret_width,
                moving: landing.is_some(),
                selected: selection.is_some(),
                rich: s.doc.rich,
                bits: s.pending,
                can_undo: !s.undo.is_empty(),
                can_redo: !s.redo.is_empty(),
                line: s.doc.paras[s.caret.line].text.as_str().into(),
                line_caret: s.caret.byte as i32,
                word: s.target.map(|(a, b)| fragment_text(&s.doc.slice(s.doc.clamp(a), s.doc.clamp(b)))).unwrap_or_default().into(),
                suggestions: s.suggestions.clone(),
            }
        };
        self.host.show(shown);
        timer.record("editor_refresh", 1);
    }

    pub(crate) fn resized(&self) {
        let Some(look) = self.host.look() else { return };
        {
            let s = &mut *self.state.borrow_mut();
            // Slint may notify width, height, scale and colours together. Each
            // callback reads the same final look; only its first change needs
            // layout, rasterization and an accessibility revision.
            if s.view.look == look { return; }
            s.view.set_look(look, &s.doc);
        }
        self.refresh(false);
    }

    pub(crate) fn scrolled(&self) {
        let to = self.host.scroll();
        {
            let v = &mut self.state.borrow_mut().view;
            let to = to * v.look.scale;
            if (to - v.scroll).abs() < 0.5 { return; }
            v.scroll = to;
        }
        self.refresh(false);
    }

    /// Input method text before it is final.
    pub(crate) fn preedit(&self, text: &str) {
        {
            let s = &mut *self.state.borrow_mut();
            if text.is_empty() && s.view.preedit.is_none() { return; }
            if !text.is_empty() && let Some((a, b)) = s.selection() { s.step(|s| s.delete(a, b, Kind::Other)); }
            s.view.preedit = (!text.is_empty()).then(|| (s.caret, text.to_owned()));
            let line = s.caret.line;
            s.view.touch(line);
        }
        self.refresh(true);
    }

    /// The hidden input holds the caret line. Find what the keyboard or input method changed in it.
    pub(crate) fn typed(&self, line: &str) {
        {
            let s = &mut *self.state.borrow_mut();
            if s.view.preedit.take().is_some() { s.view.touch(s.caret.line); }
            let (old, at) = (&s.doc.paras[s.caret.line].text, s.caret.byte);
            let line = line.replace("\r\n", "\n");
            // Prefer the caret as the place of the change.
            let tail = old.len() - at;
            if line.len() >= old.len() && line.starts_with(&old[..at]) && line.ends_with(&old[at..]) {
                let new = line[at..line.len() - tail].to_owned();
                if !new.is_empty() {
                    s.step(|s| {
                        if s.overwrite && s.selection().is_none() {
                            for _ in new.chars() {
                                let to = s.view.neighbour(&s.doc, s.caret, true);
                                if to.line == s.caret.line { s.delete(s.caret, to, Kind::Other); }
                            }
                        }
                        s.insert(&new);
                    });
                }
            } else {
                // Accent menus replace the letter before the caret.
                let same = |(a, b): &(char, char)| a == b;
                let head: usize = old.chars().zip(line.chars()).take_while(same).map(|(c, _)| c.len_utf8()).sum();
                let tail: usize = old[head..].chars().rev().zip(line[head..].chars().rev()).take_while(same).map(|(c, _)| c.len_utf8()).sum();
                let (a, b) = (Pos { line: s.caret.line, byte: head }, Pos { line: s.caret.line, byte: old.len() - tail });
                let new = line[head..line.len() - tail].to_owned();
                s.step(|s| { (s.anchor, s.caret) = (a, b); s.insert(&new); });
            }
            s.goal = None;
            s.affinity = Affinity::Downstream;
        }
        self.edited(true);
    }

    pub(crate) fn press(&self, x: f32, y: f32, shift: bool) {
        {
            let s = &mut *self.state.borrow_mut();
            let now = Instant::now();
            let again = s.last_click.is_some_and(|(at, px, py)| now - at < Duration::from_millis(400) && (px - x).hypot(py - y) < 5.);
            s.clicks = if again && !shift { s.clicks % 3 + 1 } else { 1 };
            s.last_click = Some((now, x, y));
            let k = s.view.look.scale;
            let (at, affinity) = s.view.hit(&s.doc, x * k, y * k + s.view.scroll);
            s.moving = None;
            if s.clicks == 1 && !shift && s.selection().is_some_and(|(a, b)| a <= at && at < b) {
                s.moving = Some(None);
                return;
            }
            s.place(at, affinity, shift);
            s.origin = s.unit_at(at, affinity);
            if s.clicks > 1 { (s.anchor, s.caret) = s.origin; s.affinity = Affinity::Upstream; }
            s.target = None;
            s.sealed = true;
        }
        self.refresh(false);
    }

    pub(crate) fn drag(&self, x: f32, y: f32) {
        {
            let s = &mut *self.state.borrow_mut();
            let k = s.view.look.scale;
            let (at, affinity) = s.view.hit(&s.doc, x * k, y * k + s.view.scroll);
            if s.moving.is_some() {
                if s.moving == Some(None) && s.last_click.is_some_and(|(_, px, py)| (px - x).hypot(py - y) < 5.) { return; }
                s.moving = Some(Some(at));
            } else if s.clicks < 2 {
                if at == s.caret && (0. ..=s.view.look.height).contains(&y) { return; }
                s.place(at, affinity, true);
            } else {
                let (a, b) = s.unit_at(at, affinity);
                (s.anchor, s.caret) = if a < s.origin.0 { (s.origin.1, a) } else { (s.origin.0, b.max(s.origin.1)) };
            }
        }
        self.refresh(true);
    }

    /// End of a press on the selection. A plain click there only places the caret.
    pub(crate) fn release(&self, copy: bool) {
        let changed = {
            let s = &mut *self.state.borrow_mut();
            match s.moving.take() {
                Some(Some(to)) => { s.last_click = None; s.step(|s| s.drop_selection(to, copy)); true }
                Some(None) => {
                    let Some((_, x, y)) = s.last_click else { return };
                    let k = s.view.look.scale;
                    let (at, affinity) = s.view.hit(&s.doc, x * k, y * k + s.view.scroll);
                    s.place(at, affinity, false);
                    s.origin = s.unit_at(at, affinity);
                    s.sealed = true;
                    false
                }
                None => return self.offer_selection(s),
            }
        };
        if changed { self.edited(true) } else { self.refresh(false) }
    }

    fn offer_selection(&self, s: &State) {
        if HAS_PRIMARY && let Some((a, b)) = s.selection() { set_primary(fragment_text(&s.doc.slice(a, b)).replace('\u{fffc}', "")); }
    }

    fn place_at(&self, x: f32, y: f32) {
        let s = &mut *self.state.borrow_mut();
        let k = s.view.look.scale;
        let (at, affinity) = s.view.hit(&s.doc, x * k, y * k + s.view.scroll);
        s.place(at, affinity, false);
        s.target = None;
        s.sealed = true;
    }

    /// Paste what is selected anywhere, as X11 and Wayland do.
    pub(crate) fn middle_press(&self, x: f32, y: f32) {
        if !HAS_PRIMARY { return; }
        let text = primary().replace("\r\n", "\n");
        self.place_at(x, y);
        if !text.is_empty() { self.state.borrow_mut().step(|s| s.insert(&text)); }
        self.edited(true);
    }

    /// Look for a misspelled word before the menu opens. Caret and selection stay.
    pub(crate) fn right_press(&self, x: f32, y: f32) {
        {
            let s = &mut *self.state.borrow_mut();
            let k = s.view.look.scale;
            let (at, _) = s.view.hit(&s.doc, x * k, y * k + s.view.scroll);
            let bad = s.doc.paras[at.line].bad.iter().find(|r| r.start <= at.byte && at.byte <= r.end).cloned();
            s.target = bad.map(|r| (Pos { line: at.line, byte: r.start }, Pos { line: at.line, byte: r.end }));
            s.suggestions.clear();
            if let (Some((a, b)), Some(d)) = (s.target, self.speller.borrow().as_ref()) {
                s.suggestions = d.borrow().suggest(&s.doc.paras[a.line].text[a.byte..b.byte]).into_iter().map(Into::into).collect();
            }
        }
        self.refresh(false);
    }

    /// True when the key is used up. Printable text goes on to the hidden input.
    pub(crate) fn key(&self, text: &str, held: Held) -> bool {
        let Some(c) = text.chars().next() else { return false };
        let is = |k: Key| c == char::from(k);
        let Held { control, alt, shift, meta } = held;
        let mac = cfg!(target_os = "macos");
        // Input method keys while it composes.
        if self.state.borrow().view.preedit.is_some() { return false; }
        if is(Key::Tab) || is(Key::Backtab) {
            if self.leaving.take() { return false; }
            if meta { return false; }
            if control {
                let me = self.me.clone();
                let back = shift || is(Key::Backtab);
                runtime::spawn(async move { if let Some(e) = me.upgrade() { e.leaving.set(true); e.host.leave(back); e.leaving.set(false); } });
                return true;
            }
            if alt { return false; }
            self.edit(|s| s.insert("\t"));
            return true;
        }
        if is(Key::Insert) && (shift ^ control) && !alt {
            self.act(if shift { "paste" } else { "copy" }, "");
            return true;
        }
        if is(Key::Insert) && !(shift || control || alt || meta) {
            { let s = &mut *self.state.borrow_mut(); s.overwrite = !s.overwrite; }
            self.refresh(false);
            return true;
        }
        if is(Key::Delete) && shift && !control && !alt { self.act("cut", ""); return true; }
        if control && !meta {
            let action = match c.to_lowercase().next().unwrap_or(c) {
                '\'' | 'æ' | '"' => { let up = !alt; self.edit_lines(|s| s.quote_level(up)); return true; }
                _ if alt => "",
                'z' => if shift { "redo" } else { "undo" },
                'y' if !mac && !shift => "redo",
                'a' if !shift => "select-all",
                'c' if !shift => "copy",
                'x' if !shift => "cut",
                'v' if !shift => "paste",
                'b' if self.is_rich() => return self.toggle("bold", BOLD),
                'i' if self.is_rich() => return self.toggle("italic", ITALIC),
                'u' if self.is_rich() => return self.toggle("underline", UNDERLINE),
                _ => "",
            };
            if !action.is_empty() { self.act(action, ""); return true; }
        }
        let word = if mac { alt && !control && !meta } else { control && !alt && !meta };
        let whole = mac && control && !alt;
        if is(Key::Return) {
            if control || meta || alt { return false; }
            self.edit(|s| s.insert("\n"));
            return true;
        }
        if is(Key::Backspace) || is(Key::Delete) {
            let forward = is(Key::Delete);
            self.edit(|s| {
                if let Some((a, b)) = s.selection() { return s.delete(a, b, Kind::Other); }
                let to = if word { s.word_step(s.caret, forward) }
                    else if whole && !forward { s.view.line_edge(&s.doc, s.caret, s.affinity, false).0 }
                    else { s.view.neighbour(&s.doc, s.caret, forward) };
                let kind = if word || whole { Kind::Other } else if forward { Kind::Delete } else { Kind::Backspace };
                s.delete(s.caret.min(to), s.caret.max(to), kind);
            });
            return true;
        }
        let keys = [Key::LeftArrow, Key::RightArrow, Key::UpArrow, Key::DownArrow, Key::Home, Key::End, Key::PageUp, Key::PageDown];
        let Some(key) = keys.into_iter().find(|k| is(*k)) else { return false };
        if (alt && !word) || (meta && !mac) { return false; }
        {
            let s = &mut *self.state.borrow_mut();
            let (caret, down) = (s.caret, Affinity::Downstream);
            let forward = matches!(key, Key::RightArrow | Key::DownArrow | Key::End | Key::PageDown);
            match key {
                Key::LeftArrow | Key::RightArrow => {
                    let (to, affinity) = if whole { s.view.line_edge(&s.doc, caret, s.affinity, forward) }
                        else if word { (s.word_step(caret, forward), down) }
                        // An arrow without Shift goes to the edge of the selection.
                        else if let (Some((a, b)), false) = (s.selection(), shift) { (if forward { b } else { a }, down) }
                        else { s.view.step(&s.doc, caret, s.affinity, forward) };
                    s.place(to, affinity, shift);
                }
                Key::UpArrow | Key::DownArrow if whole => s.place(if forward { s.doc.end() } else { Pos::default() }, down, shift),
                Key::UpArrow | Key::DownArrow if word => {
                    let end = s.doc.line_end(caret.line);
                    let to = if forward { if caret == end && end != s.doc.end() { s.doc.line_end(caret.line + 1) } else { end } }
                        else { Pos { line: if caret.byte == 0 { caret.line.saturating_sub(1) } else { caret.line }, byte: 0 } };
                    s.place(to, down, shift);
                }
                Key::UpArrow | Key::DownArrow => { let by = 2. * s.view.look.scale; s.vertical(if forward { by } else { -by }, shift); }
                Key::PageUp | Key::PageDown => {
                    let by = (s.view.page() * 0.9).max(1.);
                    s.vertical(if forward { by } else { -by }, shift);
                    s.view.scroll += if forward { by } else { -by };
                    s.view.clamp_scroll();
                }
                _ if control => s.place(if forward { s.doc.end() } else { Pos::default() }, down, shift),
                _ => { let (to, affinity) = s.view.line_edge(&s.doc, caret, s.affinity, forward); s.place(to, affinity, shift); }
            }
        }
        if shift { self.offer_selection(&self.state.borrow()); }
        self.refresh(true);
        true
    }

    fn toggle(&self, name: &str, bit: u8) -> bool {
        let on = self.state.borrow().pending & bit == 0;
        self.act(name, if on { "on" } else { "" });
        true
    }

    /// One user edit as one undo step.
    fn edit(&self, edit: impl FnOnce(&mut State)) {
        {
            let s = &mut *self.state.borrow_mut();
            s.step(edit);
            s.goal = None;
            s.affinity = Affinity::Downstream;
        }
        self.edited(true);
    }

    fn edit_lines(&self, edit: impl FnOnce(&mut State)) {
        edit(&mut self.state.borrow_mut());
        self.edited(true);
    }
}

impl State {
    /// Set `to` out of the group `bits` on the selection and on the next typing.
    fn style(&mut self, bits: u8, to: u8, on: bool) {
        if !self.doc.rich { return; }
        let set = move |b: u8| (b & !bits) | if on { to } else { 0 };
        if let Some((a, b)) = self.selection() { self.step(|s| s.restyle(a, b, &|style| style.bits = set(style.bits))); }
        self.pending = set(self.pending);
    }

    fn link(&mut self, url: &str) {
        if !self.doc.rich || !["http://", "https://", "mailto:"].iter().any(|p| url.starts_with(p)) { return; }
        let link: Option<Rc<str>> = Some(url.into());
        if let Some((a, b)) = self.selection() {
            return self.step(|s| s.restyle(a, b, &|style| style.link = link.clone()));
        }
        if !self.doc.editable(self.caret) { return; }
        let style = Style { link, ..self.doc.inherit(self.caret, self.pending) };
        self.step(|s| { s.change(s.caret, s.caret, fragment(url, &style), Kind::Other); });
    }
}

#[cfg(all(test, feature = "compose"))]
#[path = "rich_tests.rs"]
mod tests;

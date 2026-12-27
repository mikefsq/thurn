use super::*;
use crate::testing::Session;
use i_slint_backend_testing::ElementHandle;
use slint::{ComponentHandle, LogicalPosition, platform::{PointerEventButton, WindowEvent}};

use crate::ui::compose as ui;

/// The composer's own window without a draft behind it.
struct Bench { s: Session, w: ui::ComposeWindow, e: Rc<RichEditor> }

impl Bench {
    fn new() -> anyhow::Result<Self> {
        let s = Session::new(0)?;
        let w = ui::ComposeWindow::new()?;
        w.show()?;
        let e = RichEditor::new(w.as_weak());
        e.focus();
        s.settle();
        Ok(Self { s, w, e })
    }

    fn key(&self, text: impl Into<SharedString>, held: &[Key]) { self.s.key(&self.w, text, held); }
    fn type_text(&self, text: &str) { for c in text.chars() { self.key(SharedString::from(c), &[]); } }
    fn body(&self) -> String {
        let html = self.e.to_html();
        html.split_once("14px\">").unwrap().1.strip_suffix("</body></html>").unwrap().to_owned()
    }
    fn state(&self) -> ui::RichState { self.w.global::<ui::RichText>().get_state() }
    fn at(&self) -> (usize, usize) { let s = self.e.state.borrow(); (s.caret.line, s.caret.byte) }

    /// Point relative to the text area.
    fn point(&self, x: f32, y: f32) -> LogicalPosition {
        let at = self.s.labelled(&self.w, "Message text").absolute_position();
        LogicalPosition::new(at.x + x, at.y + y)
    }

    fn mouse(&self, x: f32, y: f32, clicks: u8) {
        let position = self.point(x, y);
        for _ in 0..clicks {
            self.w.window().dispatch_event(WindowEvent::PointerPressed { position, button: PointerEventButton::Left });
            self.w.window().dispatch_event(WindowEvent::PointerReleased { position, button: PointerEventButton::Left });
        }
        self.s.settle();
    }
}

fn word_key() -> Key { if cfg!(target_os = "macos") { Key::Alt } else { Key::Control } }

#[test]
fn typing_moves_and_undo() -> anyhow::Result<()> {
    let b = Bench::new()?;
    b.type_text("Hello brave world");
    b.key(Key::Return, &[]);
    b.type_text("x\ty");
    assert_eq!(b.e.to_plain(), "Hello brave world\nx\ty");
    b.key(Key::Backspace, &[]);
    b.key("z", &[Key::Control]);
    assert_eq!(b.e.text(), "Hello brave world\nx\ty");
    // One step per word, as in GTK.
    b.key("z", &[Key::Control]);
    b.key("z", &[Key::Control]);
    assert_eq!(b.e.text(), "Hello brave world\n");
    b.key("z", &[Key::Control]);
    b.key("z", &[Key::Control]);
    assert_eq!(b.e.text(), "Hello brave");
    b.key("z", &[Key::Control, Key::Shift]);
    assert_eq!(b.e.text(), "Hello brave world");
    b.key(Key::LeftArrow, &[word_key()]);
    assert_eq!(b.at(), (0, 12));
    b.key(Key::LeftArrow, &[word_key(), Key::Shift]);
    assert_eq!(b.e.selected_text(), "brave ");
    b.key(Key::Delete, &[]);
    assert_eq!(b.e.text(), "Hello world");
    b.key(Key::Home, &[]);
    b.key(Key::Delete, &[word_key()]);
    assert_eq!(b.e.text(), if cfg!(windows) { "world" } else { " world" });
    b.key("a", &[Key::Control]);
    b.key("c", &[Key::Control]);
    b.key(Key::End, &[]);
    b.key("v", &[Key::Control]);
    assert_eq!(b.e.text(), if cfg!(windows) { "worldworld" } else { " world world" });
    b.key("a", &[Key::Control]);
    b.key("x", &[Key::Control]);
    assert!(b.e.text().is_empty() && b.state().can_undo);
    Ok(())
}

#[test]
fn toolbar_writes_html() -> anyhow::Result<()> {
    let b = Bench::new()?;
    b.e.set_rich(true);
    b.key("b", &[Key::Control]);
    assert!(b.state().bold);
    b.type_text("Bold");
    b.s.click(&b.w, if cfg!(target_os = "macos") { "Bold (⌘B)" } else { "Bold (Ctrl+B)" });
    b.type_text(" plain");
    b.key(Key::Return, &[]);
    b.type_text("item");
    b.s.click(&b.w, "1. List");
    assert_eq!(b.body(), "<div><b>Bold</b> plain</div><ol><li value=\"1\">item</li></ol>");
    b.s.click(&b.w, "• List");
    assert_eq!(b.e.to_plain(), "Bold plain\n• item");
    b.s.click(&b.w, "• List");
    b.s.click(&b.w, "❝ Quote");
    assert_eq!(b.e.to_plain(), "Bold plain\n> item");
    b.key("'", &[Key::Control, Key::Alt]);
    b.key(Key::LeftArrow, &[Key::Shift, word_key()]);
    b.s.click(&b.w, "Link…");
    b.s.shot(&b.w, "link");
    b.type_text("https://example.org");
    b.key(Key::Return, &[]);
    b.e.act("size", "1");
    assert_eq!(b.body(), "<div><b>Bold</b> plain</div><div><a href=\"https://example.org\"><span style=\"font-size:1.4em\">item</span></a></div>");
    assert_eq!(b.e.to_plain(), "Bold plain\nitem <https://example.org>");
    b.s.click(&b.w, "Clear Formatting");
    assert!(b.body().ends_with("<div>item</div>"));
    // Styles inside this program survive the clipboard.
    b.key("a", &[Key::Control]);
    b.key("c", &[Key::Control]);
    b.key(Key::RightArrow, &[]);
    b.key("v", &[Key::Control]);
    assert_eq!(b.body(), "<div><b>Bold</b> plain</div><div>item<b>Bold</b> plain</div><div>item</div>");
    assert!(b.e.loses_formatting());
    b.e.set_rich(false);
    assert!(!b.e.loses_formatting() && b.e.to_plain() == "Bold plain\nitemBold plain\nitem");
    b.key("'", &[Key::Control]);
    b.key("'", &[Key::Control]);
    assert!(b.e.to_plain().ends_with("\n>> item"));
    b.key("'", &[Key::Control, Key::Alt]);
    assert!(b.e.to_plain().ends_with("\n> item"));
    Ok(())
}

#[test]
fn mouse_selects_and_paints() -> anyhow::Result<()> {
    let b = Bench::new()?;
    b.e.load_plain("alpha beta gamma\nsecond line\nthird");
    b.mouse(60., 16., 2);
    assert_eq!(b.e.selected_text(), "beta");
    std::thread::sleep(Duration::from_millis(450));
    b.mouse(60., 16., 3);
    assert_eq!(b.e.selected_text(), "alpha beta gamma");
    std::thread::sleep(Duration::from_millis(450));
    // A press on the selection would drag it.
    b.mouse(300., 50., 1);
    let send = |event| b.w.window().dispatch_event(event);
    let (from, to) = (b.point(11., 16.), b.point(300., 34.));
    send(WindowEvent::PointerPressed { position: from, button: PointerEventButton::Left });
    send(WindowEvent::PointerMoved { position: to });
    send(WindowEvent::PointerReleased { position: to, button: PointerEventButton::Left });
    b.s.settle();
    assert_eq!(b.e.selected_text(), "alpha beta gamma\nsecond line");
    b.type_text("é");
    assert_eq!(b.e.text(), "é\nthird");
    b.e.set_rich(true);
    b.e.load_html("<div>Plain, <b>bold</b>, <i>italic</i>, <u>under</u>, <s>strike</s>, <a href=\"https://example.org\">link</a> 😀 日本語 שלום</div>\
        <div><span style=\"font-size:1.4em\">Big</span> and <span style=\"font-size:.85em\">small</span></div><ul><li>one</li><li>two</li></ul>\
        <blockquote><div>Quoted text that is long enough to need more than one line in this window, so the indent shows on both of them.</div></blockquote><div>a\tb\tc</div><div>aaaa\tb\tc</div>", &[]);
    b.key("a", &[Key::Control]);
    b.key(Key::DownArrow, &[Key::Shift]);
    b.s.shot(&b.w, "rich-selected");
    b.mouse(100., 60., 1);
    b.s.shot(&b.w, "rich");
    Ok(())
}

#[test]
fn pictures_and_files() -> anyhow::Result<()> {
    let b = Bench::new()?;
    let png = {
        let mut out = std::io::Cursor::new(vec![]);
        image::RgbaImage::from_fn(120, 60, |x, y| image::Rgba([x as u8 * 2, y as u8 * 4, 120, 255])).write_to(&mut out, image::ImageFormat::Png)?;
        out.into_inner()
    };
    let got = Rc::new(RefCell::new(vec![]));
    let sink = got.clone();
    b.e.on_attach(move |p| sink.borrow_mut().push(match p { Pasted::File(p) => p.display().to_string(), Pasted::Picture(name, mime, _) => format!("{name} {mime}") }));
    CLIPBOARD.set(Some(Clip::Picture(png.clone())));
    b.key("v", &[Key::Control]);
    assert_eq!(*got.borrow(), ["Pasted image.png image/png"]);
    b.e.set_rich(true);
    b.type_text("See ");
    let file = b.s.dir.path().join("p.PNG");
    std::fs::write(&file, &png)?;
    CLIPBOARD.set(Some(Clip::Files(vec![file.clone(), "/tmp/note.txt".into()])));
    b.key("v", &[Key::Control]);
    b.type_text(" here");
    assert_eq!(got.borrow().last().unwrap(), "/tmp/note.txt");
    b.s.shot(&b.w, "picture");
    let img = "<img src=\"cid:thurn-img-0@local\" alt=\"\" style=\"max-width:100%\">";
    assert_eq!((b.body(), b.e.to_plain()), (format!("<div>See {img} here</div>"), "See [image] here".into()));
    let parts = b.e.inline_parts();
    assert!(parts.len() == 1 && parts[0].data == png && parts[0].name == "thurn-img-0@local");
    let html = b.e.to_html();
    b.e.load_html(&html, &parts);
    assert_eq!((b.e.to_html(), b.e.inline_parts().len()), (html, 1));
    b.e.act("select-all", "");
    b.e.act("delete", "");
    assert!(b.e.inline_parts().is_empty());
    // A drop lands under the pointer, also inside a selection.
    b.type_text("ab");
    b.e.act("select-all", "");
    let text = b.w.global::<ui::RichText>();
    let mut note = slint::DataTransfer::default();
    note.set_file_paths(["/tmp/note.txt"]);
    assert!(!text.invoke_can_drop(note));
    let mut data = slint::DataTransfer::default();
    data.set_file_paths([&file]);
    assert!(text.invoke_can_drop(data.clone()));
    text.invoke_dropped(data, 400., 16.);
    text.invoke_released(false);
    b.s.settle();
    assert_eq!(b.e.to_plain(), "ab[image]");
    Ok(())
}

#[test]
fn quotes_switch_between_their_sources() -> anyhow::Result<()> {
    let b = Bench::new()?;
    let mut draft = Draft::new(&b.s.gui.cfg(), "first")?;
    draft.body = "\n\nAnn wrote:\n> The plain report.\n> Second.\n".into();
    let source = || Some(Box::new(RichQuote { plain: "> The plain report.\n> Second.".into(), html: "<div>The <b>rich</b> report.</div><div>Second.</div><p></p>".into() }));
    b.e.load_draft(&draft, source(), true, true);
    assert!(b.body().contains("<b>rich</b>") && b.e.to_plain() == "\n\nAnn wrote:\n> The rich report.\n> Second.\n", "{}", b.e.to_plain());
    assert_eq!(b.at(), (0, 0));
    b.type_text("Hi");
    assert!(!b.e.loses_formatting(), "an untouched quote returns from its source");
    b.e.change_format(false, 0, None, &mut []);
    assert_eq!((b.e.to_plain().as_str(), b.at()), ("Hi\n\nAnn wrote:\n> The plain report.\n> Second.\n", (0, 2)));
    b.e.change_format(true, 0, None, &mut []);
    assert!(b.body().contains("<b>rich</b>"));
    // An edited quote stays as it is.
    b.e.place_cursor(3);
    b.type_text("X");
    assert!(b.e.loses_formatting());
    b.e.change_format(false, 0, None, &mut []);
    assert!(b.e.to_plain().contains("XThe rich report.\n> Second."));
    // HTML without text falls back to the plain form.
    b.e.load_draft(&draft, Some(Box::new(RichQuote { html: "<img src=x>".into(), ..*source().unwrap() })), true, true);
    assert!(b.e.to_plain().contains("> The plain report.\n> Second."));
    Ok(())
}

#[test]
fn signatures_swap() -> anyhow::Result<()> {
    let b = Bench::new()?;
    b.e.swap_signature("", "-- \nAnn", false);
    assert_eq!(b.e.text(), "\n\n-- \nAnn\n\n");
    b.e.swap_signature("-- \nAnn", "-- \nBob", false);
    assert_eq!(b.e.text(), "\n\n-- \nBob\n\n");
    b.e.set_rich(true);
    b.e.richen_signature("Bob\n", "<div><b>Bob</b></div><div>Office</div>");
    assert_eq!(b.e.text(), "\n\n-- \nBob\nOffice\n\n");
    assert!(b.body().contains("<b>Bob</b>"));
    b.e.set_rich(false);
    b.e.load_plain("\n\nAnn wrote:\n> x\n");
    b.e.swap_signature("", "-- \nAnn", false);
    assert_eq!(b.e.text(), "\n\n-- \nAnn\n\nAnn wrote:\n> x\n");
    b.e.load_plain("text");
    b.e.swap_signature("", "-- \nAnn", true);
    assert_eq!(b.e.text(), "text\n\n-- \nAnn\n");
    crate::clipboard::copy_text("one\ntwo\n");
    b.e.place_cursor(0);
    b.key(Key::RightArrow, &[]);
    b.e.paste_quoted();
    assert_eq!(b.e.text(), "t\n> one\n> twoext\n\n-- \nAnn\n");
    b.e.act("undo", "");
    assert_eq!(b.e.text(), "text\n\n-- \nAnn\n");
    Ok(())
}

#[test]
fn spelling_marks_and_corrects() -> anyhow::Result<()> {
    let b = Bench::new()?;
    let dir = b.s.dir.path().join("dict");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("test.aff"), "SET UTF-8\nTRY esianrtolcdugmphbyfvkwzxjq\n")?;
    std::fs::write(dir.join("test.dic"), "2\nhello\nworld\n")?;
    b.e.check_spelling(b.s.dir.path(), Some("test"));
    b.type_text("hello wrold");
    let bad = || b.e.state.borrow().doc.paras[0].bad.clone();
    b.s.wait(|| matches!(&bad()[..], [r] if *r == (6..11)));
    b.s.shot(&b.w, "spelling");
    b.e.right_press(60., 16.);
    assert!(b.state().word == "wrold" && slint::Model::iter(&b.state().suggestions).any(|w| w == "world"));
    b.e.act("replace", "world");
    assert_eq!(b.e.text(), "hello world");
    b.type_text(" thurn");
    b.s.wait(|| bad().len() == 1);
    b.e.right_press(125., 16.);
    b.e.act("learn", "");
    b.s.wait(|| bad().is_empty());
    assert_eq!(std::fs::read_to_string(dir.join("personal.txt"))?, "thurn\n");
    Ok(())
}

#[test]
fn long_quotes_stay_quick() -> anyhow::Result<()> {
    let b = Bench::new()?;
    let text = (0..10_000).map(|i| format!("> Line {i} of a long conversation with enough words that some of them wrap in a narrow window")).collect::<Vec<_>>().join("\n");
    let begin = Instant::now();
    b.e.set_rich(true);
    b.e.load_plain(&format!("Hi\n{text}"));
    let loaded = begin.elapsed();
    let begin = Instant::now();
    for _ in 0..20 { b.type_text("a"); b.key(Key::PageDown, &[]); }
    let edits = begin.elapsed() / 40;
    b.e.act("select-all", "");
    b.key(if cfg!(target_os = "macos") { Key::DownArrow } else { Key::End }, &[Key::Control]);
    assert_eq!(b.at().0, 10_000);
    b.s.shot(&b.w, "long-end");
    let bottom = b.w.global::<ui::RichText>().get_scroll();
    for _ in 0..30 { b.key(Key::PageUp, &[]); }
    assert!(b.w.global::<ui::RichText>().get_scroll() > bottom);
    b.s.shot(&b.w, "long-up");
    eprintln!("load {loaded:?}, key {edits:?}");
    assert!(loaded < Duration::from_secs(2) && edits < Duration::from_millis(100), "load {loaded:?}, key {edits:?}");
    Ok(())
}

#[test]
fn closing_frees_the_editor() -> anyhow::Result<()> {
    let b = Bench::new()?;
    let weak = Rc::downgrade(&b.e);
    drop(b.e);
    assert!(weak.upgrade().is_none());
    Ok(())
}

#[test]
fn menu_wheel_scale_and_focus() -> anyhow::Result<()> {
    let b = Bench::new()?;
    b.e.load_plain(&(0..100).map(|i| format!("wrold {i}")).collect::<Vec<_>>().join("\n"));
    let dir = b.s.dir.path().join("dict");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("test.aff"), "SET UTF-8\nTRY dlrow\n")?;
    std::fs::write(dir.join("test.dic"), "1\nworld\n")?;
    b.e.check_spelling(b.s.dir.path(), Some("test"));
    b.s.wait(|| b.e.state.borrow().doc.paras[99].bad.len() == 1);
    let send = |event| b.w.window().dispatch_event(event);
    // Menu items report positions within the popup. Click the suggestion at
    // its expected window coordinates so a displaced popup fails this test.
    let correct = |point: LogicalPosition, shot: &str| {
        send(WindowEvent::PointerPressed { position: point, button: PointerEventButton::Right });
        send(WindowEvent::PointerReleased { position: point, button: PointerEventButton::Right });
        b.s.settle();
        b.s.shot(&b.w, shot);
        b.s.labelled(&b.w, "Add “wrold” to Dictionary");
        let item = b.s.labelled(&b.w, "world");
        let offset = item.absolute_position();
        let position = LogicalPosition::new(point.x + offset.x + item.size().width / 2., point.y + offset.y + item.size().height / 2.);
        send(WindowEvent::PointerMoved { position });
        send(WindowEvent::PointerPressed { position, button: PointerEventButton::Left });
        send(WindowEvent::PointerReleased { position, button: PointerEventButton::Left });
        b.s.settle();
    };
    let position = b.point(20., 16.);
    correct(position, "menu");
    assert!(b.e.text().starts_with("world 0\nwrold 1"));
    let scroll = || -b.w.global::<ui::RichText>().get_scroll();
    send(WindowEvent::PointerScrolled { position, delta_x: 0., delta_y: -200. });
    b.s.wait(|| scroll() > 100.);
    b.s.wait(|| (b.e.state.borrow().view.scroll - scroll()).abs() < 1.);
    correct(b.point(28., 64.), "menu-scrolled");
    assert_eq!(b.e.text().matches("world ").count(), 2);
    // Dragging below the edge keeps scrolling.
    let from = scroll();
    send(WindowEvent::PointerPressed { position, button: PointerEventButton::Left });
    send(WindowEvent::PointerMoved { position: b.point(20., 900.) });
    b.s.wait(|| scroll() > from + 200.);
    send(WindowEvent::PointerReleased { position, button: PointerEventButton::Left });
    b.e.set_rich(true);
    b.e.load_html("<div>Sharp <b>text</b> on a dense screen</div><blockquote><div>quoted</div></blockquote>", &[]);
    b.w.window().set_size(slint::PhysicalSize::new(520, 500));
    b.s.settle();
    b.s.shot(&b.w, "narrow");
    // The first "More" belongs to the composer's own toolbar.
    ElementHandle::find_by_accessible_label(&b.w, "More").last().unwrap().mock_single_click(PointerEventButton::Left);
    b.s.settle();
    b.s.click(&b.w, "1. List");
    assert_eq!(b.e.to_plain(), "1. Sharp text on a dense screen\n> quoted");
    b.e.focus();
    b.s.settle();
    b.key(Key::Tab, &[Key::Control]);
    b.type_text("x");
    assert_eq!(b.e.to_plain(), "1. Sharp text on a dense screen\n> quoted", "Ctrl+Tab leaves the text");
    let width = b.state().picture.size().width;
    send(WindowEvent::ScaleFactorChanged { scale_factor: 2. });
    b.s.wait(|| b.e.state.borrow().view.look.scale == 2.);
    assert_eq!((b.state().picture.size().width, b.state().picture_width), (width * 2, width as f32));
    if let Some(dir) = std::env::var_os("THURN_SHOT_DIR") {
        let pixels = b.state().picture.to_rgba8().unwrap();
        image::save_buffer(Path::new(&dir).join("dense.png"), pixels.as_bytes(), pixels.width(), pixels.height(), image::ColorType::Rgba8)?;
    }
    Ok(())
}

#[test]
fn input_methods_compose_in_place() -> anyhow::Result<()> {
    let b = Bench::new()?;
    b.type_text("ab");
    b.key(Key::LeftArrow, &[]);
    b.e.preedit("にほ");
    assert_eq!(b.e.text(), "ab");
    let wide = b.state().caret_x;
    b.s.shot(&b.w, "preedit");
    b.e.typed("a日本b");
    assert_eq!((b.e.text().as_str(), b.at()), ("a日本b", (0, 7)));
    assert!(wide > 30. && b.e.state.borrow().view.preedit.is_none());
    // An accent menu replaces the letter before the caret.
    b.e.load_plain("cafe");
    b.key(Key::End, &[]);
    b.e.typed("café");
    assert_eq!((b.e.text().as_str(), b.at()), ("café", (0, 5)));
    b.type_text("s");
    assert_eq!(b.e.text(), "cafés");
    Ok(())
}

#[test]
fn narrow_card_wraps_and_scrolls_with_its_button() -> anyhow::Result<()> {
    let _session = Session::new(0)?;
    let block = format!("Shared file: driver.dll (5.7 MiB)\nDownload available until: Dec 31, 2026\nDownload File\nSHA-256: {}", "a".repeat(64));
    let mut doc = Doc { rich: true, ..Doc::default() };
    let mut view = View::default();
    view.set_look(Look { width: 260., height: 100., scale: 2., font: 14., ..Look::default() }, &doc);
    let mut card = fragment(&block, &Style::of(SHARED));
    card.last_mut().unwrap().end = Style::default();
    card.push(Para::default());
    let (_, after) = doc.splice(Pos::default(), Pos::default(), card);
    view.splice(&doc, 0, 1, doc.paras.len());
    let caret = view.caret(&doc, after, Affinity::Downstream);
    assert!(caret.y0 > 2. * 159.); // taller than the unwrapped card
    view.reveal(caret);
    view.paint(&doc, None, &mut vec![]);
    assert!(view.scroll > 0. && caret.y1 as f32 <= view.scroll + view.page());
    let label = view.caret(&doc, Pos { line: 2, byte: 0 }, Affinity::Downstream);
    view.scroll = label.y0 as f32 - 40.;
    let mut buttons = Vec::new();
    view.paint(&doc, None, &mut buttons);
    let (rect, text) = &buttons[0];
    assert_eq!(text, &block);
    assert!(rect.x1 <= 250. && rect.y0 < 20. && rect.y1 > 20.);
    let (at, _) = view.hit(&doc, rect.center().x as f32 * 2., rect.center().y as f32 * 2. + view.scroll);
    assert_eq!(at.line, 2);
    Ok(())
}

#[test]
fn shared_lines_are_protected() -> anyhow::Result<()> {
    let b = Bench::new()?;
    let file = b.s.dir.path().join("Résumé & budget.xlsx");
    std::fs::write(&file, "x")?;
    let settings = thurn_mail::sharing::Settings { enabled: true, endpoint: "https://storage.googleapis.com".into(), bucket: "bucket".into(),
        access_key: "offline".into(), region: "auto".into(), ..Default::default() };
    let mut shared = vec![Pending::snapshot(&b.s.gui.paths, &settings, &file)?];
    let block = shared[0].draft_block();
    b.e.load_plain("Above\nBelow\n");
    b.e.place_cursor(1);
    b.e.place_shares(&mut shared);
    b.type_text("More ");
    assert_eq!(b.e.to_plain(), format!("Above\n{block}\nMore Below\n"));
    b.key(Key::UpArrow, &[]);
    b.type_text("no");
    b.key(Key::Backspace, &[]);
    assert_eq!(b.e.to_plain(), format!("Above\n{block}\nMore Below\n"));
    b.e.change_format(true, 0, None, &mut shared);
    b.e.act("select-all", "");
    b.e.act("bold", "on");
    let divs: String = block.split('\n').map(|l| format!("<div>{}</div>", l.replace('&', "&amp;"))).collect();
    assert!(b.e.to_html().contains(&divs), "{}", b.e.to_html());
    b.e.act("delete", "");
    assert_eq!(b.e.to_plain(), block);
    b.e.act("undo", "");
    b.e.remove_share(&shared[0]);
    assert_eq!(b.e.to_plain(), "Above\nMore Below\n");
    Ok(())
}

#[test]
fn selection_moves_by_mouse_and_insert_overwrites() -> anyhow::Result<()> {
    let b = Bench::new()?;
    let send = |event| b.w.window().dispatch_event(event);
    let drag = |from: f32, to: f32| {
        send(WindowEvent::PointerPressed { position: b.point(from, 16.), button: PointerEventButton::Left });
        send(WindowEvent::PointerMoved { position: b.point(to, 16.) });
        b.s.settle();
    };
    let release = |x: f32| {
        send(WindowEvent::PointerReleased { position: b.point(x, 16.), button: PointerEventButton::Left });
        b.s.settle();
    };
    b.e.load_plain("alpha beta gamma");
    b.mouse(60., 16., 2);
    assert_eq!(b.e.selected_text(), "beta");
    std::thread::sleep(Duration::from_millis(450));
    drag(60., 11.);
    assert!(b.state().moving);
    b.s.shot(&b.w, "drag-text");
    release(11.);
    assert_eq!(b.e.text(), "betaalpha  gamma");
    b.key("z", &[Key::Control]);
    assert_eq!(b.e.text(), "alpha beta gamma");
    std::thread::sleep(Duration::from_millis(450));
    b.mouse(60., 16., 2);
    std::thread::sleep(Duration::from_millis(450));
    drag(60., 400.);
    release(400.);
    assert_eq!(b.e.text(), "alpha  gammabeta");
    // A plain click on the selection only drops it.
    b.key("a", &[Key::Control]);
    b.mouse(60., 16., 1);
    assert!(!b.state().selected && b.e.text() == "alpha  gammabeta");

    b.key(Key::Home, &[]);
    b.key(Key::RightArrow, &[Key::Shift]);
    let position = b.point(400., 16.);
    send(WindowEvent::PointerPressed { position, button: PointerEventButton::Middle });
    send(WindowEvent::PointerReleased { position, button: PointerEventButton::Middle });
    b.s.settle();
    assert_eq!(b.e.text(), "alpha  gammabetaa");

    b.key(Key::Home, &[]);
    b.key(Key::Insert, &[]);
    b.s.shot(&b.w, "overwrite");
    assert!(b.state().caret_width > 2.);
    b.type_text("XY");
    assert_eq!(b.e.text(), "XYpha  gammabetaa");
    b.key(Key::End, &[]);
    b.type_text("Z");
    b.key(Key::Insert, &[]);
    b.key(Key::Home, &[]);
    b.type_text("-");
    assert_eq!(b.e.text(), "-XYpha  gammabetaaZ");
    Ok(())
}

#[test]
fn emoji_chooser_inserts_at_the_caret() -> anyhow::Result<()> {
    let b = Bench::new()?;
    let send = |event| b.w.window().dispatch_event(event);
    b.type_text("ab");
    b.key(Key::LeftArrow, &[]);
    let position = b.point(200., 100.);
    send(WindowEvent::PointerPressed { position, button: PointerEventButton::Right });
    send(WindowEvent::PointerReleased { position, button: PointerEventButton::Right });
    b.s.settle();
    b.s.click(&b.w, "Insert Emoji");
    b.s.shot(&b.w, "emoji");
    b.type_text("red heart");
    b.s.shot(&b.w, "emoji-search");
    b.key(Key::Return, &[]);
    assert_eq!(b.e.text(), "a❤️b");
    // Focus is back and the choice is a step of its own.
    b.type_text("c");
    assert_eq!(b.e.text(), "a❤️cb");
    b.key("z", &[Key::Control]);
    b.key("z", &[Key::Control]);
    assert_eq!(b.e.text(), "ab");

    b.key(".", &[Key::Control]);
    b.s.click(&b.w, "Food & Drink");
    b.key(Key::DownArrow, &[]);
    b.key(Key::RightArrow, &[]);
    let list = emojis(3, "");
    b.key(Key::Return, &[]);
    assert_eq!(b.e.text(), format!("a{}b", slint::Model::row_data(&list, 10).unwrap()));
    b.key("z", &[Key::Control]);
    b.key(".", &[Key::Control]);
    b.key(Key::RightArrow, &[Key::Control]);
    for _ in 0..20 { b.key(Key::PageDown, &[]); }
    b.s.shot(&b.w, "emoji-end");
    b.key(Key::Escape, &[]);
    b.type_text("x");
    assert_eq!(b.e.text(), "axb");
    b.key(".", &[Key::Control]);
    b.s.click(&b.w, "grinning face");
    assert_eq!(b.e.text(), "ax😀b");
    Ok(())
}

#[test]
fn repeated_geometry_notification_preserves_editor_and_real_resize_reflows() -> anyhow::Result<()> {
    let b = Bench::new()?;
    b.type_text("An editable sentence that wraps when the window becomes narrower. ");
    let before = b.state();
    let caret = b.at();
    b.e.resized();
    b.e.resized();
    assert_eq!(b.state().rev, before.rev, "unchanged geometry must not republish pixels or accessibility state");
    assert_eq!(b.at(), caret);
    let size = b.w.window().size();
    b.w.window().set_size(slint::PhysicalSize::new(size.width + 100, size.height + 50));
    b.s.settle();
    let after = b.state();
    assert!(after.rev > before.rev, "a real resize must update the editor");
    assert_ne!(after.picture_width, before.picture_width);
    assert_eq!(b.at(), caret);
    b.type_text("Still editable.");
    assert!(b.e.text().ends_with("Still editable."));
    Ok(())
}

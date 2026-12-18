use super::*;

/// Render a window to a PNG (development screenshots).
pub fn snapshot(w: &impl IsA<gtk::Widget>, path: &std::path::Path) {
    let w = w.as_ref();
    let paintable = gtk::WidgetPaintable::new(Some(w));
    let snap = gtk::Snapshot::new();
    paintable.snapshot(&snap, w.width() as f64, w.height() as f64);
    let saved = snap.to_node().and_then(|node| w.native().and_then(|n| n.renderer()).map(|r| r.render_texture(&node, None))).map(|t| t.save_to_png(path));
    eprintln!("{} {}", if matches!(saved, Some(Ok(()))) { "screenshot:" } else { "screenshot failed:" }, path.display());
}

/// Exercise a real SMTP reply and capture screenshots. Run with a test account.
pub fn demo(gui: &Rc<Gui>, dir: std::path::PathBuf) {
    use std::time::Duration;
    let steps: Vec<crate::DemoStep> = vec![
        (1500, Box::new(|g, _| {
            if g.list.selected().is_none() {
                g.list.selection.select_item(0, true);
            }
            g.start_compose("reply");
        })),
        (1200, Box::new(|g, d| {
            let c = g.send_queue.composers.borrow().last().cloned().unwrap();
            snapshot(&c.window, &d.join("compose-1-reply.png"));
            c.cc.grab_focus();
            c.cc.set_text("ali");
            let n = g.contacts.get().map(|v| v.len());
            let m: Vec<String> = g.contacts.get().map(|v| thurn_core::contacts::complete(&v, "ali", 8).iter().map(|x| x.email.clone()).collect()).unwrap_or_default();
            eprintln!("demo: contacts {n:?}, 'ali' -> {m:?}, suggestions shown {}", c.completion.is_visible());
        })),
        (900, Box::new(|g, d| {
            let c = g.send_queue.composers.borrow().last().cloned().unwrap();
            snapshot(&c.window, &d.join("compose-2-suggest.png"));
            c.completion.accept(0);
            let file = d.join("notes.txt");
            let _ = std::fs::write(&file, "attached from the demo\n");
            c.add_files(vec![file]);
            let buf = c.editor.view.buffer();
            buf.insert(&mut buf.start_iter(), "Thanks — written in the GUI demo.\n");
            c.security.set_selected(0);
        })),
        (900, Box::new(|g, d| {
            let c = g.send_queue.composers.borrow().last().cloned().unwrap();
            snapshot(&c.window, &d.join("compose-3-filled.png"));
            c.send();
        })),
        (1200, Box::new(|g, d| snapshot(&g.window, &d.join("main-4-undo.png")))),
        (11000, Box::new(|g, d| snapshot(&g.window, &d.join("main-5-sent.png")))),
        // Exercise Undo with a separate submission.
        (500, Box::new(|g, _| g.start_compose("compose"))),
        (800, Box::new(|g, _| {
            let c = g.send_queue.composers.borrow().last().cloned().unwrap();
            c.to.set_text("undo-test@example.com");
            c.subject.set_text("must not be sent");
            c.send();
        })),
        (1500, Box::new(|g, _| g.undo_send())),
        (800, Box::new(|g, d| {
            let open = g.send_queue.composers.borrow().len();
            let subject = g.send_queue.composers.borrow().last().map(|c| c.subject.text().to_string()).unwrap_or_default();
            eprintln!("demo: after undo {open} compose window open ({subject:?}), {} waiting", g.send_queue.pending.borrow().len());
            let last = g.send_queue.composers.borrow().last().cloned();  // Release the borrow before closing invokes window callbacks.
            if let Some(c) = last {
                snapshot(&c.window, &d.join("compose-6-undone.png"));
                *c.pristine.borrow_mut() = String::new();
                c.window.close();
            }
        })),
        (11000, Box::new(|g, _| g.window.close())),
    ];
    let mut at = 0;
    for (delay, step) in steps {
        at += delay;
        let (g, d) = (Rc::downgrade(gui), dir.clone());
        glib::timeout_add_local_once(Duration::from_millis(at), move || {
            if let Some(g) = g.upgrade() {
                step(&g, &d);
            }
        });
    }
}

/// --demo-rich DIR: a rich-text message (bold, italic, list, link, quote) sent
/// through the real code, with a screenshot (development; use a test home).
pub fn demo_rich(gui: &Rc<Gui>, dir: std::path::PathBuf) {
    use std::time::Duration;
    let steps: Vec<crate::DemoStep> = vec![
        (1500, Box::new(|g, _| g.start_compose("compose"))),
        (1000, Box::new(|g, _| {
            let c = g.send_queue.composers.borrow().last().cloned().unwrap();
            c.to.set_text("rich@example.com");
            c.subject.set_text("rich text test");
            c.format.set_selected(1);
            let e = &c.editor;
            let buf = e.view.buffer();
            buf.set_text("");
            let mut end = buf.end_iter();
            buf.insert(&mut end, "Hello ");
            buf.insert_with_tags_by_name(&mut end, "bold", &["b"]);
            buf.insert(&mut end, " and ");
            buf.insert_with_tags_by_name(&mut end, "italic", &["i"]);
            buf.insert(&mut end, " text.\nFirst point\nSecond point\nquoted line\nsee the site");
            buf.select_range(&buf.iter_at_line(1).unwrap(), &buf.iter_at_line(2).unwrap());
            e.list(false);
            buf.place_cursor(&buf.iter_at_line(3).unwrap());
            e.toggle_quote();
            let mut a = buf.iter_at_line(4).unwrap();
            a.forward_chars(8);
            let mut b = a;
            b.forward_chars(4);
            let tag = gtk::TextTag::builder().name("link:https://example.org/").build();
            buf.tag_table().add(&tag);
            buf.apply_tag(&tag, &a, &b);
        })),
        (800, Box::new(|g, d| {
            let c = g.send_queue.composers.borrow().last().cloned().unwrap();
            snapshot(&c.window, &d.join("rich-1.png"));
            eprintln!("demo: html = {}", c.editor.to_html());
            eprintln!("demo: plain = {:?}", c.editor.to_plain());
            c.send();
        })),
        (11500, Box::new(|g, _| g.window.close())),
    ];
    let mut at = 0;
    for (delay, step) in steps {
        at += delay;
        let (g, d) = (Rc::downgrade(gui), dir.clone());
        glib::timeout_add_local_once(Duration::from_millis(at), move || {
            if let Some(g) = g.upgrade() {
                step(&g, &d);
            }
        });
    }
}

/// --demo-quote: reply with a selection, then quote levels (development).
pub fn demo_quote(gui: &Rc<Gui>) {
    use std::time::Duration;
    let steps: Vec<(u64, crate::GuiAction)> = vec![
        (1500, Box::new(|g| {
            g.list.selection.select_item(0, true);
        })),
        (700, Box::new(|g| {
            let buf = g.preview.text.buffer();
            let text = buf.text(&buf.start_iter(), &buf.end_iter(), false).to_string();
            if let Some(at) = text.find("invited") {
                let a = buf.iter_at_offset(text[..at].chars().count() as i32);
                let b = buf.iter_at_offset((text[..at].chars().count() + 7) as i32);
                buf.select_range(&a, &b);
            }
            g.start_compose("reply");
        })),
        (900, Box::new(|g| {
            let c = g.send_queue.composers.borrow().last().cloned().unwrap();
            eprintln!("demo: rich = {}, reply body = {:?}", c.editor.is_rich(), c.editor.to_plain());
            let buf = c.editor.view.buffer();
            buf.insert(&mut buf.start_iter(), "My answer");
            buf.place_cursor(&buf.start_iter());
            c.editor.quote_level(true);
            c.editor.quote_level(true);
            c.editor.quote_level(false);
            let first = c.editor.to_plain().lines().next().unwrap_or_default().to_string();
            eprintln!("demo: after up, up, down: {first:?}");
            *c.pristine.borrow_mut() = String::new();
            c.window.close();
        })),
        (500, Box::new(|g| g.window.close())),
    ];
    let mut at = 0;
    for (delay, step) in steps {
        at += delay;
        let g = Rc::downgrade(gui);
        glib::timeout_add_local_once(Duration::from_millis(at), move || {
            if let Some(g) = g.upgrade() {
                step(&g);
            }
        });
    }
}

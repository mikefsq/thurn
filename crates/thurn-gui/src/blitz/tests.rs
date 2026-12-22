use super::*;
use crate::live::tests::{test_mailboxes, wait};
use std::cell::Cell;

#[test]
#[ignore = "scripts/test-blitz.sh supplies a private desktop and the worker"]
fn live_reader_switch() -> anyhow::Result<()> {
    run_live_reader_switch()
}

pub(crate) fn run_live_reader_switch() -> anyhow::Result<()> {
    let (_app, g, db, folder, _) = test_mailboxes()?;
    g.window.set_opacity(1.0);
    wait(|| g.preview.root.width() > 8);
    let raw = format!(
        "Subject: Blitz test\r\nContent-Type: text/html\r\n\r\n<p>Alpha</p>{}<p>ALPHA</p>",
        "<p>Line</p>".repeat(140)
    );
    db.store_body(folder, 100, raw.as_bytes())?;
    db.store_body(
        folder,
        101,
        concat!(
            "Subject: Both\r\nContent-Type: multipart/alternative; boundary=b\r\n\r\n",
            "--b\r\nContent-Type: text/plain\r\n\r\n<script>hidden()</script>Plain <b>literal</b>\r\n\r\n\r\n\r\nNext\r\n",
            "--b\r\nContent-Type: text/html\r\n\r\n",
            "<p><a href=\"https://other.example/report\"><strong>HTML alternative</strong></a></p>\r\n--b--\r\n"
        )
        .as_bytes(),
    )?;
    let deep = "<div>".repeat(200);
    let rejected = format!(
        "Subject: Large\r\nContent-Type: multipart/alternative; boundary=b\r\n\r\n\
        --b\r\nContent-Type: text/plain\r\n\r\n<script>hidden()</script>Sender <b>fallback</b>\r\n\
        --b\r\nContent-Type: text/html\r\n\r\n{deep}Filtered alternative\r\n--b--\r\n"
    );
    db.store_body(folder, 102, rejected.as_bytes())?;
    let rejected = format!("Subject: Large\r\nContent-Type: text/html\r\n\r\n{deep}Worker fallback");
    db.store_body(folder, 103, rejected.as_bytes())?;
    wait(|| g.rows.load.borrow().is_none() && g.list.total() == 400);
    g.list.go_to(100);
    let ready = |p: &crate::preview::Preview| {
        !p.holding_content() && p.stack.visible_child_name().as_deref() == Some("html")
    };
    wait(|| ready(&g.preview) && g.html.pane.frame_ready());
    crate::msgwin::MessageWindow::open_related(&g, db.row(100)?.unwrap());
    let w = g.windows.messages.borrow().last().unwrap().upgrade().unwrap();
    wait(|| ready(w.pane().p));
    for h in [&g.html, w.pane().html] {
        wait(|| h.pane.frame_ready() && h.pane.scroll.vadjustment().upper() > 1500.);
        wait(|| h.pane.cache_ready());
        let idle = std::time::Instant::now();
        wait(|| idle.elapsed() >= std::time::Duration::from_millis(1300));
        let page = h.pane.scroll.vadjustment().page_size();
        // A page-sized burst must remain covered even before GTK can process
        // the resumed worker's reply. Check both directions in both readers.
        for direction in [1., -1.] {
            for _ in 0..4 {
                h.pane.scroll_by(direction * page / 4.);
                assert!(h.pane.cached_view(), "blank viewport row after idle scroll");
            }
            wait(|| h.pane.cache_ready());
        }
        let count = Rc::new(Cell::new(0));
        let n = count.clone();
        h.find("alpha", move |v| n.set(v));
        wait(|| count.get() == 2);
        h.find_again(true);
        wait(|| h.pane.scroll.vadjustment().value() > 1000.);
        h.selected_text(|s| assert_eq!(s.as_deref(), Some("ALPHA")));
        h.find_again(false);
        wait(|| h.pane.scroll.vadjustment().value() < 100.);
        let height = h.pane.scroll.vadjustment().upper();
        h.set_zoom(1.5);
        wait(|| h.pane.scroll.vadjustment().upper() > height * 1.2);
        h.pane.edit("selection.select-all");
        wait(|| h.pane.selection.borrow().as_ref().is_some_and(|s| s.contains("Line")));
    }
    // HTML-only mail can use the same unprefixed text as Reply in both readers.
    let p = &g.preview;
    let expected = thurn_render::quotable_text(raw.as_bytes());
    for (p, h) in [(p, &g.html), (w.pane().p, w.pane().html)] {
        assert!(p.text_btn.get_visible());
        assert!(p.html_btn.get_visible() && p.original_btn.get_visible());
        p.text_btn.emit_clicked();
        wait(|| ready(p) && p.text_btn.is_active() && h.pane.selection.borrow().is_none());
        h.pane.edit("selection.select-all");
        wait(|| h.pane.selection.borrow().is_some());
        assert_eq!(h.pane.selection.borrow().as_deref(), Some(expected.as_str()));
        // GTK press counts reach the sandbox, and releasing a double click
        // must not clear the selected word or launch a link.
        let click = h
            .pane
            .scroll
            .observe_controllers()
            .iter::<glib::Object>()
            .flatten()
            .filter_map(|c| c.downcast::<gtk::GestureClick>().ok())
            .find(|c| c.button() == 1)
            .unwrap();
        let drag = click.group().into_iter().find_map(|g| g.downcast::<gtk::GestureDrag>().ok()).unwrap();
        let zoom = f64::from(h.pane.zoom.get());
        click.emit_by_name::<()>("pressed", &[&2i32, &(21. * zoom), &(16. * zoom)]);
        drag.emit_by_name::<()>("drag-end", &[&0f64, &0f64]);
        wait(|| h.pane.selection.borrow().as_deref() == Some("Alpha"));
        click.emit_by_name::<()>("pressed", &[&1i32, &(13. * zoom), &(16. * zoom)]);
        drag.emit_by_name::<()>("drag-update", &[&(86. * zoom), &(100. * zoom)]);
        drag.emit_by_name::<()>("drag-end", &[&(86. * zoom), &(100. * zoom)]);
        wait(|| h.pane.selection.borrow().as_ref().is_some_and(|s| s.contains("Line")));
    }
    p.html_btn.emit_clicked();
    wait(|| ready(p) && p.html_btn.is_active() && g.html.pane.selection.borrow().is_none());
    g.html.pane.edit("selection.select-all");
    wait(|| g.html.pane.selection.borrow().as_ref().is_some_and(|s| s.contains("Alpha")));
    assert!(g.html.pane.selection.borrow().as_ref().unwrap().starts_with("Alpha\nLine\nLine"));
    p.original_btn.emit_clicked();
    wait(|| ready(p) && p.original_btn.is_active() && g.html.pane.selection.borrow().is_none());
    g.html.pane.edit("selection.select-all");
    wait(|| g.html.pane.selection.borrow().is_some());
    assert!(g.html.pane.selection.borrow().as_ref().unwrap().starts_with("Alpha\nLine\nLine"));
    // Both readers adapt their existing Original document in place. The
    // sender override has its own lifetime, independent of other windows.
    w.pane().p.original_btn.emit_clicked();
    let dark = gdk::RGBA::new(0.1, 0.125, 0.15, 1.);
    let light = gdk::RGBA::new(0.9, 0.925, 0.95, 1.);
    let pixel = |c: gdk::RGBA| Some([c.red(), c.green(), c.blue(), 1.].map(|v| (v * 255.).round() as u8));
    for (p, h) in [(p, &g.html), (w.pane().p, w.pane().html)] {
        wait(|| ready(p) && p.colors.button.get_visible());
        h.refresh_theme(dark);
        wait(|| h.pane.canvas.corner() == pixel(dark));
        h.pane.scroll.vadjustment().set_value(180.);
        p.colors.button.emit_clicked();
        wait(|| h.pane.canvas.corner() == Some([255; 4]));
        h.refresh_theme(light);
        assert_eq!(p.colors.button.label().as_deref(), Some("☾"));
        p.colors.button.emit_clicked();
        wait(|| h.pane.canvas.corner() == pixel(light));
        assert_eq!(h.pane.scroll.vadjustment().value(), 180.);
    }
    w.pane().html.pane.kill_worker();
    wait(|| w.pane().p.stack.visible_child_name().as_deref() == Some("text"));
    assert!(!w.pane().html.pane.frame_ready());
    assert!(!w.pane().p.colors.button.get_visible());
    let buffer = w.pane().p.text.buffer();
    assert!(buffer.text(&buffer.start_iter(), &buffer.end_iter(), false).contains("Alpha"));
    assert!(ready(&g.preview));
    w.window.close();
    p.colors.button.emit_clicked();
    p.html_btn.emit_clicked();
    wait(|| ready(p) && !p.colors.button.get_visible());
    p.original_btn.emit_clicked();
    wait(|| ready(p) && p.colors.button.get_visible());
    assert_eq!(p.colors.button.label().as_deref(), Some("☾"));
    let old = p.subject.text();
    g.list.go_to(101);
    assert_eq!(p.subject.text(), old);
    assert!(p.holding_content() && g.html.pane.frame_ready());
    wait(|| ready(p) && p.text_btn.get_visible() && p.html_btn.is_active());
    assert_eq!(p.subject.text(), "Both");
    crate::msgwin::MessageWindow::open_related(&g, db.row(101)?.unwrap());
    let both = g.windows.messages.borrow().last().unwrap().upgrade().unwrap();
    wait(|| ready(both.pane().p));
    for (p, h) in [(p, &g.html), (both.pane().p, both.pane().html)] {
        assert!(p.text_btn.get_visible() && p.html_btn.get_visible() && p.original_btn.get_visible());
        assert!(!p.colors.button.get_visible());
        h.pane.edit("selection.select-all");
        wait(|| h.pane.selection.borrow().as_ref().is_some_and(|s| s.contains("HTML alternative")));
        let z = h.pane.zoom.get();
        h.pane.enqueue(protocol::Event::Click(22. * z, 17. * z));
        let inspect = || h.widget.last_child().and_downcast::<gtk::Popover>();
        wait(|| inspect().is_some_and(|pop| pop.is_visible()));
        let pop = inspect().unwrap();
        let first = pop.child().unwrap().first_child();
        assert_eq!(first.as_ref().unwrap().downcast_ref::<gtk::Label>().unwrap().text(), "other.example");
        assert!(
            std::iter::successors(first, |w| w.next_sibling()).any(|w| w
                .downcast_ref::<gtk::Label>()
                .is_some_and(|l| l.text() == "https://other.example/report"))
        );
        pop.popdown();
        wait(|| inspect().is_none());
        p.text_btn.emit_clicked();
        wait(|| ready(p) && p.text_btn.is_active() && h.pane.selection.borrow().is_none());
        h.pane.edit("selection.select-all");
        wait(|| h.pane.selection.borrow().is_some());
        assert_eq!(h.pane.selection.borrow().as_deref(), Some("Plain literal\n\nNext"));
    }
    both.window.close();
    g.find_open();
    p.find_entry.set_text("literal");
    wait(|| p.find_note.text() == "1 found");
    p.html_btn.emit_clicked();
    wait(|| p.find_note.text() == "not found");
    p.text_btn.emit_clicked();
    wait(|| p.find_note.text() == "1 found");
    p.find_entry.set_text("");
    p.find_bar.set_visible(false);
    p.html_btn.emit_clicked();
    wait(|| ready(p) && p.html_btn.is_active() && g.html.pane.selection.borrow().is_none());
    for (id, expected) in [(102, "Sender fallback"), (103, "Worker fallback")] {
        g.list.go_to(id);
        wait(|| {
            let b = p.text.buffer();
            p.stack.visible_child_name().as_deref() == Some("text")
                && b.text(&b.start_iter(), &b.end_iter(), false).contains(expected)
        });
        let b = p.text.buffer();
        assert!(!b.text(&b.start_iter(), &b.end_iter(), false).contains("hidden()"));
        assert!(!g.html.pane.frame_ready());
    }
    g.list.go_to(100);
    wait(|| ready(p) && g.html.pane.frame_ready());
    Ok(())
}

#[test]
#[ignore = "requires THURN_TEST_BLITZ_BIN pointing to the built desktop executable"]
fn offline_worker() -> anyhow::Result<()> {
    use protocol::{Area, Event, Pipes};
    use std::net::TcpListener;
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let url = format!("http://{}/private", listener.local_addr()?);
    let html = format!(
        r#"<style>@import "{url}";body{{background-image:url({url})}}</style>
        <p>Offline check</p><img src="{url}"><iframe src="{url}"></iframe>
        <a href="{url}">Inspect only</a><script>fetch("{url}")</script>"#
    );
    // The earlier GTK test can still own the process-wide default context.
    let quote = glib::MainContext::new().block_on(clean_quote(html.clone())).unwrap();
    assert!(quote.contains("Offline check") && quote.contains("Inspect only"));
    assert!(!quote.contains("<img") && !quote.contains("fetch(") && !quote.contains("background-image"));
    let area = Area { width: 480, height: 200, x: 0, y: 0, scale: 1, zoom: 1. };
    for page in [
        Input::html(html.clone(), true, vec![]),
        Input::html(html.clone(), false, vec![]),
        Input::text(thurn_render::Bodies { text: None, html: Some(html) }),
    ] {
        let mode = page.mode;
        let (mut child, mut pipes) = Pipes::launch()?;
        let (accepted, _) = pipes.initialize(page)?;
        assert!(accepted);
        let (_, pixels) = pipes.transact(area, &Event::Draw)?;
        assert_eq!(pixels.len(), (area.width * area.height * 3) as usize);
        assert!(pixels.as_chunks::<3>().0.iter().any(|p| p != &pixels[..3]), "worker painted a blank page");
        if mode == protocol::Mode::Original {
            // An idle/resume cycle must preserve the document and RGB framing.
            std::thread::sleep(std::time::Duration::from_millis(1100));
            let (_, resumed) = pipes.transact(area, &Event::Draw)?;
            assert_eq!(resumed, pixels);
        }
        let (reply, _) = pipes.transact(area, &Event::All)?;
        assert!(
            reply.selection.as_deref().is_some_and(|s| s.contains("Offline check")),
            "{mode:?} {:?}",
            reply.selection
        );
        drop(pipes);
        child.wait()?;
    }
    listener.set_nonblocking(true)?;
    assert!(matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));
    Ok(())
}

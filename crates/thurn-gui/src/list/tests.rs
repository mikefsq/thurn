use super::*;

#[test]
fn dates_shorten_by_local_calendar_day() {
    use jiff::civil::date;
    let today = date(2026, 1, 4);
    assert_eq!(date_format(today, today), "%H:%M");
    assert_eq!(date_format(date(2025, 12, 29), today), "%a  %H:%M");
    assert_eq!(date_format(date(2025, 12, 28), today), "%Y-%m-%d");
    assert_eq!(date_format(today, date(2026, 1, 11)), "%b %d  %H:%M");
    assert_eq!(date_format(date(2026, 1, 5), today), "%b %d  %H:%M");
}

pub(super) fn row(id: i64) -> Row {
    Row {
        id,
        folder_id: 1,
        date: id,
        sender: String::new(),
        subject: String::new(),
        flags: 0,
        draft_schedule: None,
        sent_actions: 0,
        latest_sent_action: None,
        has_body: false,
        message_id: None,
        refs: String::new(),
        check: 0,
        vip: false,
        new_sender: false,
        attachment: false,
        flag_color: Default::default(),
        priority: Default::default(),
        keywords: String::new(),
        recipients: String::new(),
        size: 0,
    }
}

fn init_list_test() {
    gtk::init().unwrap();
    gtk::style_context_add_provider_for_display(
        &gtk::gdk::Display::default().unwrap(), &crate::application_style(), gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
}

// A folder switch restores the adjustment on a later GTK frame. Let
// layout run and require the requested state on two consecutive frames.
#[track_caller]
pub(super) fn wait_for_layout(view: &gtk::ColumnView, ready: impl Fn() -> bool) {
    use std::time::{Duration, Instant};
    let adj = view.vadjustment().unwrap();
    let frames = Rc::new(std::cell::Cell::new(0));
    let counter = frames.clone();
    let tick = view.add_tick_callback(move |_, _| {
        counter.set(counter.get() + 1);
        glib::ControlFlow::Continue
    });
    let ctx = glib::MainContext::default();
    let start = Instant::now();
    let mut seen = 0;
    let mut previous = None;
    loop {
        if !ctx.iteration(false) {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(start.elapsed() < Duration::from_secs(5),
            "layout timed out after {seen} frames: offset {}, upper {}, page {}",
            adj.value(), adj.upper(), adj.page_size());
        if frames.get() == seen { continue; }
        seen = frames.get();
        let state = (adj.value(), adj.upper(), adj.page_size());
        if adj.page_size() > 0.0 && ready() {
            if previous == Some(state) { break; }
            previous = Some(state);
        } else {
            previous = None;
        }
    }
    tick.remove();
}

#[test]
#[ignore = "requires a GTK display"]
fn flexible_columns_fit_the_visible_pane() {
    run_flexible_columns_fit_the_visible_pane()
}

pub(crate) fn run_flexible_columns_fit_the_visible_pane() {
    init_list_test();
    let list = MessageList::new();
    for (key, column) in &list.columns {
        column.set_visible(!crate::OPTIONAL_COLUMNS.contains(key));
    }
    let mut message = row(1);
    message.subject = "A very long subject ".repeat(40);
    message.sender = "A very long name ".repeat(40);
    list.install(PreparedRows::build(vec![message], false, None, &HashMap::new()), &[]).discard();
    let pane = list.scroller();
    let win = gtk::Window::builder().child(&pane).default_width(1100).default_height(300).build();
    let subject = list.column("subject").unwrap();
    let from = list.column("from").unwrap();
    let mailbox = list.column("mailbox").unwrap();
    let adj = list.view.hadjustment().unwrap();
    // Column fitting runs on idle after GTK allocates the viewport.
    let settle = |ready: &dyn Fn() -> bool| {
        let ctx = glib::MainContext::default();
        let end = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            ctx.iteration(false);
            let total: i32 = list.columns.iter().filter(|(_, c)| c.is_visible()).map(|(_, c)| c.fixed_width()).sum();
            let width = list.view.width();
            if width > 0 && total == width && adj.page_size() > 0.0 && adj.upper() == adj.page_size() && ready() {
                break;
            }
            assert!(std::time::Instant::now() < end,
                "columns {total}, view {width}, adjustment {}/{}, subject {}, from {}",
                adj.page_size(), adj.upper(), subject.fixed_width(), from.fixed_width());
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    };
    win.present();
    settle(&|| true);
    let wide = [subject.fixed_width(), from.fixed_width()];
    // Shrink the pane directly. Windows can ignore a change to the
    // default window size after the window has been presented.
    pane.set_margin_end(290);
    settle(&|| subject.fixed_width() < wide[0] && from.fixed_width() < wide[1]);
    assert!(mailbox.fixed_width() < list.preferred_width("mailbox", mailbox));
    let narrow = subject.fixed_width();
    mailbox.set_visible(false);
    settle(&|| subject.fixed_width() > narrow);
    mailbox.set_fixed_width(110);
    mailbox.set_visible(true);
    settle(&|| true);
    subject.set_fixed_width(170);
    settle(&|| subject.fixed_width() == 170);
    let other = from.fixed_width();
    from.set_visible(false);
    settle(&|| subject.fixed_width() == 170 + other);
    assert_eq!(list.preferred_width("subject", subject), 170);
    from.set_visible(true);
    settle(&|| subject.fixed_width() == 170 && from.fixed_width() == other);

    // Keep the divider at the last column while the header spans the
    // scrollbar. A non-overlay scrollbar guarantees a gutter on any theme.
    let scroll = pane.child().unwrap().downcast::<gtk::ScrolledWindow>().unwrap();
    scroll.set_overlay_scrolling(false);
    scroll.set_vscrollbar_policy(gtk::PolicyType::Always);
    wait_for_layout(&list.view, || list.view.width() < pane.width());
    settle(&|| true);
    let grip = pane.last_child().unwrap();
    let gutter = grip.prev_sibling().unwrap();
    assert!(!gutter.can_target());
    let cap = gutter.compute_bounds(&pane).unwrap();
    let header = list.view.first_child().unwrap().compute_bounds(&pane).unwrap();
    let divider = grip.compute_bounds(&pane).unwrap();
    assert_eq!(cap.y(), header.y());
    assert_eq!(cap.height(), header.height());
    assert_eq!(cap.x(), header.x() + header.width());
    assert_eq!(cap.x(), divider.x() + divider.width());
    assert_eq!(cap.x() + cap.width(), pane.width() as f32);
    win.close();
}

#[test]
#[ignore = "requires a GTK display"]
fn scroll_recycled_rows() {
    init_list_test();
    let list = MessageList::new();
    for (key, column) in &list.columns {
        column.set_visible(!crate::OPTIONAL_COLUMNS.contains(key));
    }
    list.tags.borrow_mut().push(("work".into(), "#3070cc".into(), "Work".into()));
    list.mailboxes.borrow_mut().insert(1, Mailbox { name: "Example/INBOX".into(), account: "Example".into(), color: gtk::gdk::RGBA::parse("#118855").ok() });
    let rows = (1..=4096).rev().map(|id| {
        let mut r = row(id);
        r.date = 1_800_000_000 + id * 60;
        r.subject = format!("Project {id} — schedule, budget & notes for the weekly meeting");
        r.sender = format!("Sender {}", id % 11);
        r.recipients = "Example <reader@example.org>".into();
        r.flags = if id % 5 == 0 { 0 } else { store::SEEN };
        if id % 13 == 0 { r.flags |= store::ANSWERED; }
        if id % 19 == 0 { r.flags |= store::FORWARDED; }
        if id % 7 == 0 { r.keywords = "work".into(); }
        r.attachment = id % 3 == 0;
        r
    }).collect();
    list.install(PreparedRows::build(rows, false, None, &HashMap::new()), &[]).discard();
    let scroll = gtk::ScrolledWindow::builder().child(&list.view).build();
    let window = gtk::Window::builder().child(&scroll).default_width(1120).default_height(500)
        .focusable(false).opacity(0.0).build();
    window.present();
    let ctx = glib::MainContext::default();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let adj = scroll.vadjustment();
    while adj.upper() < 4096.0 && std::time::Instant::now() < deadline {
        ctx.iteration(false);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(adj.upper() >= 4096.0);
    let initial_cells = list.cell_targets.counts();
    let step = adj.upper() / 4096.0 * 5.0;
    let start = std::time::Instant::now();
    for i in 1..=400 {
        adj.set_value(step * i as f64);
        scroll.allocate(scroll.width(), scroll.height(), -1, None);
    }
    eprintln!("400 scroll steps: {:?}", start.elapsed());
    let scrolled_cells = list.cell_targets.counts();
    eprintln!("cells (created, retained, bound): initial={initial_cells:?}, scrolled={scrolled_cells:?}");
    assert!(scrolled_cells.1 < 4096, "scrolling must not materialize the whole folder");
    // Return over the same region. Retention must be bounded and cached cells reused.
    for i in (1..=400).rev() {
        adj.set_value(step * i as f64);
        scroll.allocate(scroll.width(), scroll.height(), -1, None);
    }
    let returned_cells = list.cell_targets.counts();
    eprintln!("cells after return: {returned_cells:?}");
    assert!(returned_cells.1 <= scrolled_cells.1 + 32, "retained cells grew on return");
    // Exercise the forward endpoint again for the offset assertion below.
    adj.set_value(step * 400.);
    scroll.allocate(scroll.width(), scroll.height(), -1, None);
    assert!(adj.value() > adj.upper() * 0.4);
    window.close();
}

#[test]
#[ignore = "requires a GTK display"]
fn read_updates_preserve_scroll_selection_and_thread_scope() {
    init_list_test();
    // The summary and newest child now share the same subject. Only the
    // summary has a disclosure icon and reflects the whole thread's state.
    fn label_with_text(widget: &gtk::Widget, text: &str, summary: bool) -> Option<gtk::Inscription> {
        if let Some(label) = widget.downcast_ref::<gtk::Inscription>()
            && label.text().as_deref() == Some(text)
            && let Some(arrow) = label.prev_sibling().and_downcast::<gtk::Button>()
            && arrow.is_sensitive() == summary
        {
            return Some(label.clone());
        }
        let mut child = widget.first_child();
        while let Some(w) = child {
            if let Some(label) = label_with_text(&w, text, summary) { return Some(label); }
            child = w.next_sibling();
        }
        None
    }
    let list = MessageList::new();
    let rows = (1..=300).rev().map(|id| {
        let mut r = row(id);
        r.subject = format!("Message {id}");
        r.message_id = Some(format!("id{id}"));
        if id == 201 { r.refs = "id101".into(); }
        r
    }).collect();
    list.install(PreparedRows::build(rows, true, None, &HashMap::new()), &[]).discard();
    let scroll = gtk::ScrolledWindow::builder().child(&list.view).build();
    let window = gtk::Window::builder().child(&scroll).default_width(600).default_height(320)
        .focusable(false).opacity(0.0).build();
    let adj = scroll.vadjustment();
    window.present();
    wait_for_layout(&list.view, || adj.upper() > adj.page_size());
    let pos = list.lines().line_of(201).unwrap();
    list.lines().set_open(pos, true);
    list.go_to(201);
    wait_for_layout(&list.view, || adj.value() > 0.0);
    // The newest message also appears as the last child in the expanded conversation.
    let child = (pos + 2) as u32;
    list.selection.select_item(child, true);
    assert_eq!(list.read_menu_action(), ("Mark Read", true));
    assert_eq!(list.selected_read_targets().len(), 1);
    let before = adj.value();
    assert!(before > 0.0);
    let label = label_with_text(list.view.upcast_ref(), "Message 201", false).unwrap();
    let summary = label_with_text(list.view.upcast_ref(), "Message 201", true).unwrap();
    assert!(label.has_css_class("unread"));
    let unchanged = list.lines().item(child).unwrap();
    let mut newest = list.selected().unwrap();
    newest.flags |= store::SEEN;
    list.update(newest);
    wait_for_layout(&list.view, || !label.has_css_class("unread"));
    assert!(!label.has_css_class("unread"));
    assert!(summary.has_css_class("unread"));
    assert_eq!(list.lines().item(child).unwrap(), unchanged);
    assert!(list.selection.is_selected(child));
    assert_eq!(adj.value(), before);

    // Changing row height preserves the same position within an expanded
    // conversation, even when the selected row is its duplicate child.
    let upper = adj.upper();
    list.set_multiline(true, |_| true);
    wait_for_layout(&list.view, || adj.upper() > upper && (adj.value() / adj.upper() - before / upper).abs() < 0.001);
    assert_eq!(list.lines().item(child).unwrap(), unchanged);
    assert!(list.selection.is_selected(child));
    list.set_multiline(false, |_| true);
    wait_for_layout(&list.view, || (adj.value() - before).abs() < 1.0);
    assert_eq!(list.lines().item(child).unwrap(), unchanged);
    assert!(list.selection.is_selected(child));
    let saved = list.save_view();
    let previous = list.lines();
    list.switch_view(None, false);
    assert_eq!(list.len(), 0);
    wait_for_layout(&list.view, || adj.value() == 0.0);
    list.switch_view(Some(saved), true);
    wait_for_layout(&list.view, || adj.value() == before);
    assert_eq!(list.lines(), previous);
    assert_eq!(list.lines().item(child).unwrap(), unchanged);
    assert!(list.selection.is_selected(child));
    assert_eq!(adj.value(), before);
    list.selection.select_item(pos as u32, true);
    assert_eq!(list.read_menu_action(), ("Mark Thread Read", true));
    for mut member in list.selected_read_targets() {
        member.flags |= store::SEEN;
        list.update(member);
    }
    assert_eq!(list.read_menu_action(), ("Mark Thread Unread", false));
    list.lines().set_open(pos, false);
    assert_eq!(list.selected_read_targets().len(), 2);
    assert!(list.selected_read_targets().iter().all(|r| r.flags & store::SEEN != 0));
    window.close();
}

#[test]
#[ignore = "requires a GTK display and a new or empty THURN_HOME"]
fn paged_swaps_and_deltas_keep_live_rows() -> anyhow::Result<()> {
    run_paged_swaps_and_deltas_keep_live_rows()
}

pub(crate) fn run_paged_swaps_and_deltas_keep_live_rows() -> anyhow::Result<()> {
    let home = std::path::PathBuf::from(std::env::var("THURN_HOME")?);
    assert!(home.is_absolute() && (!home.try_exists()? || home.read_dir()?.next().is_none()));
    let paths = thurn_core::Paths::discover()?;
    assert_eq!(paths.config_file, home.join("config.toml"));
    init_list_test();
    // GTK releases paged SQLite readers asynchronously. Give each case its
    // own database and let the harness remove both after this process exits.
    for threaded in [true, false] {
        let mut case = paths.clone();
        case.data_dir.push(if threaded { "threaded" } else { "flat" });
        check_paged_swaps(case, threaded)?;
    }
    Ok(())
}

fn check_paged_swaps(paths: thurn_core::Paths, threaded: bool) -> anyhow::Result<()> {
    use thurn_core::store::{Store, parse_header, browse::Browse};
    let writer = Store::open(&paths)?;
    let folder = writer.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
    let raw = b"Subject: Test\r\n\r\n";
    writer.insert_headers(folder, &(1..=1024).map(|uid| {
        parse_header(uid, raw, Some(uid as i64), 100, 0)
    }).collect::<Vec<_>>())?;
    let mut seq = writer.change_seq()?;
    let index = Browse::new(Store::open_browser(&paths)?, &[folder], threaded, None, &[])?;
    let list = MessageList::new();
    let opening = store::browse::OpeningCache::default().read(&writer, &[folder], false)?.rows;
    let headers = PreparedRows::build(opening.clone(), false, None, &HashMap::new());
    list.install(headers, &[]).discard();
    let scroll = gtk::ScrolledWindow::builder().child(&list.view).build();
    let win = gtk::Window::builder().child(&scroll).default_width(600).default_height(320)
        .focusable(false).opacity(0.0).build();
    let adj = scroll.vadjustment();
    win.present();
    wait_for_layout(&list.view, || adj.upper() > adj.page_size());
    let opening_height = adj.upper();
    let first = list.lines().item(0).unwrap();
    list.selection.select_item(2, true);
    let additions = Rc::new(RefCell::new(Vec::new()));
    let capture = additions.clone();
    let signal = list.lines().connect_items_changed(move |_, pos, removed, added| {
        capture.borrow_mut().push((pos, removed, added));
    });
    list.finish_opening(PreparedRows::paged(index, paths.clone(), &opening)?, &[1022]).discard();
    wait_for_layout(&list.view, || adj.upper() > opening_height);
    list.lines().disconnect(signal);
    assert_eq!(*additions.borrow(), [(100, 0, 924)]);
    assert_eq!(list.lines().item(0).unwrap(), first);
    assert_eq!(list.selected().unwrap().id, 1022);
    list.selection.select_all();
    let ids = list.selection_ids(false)?;
    assert_eq!(ids.len(), 1024);
    assert_eq!((ids[0], ids[1023]), (1024, 1));
    list.selection.unselect_all();
    // A distant GTK row is delivered immediately and filled in place.
    let placeholder = list.lines().item(640).unwrap();
    assert!(item_of(&placeholder).is_none());
    assert_eq!(list.lines().item(640).unwrap(), placeholder);
    wait_for_layout(&list.view, || item_of(&placeholder).is_some());
    assert_eq!(item_of(&placeholder).unwrap().row.id, 384);
    drop(placeholder);
    list.go_to(824);
    wait_for_layout(&list.view, || adj.value() > 0.0);
    let before = adj.value();
    assert!(before > 0.0);
    let live = list.lines().item(200).unwrap();
    let parked = list.save_view();
    list.switch_view(None, false);
    wait_for_layout(&list.view, || adj.value() == 0.0);
    writer.set_flag(824, store::SEEN, true)?;
    list.switch_view(Some(parked), true);
    seq = list.refresh_paged(seq)?.unwrap();
    wait_for_layout(&list.view, || adj.value() == before);
    assert_eq!(list.lines().item(200).unwrap(), live);
    assert_eq!(adj.value(), before);
    assert!(list.selected().unwrap().flags & store::SEEN != 0);
    assert_eq!(item_of(&live).unwrap().row.flags & store::SEEN, store::SEEN);

    let signals = Rc::new(RefCell::new(Vec::new()));
    let record = signals.clone();
    list.lines().connect_items_changed(move |_, at, removed, added| record.borrow_mut().push((at, removed, added)));
    // A new arrival moves this unfilled row before its worker starts.
    let shifted = list.lines().item(896).unwrap();
    assert!(item_of(&shifted).is_none());
    writer.insert_headers(folder, &[parse_header(1025, raw, Some(1025), 100, 0)])?;
    seq = list.refresh_paged(seq)?.unwrap();
    wait_for_layout(&list.view, || item_of(&shifted).is_some() && adj.value() > 0.0);
    assert_eq!(list.selected().unwrap().id, 824);
    assert_eq!(list.lines().item(897).unwrap(), shifted);
    assert_eq!(item_of(&shifted).unwrap().row.id, 128);
    assert_eq!(list.lines().item(201).unwrap(), live);
    assert!(adj.value() > 0.0);
    assert!(list.apply(vec![], &[1025], true));
    writer.discard(1025)?;
    assert!(list.refresh_paged(seq)?.is_some());
    wait_for_layout(&list.view, || list.total() == 1024);
    assert_eq!(list.selected().unwrap().id, 824);
    assert_eq!(list.lines().item(200).unwrap(), live);
    assert_eq!(list.total(), 1024);
    assert_eq!(*signals.borrow(), [(0,0,1), (0,1,0)]);
    if !threaded {
        // The worker rejected the move without writing to the change log.
        assert!(list.apply(vec![], &[1024], false));
        assert_eq!(list.total(), 1023);
        assert!(list.unhide(&[1024]));
        assert_eq!(list.total(), 1024);
        assert_eq!(list.selected().unwrap().id, 824);
        assert_eq!(list.lines().item(200).unwrap(), live);
        assert_eq!(&signals.borrow()[2..], [(0,1,0), (0,0,1)]);
    }
    if threaded {
        // A reply near the top folds into the first row. A new message
        // arrives after the opening rows were read. Keep the row below
        // both changes and open the folded selection.
        let other = writer.upsert_folder("a", "Threaded", None, None, true)?;
        let mut rows: Vec<_> = (1..=150).map(|uid| {
            parse_header(uid, raw, Some(uid as i64), 100, 0)
        }).collect();
        rows[39].message_id = Some("far".into());
        rows[148].message_id = Some("older".into());
        rows[149].message_id = Some("newer".into());
        rows[149].refs = "older".into();
        writer.insert_headers(other, &rows)?;
        let sample = store::browse::OpeningCache::default().read(&writer, &[other], false)?.rows;
        let selected = sample[1].id;
        let below = sample[4].id;
        list.install(PreparedRows::build(sample, false, None, &HashMap::new()), &[]).discard();
        let retained = list.lines().item(4).unwrap();
        list.selection.select_item(1, true);
        writer.insert_headers(other, &[parse_header(151, raw, Some(151), 100, 0)])?;
        let index = Browse::new(Store::open_browser(&paths)?, &[other], true, None, &[])?;
        assert_eq!(index.roots, 150);
        drop(index);
        let index = Browse::new(Store::open_browser(&paths)?, &[other], true, None, &[])?;
        assert!(index.uses_shared_order());
        let seq = index.snapshot().0;
        list.finish_opening(PreparedRows::paged(index, paths.clone(), &[])?, &[selected]).discard();
        wait_for_layout(&list.view, || list.selected().is_some_and(|row| row.id == selected));
        assert_eq!(list.selected().unwrap().id, selected);
        assert_eq!(list.lines().item(6).unwrap(), retained);
        assert_eq!(item_of(&retained).unwrap().row.id, below);

        // Regroup the open conversation in the published order while the
        // reader is scrolled down. Only its summary and children change.
        let distant = list.lines().line(90).unwrap().row.id;
        list.go_to(distant);
        wait_for_layout(&list.view, || adj.value() > 0.0);
        let before = adj.value();
        assert!(before > 0.0);
        let height = adj.upper() / list.len() as f64;
        signals.borrow_mut().clear();
        let mut reply = parse_header(152, raw, Some(152), 100, 0);
        reply.refs = "older newer".into();
        // Message 151 still precedes the thread until the patch commits.
        let thread = list.lines().line(1).unwrap();
        assert!(thread.open);
        writer.insert_headers(other, &[reply])?;
        writer.transaction(|_| {
            let err = list.refresh_paged(seq).expect_err("active writer");
            assert!(store::browse::thread_patch_retry(&err, 0).is_some());
            wait_for_layout(&list.view, || adj.value() == before);
            assert!(signals.borrow().is_empty());
            assert_eq!(list.selected().unwrap().id, distant);
            let retained_thread = list.lines().line(1).unwrap();
            assert_eq!(retained_thread.row.id, thread.row.id);
            assert!(retained_thread.open);
            assert_eq!(adj.value(), before);
            Ok(())
        })?;
        let seq = list.refresh_paged(seq)?.expect("live shared order");
        wait_for_layout(&list.view, || (adj.value() - before - height).abs() < 2.0);
        assert!(list.uses_shared_order());
        assert_eq!(*signals.borrow(), [(0, 4, 5)]);
        assert!(list.lines().line(0).unwrap().open);
        assert_eq!(list.selected().unwrap().id, distant);
        assert_eq!(list.lines().item(7).unwrap(), retained);
        assert!((adj.value() - before - height).abs() < 2.0, "{before} + {height} vs {}", adj.value());

        // The selected reply is inside the replaced range this time.
        list.go_to(selected);
        wait_for_layout(&list.view, || adj.value() < before);
        let mut reply = parse_header(153, raw, Some(153), 100, 0);
        reply.refs = "older".into();
        writer.insert_headers(other, &[reply])?;
        let seq = list.refresh_paged(seq)?.unwrap();
        wait_for_layout(&list.view, || list.selected().is_some_and(|row| row.id == selected));
        assert_eq!(list.selected().unwrap().id, selected);
        assert!(list.lines().line(0).unwrap().open);
        assert_eq!(list.lines().line(0).unwrap().count, 4);

        list.go_to(distant);
        wait_for_layout(&list.view, || adj.value() > 0.0);
        writer.discard(list.lines().line(0).unwrap().row.id)?;
        let seq = list.refresh_paged(seq)?.unwrap();
        wait_for_layout(&list.view, || list.selected().is_some_and(|row| row.id == distant));
        assert!(list.lines().line(0).unwrap().open);
        assert_eq!(list.lines().line(0).unwrap().count, 3);
        let before = adj.value();
        let mut reply = parse_header(154, raw, Some(154), 100, 0);
        reply.refs = "far".into();
        writer.insert_headers(other, &[reply])?;
        assert!(list.refresh_paged(seq)?.is_some());
        wait_for_layout(&list.view, || (adj.value() - before - height).abs() < 2.0);
        assert_eq!(list.selected().unwrap().id, distant);
        assert!(list.lines().line(1).unwrap().open);
        assert!((adj.value() - before - height).abs() < 2.0, "{before} + {height} vs {}", adj.value());
    }
    // GTK can keep the view alive after close.
    list.switch_view(None, false);
    win.close();
    scroll.set_child(gtk::Widget::NONE);
    Ok(())
}

#[test]
fn expanding_an_open_thread_skips_its_child_with_the_same_id() {
    let model = model::RowModel::new();
    let root = Item::new(row(2), 0);
    let replies = vec![Item::new(row(1), 1), Item::new(row(2), 1)];
    model.set_all(vec![root], HashMap::from([(2, replies)]), None);
    model.set_open(0, true);
    for pos in (0..model.len()).rev() {
        model.set_open(pos, true);
    }
    assert_eq!(model.len(), 3);
    model.set_open(0, false);
    assert_eq!(model.len(), 1);
}

#[test]
#[ignore = "requires a GTK display"]
fn conversation_selection_scope() -> anyhow::Result<()> {
    init_list_test();
    let list = MessageList::new();
    let rows = (1..=14).rev().map(|id| {
        let mut r = row(id);
        r.message_id = Some(format!("id{id}"));
        if matches!(id, 2 | 3) { r.refs = "id1".into(); }
        r
    }).collect();
    list.install(PreparedRows::build(rows, true, None, &HashMap::new()), &[]).discard();
    list.select_ids(&[3]);
    assert_eq!(list.selection_scope(), (1, Some(3)));
    assert_eq!(list.selection_ids(false)?, [3]);
    list.select_conversations()?;
    assert_eq!(list.selection_ids(false)?.len(), 3);
    assert_eq!(list.selection_scope(), (3, Some(3)));
    list.set_all_open(false);
    list.selection.select_all();
    assert_eq!(list.selection_scope(), (12, Some(14)));
    list.select_conversations()?;
    assert_eq!(list.selection_scope(), (14, Some(14)));
    assert_eq!(list.selection_ids(false)?.len(), 14);
    list.set_all_open(false);
    list.select_ids(&[3, 5]);
    list.select_conversations()?;
    assert_eq!(list.selection_scope(), (4, Some(4)));
    assert_eq!(list.selection_ids(false)?.len(), 4);
    Ok(())
}

#[test]
#[ignore = "requires isolated GTK"]
fn paged_conversation_scope() -> anyhow::Result<()> {
    use thurn_core::{Paths, store::{Store, parse_header, browse::Browse}};
    let paths = Paths::discover()?;
    let home = std::path::PathBuf::from(std::env::var("THURN_HOME")?);
    assert!(home.is_absolute() && home.read_dir()?.next().is_none() && paths.config_file == home.join("config.toml"));
    // GTK can create its XDG cache inside the isolated profile.
    init_list_test();
    let db = Store::open(&paths)?;
    let folder = db.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
    let headers: Vec<_> = (1..=14).map(|n| {
        let mut h = parse_header(n, b"Subject: Test\r\n\r\n", Some(n as i64), n, 1);
        h.message_id = Some(n.to_string());
        if matches!(n, 2 | 3) { h.refs = "1".into(); }
        h
    }).collect();
    db.insert_headers(folder, &headers)?;
    let list = MessageList::new();
    let index = Browse::new(Store::open_browser(&paths)?, &[folder], true, None, &[])?;
    let ids = db.ids_for_uids(folder, &[3, 5])?;
    list.install(PreparedRows::paged(index, paths, &[])?, &[]).discard();
    list.select_ids(&ids);
    list.select_conversations()?;
    assert_eq!(list.selection_scope().0, 4);
    assert_eq!(list.selection_ids(false)?.len(), 4);
    let pos = list.lines().line_of(ids[0]).unwrap() as u32;
    list.selection.unselect_item(pos + 1);
    assert_eq!(list.selection_scope().0, list.selection_ids(false)?.len());
    list.set_all_open(false);
    list.selection.select_all();
    assert_eq!(list.selection_scope(), (12, Some(14)));
    list.select_conversations()?;
    assert_eq!(list.selection_scope(), (14, Some(14)));
    assert_eq!(list.selection_ids(false)?.len(), 14);
    Ok(())
}

#[cfg(feature = "blitz")]
use crate::html_api::HtmlApi as _;
use super::*;

impl Gui {
    /// Display external .eml files without importing them.
    pub(crate) fn open_eml(self: &Rc<Self>, path: &std::path::Path) {
        let path = path.to_owned();
        let weak = self.weak.clone();
        glib::spawn_future_local(async move {
            let file = path.clone();
            let result = gio::spawn_blocking(move || std::fs::read(file)).await;
            let Some(g) = weak.upgrade() else {return};
            match result {
                Ok(Ok(raw)) => g.show_eml(raw),
                _ => g.set_status(&format!("can't read {}", path.display()), true),
            }
        });
    }

    pub(super) fn show_eml(self: &Rc<Self>, raw: Vec<u8>) {
        let id = self.next_file_id.get();
        self.next_file_id.set(id - 1);
        let msg = mail_parser::MessageParser::default().parse_headers(&raw);
        let row = Row {
            id,
            folder_id: 0,
            date: msg.as_ref().and_then(|m| m.date()).map(|d| d.to_timestamp()).unwrap_or(0),
            sender: msg.as_ref().and_then(|m| m.from()).and_then(|a| a.first()).and_then(|a| a.name().or(a.address())).unwrap_or("").to_string(),
            subject: msg.as_ref().and_then(|m| m.subject()).unwrap_or("").to_string(),
            flags: store::SEEN,
            draft_schedule: None,
            sent_actions: 0,
            latest_sent_action: None,
            has_body: true,
            message_id: msg.as_ref().and_then(|m| m.message_id()).map(str::to_string),
            refs: String::new(),
            check: 0,
            vip: false,
            new_sender: false,
            attachment: false,
            flag_color: Default::default(),
            priority: Default::default(),
            keywords: String::new(),
            recipients: msg.as_ref().and_then(|m| m.to()).and_then(|a| a.first()).and_then(|a| a.address()).unwrap_or("").to_string(),
            size: 0,
        };
        self.files.borrow_mut().insert(id, Arc::new(raw));
        msgwin::MessageWindow::open(self, row);
    }
}

impl Gui {
    pub(super) fn default_view(&self) -> DefaultView {
        let state = self.default_view_action.state().expect("default view action has a state");
        DefaultView::parse(state.str().expect("default view state is a string"))
    }

    pub(crate) fn show_selected_again(&self) {
        self.show_selected(true);
    }

    pub(super) fn show_selected(&self, refresh: bool) {
        let (n, total) = self.list.selection_scope();
        let label = match (n, total) {
            (1, Some(t)) if t > 1 => Some(format!("1 message selected · Select all {t} in conversation")),
            (n, Some(t)) if t > n => Some(format!("{n} selected · Include {} more replies", t - n)),
            (n, None) if n > 1 => Some(format!("{n} selected · Select entire conversations")),
            _ => None,
        };
        self.scope.set_visible(label.is_some());
        if let Some(label) = label { self.scope.set_label(&label); }
        self.refresh_sidebar(sidebar::Tab::Files);
        if self.sidebar.search_empty() { self.refresh_sidebar(sidebar::Tab::Contacts); }
        if !self.window.is_visible() || !self.preview.root.get_visible() { return; }
        let Some(row) = self.list.preview_selection() else {
            if std::env::var_os("THURN_TRACE_SELECTION").is_some() {
                eprintln!("show_selected: nothing ({} selected)\n{}", self.list.selection.selection().size(), std::backtrace::Backtrace::force_capture());
            }
            log::debug!("show_selected: nothing selected");
            self.shown.set(None);
            self.shown_at.set(None);

            if n <= 1 {
                // select_ids clears the selection before setting it. A new
                // row may also need to page in its headers asynchronously.
                self.preview.job.cancel();
                self.preview.hold_content();
                if n == 1 {
                    return;
                }
                let weak = self.weak.clone();
                glib::idle_add_local_once(move || {
                    if let Some(g) = weak.upgrade() && g.list.selection.selection().is_empty() {
                        g.preview.show_status("No message selected");
                    }
                });
                return;
            }
            self.preview.show_status(&format!("{n} messages selected"));
            return;
        };
        let (choice, delay) = match self.shown.get() {
            Some((id, c)) if id == row.id => {
                if !refresh {
                    // A new reply or a change to threading can leave the same
                    // message selected. Keep its reader and scroll position.
                    if let Some(count) = total && !self.preview.holding_content()
                        && self.preview.conversation_count.get() != count.max(1) {
                        self.set_conversation(&self.preview, id, count, false);
                    }
                    return;
                }
                (c, Duration::ZERO)
            }
            _ => {
                self.preview.hold_content();
                self.preview.arm_read.set(true);
                self.shown_at.set(None);
                let (choice, original) = thurn_core::config::view_choice(self.default_view());
                self.original.set(original);
                (choice, self.preview.job.selection_delay(Instant::now()))
            }
        };
        self.shown.set(Some((row.id, choice)));
        self.render_in(&self.main_pane(), &row, choice, None, delay);
    }

    pub(super) fn main_pane(&self) -> Pane<'_> {
        Pane {
            p: &self.preview,
            #[cfg(feature = "blitz")]
            html: &self.html,
            original: self.original.get(),
            conversation: true,
        }
    }

    pub(super) fn display_ready(self: &Rc<Self>, pane: &Pane, row: &Row, ready: reader::Ready) {
        self.engine.browsed();
        let p = pane.p;
        let report = ready.report;
        if report.partial && self.connectivity.network.online()
            && let Some(acct) = self.account_of(row.folder_id)
        {
            self.engine.send(&acct, Cmd::Complete(row.id));  // Verify signatures against the complete message bytes.
        }
        let mut lines = report.lines();
        let mut spam_warning = None;
        if row.id < 0 {
            lines.push((thurn_core::crypto::Tone::Warn, "Opened from a file: not checked like your mail".into()));
        }
        let missing = row.id >= 0 && !matches!(ready.special.as_deref(), Some("sent" | "drafts" | "outbox"))
            && ready.missing_dmarc;
        match &ready.checks {
            Ok(c) => {
                for f in &c.findings {
                    if f.sender_notice().is_some() { continue; }
                    if f.bogofilter_spam {
                        spam_warning = Some(f.text.as_str());
                    } else if f.is_malware() && matches!(&ready.scan, Some(reader::ScanBanner::Blocked(_))) {
                        // The attachment banner already names the detected files.
                        continue;
                    } else if f.level > 0 {
                        lines.push((f.tone, f.text.clone()));
                    }
                }
            }
            Err(e) => log::warn!("checks: {e:#}"),
        }
        if ready.special.as_deref() == Some("drafts") {
            use thurn_core::compose::DraftSchedule;
            match ready.schedule {
                Some(DraftSchedule::Scheduled(at)) => {
                    let message = format!("Scheduled for {}. Double-click to change the time or send now.", compose::fmt_when(at));
                    lines.insert(0, (thurn_core::crypto::Tone::Good, message));
                }
                Some(status) => lines.insert(0, (thurn_core::crypto::Tone::Warn, status.notice().unwrap_or_default().into())),
                None => {}
            }
        }
        let junk = ready.special.as_deref() == Some("junk");
        p.set_banners(&lines);
        p.show_sender_info(missing, ready.checks.as_ref().ok());
        if junk || spam_warning.is_some() {
            p.spam.show(spam_warning.unwrap_or("This message is in Junk."), "Not Spam");
            p.banners.set_visible(true);
            let row = row.clone();
            let weak = p.spam.root.downgrade();
            let gui = self.weak.clone();
            p.spam.action.bind(move |_| {
                let Some(g) = gui.upgrade() else { return };
                let result = (|| -> anyhow::Result<()> {
                    use anyhow::Context;
                    let destination = if junk {
                        let account = g.account_of(row.folder_id).context("unknown mail account")?;
                        let folder = g.store.special_folder(&account, "inbox")?.map(|(_, name)| name)
                            .or_else(|| g.store.folder_named(&account, "INBOX").ok().flatten().map(|_| "INBOX".to_owned()))
                            .context("this account has no Inbox")?;
                        Some(folder)
                    } else { None };
                    // Hide only the banner being clicked. Completion may belong to an old pane.
                    if let Some(bar) = weak.upgrade() { bar.set_visible(false); }
                    g.train_and_move(vec![row.clone()], false, destination.map(thurn_core::actions::Target::Folder));
                    Ok(())
                })();
                if let Err(e) = result { g.set_status(&format!("{e:#}"), true); }
            });
        }
        let account = self.account_of(row.folder_id);
        self.set_invite(p, account.clone(), ready.invite);
        let s = ready.body;
        let embedded_html = cfg!(feature = "blitz") && ready.has_html;
        #[cfg(feature = "blitz")]
        let embedded_html = embedded_html && (!s.html || ready.page.is_some());
        p.text_btn.set_visible(true);
        p.html_btn.set_visible(s.both || embedded_html);
        p.original_btn.set_visible(embedded_html);
        #[cfg(feature = "blitz")]
        p.colors.reset();
        if s.html && embedded_html && pane.original {
            p.original_btn.set_active(true);
        } else if s.html {
            p.html_btn.set_active(true);
        } else {
            p.text_btn.set_active(true);
        }
        p.browser_btn.set_visible(row.id >= 0);
        p.browser_btn.set_sensitive(report.encrypted.is_none() && ready.has_html);
        let note = s.auto_reason.map(|r| format!("({r}: showing the HTML version)"));
        #[cfg(feature = "blitz")]
        let note = if s.html && ready.page.is_none() {
            Some("HTML preview unavailable. Showing the message as text.".to_owned())
        } else { note };
        self.set_unsubscribe(p, row.folder_id, ready.list);
        let mine: Vec<&str> = row.keywords.split_whitespace().collect();
        p.set_tags(&self.cfg().tags().into_iter().filter(|t| mine.contains(&t.keyword().as_str())).map(|t| (t.name, t.color)).collect::<Vec<_>>());
        #[cfg(feature = "blitz")]
        let html_ready = ready.page.is_some();
        #[cfg(not(feature = "blitz"))]
        let html_ready = false;
        if html_ready {
            #[cfg(feature = "blitz")]
            pane.html.fallback(p, &s.rendered);
            p.stack.set_visible_child_name("html");
        } else {
            #[cfg(feature = "blitz")]
            pane.html.release();
            p.stack.set_visible_child_name("text");
            p.set_text(&s.rendered, note.as_deref());
        }
        p.set_links(s.rendered.links);
        p.set_images(&ready.images);
        self.set_attachments(p, row.id, ready.items, ready.hash, report.encrypted.is_some(), ready.scan);
        crate::sharing::show_links(self, &p.shared, ready.shared);
        if pane.conversation {
            let window = !std::ptr::eq(p, &self.preview);
            let count = if self.threaded.get() || window {
                self.list.thread_summary(row.id).map_or(1, |(_, count)| count)
            } else { 1 };
            self.set_conversation(p, row.id, count, window);
        }
        // Publish the header only after the matching body has been installed.
        p.sender.set_text(&ready.name);
        p.sender.set_tooltip_text(Some(&ready.name));
        p.address.set_text(&ready.email);
        p.address.set_tooltip_text(Some(&ready.email));
        p.set_logo(ready.logo.as_ref(), &ready.email);
        self.vip_header(p);
        p.to.set_text(&ready.to);
        p.set_account(account, &self.cfg());
        p.date.set_text(&full_date(row.date));
        p.subject.set_text(&ready.subject);
        p.show_content();
        if !std::ptr::eq(p, &self.preview) { return; }
        if p.find_bar.get_visible() && !p.find_entry.text().is_empty() {
            p.find_note.set_text("");
            self.find_run(false, true);
        }
        if matches!(self.render_check.get(), startup::RenderCheck::Waiting) {
            self.render_check.set(if s.html && cfg!(feature = "blitz") && !html_ready {
                startup::RenderCheck::Failed
            } else {
                startup::RenderCheck::Loaded(row.id, html_ready)
            });
        }
        if p.arm_read.replace(false) && row.flags & store::SEEN == 0 && matches!(self.render_check.get(), startup::RenderCheck::Off) {
            let now = Instant::now();
            self.shown_at.set(Some(now));
            self.wake_at(now + self.cfg().view.mark_read_delay());
        }
    }

    /// Lines of the message per wheel step, in the text and HTML views.
    pub(crate) fn set_message_lines(&self, n: f64) {
        self.message_lines.set(n);
    }

    /// Animated scrolling (Settings → General): the message views, and the
    /// list and folder panes (GTK's kinetic scrolling).
    pub(crate) fn set_smooth_scrolling(&self, on: bool) {
        for w in [self.list.view.upcast_ref::<gtk::Widget>(), self.folders.view.upcast_ref(), self.preview.text.upcast_ref()] {
            if let Some(sw) = w.ancestor(gtk::ScrolledWindow::static_type()).and_downcast::<gtk::ScrolledWindow>() {
                sw.set_kinetic_scrolling(on);
            }
        }
    }

    /// Show the unsubscribe methods supplied by the message. Web destinations are available for
    /// copying.
    pub(super) fn set_unsubscribe(&self, p: &preview::Preview, folder_id: i64, list: Option<thurn_core::compose::ListInfo>) {
        let ways = list.as_ref().map(|l| l.unsubscribe.clone()).unwrap_or_default();
        p.unsub_btn.set_visible(!ways.is_empty());
        if ways.is_empty() {
            return;
        }
        let b = gtk::Box::new(gtk::Orientation::Vertical, 8);
        b.add_css_class("links");
        if let Some(id) = list.as_ref().and_then(|l| l.id.clone()) {
            b.append(&gtk::Label::builder().label(format!("List: {id}")).xalign(0.0).wrap(true).css_classes(["dim"]).build());
        }
        let gui: Rc<Gui> = self.rc();
        for u in ways {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            if let Some((addr, subject, body)) = thurn_core::compose::parse_mailto(&u) {
                row.append(&gtk::Label::builder().label(format!("Email {addr}")).xalign(0.0).hexpand(true).wrap(true).build());
                let write = gtk::Button::with_label("Draft Email…");
                write.set_tooltip_text(Some("Draft an unsubscribe request for review"));
                let (g, mb) = (Rc::downgrade(&gui), p.more.downgrade());
                write.connect_clicked(move |_| {
                    let Some(g) = g.upgrade() else { return };
                    if let Some(mb) = mb.upgrade() { mb.popdown(); }
                    let Some(account) = g.mail_account_for(Some(folder_id)) else { return };
                    match thurn_core::compose::Draft::new(&g.cfg(), &account) {
                        Ok(mut d) => {
                            d.to = thurn_core::compose::parse_addrs(&addr);
                            d.subject = if subject.is_empty() { "unsubscribe".into() } else { subject.clone() };
                            if !body.is_empty() {
                                d.body = body.clone();
                            }
                            compose::Compose::open(&g, d, None, None);
                        }
                        Err(e) => g.set_status(&format!("{e:#}"), true),
                    }
                });
                row.append(&write);
            } else {
                let l = thurn_render::links::inspect(0, "", &u);
                let text = gtk::Label::builder().xalign(0.0).hexpand(true).wrap(true).wrap_mode(gtk::pango::WrapMode::Char).selectable(true).max_width_chars(60).build();
                let warn = l.warnings.first().map(|w| format!("\n⚠ {w}")).unwrap_or_default();
                text.set_text(&format!("Web page: {}{warn}", l.target));
                row.append(&text);
                let copy = gtk::Button::with_label("Copy Address");
                let (t, mb) = (l.target.clone(), p.more.downgrade());
                copy.connect_clicked(move |b| {
                    b.clipboard().set_text(&t);
                    if let Some(mb) = mb.upgrade() { mb.popdown(); }
                });
                row.append(&copy);
            }
            b.append(&row);
        }
        b.append(&gtk::Label::builder().label("Check the address first. Nothing is sent automatically.").xalign(0.0).css_classes(["dim"]).build());
        p.unsub_btn.set_popover(Some(&gtk::Popover::builder().child(&b).build()));
    }

    #[cfg(feature = "blitz")]
    pub(super) fn hover_link(&self, uri: Option<&str>, label: &str) {
        if let Some(uri) = uri {
            let link = thurn_render::links::inspect(0, label, uri);
            let warning = link.warnings.first().map(|w| format!("   ⚠ {w}")).unwrap_or_default();
            self.set_status(&format!("→ {}{warning}", link.target), !warning.is_empty());
        } else {
            self.set_status("", false);
        }
    }

    /// A link clicked in the rendered HTML: its destination, and Copy.
    /// Opening the destination requires an explicit click in the preview.
    pub(crate) fn show_link(&self, parent: &gtk::Widget, uri: &str, label: &str, x: f64, y: f64) {
        let l = thurn_render::links::inspect(0, label, uri);
        let (b, copy) = preview::link_details(&l);
        b.add_css_class("links");
        let pop = gtk::Popover::builder().child(&b).build();
        crate::dialogs::attach_popover(&pop, parent, Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        pop.popup();
        copy.grab_focus();
    }

    /// Selecting a conversation member opens it in the list or in a separate conversation window.
    fn set_conversation(&self, p: &preview::Preview, id: i64, count: usize, window: bool) {
        let expanded = p.conversation_bar.bar.is_expanded() && !p.holding_content();
        p.clear_conversation();
        if count < 2 { return; }
        p.conversation_count.set(count);
        let summary = format!("{count} messages");
        let weak = self.weak.clone();
        let container = p.conversation.clone();
        p.conversation_bar.prepare(&summary, move || {
            let Some(g) = weak.upgrade() else { return };
            let others = g.list.thread_of(id).into_iter().filter(|r| r.id != id)
                .map(|r| (r.id, format!("{}   ·   {}   ·   {}", r.sender, list::short_date(r.date), r.subject), r.flags & store::SEEN == 0))
                .collect::<Vec<_>>();
            if others.is_empty() {
                container.append(&gtk::Label::new(Some("No other messages in this conversation.")));
                return;
            }
            preview::Preview::populate_conversation(&container, &others, g.paths.clone(), Rc::new(move |id| {
                if let Some(g) = weak.upgrade() {
                    if window {
                        if let Ok(Some(r)) = g.store.row(id) {
                            msgwin::MessageWindow::open_conversation(&g, r);
                        }
                    } else {
                        g.list.go_to(id);
                    }
                }
            }));
        });
        // Opening a dedicated conversation window is itself an explicit request.
        if window || expanded { p.conversation_bar.bar.set_expanded(true); }
    }
}

// GTK also displays the reader when the HTML worker cannot run. Its body font is monospace.
pub(super) fn fit_reader(text: &gtk::TextView, width: thurn_core::config::ReadingWidth) {
    if !text.is_mapped() { return; }
    let margin = width.columns().map_or(12, |cols| {
        let glyph = text.create_pango_layout(Some("0")).pixel_size().0;
        (text.width() - text.left_margin() - cols * glyph).max(12)
    });
    if text.right_margin() != margin { text.set_right_margin(margin); }
}

/// Apply configured line steps to discrete wheel events and preserve touchpad scrolling.
pub(crate) fn text_wheel(gui: &Rc<Gui>, text: &gtk::TextView) {
    let Some(sw) = text.ancestor(gtk::ScrolledWindow::static_type()).and_downcast::<gtk::ScrolledWindow>() else { return };
    let (weak, body) = (gui.weak.clone(), text.downgrade());
    sw.hadjustment().connect_page_size_notify(move |_| {
        if let (Some(g), Some(t)) = (weak.upgrade(), body.upgrade()) { fit_reader(&t, g.cfg().view.reading_width); }
    });
    let weak = gui.weak.clone();
    text.connect_map(move |t| {
        if let Some(g) = weak.upgrade() { fit_reader(t, g.cfg().view.reading_width); }
    });
    let wheel = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
    wheel.set_propagation_phase(gtk::PropagationPhase::Capture);
    let (g, adj, t) = (Rc::downgrade(gui), sw.vadjustment(), text.clone());
    wheel.connect_scroll(move |c, _, dy| {
        let Some(g) = g.upgrade() else { return glib::Propagation::Proceed };
        let lines = g.message_lines.get();
        if lines <= 0.0 || c.unit() != gdk::ScrollUnit::Wheel {
            return glib::Propagation::Proceed;
        }
        // Derive scroll steps from actual row height.
        let (_, h) = t.line_yrange(&t.buffer().start_iter());
        let line = if h > 4 { f64::from(h) } else { 18.0 };
        let to = adj.value() + dy * lines * line;
        adj.set_value(to.clamp(adj.lower(), (adj.upper() - adj.page_size()).max(adj.lower())));
        glib::Propagation::Stop
    });
    sw.add_controller(wheel);
}

/// Where a message is shown: the main window's message pane, or a message window.
pub(crate) struct Pane<'a> {
    pub p: &'a preview::Preview,
    #[cfg(feature = "blitz")]
    pub html: &'a html_api::Reader,
    pub original: bool,
    pub conversation: bool,
}

pub(super) fn full_date(ts: i64) -> String {
    thurn_core::format_local(ts, "%a %Y-%m-%d %H:%M")
}

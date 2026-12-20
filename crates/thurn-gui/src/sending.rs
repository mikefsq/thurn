#[cfg(feature = "blitz")]
use crate::html_api::HtmlApi as _;
use super::*;

#[derive(Default)]
pub(super) struct SendQueue {
    /// Messages waiting to be sent, each with its own Undo action.
    pub(super) pending: RefCell<Vec<Pending>>,
    pub(super) composers: RefCell<Vec<Rc<compose::Compose>>>,
    pub(super) quit_after_compose: Cell<bool>,
}

pub(super) struct Pending {
    pub(super) due: Instant,
    row: gtk::Box,
    countdown: gtk::Label,
    pub(super) draft: thurn_core::compose::Draft,
    pub(super) window: Rc<compose::Compose>,
}

impl Gui {
    pub(crate) fn open_mailto(self: &Rc<Self>, uri: &str) {
        let Some((to, subject, body)) = thurn_core::compose::parse_mailto(uri) else { return };
        let Some(account) = self.mail_account_for(self.list.selected().map(|r| r.folder_id)) else { return };
        let Ok(mut d) = thurn_core::compose::Draft::new(&self.cfg(), &account) else { return };
        let query = uri.split_once('?').map(|(_, q)| q).unwrap_or("");
        for kv in query.split('&') {
            if let Some((k, v)) = kv.split_once('=')
                && k.eq_ignore_ascii_case("cc")
            {
                d.cc = thurn_core::compose::parse_addrs(&v.replace("%40", "@").replace("%20", " "));
            }
        }
        d.to = thurn_core::compose::parse_addrs(&to);
        d.subject = subject;
        if !body.is_empty() {
            d.body = format!("{body}{}", d.body);
        }
        self.window.present();
        compose::Compose::open(self, d, None, None);
    }

    pub(super) fn show_sent_copies(self: &Rc<Self>, id: i64, anchor: &gtk::Widget) {
        use thurn_core::compose::SentAction;
        let copies = match self.store.sent_history(id) {
            Ok(rows) => rows.into_iter().filter(|(_, r)| self.account_of(r.folder_id)
                .is_some_and(|account| self.is_mail_account(&account))).collect::<Vec<_>>(),
            Err(e) => return self.set_status(&format!("Could not look up sent messages: {e}"), true),
        };
        let popover = gtk::Popover::new();
        // Return focus to this row when the picker closes so GTK keeps its scroll position.
        crate::dialogs::attach_popover(&popover, anchor, None);
        let choices = gtk::Box::new(gtk::Orientation::Vertical, 2);
        if copies.is_empty() {
            choices.append(&gtk::Label::new(Some("No matching sent copy is available.")));
        }
        for (action, row) in copies {
            let kind = match action { SentAction::Reply => "Reply", SentAction::Forward => "Forward" };
            let label = gtk::Label::builder().label(format!("{kind}  ·  {}  ·  {}", full_date(row.date), row.recipients))
                .xalign(0.0).max_width_chars(64).ellipsize(gtk::pango::EllipsizeMode::End).build();
            let choice = gtk::Button::builder().child(&label).tooltip_text(&row.subject).build();
            let (gui, pop) = (self.weak.clone(), popover.downgrade());
            choice.connect_clicked(move |_| {
                if let Some(pop) = pop.upgrade() { pop.popdown(); }
                if let Some(gui) = gui.upgrade() { msgwin::MessageWindow::open_related(&gui, row.clone()); }
            });
            choices.append(&choice);
        }
        popover.set_child(Some(&gtk::ScrolledWindow::builder().child(&choices).max_content_height(360)
            .propagate_natural_height(true).propagate_natural_width(true).build()));
        popover.popup();
    }
}

impl Gui {
    pub(super) fn scheduled_messages(self: &Rc<Self>) {
        let ids = match self.store.scheduled_messages() {
            Ok(ids) => ids,
            Err(e) => return self.set_status(&format!("Could not check scheduled messages. {e}"), true),
        };
        let window = gtk::Window::builder().title("Scheduled Messages").transient_for(&self.window)
            .default_width(560).default_height(320).destroy_with_parent(true).build();
        let rows = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(8)
            .margin_start(12).margin_end(12).margin_top(12).margin_bottom(12).build();
        for id in ids {
            let Ok(Some(row)) = self.store.row(id) else { continue };
            let Some(thurn_core::compose::DraftSchedule::Scheduled(at)) = row.draft_schedule else { continue };
            let Some(account) = self.account_of(row.folder_id) else { continue };
            let line = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            let text = format!("{} · {}\n{}", compose::fmt_when(at), self.account_label(&account), row.subject);
            line.append(&gtk::Label::builder().label(&text).tooltip_text(&text).xalign(0.0).hexpand(true)
                .ellipsize(gtk::pango::EllipsizeMode::End).build());
            let edit = gtk::Button::with_label("Pause and Edit");
            let (gui, dialog) = (self.weak.clone(), window.downgrade());
            edit.connect_clicked(move |_| {
                if let (Some(g), Some(d)) = (gui.upgrade(), dialog.upgrade()) {
                    d.close();
                    g.prepare_composition("scheduled", row.clone());
                }
            });
            line.append(&edit);
            rows.append(&line);
        }
        let note = if rows.first_child().is_none() { "No messages are scheduled on this device." }
            else { "Pausing cancels automatic delivery and keeps the draft. Use Send Later to reschedule." };
        rows.prepend(&gtk::Label::builder().label(note).wrap(true).xalign(0.0).build());
        window.set_child(Some(&gtk::ScrolledWindow::builder().child(&rows).hscrollbar_policy(gtk::PolicyType::Never).build()));
        window.present();
    }

    /// New message, reply or forward of the selected message, in a compose window.
    pub(super) fn start_compose(self: &Rc<Self>, mode: &str) {
        let pane = Pane {
            p: &self.preview,
            #[cfg(feature = "blitz")]
            html: &self.html,
            original: self.original.get(),
            conversation: false,
        };
        self.compose_for_row(mode, self.list.selected(), &pane);
    }

    pub(super) fn is_mail_account(&self, name: &str) -> bool {
        self.cfg().mail_accounts().any(|a| a.name == name)
    }

    pub(super) fn mail_account_for(&self, folder: Option<i64>) -> Option<String> {
        let account = folder.and_then(|id| self.account_of(id)).filter(|n| self.is_mail_account(n))
            .or_else(|| self.cfg().mail_accounts().next().map(|a| a.name.clone()));
        if account.is_none() { self.set_status("Add a sending account in Account Settings to send mail.", false); }
        account
    }

    pub(super) fn compose_for_row(self: &Rc<Self>, mode: &str, row: Option<Row>, pane: &Pane) {
        use thurn_core::compose::{Draft, ReplyKind};
        let Some(account) = self.mail_account_for(row.as_ref().map(|r| r.folder_id)) else { return };
        if mode == "compose" {
            match Draft::new(&self.cfg(), &account) {
                Ok(d) => {
                    compose::Compose::open(self, d, None, None);
                }
                Err(e) => self.set_status(&format!("{e:#}"), true),
            }
            return;
        }
        let Some(row) = row else {
            self.set_status("select a message first", false);
            return;
        };
        if mode == "forward" { return self.prepare_composition(mode, row); }
        let Some(raw) = self.store.load_body(row.id).ok().flatten() else {
            self.engine.send(&account, Cmd::FetchBody(row.id));
            self.set_status("the message is still downloading — try again in a moment", false);
            return;
        };
        let kind = match mode {
            "reply" => ReplyKind::Sender,
            "reply-all" => ReplyKind::All,
            "reply-list" => ReplyKind::List,
            _ => return,
        };
        let g = Rc::downgrade(self);
        let id = row.id;
        let folder_role = self.store.folder_special(row.folder_id).ok().flatten();
        Self::selected_text(pane, move |selection| {
            let Some(g) = g.upgrade() else { return };
            match Draft::reply_quoting(&g.cfg(), &account, folder_role.as_deref(), &raw, kind, selection.as_deref()) {
                Ok(mut d) => {
                    d.answers = Some(id);
                    compose::Compose::respond(&g, d, OriginalMessage { account, folder_role, raw }, Some(kind));
                }
                Err(e) => g.set_status(&format!("{e:#}"), true),
            }
        });
    }

    pub(super) fn forward_loaded(self: &Rc<Self>, row: Row, account: String, raw: Vec<u8>) {
        use thurn_core::compose::Draft;
        let folder_role = self.store.folder_special(row.folder_id).ok().flatten();
        let result = if folder_role.as_deref() == Some("sent") {
            Draft::forward_sent(&self.cfg(), &account, &raw, &self.paths)
                .map(|(d, links)| crate::sharing::forward(self, d, OriginalMessage { account, folder_role, raw }, links))
        } else {
            Draft::forward(&self.cfg(), &account, &raw)
                .map(|d| compose::Compose::respond(self, d, OriginalMessage { account, folder_role, raw }, None))
        };
        if let Err(e) = result { self.set_status(&format!("{e:#}"), true); }
    }

    /// Text selected in the message view (text or rendered HTML), if any.
    pub(super) fn selected_text(pane: &Pane, done: impl FnOnce(Option<String>) + 'static) {
        if pane.p.holding_content() {
            // A reply to the new selection mustn't quote the previous message.
            return done(None);
        }
        #[cfg(feature = "blitz")]
        if pane.p.stack.visible_child_name().as_deref() == Some("html") {
            return pane.html.selected_text(done);
        }
        let buf = pane.p.text.buffer();
        let sel = buf.selection_bounds().map(|(a, b)| buf.text(&a, &b, false).to_string()).filter(|s| !s.trim().is_empty());
        done(sel);
    }

    /// Send after a few seconds, so it can still be undone.
    pub(super) fn queue_send(&self, draft: thurn_core::compose::Draft, window: Rc<compose::Compose>) -> bool {
        if self.send_queue.pending.borrow().iter().any(|p| Rc::ptr_eq(&p.window, &window)) { return false; }
        let delay = self.cfg().compose.undo_delay();
        if delay.is_zero() {
            self.submit_pending(draft, window);
            return true;
        }
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.add_css_class("statusbar");
        let subject = if draft.subject.trim().is_empty() { "(No subject)" } else { &draft.subject };
        let who = draft.to.first().or(draft.cc.first()).or(draft.bcc.first());
        let mut description = subject.to_owned();
        if let Some(who) = who { description = format!("{} — {subject}", who.email); }
        let label = gtk::Label::builder().label(&description).xalign(0.).hexpand(true)
            .single_line_mode(true).ellipsize(gtk::pango::EllipsizeMode::End).build();
        label.set_tooltip_text(Some(&description));
        let countdown = gtk::Label::new(None);
        let cancel = gtk::Button::with_label("Undo Send");
        cancel.update_property(&[gtk::accessible::Property::Label(&format!("Undo Send for {description}"))]);
        let (gui, target) = (self.weak.clone(), row.downgrade());
        cancel.connect_clicked(move |_| {
            if let (Some(g), Some(row)) = (gui.upgrade(), target.upgrade()) { g.undo_pending(&row); }
        });
        row.append(&label);
        row.append(&countdown);
        let send = gtk::Button::with_label("Send Now");
        send.update_property(&[gtk::accessible::Property::Label(&format!("Send {description} now"))]);
        let (gui, target) = (self.weak.clone(), row.downgrade());
        send.connect_clicked(move |_| {
            if let (Some(g), Some(row)) = (gui.upgrade(), target.upgrade())
                && let Some(p) = g.take_pending(&row)
            {
                g.submit_pending(p.draft, p.window);
            }
        });
        row.append(&send);
        row.append(&cancel);
        self.undo.append(&row);
        self.send_queue.pending.borrow_mut().push(Pending { due: Instant::now() + delay, draft, window, row, countdown });
        self.undo.set_visible(true);
        if !self.window.is_visible() { self.window.present(); }
        self.wake_at(Instant::now() + Duration::from_secs(1));
        self.show_pending();
        true
    }

    fn show_pending(&self) {
        let now = Instant::now();
        let pending = self.send_queue.pending.borrow();
        for p in pending.iter() {
            let seconds = p.due.saturating_duration_since(now).as_millis().div_ceil(1000);
            p.countdown.set_text(&format!("Sending in {seconds} s"));
        }
        self.undo.set_visible(!pending.is_empty());
    }

    fn take_pending(&self, row: &gtk::Box) -> Option<Pending> {
        let mut queue = self.send_queue.pending.borrow_mut();
        let index = queue.iter().position(|p| p.row == *row)?;
        let p = queue.remove(index);
        drop(queue);
        self.undo.remove(row);
        self.show_pending();
        Some(p)
    }

    fn undo_pending(&self, row: &gtk::Box) {
        if let Some(p) = self.take_pending(row) { p.window.reopen(); }
    }

    fn submit_pending(&self, draft: thurn_core::compose::Draft, window: Rc<compose::Compose>) {
        self.set_status(&format!("sending from {}…", draft.from.email), false);
        window.submit(draft, thurn_core::send::ComposeAction::Send);
    }

    #[cfg(any(test, feature = "dev-shots"))]
    pub(super) fn undo_send(&self) {
        let row = self.undo.first_child().and_downcast::<gtk::Box>().unwrap();
        self.undo_pending(&row);
    }

    /// Submit only messages whose individual grace periods have elapsed.
    pub(super) fn flush_sends(&self, now: Instant) {
        let due: Vec<Pending> = {
            let mut p = self.send_queue.pending.borrow_mut();
            let (go, wait): (Vec<Pending>, Vec<Pending>) = p.drain(..).partition(|x| x.due <= now);
            *p = wait;
            go
        };
        for p in due {
            self.undo.remove(&p.row);
            self.submit_pending(p.draft, p.window);
        }
        self.show_pending();
    }
}

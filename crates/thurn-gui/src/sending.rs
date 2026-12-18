#[cfg(feature = "blitz")]
use crate::html_api::HtmlApi as _;
use super::*;

#[derive(Default)]
pub(super) struct SendQueue {
    /// Messages waiting to be sent, and the status bar's Undo button.
    pub(super) pending: RefCell<Vec<Pending>>,
    pub(super) composers: RefCell<Vec<Rc<compose::Compose>>>,
    pub(super) quit_after_compose: Cell<bool>,
}

/// Sending waits this long, with Undo in the status bar.
pub(super) const UNDO_SEND: Duration = Duration::from_secs(10);


pub(super) struct Pending {
    pub(super) due: Instant,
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
        let Some(raw) = self.store.load_body(row.id).ok().flatten() else {
            self.engine.send(&account, Cmd::FetchBody(row.id));
            self.set_status("the message is still downloading — try again in a moment", false);
            return;
        };
        if mode == "forward" && self.store.is_partial(row.id).unwrap_or(false) {
            self.engine.send(&account, Cmd::Complete(row.id));
            self.set_status("downloading the attachments first — try again in a moment", false);
            return;
        }
        let kind = match mode {
            "reply" => Some(ReplyKind::Sender),
            "reply-all" => Some(ReplyKind::All),
            "reply-list" => Some(ReplyKind::List),
            _ => None,
        };
        let g = Rc::downgrade(self);
        let id = row.id;
        let folder_role = self.store.folder_special(row.folder_id).ok().flatten();
        Self::selected_text(pane, move |selection| {
            let Some(g) = g.upgrade() else { return };
            let draft = match kind {
                Some(k) => Draft::reply_quoting(&g.cfg(), &account, folder_role.as_deref(), &raw, k, selection.as_deref()).map(|mut d| {
                    d.answers = Some(id);
                    d
                }),
                None => Draft::forward(&g.cfg(), &account, &raw),
            };
            match draft {
                Ok(d) => {
                    compose::Compose::open(&g, d, Some(OriginalMessage { account, folder_role, raw }), kind);
                }
                Err(e) => g.set_status(&format!("{e:#}"), true),
            }
        });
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
        self.send_queue.pending.borrow_mut().push(Pending { due: Instant::now() + UNDO_SEND, draft, window });
        self.wake_at(Instant::now() + Duration::from_secs(1));
        self.undo.set_visible(true);
        self.show_pending();
        true
    }

    pub(super) fn show_pending(&self) {
        let p = self.send_queue.pending.borrow();
        if let Some(next) = p.iter().map(|x| x.due).min() {
            let secs = next.saturating_duration_since(Instant::now()).as_secs() + 1;
            let n = p.len();
            self.set_status(&format!("Sending {} in {secs} s", if n == 1 { "your message".to_string() } else { format!("{n} messages") }), false);
        }
    }

    /// Undo restores the newest pending message to its composer.
    pub(super) fn undo_send(self: &Rc<Self>) {
        let Some(p) = self.send_queue.pending.borrow_mut().pop() else { return };
        self.undo.set_visible(!self.send_queue.pending.borrow().is_empty());
        self.set_status("not sent — the message is open again", false);
        p.window.reopen();
    }

    /// Hand due messages (or all, when quitting) to the engine.
    pub(super) fn flush_sends(&self, all: bool) {
        let now = Instant::now();
        let due: Vec<Pending> = {
            let mut p = self.send_queue.pending.borrow_mut();
            let (go, wait): (Vec<Pending>, Vec<Pending>) = p.drain(..).partition(|x| all || x.due <= now);
            *p = wait;
            go
        };
        for p in due {
            self.set_status(&format!("sending from {}…", p.draft.from.email), false);
            p.window.submit(p.draft, thurn_core::send::ComposeAction::Send);
        }
        if self.send_queue.pending.borrow().is_empty() {
            self.undo.set_visible(false);
        } else {
            self.show_pending();
        }
    }
}

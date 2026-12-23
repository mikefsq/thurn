#[cfg(feature = "blitz")]
use crate::html_api::HtmlApi as _;
use super::*;

#[derive(Default)]
pub(super) struct SendQueue {
    /// The Undo bar: send ID, its row and its countdown.
    rows: RefCell<Vec<(u64, gtk::Box, gtk::Label)>>,
    pub(super) composers: RefCell<Vec<Rc<compose::Compose>>>,
}

impl Gui {
    pub(crate) fn open_mailto(self: &Rc<Self>, uri: &str) {
        let Some(d) = self.mailto_draft(uri, self.list.selected().map(|r| r.folder_id)) else { return };
        self.window.present();
        compose::Compose::open(self, d, None, None);
    }

    pub(super) fn show_sent_copies(self: &Rc<Self>, id: i64, anchor: &gtk::Widget) {
        use thurn_mail::compose::SentAction;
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
            let Some(thurn_mail::compose::DraftSchedule::Scheduled(at)) = row.draft_schedule else { continue };
            let Some(account) = self.account_of(row.folder_id) else { continue };
            let line = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            let text = format!("{} · {}\n{}", thurn_app::outgoing::fmt_when(at), self.account_label(&account), row.subject);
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

    pub(super) fn compose_for_row(self: &Rc<Self>, mode: &str, row: Option<Row>, pane: &Pane) {
        use thurn_mail::compose::{Draft, ReplyKind};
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
        use thurn_mail::compose::Draft;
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

    /// Show one row for each waiting message.
    pub(super) fn show_sends(&self) {
        let now = Instant::now();
        let pending = self.outbox.pending.borrow();
        let mut rows = self.send_queue.rows.borrow_mut();
        rows.retain(|(id, row, _)| {
            let keep = pending.iter().any(|p| p.id == *id);
            if !keep { self.undo.remove(row); }
            keep
        });
        let added = pending.len() > rows.len();
        for p in pending.iter() {
            let countdown = match rows.iter().find(|(id, ..)| *id == p.id) {
                Some((_, _, countdown)) => countdown.clone(),
                None => {
                    let (row, countdown) = self.send_row(p);
                    self.undo.append(&row);
                    rows.push((p.id, row, countdown.clone()));
                    countdown
                }
            };
            countdown.set_text(&p.countdown(now));
        }
        self.undo.set_visible(!pending.is_empty());
        drop((pending, rows));
        if added && !self.window.is_visible() { self.window.present(); }
    }

    fn send_row(&self, p: &thurn_app::outgoing::Pending) -> (gtk::Box, gtk::Label) {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.add_css_class("statusbar");
        let description = p.describe();
        let label = gtk::Label::builder().label(&description).xalign(0.).hexpand(true)
            .single_line_mode(true).ellipsize(gtk::pango::EllipsizeMode::End).build();
        label.set_tooltip_text(Some(&description));
        let countdown = gtk::Label::new(None);
        row.append(&label);
        row.append(&countdown);
        for (text, name, action) in [
            ("Send Now", format!("Send {description} now"), App::send_now as fn(&App, u64)),
            ("Undo Send", format!("Undo Send for {description}"), App::undo_send),
        ] {
            let button = gtk::Button::with_label(text);
            button.update_property(&[gtk::accessible::Property::Label(&name)]);
            let (gui, id) = (self.weak.clone(), p.id);
            button.connect_clicked(move |_| if let Some(g) = gui.upgrade() { action(&g.app, id); });
            row.append(&button);
        }
        (row, countdown)
    }

    #[cfg(any(test, feature = "dev-shots"))]
    pub(super) fn undo_first_send(&self) {
        let id = self.outbox.pending.borrow()[0].id;
        self.undo_send(id);
    }
}

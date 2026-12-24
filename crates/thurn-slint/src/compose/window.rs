//! One composer window: headers, sender, security and closing.
use super::{Response, recovery::Autosave};
use crate::{Gui, addresses::strings, rich_editor::RichEditor, ui::compose as area, windows::Frame};
use slint::ComponentHandle;
use std::{cell::{Cell, RefCell}, collections::HashSet, path::PathBuf, rc::{Rc, Weak}};
use thurn_app::{jobs, profile, outgoing::{fmt_when, start_rich}, runtime};
use thurn_mail::{compose::{Addr, Draft, OriginalMessage, Priority, ReplyKind, parse_addrs, sender_identities, signature_block}, crypto::{self, EncryptPolicy, Protocol}};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SendState { Editing, Preparing, Confirming, Unlocking, Queued, Submitting }

pub struct Compose {
    pub(super) gui: Weak<Gui>,
    pub(super) ui: area::ComposeWindow,
    pub(super) frame: Rc<Frame>,
    pub(super) editor: Rc<RichEditor>,
    pub(super) draft: RefCell<Draft>,
    original: Option<OriginalMessage>,
    pub(super) kind: Cell<Option<ReplyKind>>,
    /// Sending accounts and addresses in From order. One more entry takes a typed address.
    pub(super) identities: Vec<(String, Addr)>,
    personal_keys: RefCell<HashSet<String>>,
    pub(super) storage_override: RefCell<Option<String>>,
    /// IDs behind the storage menu.
    pub(super) storages: RefCell<Vec<String>>,
    pristine: RefCell<String>,
    pub(super) recovery: Autosave,
    pub(super) state: Cell<SendState>,
    /// Pasted files on their way to the attachment list.
    pub(super) arriving: RefCell<Vec<PathBuf>>,
    active: Cell<bool>,
    /// Last field, so the window has freed its text by then.
    _released: Released,
}

struct Released(Weak<Gui>);

impl Drop for Released {
    fn drop(&mut self) { if let Some(g) = self.0.upgrade() { g.engine.composer_closed(); } }
}

pub(super) fn list(addresses: &[Addr]) -> String {
    addresses.iter().map(Addr::to_string).collect::<Vec<_>>().join(", ")
}

impl Compose {
    pub fn open(gui: &Gui, draft: Draft, response: Option<Response>, kind: Option<ReplyKind>) -> Option<Rc<Self>> {
        let total = profile::Timer::start();
        let ui = match profile::timed("compose_window_construct", area::ComposeWindow::new) {
            Ok(ui) => ui,
            Err(e) => { log::error!("cannot open composer: {e}"); return None; }
        };
        let (original, source) = response.map_or((None, None), |r| (Some(r.original), r.quote));
        let identities = sender_identities(&gui.cfg(), &draft);
        let c = Rc::new(Self {
            gui: gui.weak(),
            frame: gui.adopt(&ui, None, false),
            editor: profile::timed("compose_editor_construct", || RichEditor::new(ui.as_weak())),
            ui, original, identities,
            kind: Cell::new(kind),
            personal_keys: RefCell::default(),
            storage_override: RefCell::default(),
            storages: RefCell::default(),
            pristine: RefCell::default(),
            recovery: Autosave::default(),
            state: Cell::new(SendState::Editing),
            arriving: RefCell::default(),
            active: Cell::default(),
            _released: Released(gui.weak()),
            draft: RefCell::new(draft),
        });
        crate::addresses!(crate::ui::compose, gui, &c.ui);
        c.show_headers(gui);
        profile::timed("compose_load_body", || c.load_body(gui, source));
        c.richen_signature();
        c.load_security();
        c.editor.place_shares(&mut c.draft.borrow_mut().shared);
        c.show_files();
        c.connect();
        c.update_title();
        c.update_toggle();
        c.update_schedule();
        if let Some(at) = c.draft.borrow().send_at { c.say(&format!("Scheduled for {}", fmt_when(at)), false); }
        c.pristine.replace(c.snapshot());
        gui.compose.composers.borrow_mut().push(c.clone());
        profile::timed("compose_window_show", || c.frame.present());
        total.record("compose_open", 1);
        crate::latency::ready(crate::latency::Kind::Reply);
        if kind.is_some() {
            profile::timed("compose_focus_editor", || c.editor.focus());
            profile::timed("compose_place_cursor", || c.place_reply_cursor());
        } else {
            c.ui.invoke_focus_to();
        }
        profile::timed("compose_start_autosave", || c.start_autosave());
        total.record("compose_open_complete", 1);
        let weak = Rc::downgrade(&c);
        runtime::spawn(async move {
            let keys = jobs::work("personal-keys", crypto::personal_key_addresses).await;
            if let (Some(c), Ok(keys)) = (weak.upgrade(), keys) {
                c.personal_keys.replace(keys);
                c.update_security_row();
            }
        });
        Some(c)
    }

    fn show_headers(&self, gui: &Gui) {
        let (ui, d) = (&self.ui, self.draft.borrow());
        ui.set_senders(strings(self.identities.iter().map(|(account, a)| format!("{a}   ({})", gui.account_label(account)))
            .chain(["Other address…".to_owned()])));
        ui.set_sender(self.identity_index(&d) as i32);
        ui.set_to(list(&d.to).into());
        ui.set_cc(list(&d.cc).into());
        ui.set_bcc(list(&d.bcc).into());
        ui.set_reply_to(list(&d.reply_to).into());
        ui.set_subject(d.subject.as_str().into());
        ui.set_priority(match d.priority { Priority::Normal => 0, Priority::High => 1, Priority::Low => 2 });
        let saved = gui.state.borrow().compose_headers.clone();
        let shown = |name: &str, filled: bool| filled || saved.iter().any(|h| h == name);
        ui.set_show_cc(shown("Cc", !d.cc.is_empty()));
        ui.set_show_bcc(shown("Bcc", !d.bcc.is_empty()));
        ui.set_show_reply_to(shown("Reply-To", !d.reply_to.is_empty()));
        ui.set_show_priority(shown("Priority", d.priority != Priority::Normal));
        ui.set_format(start_rich(&gui.cfg().compose, &d).into());
    }

    fn identity_index(&self, d: &Draft) -> usize {
        self.identities.iter().position(|(account, a)| *account == d.account && a.email.eq_ignore_ascii_case(&d.from.email)).unwrap_or(0)
    }

    fn connect(self: &Rc<Self>) {
        /// Call a method while the composer lives.
        macro_rules! on {
            ($($event:ident($($arg:ident),*) => $call:expr;)+) => { $(
                let weak = Rc::downgrade(self);
                self.ui.$event(move |$($arg),*| if let Some(c) = weak.upgrade() { $call(&c, $($arg),*); });
            )+ };
        }
        on! {
            on_send() => Self::send;
            on_send_later() => Self::send_later;
            on_save() => Self::save_draft;
            on_save_template() => Self::save_template;
            on_attach() => Self::attach;
            on_switch_audience() => Self::toggle_reply_all;
            on_format_picked() => Self::format_picked;
            on_sender_picked() => Self::sender_picked;
            on_from_edited() => Self::apply_sender_security;
            on_security_picked() => Self::security_picked;
            on_recipients_edited() => Self::update_audience;
            on_touched() => |c: &Rc<Self>| c.recovery.changed.set(true);
            on_share_local() => Self::share_local;
            on_share_stored() => Self::share_stored;
            on_set_up_sharing() => |c: &Rc<Self>| if let Some(g) = c.gui.upgrade() { g.file_sharing(&c.account()); };
            on_use_storage(i) => Self::use_storage;
            on_share_file(i) => Self::share_file;
            on_unshare_file(i) => Self::unshare_file;
            on_renew_file(i, on) => Self::renew_file;
            on_remove_file(i) => Self::remove_file;
        }
        let gui = self.gui.clone();
        self.ui.on_header_toggled(move |name, on| {
            let Some(g) = gui.upgrade() else { return };
            {
                let headers = &mut g.state.borrow_mut().compose_headers;
                headers.retain(|h| h != name.as_str());
                if on { headers.push(name.into()); }
            }
            g.save_state();
        });
        let weak = Rc::downgrade(self);
        self.frame.may_close.replace(Some(Rc::new(move || weak.upgrade().is_none_or(|c| c.may_close()))));
        self.connect_window();
    }

    /// Slint has no event for files from other programs, nor for focus of a window.
    fn connect_window(self: &Rc<Self>) {
        use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent};
        let weak = Rc::downgrade(self);
        let dropped: Rc<RefCell<Vec<PathBuf>>> = Rc::default();
        self.ui.window().on_winit_window_event(move |_, event| {
            let Some(c) = weak.upgrade() else { return EventResult::Propagate };
            c.frame.activation_event(event);
            match event {
                WindowEvent::RedrawRequested => crate::latency::redraw(crate::latency::Kind::Reply),
                WindowEvent::Focused(on) => {
                    c.active.set(*on);
                    if *on && !c.busy() { c.show_files(); }
                    if *on { c.frame.focus_gained(); }
                }
                // One event per file. Handle the whole drop at once.
                WindowEvent::DroppedFile(path) => {
                    dropped.borrow_mut().push(path.clone());
                    if dropped.borrow().len() == 1 {
                        let (weak, dropped) = (weak.clone(), dropped.clone());
                        runtime::spawn(async move {
                            runtime::sleep(std::time::Duration::from_millis(50)).await;
                            let paths = dropped.take();
                            if let Some(c) = weak.upgrade() { c.drop_files(paths); }
                        });
                    }
                }
                _ => {}
            }
            EventResult::Propagate
        });
    }

    pub fn is_front(&self) -> bool { self.active.get() && self.ui.window().is_visible() }

    pub fn say(&self, text: &str, error: bool) {
        self.ui.set_status(text.into());
        self.ui.set_status_error(error);
    }

    pub(super) fn set_state(&self, state: SendState) {
        self.state.set(state);
        self.ui.set_busy(self.busy());
    }

    pub fn busy(&self) -> bool { matches!(self.state.get(), SendState::Preparing | SendState::Unlocking | SendState::Submitting) }

    pub(super) fn account(&self) -> String { self.draft.borrow().account.clone() }

    pub(super) fn account_label(&self) -> String {
        let account = self.account();
        self.gui.upgrade().map_or(account.clone(), |g| g.account_label(&account))
    }

    pub fn update_title(&self) {
        let title = match (self.kind.get(), &self.original) {
            (Some(ReplyKind::All), _) => "Reply All",
            (Some(ReplyKind::List), _) => "Reply to List",
            (Some(ReplyKind::Sender), _) => "Reply",
            (None, Some(_)) => "Forward",
            (None, None) if self.draft.borrow().replaces.is_some() => "Edit Draft",
            (None, None) => "New Message",
        };
        self.ui.set_heading(format!("{title} — {} — thurn", self.account_label()).into());
    }

    // ---- closing

    fn may_close(self: &Rc<Self>) -> bool {
        if self.state.get() != SendState::Editing {
            if self.state.get() == SendState::Unlocking {
                self.say("Waiting for GnuPG. Cancel in the passphrase window to keep editing.", false);
            }
            return false;
        }
        if self.pristine.borrow().is_empty() || !self.modified() {
            self.forget();
            return true;
        }
        let Some(g) = self.gui.upgrade() else { return true };
        self.set_state(SendState::Confirming);
        let c = self.clone();
        runtime::spawn(async move {
            let detail = format!("Save your changes to Drafts in {} or discard them.", c.account_label());
            let answer = g.choose(Some(&c.frame), "Discard this message?", &detail, &["Keep Writing", "Save Draft", "Discard"], None).await;
            c.set_state(SendState::Editing);
            match answer {
                1 => c.save_draft(),
                2 => { c.done(); crate::system::resume_exit(&g); }
                _ => c.edit_again(),
            }
        });
        false
    }

    /// Close without a question.
    pub(super) fn done(&self) {
        self.forget();
        self.frame.close();
    }

    fn forget(&self) {
        self.clear_recovery();
        if let Some(g) = self.gui.upgrade() {
            let mut composers = g.compose.composers.borrow_mut();
            let mine = composers.iter().position(|c| std::ptr::eq(&**c, self)).map(|i| composers.swap_remove(i));
            drop((composers, mine));
        }
    }

    /// Unlock the window after a question, a failure or Undo Send. A waiting Quit is off.
    pub(super) fn edit_again(&self) {
        self.set_state(SendState::Editing);
        self.frame.present();
        if let Some(g) = self.gui.upgrade() { crate::system::cancel_exit(&g); }
    }

    // ---- draft

    pub(super) fn fields(&self) -> [String; 4] {
        [self.ui.get_to(), self.ui.get_cc(), self.ui.get_bcc(), self.ui.get_reply_to()].map(Into::into)
    }

    /// Unfinished addresses do not survive in the draft itself.
    pub(super) fn set_fields(&self, [to, cc, bcc, reply_to]: [String; 4]) {
        self.ui.set_to(to.into());
        self.ui.set_show_cc(self.ui.get_show_cc() || !cc.is_empty());
        self.ui.set_cc(cc.into());
        self.ui.set_show_bcc(self.ui.get_show_bcc() || !bcc.is_empty());
        self.ui.set_bcc(bcc.into());
        self.ui.set_show_reply_to(self.ui.get_show_reply_to() || !reply_to.is_empty());
        self.ui.set_reply_to(reply_to.into());
    }

    fn snapshot(&self) -> String {
        let d = self.collect();
        format!("{:?}", (d.from, self.fields(), self.ui.get_subject(), d.body, d.security, d.html, d.attachments, d.shared,
            (d.unresolved, d.send_at, d.priority, d.carried.iter().map(|a| &a.name).collect::<Vec<_>>())))
    }

    pub(super) fn modified(&self) -> bool { self.snapshot() != *self.pristine.borrow() }

    /// A recovered message counts as edited.
    pub(super) fn mark_modified(&self) { self.pristine.replace("recovered".into()); }

    pub(super) fn collect(&self) -> Draft {
        let mut d = self.draft.borrow().clone();
        [d.to, d.cc, d.bcc, d.reply_to] = self.fields().map(|f| parse_addrs(&f));
        d.subject = self.ui.get_subject().trim().to_owned();
        d.priority = match self.ui.get_priority() { 1 => Priority::High, 2 => Priority::Low, _ => Priority::Normal };
        d.from = self.sender();
        self.collect_body(&mut d);
        let recipients = d.recipients();
        crypto::resolve(&mut d.security, &recipients);
        d
    }

    // ---- sender and security

    fn sender(&self) -> Addr {
        if self.ui.get_other_sender() && let Some(addr) = parse_addrs(&self.ui.get_from_other()).into_iter().next() { return addr; }
        self.draft.borrow().from.clone()
    }

    fn sender_picked(self: &Rc<Self>) {
        let index = self.ui.get_sender();
        let account = self.identities.get(index as usize).map(|(a, _)| a.clone());
        if let Some(account) = account.filter(|a| *a != self.draft.borrow().account) {
            if !self.draft.borrow().shared.is_empty() {
                let old = {
                    let d = self.draft.borrow();
                    self.identities.iter().position(|(a, f)| *a == d.account && f.email.eq_ignore_ascii_case(&d.from.email)).unwrap_or(self.identities.len())
                };
                self.ui.set_sender(old as i32);
                return self.change_storage(&account, None, Some(index));
            }
            self.storage_override.take();
        }
        self.apply_sender();
        self.show_files();
    }

    pub(super) fn apply_sender(self: &Rc<Self>) {
        let Some((account, addr)) = self.identities.get(self.ui.get_sender() as usize).cloned() else {
            if self.ui.get_from_other().is_empty() {
                let from = self.draft.borrow().from.to_string();
                self.ui.set_from_other(from.into());
            }
            return self.apply_sender_security();
        };
        let Some(g) = self.gui.upgrade() else { return };
        let (old, below) = {
            let d = self.draft.borrow();
            (signature_block(&g.cfg(), &d.account, &d.from.email), d.reply_line != 0)
        };
        let new = signature_block(&g.cfg(), &account, &addr.email);
        if old != new { self.editor.swap_signature(&old, &new, below); }
        {
            let mut d = self.draft.borrow_mut();
            d.account = account;
            d.from = addr;
        }
        self.update_title();
        self.richen_signature();
        self.apply_sender_security();
    }

    fn load_security(&self) {
        let s = self.draft.borrow().security.clone();
        self.ui.set_security(match (s.sign, s.encrypt, s.auto) {
            (_, _, true) => 3,
            (true, true, _) => 2,
            (true, false, _) => 1,
            (false, true, _) => 4,
            _ => 0,
        });
        self.ui.set_protocol((s.protocol == Protocol::Smime).into());
        self.update_security_row();
    }

    /// Hidden until this sender has a key or a policy.
    fn update_security_row(&self) {
        let Some(g) = self.gui.upgrade() else { return };
        let (addr, d, cfg) = (self.sender(), self.draft.borrow(), g.cfg());
        let configured = cfg.account(&d.account).ok().and_then(|a| a.identity(&addr.email))
            .is_some_and(|i| i.sign || i.encrypt != EncryptPolicy::Never || i.pgp_key.is_some() || i.smime_key.is_some());
        self.ui.set_show_security(configured || d.security.sign || d.security.encrypt || d.security.auto
            || self.personal_keys.borrow().contains(&addr.email.to_ascii_lowercase()));
    }

    fn apply_sender_security(self: &Rc<Self>) {
        let Some(g) = self.gui.upgrade() else { return };
        let addr = self.sender();
        self.draft.borrow_mut().apply_sender_security(&g.cfg(), &addr.email);
        self.load_security();
    }

    fn security_picked(self: &Rc<Self>) {
        let Some(g) = self.gui.upgrade() else { return };
        let (addr, cfg) = (self.sender(), g.cfg());
        {
            let mut d = self.draft.borrow_mut();
            let id = cfg.account(&d.account).ok().and_then(|a| a.identity(&addr.email));
            d.message_security = true;
            let s = &mut d.security;
            s.protocol = if self.ui.get_protocol() == 1 { Protocol::Smime } else { Protocol::Pgp };
            s.key = id.and_then(|i| i.key_for(s.protocol));
            (s.sign, s.encrypt, s.auto) = match self.ui.get_security() {
                1 => (true, false, false),
                2 => (true, true, false),
                3 => (s.sign, false, true),
                4 => (false, true, false),
                _ => (false, false, false),
            };
        }
        self.update_security_row();
    }

    // ---- recipients

    fn recipients_edited(&self) -> bool {
        let d = self.draft.borrow();
        self.ui.get_to() != list(&d.to) || self.ui.get_cc() != list(&d.cc)
    }

    fn update_audience(self: &Rc<Self>) {
        let Some(kind) = self.kind.get() else { return };
        let edited = self.recipients_edited() || !self.ui.get_bcc().is_empty();
        let [to, cc, bcc, _] = self.fields();
        let addresses: Vec<_> = [to, cc, bcc].iter().flat_map(|f| parse_addrs(f)).map(|a| a.email).collect();
        let scope = if edited { "Recipients changed" } else { "Reply All" };
        self.ui.set_audience(if edited || kind == ReplyKind::All {
            format!("{scope} · {}", thurn_app::people::counted(addresses.len(), "recipient"))
        } else { String::new() }.into());
        self.ui.set_audience_tip(addresses.join("\n").into());
    }

    /// The arrows are an icon. Font fallback has no glyph for them.
    fn update_toggle(self: &Rc<Self>) {
        self.update_audience();
        self.ui.set_toggle_text(match self.kind.get() {
            None => "",
            Some(ReplyKind::All) => "Reply to Sender Only",
            Some(_) => "Reply All",
        }.into());
    }

    fn toggle_reply_all(self: &Rc<Self>) {
        if !self.recipients_edited() { return self.switch_audience(); }
        let (Some(g), weak) = (self.gui.upgrade(), Rc::downgrade(self)) else { return };
        g.confirm_in(Some(&self.frame), "Replace the edited recipients?", "Switching reply mode replaces To and Cc. Bcc stays unchanged.",
            "Replace Recipients", move || if let Some(c) = weak.upgrade() { c.switch_audience(); });
    }

    fn switch_audience(self: &Rc<Self>) {
        let (Some(kind), Some(original), Some(g)) = (self.kind.get(), &self.original, self.gui.upgrade()) else { return };
        let other = if kind == ReplyKind::All { ReplyKind::Sender } else { ReplyKind::All };
        match Draft::reply(&g.cfg(), &original.account, original.folder_role.as_deref(), &original.raw, other) {
            Ok(d) => {
                self.ui.set_to(list(&d.to).into());
                self.ui.set_cc(list(&d.cc).into());
                if !d.cc.is_empty() { self.ui.set_show_cc(true); }
                {
                    let mut draft = self.draft.borrow_mut();
                    draft.to = d.to;
                    draft.cc = d.cc;
                }
                self.kind.set(Some(other));
                self.update_toggle();
                self.update_title();
            }
            Err(e) => self.say(&format!("{e:#}"), true),
        }
    }
}

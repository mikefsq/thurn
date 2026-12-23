use super::*;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum ReplyMode {
    Reply,
    All,
    Forward,
}

/// A send or save still running after Esc.
pub(super) struct Detached {
    pub(super) rx: std::sync::mpsc::Receiver<Result<String, String>>,
    /// Its composition ([`thurn_core::compose::Draft::compose_id`]): not
    /// submitted again until this finishes.
    pub(super) compose_id: String,
    /// Keep the hidden send editor until the engine confirms submission. Saves can finish while
    /// the editor stays visible.
    pub(super) editor: Option<crate::compose_tui::ComposeView>,
}

impl App {
    pub(super) fn poll_compose(&mut self) {
        let mut i = 0;
        while i < self.detached.len() {
            let result = match self.detached[i].rx.try_recv() {
                Ok(r) => r,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Err("The mail engine stopped before confirming the send or save; check Drafts and Sent.".into()),
                Err(_) => {
                    i += 1;
                    continue;
                }
            };
            let done = self.detached.remove(i);
            self.quit_armed = false;
            match (result, done.editor) {
                (Ok(message), _) => (self.status, self.error) = (message, false),
                // Not confirmed: the editor comes back with the text.
                (Err(error), Some(editor)) => {
                    (self.status, self.error) = (format!("{error} (the message is back in its editor)"), true);
                    self.reopen.push((editor, error));
                }
                (Err(error), None) => (self.status, self.error) = (error, true),
            }
        }
        if self.composer.is_none()
            && self.compose_result.is_none()
            && let Some((mut editor, error)) = self.reopen.pop()
        {
            editor.say(error, true);
            self.composer = Some(editor);
        }
        if let Some(rx) = &self.compose_result {
            let result = match rx.try_recv() {
                Ok(r) => Some(r),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err("The mail engine stopped before confirming the operation.".into())),
                Err(_) => None,
            };
            if let Some(result) = result {
                self.compose_result = None;
                self.compose_action = None;
                match result {
                    Ok(message) => {
                        self.composer = None;
                        self.status = message;
                    }
                    Err(error) => {
                        if let Some(c) = &mut self.composer { c.say(error, true); }
                    }
                }
            }
        }
    }
}
impl App {
    /// A new message to someone from the Contacts screen (which stays
    /// open underneath and comes back when the message is sent or closed).
    pub(super) fn write_to(&mut self, to: thurn_core::compose::Addr) -> Result<()> {
        let Some(account) = self.cfg.mail_accounts().next().map(|a| a.name.clone()) else {
            self.status = "Add a mail account to compose a message.".into();
            return Ok(());
        };
        let mut d = thurn_core::compose::Draft::new(&self.cfg, &account)?;
        d.to = vec![to];
        let contacts = self.contacts.clone();
        self.composer = Some(crate::compose_tui::ComposeView::new(&self.cfg, d, None, None, contacts));
        Ok(())
    }

    pub(super) fn start_compose(&mut self, mode: Option<ReplyMode>) -> Result<()> {
        use thurn_core::compose::{Draft, OriginalMessage, ReplyKind};
        let row = self.cur().cloned();
        let Some(account) = row.as_ref().and_then(|r| self.account_of(r.folder_id)).or_else(|| self.cfg.mail_accounts().next().map(|a| a.name.clone())) else {
            self.status = "Add a mail account to compose a message.".into();
            return Ok(());
        };
        let Some(mode) = mode else {
            let contacts = self.contacts.clone();
            self.composer = Some(crate::compose_tui::ComposeView::new(&self.cfg, Draft::new(&self.cfg, &account)?, None, None, contacts));
            return Ok(());
        };
        let Some(row) = row else { return Ok(()) };
        let Some(raw) = self.store.load_body(row.id)? else {
            self.engine.send(&account, Cmd::FetchBody(row.id));
            self.status = "message is still downloading — try again in a moment".into();
            return Ok(());
        };
        if thurn_core::crypto::open_quiet(&raw).report.locked {
            self.status = "decrypt it first: D (asks for your passphrase)".into();
            return Ok(());
        }
        if mode == ReplyMode::Forward && self.store.is_partial(row.id)? {
            self.engine.send(&account, Cmd::Complete(row.id));
            self.status = "downloading the attachments first — press f again in a moment".into();
            return Ok(());
        }
        let folder_role = self.store.folder_special(row.folder_id)?;
        let draft = match mode {
            ReplyMode::Forward if folder_role.as_deref() == Some("sent") => {
                let (d, links) = Draft::forward_sent(&self.cfg, &account, &raw, &self.paths)?;
                if !links.is_empty() {
                    let (tx, rx) = mpsc::channel();
                    let (paths, mail) = (self.paths.clone(), d.account.clone());
                    std::thread::spawn(move || {
                        let result = thurn_core::send::block_on(thurn_core::sharing::prepare_forward(&paths, &mail, links));
                        let _ = tx.send(result);
                    });
                    self.overlay = Some(Overlay::SharedForward(Box::new(overlay::SharedForward {
                        draft: d, original: OriginalMessage { account, folder_role, raw }, rx, result: None,
                    })));
                    return Ok(());
                }
                Ok(d)
            }
            ReplyMode::Forward => Draft::forward(&self.cfg, &account, &raw),
            ReplyMode::Reply | ReplyMode::All => {
                let kind = if mode == ReplyMode::All { ReplyKind::All } else { ReplyKind::Sender };
                Draft::reply(&self.cfg, &account, folder_role.as_deref(), &raw, kind).map(|mut d| {
                    d.answers = Some(row.id);
                    d
                })
            }
        };
        let kind = match mode {
            ReplyMode::Reply => Some(ReplyKind::Sender),
            ReplyMode::All => Some(ReplyKind::All),
            ReplyMode::Forward => None,
        };
        match draft {
            Ok(d) => {
                let contacts = self.contacts.clone();
                self.composer = Some(crate::compose_tui::ComposeView::new(&self.cfg, d, Some(OriginalMessage { account, folder_role, raw }), kind, contacts));
            }
            Err(e) => (self.status, self.error) = (format!("{e:#}"), true),
        }
        Ok(())
    }

    pub(super) fn compose_outcome(&mut self, o: crate::compose_tui::Outcome) {
        use crate::compose_tui::Outcome;
        match o {
            Outcome::Nothing => {}
            Outcome::External => self.external_edit = true,
            Outcome::Cancel => {
                self.composer = None;
                self.status = "discarded".into();
            }
            Outcome::Postpone(d) => {
                self.submit_compose(*d, thurn_core::send::ComposeAction::Save);
            }
            Outcome::Send(d) => {
                let warned = std::mem::take(&mut self.attach_warned);
                if let Err(e) = d.check() {
                    if let Some(c) = &mut self.composer {
                        c.say(format!("cannot send: {e:#}"), true);
                    }
                } else if !warned && let Some(w) = d.forgotten_attachment() {
                    self.attach_warned = true;
                    if let Some(c) = &mut self.composer {
                        c.say(format!("it says “{w}” but nothing is attached — Send again to send anyway"), true);
                    }
                } else {
                    match thurn_core::send::unconfirmed_id(&self.paths, &d) {
                        Ok(None) => self.send_reviewed(*d),
                        Ok(Some(_)) => {
                            if let Some(c) = &mut self.composer { c.review_resend(); }
                        }
                        Err(e) => {
                            if let Some(c) = &mut self.composer {
                                c.say(format!("cannot check the previous delivery attempt: {e:#}"), true);
                            }
                        }
                    }
                }
            }
            Outcome::Resend(d) => self.send_reviewed(*d),
        }
    }

    fn send_reviewed(&mut self, d: thurn_core::compose::Draft) {
        if d.send_at.is_some() {
            self.submit_compose(d, thurn_core::send::ComposeAction::Schedule);
        } else if thurn_core::crypto::needs_unlock(&d.security, &d.from.email) {
            self.send_after_unlock = Some(d);  // Release the terminal before prompting for a passphrase.
        } else {
            self.send_now(d);
        }
    }

    pub(super) fn send_now(&mut self, d: thurn_core::compose::Draft) {
        self.submit_compose(d, thurn_core::send::ComposeAction::Send);
    }

    pub(super) fn submit_compose(&mut self, draft: thurn_core::compose::Draft, action: thurn_core::send::ComposeAction) {
        if self.detached.iter().any(|d| d.compose_id == draft.compose_id) {
            if let Some(c) = &mut self.composer {
                c.say("This message is still being saved. Try again when that finishes (see the status line).", true);
            }
            return;
        }
        if let Some(c) = &mut self.composer { c.say("Working… (Esc stops waiting)", false); }
        self.compose_id = draft.compose_id.clone();
        self.compose_action = Some(action);
        self.compose_result = Some(self.engine.compose(draft, action));
    }

    /// Escape releases the TUI while the engine finishes. Hide a pending send to prevent
    /// duplicate submission and reopen it on failure. A pending save keeps the editor visible and
    /// serializes later saves.
    pub(super) fn stop_waiting(&mut self) {
        use thurn_core::send::ComposeAction;
        let Some(rx) = self.compose_result.take() else { return };
        let compose_id = std::mem::take(&mut self.compose_id);
        let editor = match self.compose_action.take() {
            Some(ComposeAction::Save) => {
                if let Some(c) = &mut self.composer {
                    c.say("Stopped waiting for the save; the mail engine still finishes it (the result shows in the status line).", true);
                }
                None
            }
            _ => {
                (self.status, self.error) = ("Stopped waiting; the mail engine still finishes the send. If it fails, the message reopens in its editor.".into(), false);
                self.composer.take()
            }
        };
        self.detached.push(Detached { rx, compose_id, editor });
    }
}

#[cfg(test)]
fn composing(dir: &std::path::Path) -> Result<App> {
    let mut app = mailbox(dir)?;
    app.cfg = toml::from_str(
        r#"
        [[account]]
        name = "a"
        identity = [{address="me@example.org"}]
        imap = {host="unused.invalid", user="u"}
        auth = {method="password"}
        [[account]]
        name = "b"
        identity = [{address="me@example.org"}, {address="other@example.org"}]
        imap = {host="unused.invalid", user="u"}
        auth = {method="password"}
        "#,
    )?;
    Ok(app)
}

#[test]
fn unconfirmed_delivery_is_reviewed_before_another_copy() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut app = composing(dir.path())?;
    let mut d = thurn_core::compose::Draft::new(&app.cfg, "a")?;
    d.to = thurn_core::compose::parse_addrs("you@example.org");
    let receipts = app.paths.data_dir.join("editor-recovery");
    std::fs::create_dir_all(&receipts)?;
    let key = format!("{:?}", (&d.account, &d.compose_id));
    std::fs::write(receipts.join(format!("{}.attempt", store::digest(key.as_bytes()))), "pending")?;
    assert!(thurn_core::send::unconfirmed_id(&app.paths, &d)?.is_some());
    for send_at in [None, Some(4_000_000_000)] {
        d.send_at = send_at;
        app.composer = Some(crate::compose_tui::ComposeView::new(&app.cfg, d.clone(), None, None, Default::default()));
        let send = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::ALT);
        let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        app.on_key(send)?;
        assert!(app.compose_result.is_none());
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24))?;
        term.draw(|f| app.draw(f))?;
        let screen: String = term.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        assert!(screen.contains("y = another copy, other key = keep writing"));
        app.on_key(key('n'))?;
        app.on_key(key('y'))?;
        assert!(app.compose_result.is_none(), "declining ends the review");
        app.on_key(send)?;
        app.on_key(key('y'))?;
        assert!(app.compose_result.take().is_some());
    }
    Ok(())
}

#[test]
fn from_cycles_through_one_address_in_two_accounts() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let app = composing(dir.path())?;
    let d = thurn_core::compose::Draft::new(&app.cfg, "b")?;
    let mut c = crate::compose_tui::ComposeView::new(&app.cfg, d, None, None, Default::default());
    c.key(&app.cfg, KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE));  // To -> From
    let mut seen = vec![];
    for _ in 0..3 {
        c.key(&app.cfg, KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        let d = c.draft();
        seen.push((d.account, d.from.email));
    }
    let want = [("b", "other@example.org"), ("a", "me@example.org"), ("b", "me@example.org")];
    assert_eq!(seen, want.map(|(a, e)| (a.to_string(), e.to_string())));
    Ok(())
}

#[test]
fn external_edit_keeps_the_sending_account() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut app = composing(dir.path())?;
    app.cfg.accounts[1].identities[0].address = "*@example.org".into();
    let d = thurn_core::compose::Draft::new(&app.cfg, "a")?;
    let mut c = crate::compose_tui::ComposeView::new(&app.cfg, d.clone(), None, None, Default::default());
    let mut edited = d;
    edited.account = "b".into();
    c.reload(edited);
    c.key(&app.cfg, KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE));  // To -> From
    for code in [KeyCode::Right, KeyCode::Left] {
        c.key(&app.cfg, KeyEvent::new(code, KeyModifiers::NONE));
    }
    assert_eq!(c.draft().account, "b");
    Ok(())
}

#[test]
fn changing_from_updates_signature_and_key() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut app = composing(dir.path())?;
    let ids = &mut app.cfg.accounts[1].identities;
    (ids[0].signature, ids[0].pgp_key) = (Some("Me".into()), Some("KEY1".into()));
    (ids[1].signature, ids[1].pgp_key) = (Some("Other".into()), Some("KEY2".into()));
    let mut d = thurn_core::compose::Draft::new(&app.cfg, "b")?;
    d.body = format!("Hello{}", d.body);
    let mut c = crate::compose_tui::ComposeView::new(&app.cfg, d, None, None, Default::default());
    let mut press = |code| { c.key(&app.cfg, KeyEvent::new(code, KeyModifiers::NONE)); c.draft() };
    press(KeyCode::BackTab);  // To -> From
    let d = press(KeyCode::Right);
    assert_eq!((d.from.email.as_str(), d.body.as_str(), d.security.key.as_deref()), ("other@example.org", "Hello\n\n-- \nOther\n", Some("KEY2")));
    let d = press(KeyCode::Left);
    assert_eq!((d.body.as_str(), d.security.key.as_deref()), ("Hello\n\n-- \nMe\n", Some("KEY1")));
    Ok(())
}

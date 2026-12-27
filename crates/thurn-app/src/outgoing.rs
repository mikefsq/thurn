//! Messages on their way out: the Undo Send queue, new drafts and templates.
pub mod delivery;
pub mod attachments;
pub mod recovery;
pub mod spelling;
use crate::{App, compose::{self, Draft}, config::{ComposePrefs, Format, ReplyFormat}, runtime, sharing::{Mode, Settings}, sync::Cmd};
use std::{cell::{Cell, RefCell}, path::PathBuf, rc::Rc, time::{Duration, Instant}};

/// The editor of a queued message. It keeps the text until the send succeeds.
pub trait Composer {
    fn send(self: Rc<Self>, draft: Draft);
    /// The user chose Undo Send.
    fn reopen(&self);
}

pub struct Pending {
    pub id: u64,
    pub due: Instant,
    pub draft: Draft,
    composer: Rc<dyn Composer>,
}

impl Pending {
    pub fn describe(&self) -> String {
        let d = &self.draft;
        let subject = if d.subject.trim().is_empty() { "(No subject)" } else { &d.subject };
        match d.to.first().or(d.cc.first()).or(d.bcc.first()) {
            Some(who) => format!("{} — {subject}", who.email),
            None => subject.to_owned(),
        }
    }

    pub fn countdown(&self, now: Instant) -> String {
        let seconds = self.due.saturating_duration_since(now).as_millis().div_ceil(1000);
        format!("Sending in {seconds} s")
    }
}

/// Messages waiting to be sent, each with its own Undo.
#[derive(Default)]
pub struct Outbox {
    pub pending: RefCell<Vec<Pending>>,
    last_id: Cell<u64>,
}

impl App {
    /// Send after a few seconds, so it can still be undone. False if this composer already waits.
    pub fn queue_send(&self, draft: Draft, composer: Rc<dyn Composer>) -> bool {
        if self.outbox.pending.borrow().iter().any(|p| std::ptr::addr_eq(Rc::as_ptr(&p.composer), Rc::as_ptr(&composer))) { return false; }
        let delay = self.cfg().compose.undo_delay();
        if delay.is_zero() {
            self.submit(draft, composer);
            return true;
        }
        let id = self.outbox.last_id.get() + 1;
        self.outbox.last_id.set(id);
        self.outbox.pending.borrow_mut().push(Pending { id, due: Instant::now() + delay, draft, composer });
        self.ui(|ui| {
            ui.wake_at(Instant::now() + Duration::from_secs(1));
            ui.sends_changed();
        });
        true
    }

    fn take_send(&self, id: u64) -> Option<Pending> {
        let mut queue = self.outbox.pending.borrow_mut();
        let index = queue.iter().position(|p| p.id == id)?;
        let p = queue.remove(index);
        drop(queue);
        self.ui(|ui| ui.sends_changed());
        Some(p)
    }

    /// A stale ID does nothing.
    pub fn undo_send(&self, id: u64) {
        if let Some(p) = self.take_send(id) { p.composer.reopen(); }
    }

    pub fn send_now(&self, id: u64) {
        if let Some(p) = self.take_send(id) { self.submit(p.draft, p.composer); }
    }

    fn submit(&self, draft: Draft, composer: Rc<dyn Composer>) {
        self.set_status(&format!("sending from {}…", draft.from.email), false);
        composer.send(draft);
    }

    /// Submit only messages whose individual grace periods have elapsed.
    pub fn flush_sends(&self, now: Instant) {
        if self.outbox.pending.borrow().is_empty() { return; }
        let due: Vec<Pending> = self.outbox.pending.borrow_mut().extract_if(.., |p| p.due <= now).collect();
        self.ui(|ui| ui.sends_changed());
        for p in due { self.submit(p.draft, p.composer); }
    }

    pub fn mail_account_for(&self, folder: Option<i64>) -> Option<String> {
        let account = folder.and_then(|id| self.account_of(id)).filter(|n| self.is_mail_account(n))
            .or_else(|| self.cfg().mail_accounts().next().map(|a| a.name.clone()));
        if account.is_none() { self.set_status("Add a sending account in Account Settings to send mail.", false); }
        account
    }

    /// Always return an editable draft for review before an unsubscribe request.
    pub fn unsubscribe_draft(&self, folder: i64, address: &str, subject: &str, body: &str) -> Option<anyhow::Result<Draft>> {
        let account = self.mail_account_for(Some(folder))?;
        Some(Draft::new(&self.cfg(), &account).map(|mut d| {
            d.to = compose::parse_addrs(address);
            d.subject = if subject.is_empty() { "unsubscribe" } else { subject }.to_owned();
            if !body.is_empty() { d.body = body.to_owned(); }
            d
        }))
    }

    /// A new message from a mailto: link.
    pub fn mailto_draft(&self, uri: &str, folder: Option<i64>) -> Option<Draft> {
        let link = compose::Mailto::parse(uri)?;
        let mut d = Draft::new(&self.cfg(), &self.mail_account_for(folder)?).ok()?;
        d.to = compose::parse_addrs(&link.to);
        d.cc = link.cc;
        d.subject = link.subject;
        if !link.body.is_empty() {
            d.body.insert_str(0, &link.body);
        }
        Some(d)
    }

    /// Templates of all accounts by subject: (message, account, subject).
    pub fn templates(&self) -> Vec<(i64, String, String)> {
        let mut items: Vec<(i64, String, String)> = vec![];
        for f in self.store.folders().unwrap_or_default().into_iter().filter(|f| f.special.as_deref() == Some("templates")) {
            for (id, _) in self.store.uids_in(f.id).unwrap_or_default() {
                if let Ok(Some(r)) = self.store.row(id) {
                    items.push((id, f.account.clone(), r.subject));
                }
            }
        }
        items.sort_by_cached_key(|item| item.2.to_lowercase());
        items
    }

    /// A copy in Sent with this Message-ID, and what to tell the user about the unconfirmed send.
    pub fn unconfirmed_send(&self, account: &str, message_id: &str) -> (Option<i64>, &'static str) {
        let sent = self.store.messages_with_id(account, message_id);
        let found = sent.as_ref().ok().and_then(|rows| rows.iter()
            .find(|(_, role)| role.as_deref() == Some("sent")).map(|(id, _)| *id));
        (found, if found.is_some() {
            "A message with the same Message-ID is already in Sent. Sending again could deliver a duplicate."
        } else if sent.is_err() {
            "Thurn couldn’t check Sent. Check the outgoing server before retrying to avoid a duplicate."
        } else {
            "No matching Message-ID is in the local Sent folder yet. The server may still have accepted the first copy. Check before retrying."
        })
    }

    /// Send the original to other recipients. Replies still go to its sender.
    pub fn redirect(&self, account: &str, raw: &[u8], to: &str) {
        match compose::redirect(&self.cfg(), account, raw, compose::parse_addrs(to)) {
            Ok((acct, built)) => {
                self.engine.send(&acct, Cmd::Transmit(Box::new(built)));
                self.set_status("redirecting…", false);
            }
            Err(e) => self.set_status(&format!("{e:#}"), true),
        }
    }

    // Finish pending downloads before opening a file dialog. Hold only IDs
    // until the user has selected the destination.
    pub fn with_complete_messages(&self, ids: Vec<i64>, done: impl FnOnce(&Rc<Self>, Vec<i64>) + 'static) {
        if ids.len() == 1 && ids[0] < 0 { return done(&self.rc(), ids); }
        if ids.is_empty() { return self.set_status("Select a message first", false); }
        let weak = self.weak.clone();
        runtime::spawn(async move {
            let Some(g) = weak.upgrade() else { return };
            let result = async {
                for batch in ids.chunks(crate::mailbox::bulk::BATCH) {
                    let mut accounts = std::collections::HashSet::new();
                    for (&id, meta) in batch.iter().zip(g.store.selection_meta(batch,None)?) {
                        if !meta.complete {
                            let acct = g.account_of(meta.folder).ok_or_else(|| anyhow::anyhow!("Account unavailable"))?;
                            g.engine.send(&acct, Cmd::Complete(id));
                            accounts.insert(acct);
                        }
                    }
                    if !accounts.is_empty() {
                        g.set_status("Downloading complete messages…", false);
                        g.wait_for_batch(accounts).await?;
                        anyhow::ensure!(g.store.selection_meta(batch,None)?.iter().all(|m| m.complete),
                            "Some messages could not be downloaded. Try again when connected.");
                    }
                    if ids.len() > crate::mailbox::bulk::BATCH { runtime::sleep(std::time::Duration::from_millis(1)).await; }
                }
                Ok::<_,anyhow::Error>(())
            }.await;
            match result {
                Ok(()) => done(&g,ids),
                Err(e) => g.set_status(&format!("{e:#}"),true),
            }
        });
    }
}

/// Files the user added, by how they leave.
#[derive(Default)]
pub struct Added {
    pub attach: Vec<PathBuf>,
    /// Large enough to share as links.
    pub share: Vec<PathBuf>,
    pub missing: Vec<PathBuf>,
}

pub fn sort_files(paths: Vec<PathBuf>, mode: Mode, settings: Option<&Settings>) -> Added {
    let limit = settings.filter(|_| matches!(mode, Mode::Ask | Mode::Automatic)).map(|s| u64::from(s.threshold_mb) * 1_000_000);
    let mut out = Added::default();
    for path in paths {
        if !path.is_file() {
            out.missing.push(path);
        } else if limit.is_some_and(|limit| path.metadata().is_ok_and(|m| m.len() >= limit)) {
            out.share.push(path);
        } else {
            out.attach.push(path);
        }
    }
    out
}

pub fn start_rich(prefs: &ComposePrefs, draft: &Draft) -> bool {
    if draft.html.is_some() {
        return true;
    }
    match draft.original_format {
        Some(original) => match prefs.reply_format {
            ReplyFormat::Original => original == Format::Rich,
            ReplyFormat::Plain => false,
            ReplyFormat::Rich => true,
        },
        None => draft.replaces.is_none() && prefs.format == Format::Rich,
    }
}

pub fn next_send_time(now: jiff::Timestamp) -> jiff::Timestamp {
    let at = now.as_second() + 3600;
    jiff::Timestamp::from_second(at + (-at).rem_euclid(300)).unwrap()
}

pub fn fmt_when(t: i64) -> String {
    crate::format_local(t, "%a %-d %b %Y %H:%M %Z")
}

#[test]
fn custom_send_time_carries_the_date() {
    let now = "2026-12-31T23:58:00Z".parse().unwrap();
    assert_eq!(next_send_time(now), "2027-01-01T01:00:00Z".parse::<jiff::Timestamp>().unwrap());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headless::Session;

    #[derive(Default)]
    struct Editor {
        sent: RefCell<Vec<String>>,
        reopened: Cell<usize>,
    }

    impl Composer for Editor {
        fn send(self: Rc<Self>, draft: Draft) { self.sent.borrow_mut().push(draft.subject); }
        fn reopen(&self) { self.reopened.set(self.reopened.get() + 1); }
    }

    #[test]
    fn undo_and_send_now_touch_only_their_own_message() -> anyhow::Result<()> {
        let s = Session::new(1)?;
        let app = &s.app;
        let queue = |subject: &str| {
            let editor = Rc::new(Editor::default());
            let draft = app.mailto_draft(&format!("mailto:test@example.org?subject={subject}"), None).unwrap();
            assert!(app.queue_send(draft.clone(), editor.clone()));
            assert!(!app.queue_send(draft, editor.clone()), "one send per composer");
            (editor, app.outbox.pending.borrow().last().unwrap().id)
        };
        let ((a, first), (b, second), (c, _)) = (queue("A"), queue("B"), queue("C"));
        assert_eq!(app.outbox.pending.borrow()[0].describe(), "test@example.org — A");
        app.flush_sends(Instant::now());
        assert_eq!(app.outbox.pending.borrow().len(), 3);

        app.undo_send(first);
        app.undo_send(first);
        app.send_now(second);
        app.undo_send(second);
        assert_eq!((a.reopened.get(), b.reopened.get()), (1, 0));
        assert!(a.sent.borrow().is_empty());
        assert_eq!(*b.sent.borrow(), ["B"]);

        app.flush_sends(Instant::now() + app.cfg().compose.undo_delay());
        assert_eq!(*c.sent.borrow(), ["C"]);
        assert!(app.outbox.pending.borrow().is_empty());

        std::sync::Arc::make_mut(&mut app.cfg.borrow_mut()).compose.undo_send_seconds = Some(0);
        let draft = app.mailto_draft("mailto:test@example.org?subject=D", None).unwrap();
        assert!(app.queue_send(draft, a.clone()));
        assert_eq!(*a.sent.borrow(), ["D"]);
        Ok(())
    }

    #[test]
    fn only_large_files_become_links_and_only_if_enabled() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (small, large, gone) = (dir.path().join("small"), dir.path().join("large"), dir.path().join("gone"));
        std::fs::write(&small, "x")?;
        std::fs::File::create(&large)?.set_len(3_000_000)?;
        let settings = Settings { threshold_mb: 3, ..Default::default() };
        let all = || vec![small.clone(), large.clone(), gone.clone()];
        let out = sort_files(all(), Mode::Ask, Some(&settings));
        assert_eq!((out.attach, out.share, out.missing), (vec![small.clone()], vec![large.clone()], vec![gone.clone()]));
        for out in [sort_files(all(), Mode::Ask, None), sort_files(all(), Mode::Disabled, Some(&settings))] {
            assert_eq!((out.attach.len(), out.share.len()), (2, 0));
        }
        Ok(())
    }
}

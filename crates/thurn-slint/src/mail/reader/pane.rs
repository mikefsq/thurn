//! One message on screen: load, headers, banners, format buttons.
use super::{files, invite, links, page, related};
use crate::{Gui, mail::{folders, list}, ui::mail::{Tag, Notice, Reader, SenderCheck, Tone}, windows::Frame};
use slint::{Image, ModelRc, SharedString, VecModel};
use std::{cell::{Cell, RefCell}, rc::{Rc, Weak}, sync::atomic::Ordering, time::{Duration, Instant}};
use thurn_app::{config::view_choice, jobs, profile, reader::{Job, Ready, Request, ScanBanner, sender_info}, runtime};
use thurn_mail::{compose::DraftSchedule, sync::Cmd};
use thurn_render::Choice;
use thurn_store::store::{Row, SEEN};

pub(super) type Fallback = (String, Vec<thurn_render::Link>);
pub(super) type PaintDone = Box<dyn FnOnce(bool, Option<Fallback>) -> bool>;

pub fn model<T: Clone + 'static>(items: impl IntoIterator<Item = T>) -> ModelRc<T> { ModelRc::new(VecModel::from_iter(items)) }

/// Connect a Reader callback. The pane stays free to go.
macro_rules! on {
    ($pane:expr, $set:ident, |$p:ident $(, $a:ident)*| $body:expr) => {{
        let weak = std::rc::Rc::downgrade($pane);
        $pane.ui.$set(move |$($a),*| if let Some($p) = weak.upgrade() { $body; });
    }};
}
pub(super) use on;

/// Slint has no generic font name for every system.
pub const MONO: &str = if cfg!(target_os = "macos") { "Menlo" } else if cfg!(windows) { "Consolas" } else { "monospace" };

pub struct Pane {
    pub gui: Weak<Gui>,
    pub frame: Weak<Frame>,
    pub ui: Reader<'static>,
    /// Own window, not the pane of the main window.
    pub window: bool,
    /// Show the rest of the thread.
    pub conversation: bool,
    pub job: Job,
    pub target: RefCell<Option<Row>>,
    pub choice: Cell<(Choice, bool)>,
    pub arm_read: Cell<bool>,
    pub shown_at: Cell<Option<Instant>>,
    /// Sender address on screen.
    pub email: RefCell<String>,
    pub account: RefCell<Option<String>>,
    /// Decoded text on screen and its selection.
    pub picked: Cell<(i32, i32)>,
    pub links: links::State,
    pub files: files::State,
    pub invite: invite::State,
    pub related: related::State,
    pub page: page::State,
}

impl Pane {
    pub fn new(gui: &Rc<Gui>, frame: &Rc<Frame>, ui: Reader<'static>, window: bool, conversation: bool) -> Rc<Self> {
        let pane = Rc::new(Self {
            gui: gui.weak(), frame: Rc::downgrade(frame), ui, window, conversation,
            job: Job::default(), target: Default::default(),
            choice: Cell::new(view_choice(gui.cfg().view.default)),
            arm_read: Default::default(), shown_at: Default::default(), email: Default::default(), account: Default::default(),
            picked: Default::default(), links: Default::default(), files: Default::default(), invite: Default::default(),
            related: Default::default(), page: Default::default(),
        });
        let ui = &pane.ui;
        ui.set_mono(MONO.into());
        ui.set_clean_label(if cfg!(feature = "blitz") { "Clean" } else { "HTML" }.into());
        ui.set_has_original(cfg!(feature = "blitz"));
        on!(&pane, on_retry_clicked, |p| p.render(Duration::ZERO));
        on!(&pane, on_view_picked, |p, view| {
            p.choice.set(match view.as_str() { "text" => (Choice::Text, false), "original" => (Choice::Html, true), _ => (Choice::Html, false) });
            p.render(Duration::ZERO)
        });
        on!(&pane, on_toggle_vip, |p| if let Some(g) = p.gui.upgrade() { folders::toggle_vip(&g, &p.email.borrow().clone()) });
        on!(&pane, on_text_selected, |p, a, b| p.picked.set((a, b)));
        links::connect(&pane);
        files::connect(&pane);
        invite::connect(&pane);
        related::connect(&pane);
        #[cfg(feature = "tasks")]
        on!(&pane, on_open_task, |p, id| if p.ready() && let Some(g) = p.gui.upgrade() { g.reveal_task(&id); });
        page::connect(&pane);
        super::find::connect(&pane);
        pane.configure(gui);
        pane.set_zoom(gui.state.borrow().zoom);
        pane
    }

    pub fn id(&self) -> Option<i64> { self.target.borrow().as_ref().map(|r| r.id) }

    /// The body of the wanted message is on screen.
    pub fn ready(&self) -> bool { self.ui.get_shown() && !self.ui.get_held() }

    /// View settings.
    pub fn configure(self: &Rc<Self>, gui: &Gui) {
        let cfg = gui.cfg();
        self.ui.set_columns(cfg.view.reading_width.columns().unwrap_or(0));
        self.ui.set_wheel_lines(cfg.view.message_scroll_lines.unwrap_or(0.) as f32);
        self.ui.set_smooth(cfg.view.smooth_scrolling);
        self.show_account(gui);
        self.set_width(cfg.view.reading_width);
    }

    pub fn set_zoom(&self, zoom: f64) {
        self.ui.set_text_size(self.ui.get_base_size() * zoom as f32);
        self.page_zoom(zoom as f32);
    }

    /// Keep the old message visible, without input, until the next one is ready.
    pub fn hold(&self) {
        self.ui.set_retry(false);
        self.ui.set_held(true);
        self.files.stop_watch();
    }

    pub fn show_status(&self, text: &str) {
        self.job.cancel();
        let ui = &self.ui;
        ui.set_retry(false);
        ui.set_status(text.into());
        ui.set_shown(false);
        ui.set_held(false);
        self.release_page();
        self.reset_banners();
        self.clear_invite();
        self.clear_files();
        self.clear_related();
        ui.set_tasks(Default::default());
        self.set_links(vec![]);
        ui.set_text("".into());
        ui.set_images(model([]));
        self.picked.set((0, 0));
    }

    fn show_problem(&self, text: &str) {
        self.show_status(text);
        self.ui.set_retry(true);
    }

    pub fn render(self: &Rc<Self>, delay: Duration) {
        let (Some(g), Some(row)) = (self.gui.upgrade(), self.target.borrow().clone()) else { return };
        self.ui.set_retry(false);
        let total = profile::Timer::start();
        if !self.window { crate::latency::begin(crate::latency::Kind::Reader); }
        let cancelled = self.job.start();
        let (choice, original) = self.choice.get();
        let request = Request {
            paths: g.paths.clone(), cfg: g.cfg(), history: g.contacts.history(), row: row.clone(),
            account: g.account_of(row.folder_id).unwrap_or_default(), choice,
            file: g.files.borrow().get(&row.id).cloned(),
            blitz: cfg!(feature = "blitz"), original, cancelled: cancelled.clone(),
        };
        // A click or isolated key selection needs no debounce. Begin the read before yielding
        // to the event loop, so row-highlight painting can overlap preparation.
        // Rapid keyboard navigation still waits before starting work for its target.
        let prepare = profile::Timer::start();
        let (started, request) = if delay.is_zero() {
            (Some(jobs::start("preview", move || request.prepare())), None)
        } else { (None, Some(request)) };
        let pane = Rc::downgrade(self);
        runtime::spawn(async move {
            if !delay.is_zero() { runtime::sleep(delay).await; }
            if cancelled.load(Ordering::Acquire) { return; }
            total.record("reader_selection_delay", 1);
            let prepare = if started.is_some() { prepare } else { profile::Timer::start() };
            let result = match started {
                Some(Ok(reply)) => jobs::result(reply).await,
                Some(Err(error)) => Err(error),
                None => jobs::work("preview", move || request.expect("delayed preview").prepare()).await,
            };
            prepare.record("reader_prepare_roundtrip", 1);
            if cancelled.load(Ordering::Acquire) { return; }
            let (Some(p), Some(g)) = (pane.upgrade(), pane.upgrade().and_then(|p| p.gui.upgrade())) else { return };
            match result {
                Ok(Ok(Some(mut ready))) => match ready.page.take() {
                    // Headers and body change together, after the worker finished the layout.
                    Some(page) => {
                        let (id, pane) = (row.id, Rc::downgrade(&p));
                        p.paint(id, page, Box::new(move |drawn, fallback| {
                            let Some(p) = pane.upgrade().filter(|_| !cancelled.load(Ordering::Acquire)) else { return false };
                            let Some(g) = p.gui.upgrade() else { return false };
                            let fallback = fallback.filter(|_| drawn || !ready.body.both);
                            profile::timed("reader_ui_models", || p.display(&g, &row, ready, drawn, fallback));
                            total.record("reader_selection_to_models", 1);
                            if !p.window { crate::latency::ready(crate::latency::Kind::Reader); }
                            true
                        }));
                    }
                    None => {
                        p.display(&g, &row, ready, false, None);
                        total.record("reader_selection_to_models", 1);
                        if !p.window { crate::latency::ready(crate::latency::Kind::Reader); }
                    }
                },
                Ok(Ok(None)) => p.fetch(&g, &row),
                Ok(Err(e)) => {
                    log::warn!("Preparing message: {e:#}");
                    p.show_problem("Couldn’t read this message");
                }
                Err(_) => p.show_problem("Message reader stopped"),
            }
        });
    }

    fn fetch(self: &Rc<Self>, g: &Gui, row: &Row) {
        let Some(account) = g.account_of(row.folder_id) else { return self.show_problem("This message is unavailable") };
        if !g.network.online() { return self.show_problem("Offline · This message hasn’t been downloaded"); }
        self.show_status("Loading message…");
        let pending = self.job.start();
        let (cmd, ready) = Cmd::preview(row.id);
        g.engine.send(&account, cmd);
        let pane = Rc::downgrade(self);
        // A newer selection, a close or the body itself cancels this.
        runtime::spawn(async move {
            if !ready.await && !pending.load(Ordering::Acquire) && let Some(p) = pane.upgrade() {
                p.ui.set_status("Couldn’t download this message".into());
                p.ui.set_retry(true);
            }
        });
    }

    fn display(self: &Rc<Self>, g: &Rc<Gui>, row: &Row, ready: Ready, drawn: bool, fallback: Option<Fallback>) {
        g.engine.browsed();
        let (ui, report) = (&self.ui, &ready.report);
        let account = g.account_of(row.folder_id);
        if report.partial && g.network.online() && let Some(account) = &account {
            // Signatures need the complete message.
            g.engine.send(account, Cmd::Complete(row.id));
        }
        self.show_banners(row, &ready);
        self.set_invite(g, account.clone(), ready.invite);
        let (both, html) = (ready.body.both, ready.body.html);
        let embedded = cfg!(feature = "blitz") && ready.has_html && (!html || drawn);
        ui.set_has_clean(both || embedded);
        ui.set_has_original(embedded);
        ui.set_view(if html && embedded && self.choice.get().1 { "original" } else if html { "clean" } else { "text" }.into());
        ui.set_has_browser(row.id >= 0);
        ui.set_can_browse(report.encrypted.is_none() && ready.has_html);
        let note = if cfg!(feature = "blitz") && html && !drawn {
            "HTML preview unavailable. Showing the message as text.".to_owned()
        } else { ready.body.auto_reason.map(|r| format!("({r}: showing the HTML version)")).unwrap_or_default() };
        self.set_unsubscribe(row.folder_id, ready.list);
        self.show_tags(g, row);
        let (text, links) = match fallback {
            Some(body) => body,
            None => (ready.body.rendered.plain_text(), ready.body.rendered.links),
        };
        self.picked.set((0, 0));
        ui.set_text_note(note.into());
        ui.set_text(text.into());
        ui.set_page(drawn);
        if drawn { self.show_colors(); } else { self.release_page(); }
        self.set_links(links);
        ui.set_images(model(ready.images.iter().filter_map(|(_, data)| decode(data))));
        self.set_files(g, row.id, ready.items, ready.hash, report.encrypted.is_some(), ready.scan);
        self.set_shared(g, ready.shared);
        if !self.window || self.conversation {
            let count = if g.threaded.get() || self.window { list::thread_summary(g, row.id).map_or(1, |(_, n)| n) } else { 1 };
            self.set_related(row.id, count);
        }
        ui.set_sender(ready.name.into());
        ui.set_address(ready.email.as_str().into());
        let logo = ready.logo.as_deref().and_then(links::logo);
        let domain = ready.email.rsplit_once('@').map_or(ready.email.as_str(), |(_, d)| d);
        ui.set_logo_tip(if logo.is_some() { format!("Logo of {domain}. Fastmail checked it against the brand’s certificate.") } else { String::new() }.into());
        ui.set_logo(logo.unwrap_or_default());
        self.email.replace(ready.email);
        self.show_vip(g);
        ui.set_to(ready.to.into());
        self.account.replace(account);
        self.show_account(g);
        ui.set_date(thurn_base::format_local(row.date, "%a %Y-%m-%d %H:%M").into());
        ui.set_subject(ready.subject.into());
        ui.set_shown(true);
        ui.set_held(false);
        #[cfg(feature = "tasks")]
        super::tasks::show(g, self);
        if ui.get_find_open() && !ui.get_find_text().is_empty() { self.find_text(); }
        if self.arm_read.replace(false) && row.flags & SEEN == 0 {
            let now = Instant::now();
            self.shown_at.set(Some(now));
            g.wake_at(now + g.cfg().view.mark_read_delay());
        }
    }

    pub fn show_tags(&self, g: &Gui, row: &Row) {
        let mine: Vec<_> = row.keywords.split_whitespace().collect();
        self.ui.set_tags(model(g.cfg().tags().into_iter().filter(|t| mine.contains(&t.keyword().as_str()))
            .map(|t| Tag { name: t.name.into(), color: folders::hex(&t.color) })));
    }

    pub fn show_vip(&self, g: &Gui) {
        let address = self.email.borrow();
        let can = thurn_app::accounts::valid_mailbox(&address);
        self.ui.set_can_vip(can);
        self.ui.set_vip(can && g.store.is_vip(&address).unwrap_or(false));
    }

    pub fn show_account(&self, g: &Gui) {
        let (cfg, key) = (g.cfg(), self.account.borrow());
        let key = key.as_deref().filter(|k| cfg.mailbox_names().any(|name| name == *k));
        self.ui.set_account(key.map(|k| SharedString::from(cfg.account_label(k))).unwrap_or_default());
        if let Some(key) = key { self.ui.set_account_color(folders::hex(&cfg.account_color(key))); }
    }

    fn reset_banners(&self) {
        self.ui.set_notices(model([]));
        self.ui.set_sender_check(SenderCheck::default());
        self.ui.set_spam("".into());
        self.ui.set_scan(Default::default());
        self.files.stop_watch();
    }

    fn show_banners(self: &Rc<Self>, row: &Row, ready: &Ready) {
        use thurn_mail::crypto::Tone as Mark;
        self.reset_banners();
        let notice = |tone: Mark, text: &str| Notice { tone: tone_of(tone), text: text.into() };
        let special = ready.special.as_deref();
        let mut lines: Vec<_> = ready.report.lines().iter().map(|(tone, text)| notice(*tone, text)).collect();
        if row.id < 0 { lines.push(notice(Mark::Warn, "Opened from a file: not checked like your mail")); }
        let mut spam = None;
        match &ready.checks {
            Ok(c) => for f in &c.findings {
                if f.sender_notice().is_some() { continue; }
                if f.bogofilter_spam { spam = Some(f.text.as_str()); }
                // The attachment banner names the files.
                else if f.is_malware() && matches!(ready.scan, Some(ScanBanner::Blocked(_))) {}
                else if f.level > 0 { lines.push(notice(f.tone, &f.text)); }
            },
            Err(e) => log::warn!("checks: {e:#}"),
        }
        if special == Some("drafts") {
            match &ready.schedule {
                Some(DraftSchedule::Scheduled(at)) => lines.insert(0, notice(Mark::Good,
                    &format!("Scheduled for {}. Double-click to change the time or send now.", thurn_app::outgoing::fmt_when(*at)))),
                Some(status) => lines.insert(0, notice(Mark::Warn, status.notice().unwrap_or_default())),
                None => {}
            }
        }
        self.ui.set_notices(model(lines));
        let missing = row.id >= 0 && !matches!(special, Some("sent" | "drafts" | "outbox")) && ready.missing_dmarc;
        if let Some(info) = sender_info(missing, ready.checks.as_ref().ok()) {
            self.ui.set_sender_check(SenderCheck {
                tone: match info.severity { 3.. => Tone::Bad, 2 => Tone::Warn, _ => Tone::Notice },
                // Icons replace marks such as ⓘ, since many fonts lack them.
                summary: info.summary.trim_start_matches(|c: char| !c.is_ascii_alphanumeric()).into(),
                detail: info.detail.into(),
            });
        }
        let junk = special == Some("junk");
        if junk || spam.is_some() { self.ui.set_spam(spam.unwrap_or("This message is in Junk.").into()); }
        let row = row.clone();
        on!(self, on_not_spam, |p| p.not_spam(&row, junk));
    }

    fn not_spam(&self, row: &Row, junk: bool) {
        let Some(g) = self.gui.upgrade() else { return };
        let result = (|| -> anyhow::Result<()> {
            use anyhow::Context;
            let target = if junk {
                let account = g.account_of(row.folder_id).context("unknown mail account")?;
                Some(g.store.special_folder(&account, "inbox")?.map(|(_, name)| name)
                    .or_else(|| g.store.folder_named(&account, "INBOX").ok().flatten().map(|_| "INBOX".to_owned()))
                    .context("this account has no Inbox")?)
            } else { None };
            self.ui.set_spam("".into());
            g.train_and_move(vec![row.clone()], false, target.map(thurn_mail::actions::Target::Folder));
            Ok(())
        })();
        if let Err(e) = result { g.status(&format!("{e:#}"), true); }
    }

    /// Selected body text. None while another message loads.
    pub fn selected_text(&self) -> Option<String> {
        if !self.ready() { return None; }
        if self.ui.get_page() { return self.page_selection(); }
        let (a, b) = self.picked.get();
        let text = self.ui.get_text();
        text.get(a.min(b).max(0) as usize..a.max(b).max(0) as usize).filter(|s| !s.is_empty()).map(str::to_owned)
    }
}

pub fn tone_of(tone: thurn_mail::crypto::Tone) -> Tone {
    match tone {
        thurn_mail::crypto::Tone::Good => Tone::Good,
        thurn_mail::crypto::Tone::Warn => Tone::Warn,
        thurn_mail::crypto::Tone::Bad => Tone::Bad,
    }
}

fn decode(data: &[u8]) -> Option<Image> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(data)).with_guessed_format().ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    reader.limits(limits);
    let pixels = reader.decode().ok()?.into_rgba8();
    Some(Image::from_rgba8(slint::SharedPixelBuffer::clone_from_slice(&pixels, pixels.width(), pixels.height())))
}

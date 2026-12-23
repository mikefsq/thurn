//! Worker-side preparation for the main preview and standalone message windows.
//! Only data and immutable GDK textures cross the GTK boundary. Each pane owns one cancellable job.
use crate::{Gui, Pane, Row, msgwin};
use gtk::{gio, glib, prelude::{ObjectExt, WidgetExt}};
use std::{rc::Weak, sync::atomic::Ordering, time::Duration};
use thurn_app::reader::{self, Page, Request};
pub(crate) use thurn_app::reader::{Job, ScanBanner, conversation};
use thurn_mail::{checks, compose, crypto};
use thurn_pim::invite;
use thurn_render::{Choice, Shown};
use thurn_store::attachments::Attachment;

#[cfg(feature = "blitz")]
#[derive(Default)]
pub(super) enum HtmlPage {
    #[default]
    Displayed,
    Blitz(crate::blitz::Input),
}

pub(super) struct Ready {
    pub report: crypto::Report,
    pub checks: anyhow::Result<checks::Report>,
    pub logo: Option<gtk::gdk::Texture>,
    pub missing_dmarc: bool,
    pub special: Option<String>,
    pub schedule: Option<compose::DraftSchedule>,
    pub name: String,
    pub email: String,
    pub to: String,
    pub subject: String,
    pub invite: Option<(invite::InvitationPreview, Vec<u8>)>,
    pub list: Option<compose::ListInfo>,
    pub body: Shown,
    pub has_html: bool,
    #[cfg(feature = "blitz")]
    pub page: Option<HtmlPage>,
    pub shared: Vec<thurn_mail::sharing::Link>,
    pub items: Vec<Attachment>,
    pub images: Vec<(String, gtk::gdk::Texture)>,
    pub hash: String,
    pub scan: Option<ScanBanner>,
}

impl From<reader::Ready> for Ready {
    fn from(r: reader::Ready) -> Self {
        #[cfg(not(feature = "blitz"))]
        let _: Option<Page> = r.page;
        Self {
            #[cfg(feature = "blitz")]
            page: r.page.map(|page| HtmlPage::Blitz(match page {
                Page::Text(bodies) => crate::blitz::Input::text(bodies),
                Page::Html { html, original, inline } => crate::blitz::Input::html(html, original, inline),
            })),
            logo: r.logo.and_then(|svg| crate::brand::render(&svg)),
            images: r.images.into_iter().filter_map(|(name, data)| Some((name, gtk::gdk::Texture::from_bytes(&glib::Bytes::from_owned(data)).ok()?))).collect(),
            report: r.report, checks: r.checks, missing_dmarc: r.missing_dmarc, special: r.special, schedule: r.schedule,
            name: r.name, email: r.email, to: r.to, subject: r.subject, invite: r.invite, list: r.list, body: r.body,
            has_html: r.has_html, shared: r.shared, items: r.items, hash: r.hash, scan: r.scan,
        }
    }
}

impl Gui {
    pub(crate) fn render_in(
        &self,
        pane: &Pane,
        row: &Row,
        choice: Choice,
        window: Option<Weak<msgwin::MessageWindow>>,
        delay: Duration,
    ) {
        let weak = self.weak.clone();
        pane.p.retry.set_visible(false);
        let cancelled = pane.p.job.start();
        let req = Request {
            paths: self.paths.clone(),
            cfg: self.cfg(),
            history: self.contacts.history(),
            row: row.clone(),
            account: self.account_of(row.folder_id).unwrap_or_default(),
            choice,
            file: self.files.borrow().get(&row.id).cloned(),
            cancelled: cancelled.clone(),
            blitz: cfg!(feature = "blitz"),
            original: pane.original,
        };
        let row = row.clone();
        glib::spawn_future_local(async move {
            if !delay.is_zero() {
                glib::timeout_future(delay).await;
            }
            if cancelled.load(Ordering::Acquire) {
                return;
            }
            let result = gio::spawn_blocking(move || Ok::<_, anyhow::Error>(req.prepare()?.map(Ready::from))).await;
            // Recheck the job after each asynchronous stage without keeping
            // the GUI or a closed message window alive.
            let target = move || {
                if cancelled.load(Ordering::Acquire) {
                    return None;
                }
                let g = weak.upgrade()?;
                let win = match &window {
                    Some(w) => Some(w.upgrade()?),
                    None if g.shown.get() == Some((row.id, choice)) => None,
                    None => return None,
                };
                Some((g, win))
            };
            let Some((g, win)) = target() else { return };
            let pane = win.as_ref().map_or_else(|| g.main_pane(), |w| w.pane());
            match result {
                Ok(Ok(Some(ready))) => {
                    #[cfg(feature = "blitz")]
                    let mut ready = ready;
                    #[cfg(feature = "blitz")]
                    if let Some(page) = ready.page.as_mut().map(std::mem::take) {
                        // Commit headers and body together after Blitz finishes layout.
                        let message = row.id;
                        let paper = g.pane_color(pane.p);
                        let done = move |success: bool, fallback: Option<thurn_render::Rendered>| {
                            let Some((g, win)) = target() else { return false };
                            let pane = win.as_ref().map_or_else(|| g.main_pane(), |w| w.pane());
                            if let Some(body) = fallback.filter(|_| success || !ready.body.both) {
                                ready.body.rendered = body;
                            }
                            if !success {
                                ready.page = None;
                            }
                            g.display_ready(&pane, &row, ready);
                            true
                        };
                        match page {
                            HtmlPage::Blitz(input) => pane.html.prepare_blitz(message, input, paper, done),
                            HtmlPage::Displayed => unreachable!(),
                        }
                        return;
                    }
                    g.display_ready(&pane, &row, ready);
                }
                Ok(Ok(None)) => {
                    let Some(acct) = g.account_of(row.folder_id) else {
                        return pane.p.show_problem("This message is unavailable");
                    };
                    if !g.network.online() {
                        return pane.p.show_problem("Offline · This message hasn’t been downloaded");
                    }
                    pane.p.show_status("Loading message…");
                    let pending = pane.p.job.start();
                    let retry = pane.p.retry.downgrade();
                    let label = pane.p.empty.downgrade();
                    let (cmd, ready) = thurn_mail::sync::Cmd::preview(row.id);
                    g.engine.send(&acct, cmd);
                    // A newer selection, close or successful Body event cancels
                    // this receipt. Don't hold either window across the wait.
                    glib::spawn_future_local(async move {
                        if !ready.await && !pending.load(Ordering::Acquire)
                            && let (Some(label), Some(retry)) = (label.upgrade(), retry.upgrade()) {
                            label.set_text("Couldn’t download this message");
                            retry.set_visible(true);
                        }
                    });
                }
                Ok(Err(e)) => {
                    log::warn!("Preparing message: {e:#}");
                    pane.p.show_problem("Couldn’t read this message");
                }
                Err(_) => pane.p.show_problem("Message reader stopped"),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Config, Paths, Store};
    use std::{cell::Cell, sync::Arc, time::Instant};
    use thurn_store::store;
    use gtk::prelude::*;

    const FILES: &[u8] = concat!("From: Test <test@example.org>\r\nSubject: Files\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n",
            "--b\r\nContent-Type: text/plain\r\n\r\nBody of the latest message\r\n",
            "--b\r\nContent-Type: application/pdf; name=test.pdf\r\nContent-Transfer-Encoding: base64\r\n\r\nYWJjZA==\r\n--b--\r\n").as_bytes();

    fn drag(g: &Gui, id: i64, hash: &str) -> anyhow::Result<Vec<u8>> {
        let start = Instant::now();
        let provider = g.drag_file(id, 0, false, hash.to_owned()).unwrap();
        assert!(start.elapsed() < Duration::from_millis(50), "drag blocked GTK");
        let stream = gtk::gio::MemoryOutputStream::new_resizable();
        gtk::glib::MainContext::default().block_on(provider.write_mime_type_future(
            "text/uri-list", &stream, gtk::glib::Priority::DEFAULT))?;
        stream.close(gtk::gio::Cancellable::NONE)?;
        let bytes = stream.steal_as_bytes();
        let file = gtk::gio::File::for_uri(std::str::from_utf8(&bytes)?.trim());
        Ok(std::fs::read(file.path().unwrap())?)
    }

    #[test]
    #[ignore = "requires the isolated GTK harness with a silent clamd endpoint"]
    fn signed_attachment_drag_after_scan() -> anyhow::Result<()> {
        let (_app, g, db, folder, _) = crate::live::tests::test_mailboxes()?;
        let path = &g.paths.config_file;
        let config = std::fs::read_to_string(path)?;
        std::fs::write(path, config.replace("spam='off'", "spam='off'\nvirus='daemon'"))?;
        g.cfg.replace(Arc::new(Config::load(path)?));
        assert_eq!(g.cfg().filters.virus, thurn_app::config::ClamMode::Daemon);
        let pending = std::str::from_utf8(FILES)?;
        let signed = format!("Subject: Signed\r\nContent-Type: multipart/signed; boundary=s; protocol=\"application/pgp-signature\"\r\n\r\n--s\r\n{}\r\n--s\r\nContent-Type: application/pgp-signature\r\n\r\nsig\r\n--s--\r\n", pending);
        let signed = signed.as_bytes();
        db.store_body(folder, 100, signed)?;
        let inner = crypto::open_quiet(signed).display.unwrap();
        let shown = store::digest(&inner);
        assert_ne!(shown, store::digest(signed));
        db.record_malware_scan(100, &store::digest(signed), None)?;
        assert!(drag(&g, 100, &shown).is_err());
        db.record_malware_scan(100, &shown, None)?;
        assert_eq!(drag(&g, 100, &shown)?, b"abcd");
        db.record_malware_scan(100, &shown, Some("Blocked"))?;
        assert!(drag(&g, 100, &shown).is_err());
        let encrypted = b"Content-Type: application/pkcs7-mime; smime-type=enveloped-data\r\n\r\nopaque";
        assert!(crypto::for_drag(encrypted).unwrap_err().to_string().contains("Save As"));
        std::fs::write(path, config)?;
        g.cfg.replace(Arc::new(Config::load(path)?));
        db.store_body(folder, 101, encrypted)?;
        let error = drag(&g, 101, &store::digest(encrypted)).unwrap_err();
        assert!(error.to_string().contains("Save As"), "{error}");
        Ok(())
    }

    #[test]
    #[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
    fn rapid_preview_changes_keep_latest_body_and_scan_gate() -> anyhow::Result<()> {
        #[track_caller]
        fn wait(ready: impl Fn() -> bool) {
            let start = std::time::Instant::now();
            while !ready() {
                assert!(start.elapsed() < Duration::from_secs(10), "preview timed out");
                glib::MainContext::default().iteration(false);
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        let home = std::path::PathBuf::from(std::env::var("THURN_HOME")?);
        assert!(home.is_absolute() && home.read_dir()?.next().is_none());
        let paths = Paths::discover()?;
        assert_eq!(paths.config_file, home.join("config.toml"));
        std::fs::write(
            &paths.config_file,
            r#"
[[account]]
name="test"
trusted_auth="test.example"
[[account.identity]]
address="test@example.org"
[account.imap]
host="127.0.0.1"
port=1
user="test"
[account.auth]
method="password"
password="unused"
[filters]
spam="off"
virus="auto"
"#,
        )?;
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;
        #[cfg(unix)]
        std::fs::set_permissions(&paths.config_file, std::fs::Permissions::from_mode(0o600))?;
        let mut db = Store::open(&paths)?;
        let folder = db.upsert_folder("test", "INBOX", None, Some("inbox"), true)?;
        let headers = (1..=600)
            .map(|id| {
                let mut h = store::parse_header(id, b"Subject: Test\r\n\r\n", Some(id as i64), 50, store::SEEN);
                if id == 199 { h.message_id = Some("prior".into()); }
                if id == 201 { h.refs = "prior".into(); }
                h
            })
            .collect::<Vec<_>>();
        db.insert_headers(folder, &headers)?;
        let raw = FILES;
        db.store_body(folder, 600, b"Subject: Previous\r\n\r\nPrevious message")?;
        db.store_body(folder, 200, raw)?;
        let pending = String::from_utf8(raw.to_vec())?.replace("Subject: Files", "Subject: Pending files");
        db.store_body(folder, 201, pending.as_bytes())?;
        let hash = store::digest(raw);
        db.record_malware_scan(200, &hash, Some("Test verdict"))?;
        gtk::init()?;
        let app = gtk::Application::builder()
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        app.register(gio::Cancellable::NONE)?;
        crate::build(&app, None, None, None, None)?;
        let g = crate::GUI.with(|g| g.borrow().clone()).unwrap();
        g.network.set_online(false);
        wait(|| g.list.is_paged() && g.list.len() == 599);
        g.list.go_to(201);
        wait(|| !g.preview.empty.is_visible() && g.preview.subject.text() == "Pending files");
        let has_scanner = thurn_mail::filters::Filters::detect(&g.cfg(), &paths).has_scanner();
        assert_eq!(g.preview.attachments.is_sensitive(), !has_scanner);
        let banner = g.preview.banners.last_child().expect("scan banner");
        let button = banner.last_child().and_downcast::<gtk::Button>().expect("Scan button");
        assert!(banner.is_visible() && button.is_sensitive(), "banner {} parent {} preview {} button {} sensitive {} label {:?}",
            banner.get_visible(), g.preview.banners.get_visible(), g.preview.root.is_visible(), button.get_visible(), button.is_sensitive(), button.label());
        assert_eq!(button.label().as_deref(), Some("Scan"));
        let p = &g.preview;
        assert!(p.attach_bar.bar.is_visible() && p.attachments.first_child().is_none());
        assert!(p.conversation_bar.bar.is_visible() && p.conversation.first_child().is_none());
        let disclosure = &p.conversation_bar.bar;
        assert_eq!(disclosure.parent(), p.subject.parent());
        assert_eq!(disclosure.label_widget().and_downcast::<gtk::Label>().unwrap().text(), "2 messages");
        p.attach_bar.bar.set_expanded(true);
        let tile = p.attachments.first_child().expect("attachment tile");
        assert!(!p.rescan.button.get_visible());
        assert_eq!(tile.is_sensitive(), !has_scanner);
        let status = |value: &str| crate::local_pim_test::find(&tile, &|l: &gtk::Label| l.text().contains(value)).is_some();
        assert!(status(if has_scanner { "Scan first" } else { "Unscanned" }));
        p.attach_bar.bar.set_expanded(false);
        p.attach_bar.bar.set_expanded(true);
        assert_eq!(p.attachments.first_child(), Some(tile.clone()));
        disclosure.emit_by_name::<()>("activate", &[]);
        wait(|| p.conversation.is_mapped());
        let member = p.conversation.first_child().expect("conversation member");
        assert!(member.next_sibling().is_none());
        disclosure.emit_by_name::<()>("activate", &[]);
        assert!(!p.conversation.is_mapped());
        disclosure.emit_by_name::<()>("activate", &[]);
        assert_eq!(p.conversation.first_child(), Some(member));
        let pending_hash = store::digest(pending.as_bytes());
        assert!(drag(&g, 201, &pending_hash).is_err());
        assert_eq!(db.malware_scan(&pending_hash)?, None);
        db.record_malware_scan(201, &pending_hash, None)?;
        wait(|| !banner.is_visible() && g.preview.attachments.is_sensitive());
        assert!(p.rescan.button.get_visible() && p.rescan.button.is_sensitive());
        assert_eq!(p.rescan.button.label().as_deref(), Some("Rescan Attachments"));
        assert!(status("Scanned"));
        assert_eq!(drag(&g, 201, &pending_hash)?, b"abcd");
        assert!(drag(&g, 201, "stale preview").is_err());
        for on in [false, true] {
            gtk::prelude::WidgetExt::activate_action(&g.window, "win.threads", None).unwrap();
            wait(|| g.rows.load.borrow().is_none() && g.list.selected().is_some_and(|r| r.id == 201));
            wait(|| !p.holding_content() && !p.empty.is_visible());
            assert_eq!(disclosure.get_visible(), on);
            assert_eq!(p.subject.text(), "Pending files");
        }
        let mut reply = store::parse_header(700, b"Subject: Test\r\n\r\n", Some(700), 50, store::SEEN);
        reply.refs = "prior".into();
        db.insert_headers(folder, &[reply])?;
        g.refresh_rows();
        let count = disclosure.label_widget().and_downcast::<gtk::Label>().unwrap();
        wait(|| count.text() == "3 messages");
        assert_eq!(p.subject.text(), "Pending files");
        g.list.go_to(600);
        g.list.go_to(200);
        wait(|| !g.preview.empty.is_visible() && g.preview.subject.text() == "Files");
        let buf = g.preview.text.buffer();
        assert!(
            buf.text(&buf.start_iter(), &buf.end_iter(), false)
                .contains("latest message")
        );
        assert!(!g.preview.attachments.is_sensitive());
        assert!(banner.is_visible() && !button.get_visible());
        assert!(banner.has_css_class("bad"));
        assert!(p.scan.label.text().contains("All attachments blocked"));
        assert!(p.scan.label.text().contains("Test verdict"));
        assert!(!p.scan.label.text().contains("test.pdf"), "legacy results have no known filename");
        assert!(p.rescan.button.get_visible() && p.rescan.button.is_sensitive());
        assert!(p.conversation.first_child().is_none() && !p.conversation_bar.bar.get_visible());
        assert!(p.attachments.first_child().is_none() && !p.attach_bar.bar.is_expanded());
        if std::env::var_os("THURN_TEST_CLAMAV").is_some() {
            p.attach_bar.bar.set_expanded(true);
            p.rescan.button.emit_clicked();
            assert!(!p.rescan.button.is_sensitive() && !p.attachments.is_sensitive());
            wait(|| db.malware_scan(&hash).unwrap() == Some(None) && g.manual_scan.borrow().is_none());
            assert!(g.activity.borrow().iter().any(|e| e.text.contains("rescan finished") && e.text.contains("Selected message — no threats found")));
        } else {
            db.record_malware_scan(200, &hash, None)?;
            g.show_selected(true);
        }
        // The verdict watcher can enable the files before the asynchronous
        // preview refresh has restored the rescan action.
        wait(|| g.preview.attachments.is_sensitive() && p.rescan.button.is_sensitive());
        let body_ready = std::rc::Rc::new(Cell::new(false));
        let observed = body_ready.clone();
        let text = buf.clone();
        let handler = p.subject.connect_label_notify(move |subject| {
            if subject.text() == "Previous" {
                observed.set(text.text(&text.start_iter(), &text.end_iter(), false).contains("Previous message"));
            }
        });
        g.list.go_to(600);
        assert!(!p.empty.is_visible() && p.subject.text() == "Files");
        assert!(p.holding_content());
        assert!(buf.text(&buf.start_iter(), &buf.end_iter(), false).contains("latest message"));
        wait(|| g.preview.subject.text() == "Previous");
        p.subject.disconnect(handler);
        assert!(body_ready.get(), "the new text must be installed before its subject");
        assert!(!p.holding_content());
        g.list.go_to(599);
        assert!(!g.preview.empty.is_visible() && g.preview.subject.text() == "Previous");
        wait(|| g.preview.empty.text().contains("Offline"));
        assert!(g.preview.empty.is_visible());
        g.list.go_to(600);
        wait(|| !p.empty.is_visible() && !p.holding_content());
        g.network.set_online(true);
        g.list.go_to(599);
        assert!(!p.empty.is_visible() && p.subject.text() == "Previous");
        wait(|| p.empty.is_visible() && p.retry.get_visible() && p.empty.text().contains("Couldn’t download"));
        g.network.set_online(false);
        p.retry.emit_clicked();
        wait(|| p.empty.text().contains("Offline") && p.retry.get_visible());
        db.store_body(folder, 599, b"Subject: Recovered\r\n\r\nAvailable now")?;
        p.retry.emit_clicked();
        wait(|| !p.empty.is_visible() && p.subject.text() == "Recovered");
        assert!(!p.retry.get_visible());
        if std::env::var_os("THURN_TEST_CLAMAV").is_some() {
            assert!(g.folders.select_folder(folder));
            let section = gio::Menu::new();
            g.scan_menu(&section, g.folders.selected().as_ref());
            assert_eq!(section.n_items(), 1);
            gtk::prelude::WidgetExt::activate_action(&g.window, "win.rescan-account", None)?;
            wait(|| g.manual_scan.borrow().is_none());
            assert!(g.activity.borrow().iter().any(|e| e.text.contains("rescan finished") && e.text.contains("2 of 2")));
        }
        check_invitation_switching(&g, &mut db, folder)?;
        check_inline_images(&g, &paths, &db)?;
        g.window.close();
        Ok(())
    }

    fn check_invitation_switching(g: &std::rc::Rc<Gui>, db: &mut Store, folder: i64) -> anyhow::Result<()> {
        let p = &g.preview;
        let mut event = invite::parse(concat!(
            "BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nBEGIN:VEVENT\r\nUID:test\r\n",
            "DTSTART:20270101T120000Z\r\nSUMMARY:First\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
        )).unwrap();
        // An external invite asks which account received it.
        g.set_invite(p, None, Some((invite::InvitationPreview::Complete(event.clone()), vec![])));
        let head = p.invite.first_child().and_downcast::<gtk::Label>().unwrap();
        let choices = p.invite.last_child().unwrap();
        assert!(head.text().contains("First") && choices.first_child().is_some());
        p.show_status("Loading");
        assert!(!p.invite.get_visible() && choices.first_child().is_none());
        let local = thurn_app::config::LOCAL_PIM;
        let id = g.store.upsert_calendar(local, "/one", "One", "", false, false).unwrap();
        g.store.upsert_calendar(local, "/two", "Two", "", false, false).unwrap();
        event.receiving_account = "test".into();
        g.set_invite(p, Some("test".into()), Some((invite::InvitationPreview::Complete(event.clone()), vec![])));
        assert!(head.text().contains(&g.account_label("test")));
        let start = event.start.unwrap().in_zone(thurn_pim::calendar::Tz::LOCAL);
        assert!(head.text().contains(&start.strftime("%H:%M %Z").to_string()));
        let row = head.next_sibling().unwrap();
        let which = row.first_child().and_downcast::<gtk::DropDown>().unwrap();
        let action = which.next_sibling().and_downcast::<gtk::Button>().unwrap();
        assert_eq!(action.label().as_deref(), Some("Add to Calendar"));
        g.store.put_event(id, "saved", "1", &event.ical.to_string().replace("First", "Saved title")).unwrap();
        g.refresh_invitations();
        assert_eq!(action.label().as_deref(), Some("Show in Calendar"));
        let saved = which.selected();
        which.set_selected(1 - saved);
        assert_eq!(action.label().as_deref(), Some("Add to Calendar"));
        which.set_selected(saved);
        assert_eq!(action.label().as_deref(), Some("Show in Calendar"));
        action.emit_clicked();
        let window = g.windows.calendar.borrow().as_ref().unwrap().window.clone();
        fn shows_saved_title(w: &gtk::Widget) -> bool {
            if w.downcast_ref::<gtk::Entry>().is_some_and(|e| e.text() == "Saved title") {
                return true;
            }
            let mut child = w.first_child();
            while let Some(c) = child {
                if c.get_visible() && shows_saved_title(&c) { return true; }
                child = c.next_sibling();
            }
            false
        }
        assert!(window.get_visible() && shows_saved_title(window.upcast_ref()));
        assert_eq!(g.store.events(Some(id)).unwrap().len(), 1);
        window.close();
        for method in ["CANCEL", "REPLY"] {
            event.method = method.into();
            g.set_invite(p, Some("test".into()), Some((invite::InvitationPreview::Complete(event.clone()), vec![])));
            let note = row.next_sibling().and_downcast::<gtk::Label>().unwrap();
            assert!(note.text().contains("Saved title") && note.text().contains("original message"));
            assert!(!action.get_visible() && !row.get_visible());
        }
        // Pass stored mail through the reader. Switching to an unverified copy
        // must clear the action from the preceding verified message.
        for (uid, method, organizer, label) in [
            (601, "CANCEL", "alice@example.net", "Remove from Calendar"),
            (603, "REPLY", "test@example.org", "Update Event"),
        ] {
            let sender = if method == "CANCEL" { organizer } else { "bob@example.net" };
            let saved = format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:test\r\nSUMMARY:Saved title\r\n\
                DTSTART:20270101T120000Z\r\nDTEND:20270101T130000Z\r\nORGANIZER:mailto:{organizer}\r\n\
                ATTENDEE;PARTSTAT=NEEDS-ACTION:mailto:bob@example.net\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n");
            db.put_event(id, "saved", method, &saved)?;
            let change = saved.replace("VERSION:2.0", &format!("VERSION:2.0\r\nMETHOD:{method}"))
                .replace("NEEDS-ACTION", "ACCEPTED");
            for (uid, verdict) in [(uid, "pass"), (uid + 1, "fail")] {
                let raw = format!("Authentication-Results: mx.test.example; dmarc={verdict} header.from=example.net\r\n\
                    From: {sender}\r\nMessage-ID: <{uid}@example.net>\r\nMIME-Version: 1.0\r\n\
                    Content-Type: text/calendar; method={method}\r\n\r\n{change}");
                db.insert_headers(folder, &[store::parse_header(uid, raw.as_bytes(), Some(1), raw.len() as u32, store::SEEN)])?;
                db.store_body(folder, uid, raw.as_bytes())?;
                let req = Request {
                    paths: g.paths.clone(), cfg: g.cfg(), history: g.contacts.history(), file: None,
                    row: db.row(db.ids_for_uids(folder, &[uid])?[0])?.unwrap(), account: "test".into(),
                    choice: Choice::Text, cancelled: Arc::default(),
                    blitz: cfg!(feature = "blitz"), original: true,
                };
                let ready = std::thread::spawn(move || anyhow::Ok(Ready::from(req.prepare_message()?.unwrap()))).join().unwrap()?;
                g.set_invite(p, Some("test".into()), ready.invite);
                let note = row.next_sibling().and_downcast::<gtk::Label>().unwrap();
                if verdict == "pass" {
                    assert!(row.get_visible() && action.get_visible(), "{}", note.text());
                    assert_eq!(action.label().as_deref(), Some(label));
                } else {
                    assert!(note.text().contains("didn't confirm"), "{}", note.text());
                    assert!(!action.get_visible() && !row.get_visible());
                }
            }
            assert_eq!(db.events(Some(id))?[0].data, saved);
        }
        event.summary = "Second".into();
        g.set_invite(p, Some("test".into()), Some((invite::InvitationPreview::Incomplete(event), vec![])));
        g.refresh_invitations();
        assert_eq!(p.invite.first_child().unwrap(), head);
        assert!(head.text().contains("Second") && !choices.get_visible());
        g.set_invite(p, None, None);
        assert!(!p.invite.get_visible());
        Ok(())
    }

    fn check_inline_images(g: &std::rc::Rc<Gui>, paths: &Paths, db: &Store) -> anyhow::Result<()> {
        // Exercise the same immutable texture handoff used by the async reader.
        let image = Arc::new(concat!(
            "Subject: Image\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n",
            "--b\r\nContent-Type: text/plain\r\n\r\nText\r\n",
            "--b\r\nContent-Type: text/html\r\n\r\n<img src=\"cid:dot\">\r\n",
            "--b\r\nContent-Type: image/png; name=dot.png\r\nContent-ID: <dot>\r\n",
            "Content-Disposition: inline\r\nContent-Transfer-Encoding: base64\r\n\r\n",
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=\r\n--b--\r\n"
        ).as_bytes().to_vec());
        let prepare = |choice| -> anyhow::Result<Ready> {
            let req = Request {
                paths: paths.clone(), cfg: g.cfg(), history: g.contacts.history(),
                file: Some(image.clone()), row: db.row(200)?.unwrap(), account: "test".into(),
                choice, cancelled: Arc::default(),
                blitz: cfg!(feature = "blitz"), original: true,
            };
            std::thread::spawn(move || anyhow::Ok(Ready::from(req.prepare_message()?.unwrap()))).join().unwrap()
        };
        assert!(prepare(Choice::Text)?.images.is_empty());
        #[cfg(feature = "blitz")]
        let has_image = |page: HtmlPage| match page {
            HtmlPage::Blitz(input) => input.images.contains_key("dot"),
            HtmlPage::Displayed => unreachable!(),
        };
        #[cfg(feature = "blitz")]
        assert!(!has_image(prepare(Choice::Html)?.page.unwrap()));
        db.record_malware_scan(200, &store::digest(&image), None)?;
        let text = prepare(Choice::Text)?;
        #[cfg(feature = "blitz")]
        assert!(text.images.is_empty() && matches!(text.page, Some(HtmlPage::Blitz(_))));
        #[cfg(not(feature = "blitz"))]
        assert_eq!(text.images.len(), 1);
        #[cfg(feature = "blitz")]
        {
            let mut html = prepare(Choice::Html)?;
            assert!(has_image(html.page.take().unwrap()) && html.images.is_empty());
            // A failed prepare discards the page before handing it to the pane.
            g.display_ready(&g.main_pane(), &db.row(200)?.unwrap(), html);
            assert!(!g.preview.original_btn.get_visible());
            let text = g.preview.text.buffer();
            assert!(text.text(&text.start_iter(), &text.end_iter(), false).contains("HTML preview unavailable"));
        }
        Ok(())
    }
}

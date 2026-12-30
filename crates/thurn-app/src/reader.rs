//! Message preparation for a reader pane, off the main thread.
//! Each pane owns one cancellable job.
pub mod attachments;
pub mod actions;
use crate::{Paths, checks, compose, config::Config, crypto, store::{self, Row, Store}};
use mail_parser::MessageParser;
use std::{
    cell::{Cell, RefCell},
    sync::{Arc, atomic::{AtomicBool, Ordering}},
    time::{Duration, Instant},
};
use thurn_pim::invite;
use thurn_render::{Choice, Kind, Rendered, Shown};
use thurn_store::attachments::{Attachment, PreviewMime};

#[derive(Default)]
pub struct Job {
    cancellation: Cancellation,
    last_selection: Cell<Option<Instant>>,
}

#[derive(Default)]
pub struct Cancellation {
    current: RefCell<Option<Arc<AtomicBool>>>,
}

impl Cancellation {
    pub fn cancel(&self) {
        if let Some(flag) = self.current.take() {
            flag.store(true, Ordering::Release);
        }
    }

    pub fn current(&self) -> Arc<AtomicBool> {
        self.current.borrow().as_ref().unwrap().clone()
    }

    pub fn start(&self) -> Arc<AtomicBool> {
        self.cancel();
        let flag = Arc::new(AtomicBool::new(false));
        self.current.replace(Some(flag.clone()));
        flag
    }

}

impl Drop for Cancellation {
    fn drop(&mut self) { self.cancel(); }
}

impl Job {
    pub fn cancel(&self) { self.cancellation.cancel(); }
    pub fn current(&self) -> Arc<AtomicBool> { self.cancellation.current() }
    pub fn start(&self) -> Arc<AtomicBool> { self.cancellation.start() }

    /// Keep single selections responsive. During a run of selection changes,
    /// wait for a pause longer than the key repeat interval before reading mail.
    pub fn selection_delay(&self, now: Instant) -> Duration {
        const QUIET: Duration = Duration::from_millis(135);
        match self.last_selection.replace(Some(now)) {
            Some(last) if now.duration_since(last) < QUIET => QUIET,
            _ => Duration::ZERO,
        }
    }
}

pub struct Request {
    pub paths: Paths,
    pub cfg: Arc<Config>,
    pub history: Arc<checks::History>,
    pub file: Option<Arc<Vec<u8>>>,
    pub row: Row,
    pub account: String,
    pub choice: Choice,
    /// The front end has the HTML worker. Without it HTML becomes text here.
    pub blitz: bool,
    pub original: bool,
    pub cancelled: Arc<AtomicBool>,
}

pub enum ScanBanner {
    Pending,
    Unavailable,
    Blocked(String),
}

/// Input for the HTML worker.
pub enum Page {
    Text(thurn_render::Bodies),
    Html { html: String, original: bool, inline: Vec<(String, String, Vec<u8>)> },
}

pub struct Ready {
    pub report: crypto::Report,
    pub checks: anyhow::Result<checks::Report>,
    /// SVG logo of a sender the account's server checked (BIMI).
    pub logo: Option<Vec<u8>>,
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
    pub page: Option<Page>,
    pub shared: Vec<thurn_mail::sharing::Link>,
    pub items: Vec<Attachment>,
    /// Name and encoded bytes of approved inline images.
    pub images: Vec<(String, Vec<u8>)>,
    pub hash: String,
    pub scan: Option<ScanBanner>,
}

impl Request {
    fn check(&self) -> anyhow::Result<()> {
        anyhow::ensure!(!self.cancelled.load(Ordering::Acquire), "preview cancelled");
        Ok(())
    }

    pub fn prepare(&self) -> anyhow::Result<Option<Ready>> {
        let timer = crate::profile::Timer::start();
        let result = self.prepare_message();
        let stage = match &result {
            Ok(Some(_)) => "preview_ready",
            Ok(None) => "preview_missing",
            Err(_) if self.cancelled.load(Ordering::Acquire) => "preview_cancelled",
            Err(_) => "preview_failed",
        };
        timer.record(stage, 1);
        result
    }

    pub fn prepare_message(&self) -> anyhow::Result<Option<Ready>> {
        self.check()?;
        let mut store = crate::profile::timed("preview_database_open", || Store::open_browser(&self.paths))?;
        store.cancel_reads_when(self.cancelled.clone())?;
        let data;
        let (raw, digest) = match &self.file {
            Some(file) => (file.as_slice(), None),
            None => {
                let Some((body, hash)) = crate::profile::timed("preview_body_read", || store.load_preview_body(self.row.id, &self.cancelled))? else {
                    return Ok(None);
                };
                data = body;
                (data.as_slice(), Some(hash))
            }
        };
        self.check()?;
        let opened = crate::profile::timed("preview_message_security", || crypto::open_quiet(raw));
        let report = opened.report;
        let sealed = report.decrypt_error.is_some() || report.locked;
        self.check()?;
        let shown = opened.display.as_deref().unwrap_or(raw);
        let hash = digest.filter(|_| opened.display.is_none()).unwrap_or_else(|| store::digest(shown));
        // An inline image is still an attachment. Don't pass it to either
        // a page or an image decoder until this exact message is cleared.
        let verdict = if sealed || self.cfg.filters.virus == crate::config::ClamMode::Off {
            Some(None)
        } else {
            store.malware_scan(&hash)?
        };
        let allow_images = !sealed && verdict == Some(None);
        let mime = crate::profile::timed("preview_mime", || if allow_images && (!self.blitz || self.original && self.choice == Choice::Html) {
            PreviewMime::new(shown)
        } else {
            PreviewMime::for_index(if sealed { &[] } else { shown })
        });
        self.check()?;
        let parser = MessageParser::default();
        let msg = if sealed {
            parser.parse_headers(shown)
        } else {
            parser.parse(mime.raw())
        };
        self.check()?;
        let checks = crate::profile::timed("preview_sender_checks", || if self.file.is_some() {
            Ok(checks::Report::default())
        } else {
            let evaluate = || {
                // Always check the outer message, even for decrypted previews.
                if opened.display.is_none() && !sealed {
                    checks::evaluate_parsed(&store, &self.cfg, &self.history, self.row.id, msg.as_ref())
                } else {
                    checks::evaluate(&store, &self.cfg, &self.history, self.row.id, raw)
                }
            };
            checks::cached(&store, &self.cfg, self.row.id, evaluate)
                .and_then(|cached| cached.map_or_else(evaluate, Ok))
        });
        self.check()?;
        // Use the delivery headers even when the displayed body was decrypted or
        // the checks came from a cached report created by an older version.
        let missing_dmarc = checks.as_ref().map_or(true, |r| r.needs_dmarc_notice())
            && !self.cfg.account(&self.account).is_ok_and(|account| {
                let internal = |m: &mail_parser::Message| checks::internal_delivery(&store, self.row.id, account, m);
                if opened.display.is_some() {
                    parser.parse_headers(raw).as_ref().is_some_and(internal)
                } else {
                    msg.as_ref().is_some_and(internal)
                }
            });
        // Fastmail checked the logo against the brand's certificate on arrival.
        // Use the delivery headers, not those of a decrypted inner message.
        let logo = self.file.is_none().then(|| self.cfg.account(&self.account).ok()).flatten().and_then(|account| {
            let outer = opened.display.is_some().then(|| parser.parse_headers(raw)).flatten();
            outer.as_ref().or(msg.as_ref()).and_then(|m| checks::brand_logo(m, &checks::trust_for(account)))
        });
        let special = store.folder_special(self.row.folder_id)?;
        let schedule = if special.as_deref() == Some("drafts") {
            store.row(self.row.id)?.and_then(|r| r.draft_schedule)
        } else {
            None
        };
        let (name, email) = msg
            .as_ref()
            .and_then(|m| m.from())
            .and_then(|a| a.first())
            .map(|a| {
                (
                    thurn_base::visible_text(a.name().or(a.address()).unwrap_or("")).into_owned(),
                    thurn_base::visible_text(a.address().unwrap_or("")).into_owned(),
                )
            })
            .unwrap_or_else(|| (self.row.sender.clone(), String::new()));
        use thurn_render::address_list as address;
        let mut to = address(msg.as_ref().and_then(|m| m.to()));
        let cc = address(msg.as_ref().and_then(|m| m.cc()));
        if !cc.is_empty() {
            to.push_str(&format!("   Cc {cc}"));
        }
        let to = thurn_base::visible_text(&to).into_owned();
        let subject = thurn_base::visible_text(msg
            .as_ref()
            .and_then(|m| m.subject())
            .unwrap_or(&self.row.subject))
            .into_owned();
        let visible = msg.as_ref().filter(|_| !sealed);
        self.check()?;
        let invite = visible.and_then(|m| {
            let mut invite = invite::parsed_calendar_part(m, &self.account, true)?;
            if self.file.is_none() && let invite::InvitationPreview::Complete(inv) = &mut invite {
                inv.check_message(&self.cfg, &store, self.row.id);
            }
            let end = m.root_part().offset_body() as usize;
            Some((invite, mime.raw().get(..end)?.to_vec()))
        });
        let list = visible.and_then(compose::parsed_list_info);
        let bodies = visible.map(thurn_render::parsed_bodies);
        let shared = bodies.as_ref().and_then(|b| b.text.as_deref())
            .map(|t| thurn_mail::sharing::links(t, &self.paths, self.file.is_none() && special.as_deref()==Some("sent"))).unwrap_or_default();
        let bodies = bodies.map(|b| b.for_display());
        let has_html = bodies.as_ref().is_some_and(|b| b.html.is_some());
        let body = if sealed {
            Shown {
                rendered: thurn_render::text_to_rendered("(encrypted)"),
                ..Default::default()
            }
        } else {
            bodies.as_ref().map(|b| {
                if self.blitz {
                    // Never parse HTML here. Keep the sender's plain part available
                    // even if the sandbox cannot start or the worker times out.
                    return Shown {
                        html: has_html && self.choice == Choice::Html,
                        both: has_html && b.text.as_ref().is_some_and(|t| !t.is_empty()),
                        rendered: thurn_render::text_to_rendered(b.text.as_deref().unwrap_or("No plain text part is available.")),
                        auto_reason: None,
                    };
                }
                if self.choice != Choice::Html || !has_html {
                    return Shown {
                        rendered: thurn_render::quotable_body(b),
                        both: has_html && b.text.is_some(),
                        ..Default::default()
                    };
                }
                thurn_render::render_bodies(b, 110, self.choice)
            }).unwrap_or_default()
        };
        self.check()?;
        let page = visible.filter(|_| self.blitz).zip(bodies).and_then(|(message, bodies)| {
            if !body.html { return Some(Page::Text(bodies)); }
            let html = bodies.html?;
            let inline = if self.original && allow_images { thurn_render::parsed_inline_parts(message) } else { Vec::new() };
            Some(Page::Html { html, original: self.original, inline })
        });
        self.check()?;
        let items = visible.map(|m| mime.attachments(m)).unwrap_or_default();
        // The HTML viewer handles the approved inline parts in its own page.
        // Never decode a second set for the hidden text pane.
        let text_pane = page.is_none();
        let mut images = Vec::new();
        if let Some(m) = visible.filter(|_| allow_images && text_pane) {
            let mut parts = thurn_render::mime::attachments(m);
            for item in items.iter().filter(|a| !a.on_server) {
                let Some(part) = parts.find(|p| !p.is_content_type("message", "external-body")) else {
                    break;
                };
                if item.content_type.starts_with("image/")
                    && item.size < 20 << 20
                    && (part.content_id().is_some() || !part.content_disposition().is_some_and(|d| d.is_attachment()))
                {
                    self.check()?;
                    images.push((item.name.clone(), thurn_render::mime::contents(&part).into_owned()));
                }
            }
        }
        self.check()?;
        let scan = (!items.is_empty() && !allow_images).then(|| {
            match verdict.flatten() {
                Some(signature) => ScanBanner::Blocked(signature),
                None if thurn_mail::filters::Filters::detect(&self.cfg, &self.paths).has_scanner() => ScanBanner::Pending,
                None => ScanBanner::Unavailable,
            }
        });
        Ok(Some(Ready {
            shared,
            report,
            checks,
            logo,
            missing_dmarc,
            special,
            schedule,
            name,
            email,
            to,
            subject,
            invite,
            list,
            body,
            has_html,
            page,
            items,
            images,
            hash,
            scan,
        }))
    }
}

pub fn conversation(
    paths: &Paths,
    id: i64,
    cancel: &AtomicBool,
) -> anyhow::Result<Option<thurn_render::Rendered>> {
    let store = Store::open_browser(paths)?;
    let Some((raw, _)) = store.load_preview_body(id, cancel)? else {
        return Ok(None);
    };
    let opened = crypto::open_quiet(&raw);
    if cancel.load(Ordering::Acquire) {
        return Ok(None);
    }
    if opened.report.locked || opened.report.decrypt_error.is_some() {
        return Ok(Some(thurn_render::text_to_rendered("(encrypted)")));
    }
    let mime = PreviewMime::for_index(opened.display.as_deref().unwrap_or(&raw));
    Ok(Some(
        thurn_render::render_message(mime.raw(), 110, Choice::Auto).rendered,
    ))
}

/// Collapse quoted text in conversations because adjacent messages already contain the original.
pub fn fold_quotes(r: &Rendered) -> Rendered {
    let mut out = Rendered { links: r.links.clone(), lines: vec![] };
    let mut quoted = 0;
    let flush = |out: &mut Rendered, n: &mut usize| {
        if *n > 0 {
            out.lines.push(vec![(format!("… {} quoted line{}", n, if *n == 1 { "" } else { "s" }), Kind::Image)]);
            *n = 0;
        }
    };
    for line in &r.lines {
        let text: String = line.iter().map(|(t, _)| t.as_str()).collect();
        if text.trim_start().starts_with('>') {
            quoted += 1;
        } else {
            flush(&mut out, &mut quoted);
            out.lines.push(line.clone());
        }
    }
    flush(&mut out, &mut quoted);
    out
}

/// Sender history and authentication, apart from attachment threats.
pub struct SenderInfo {
    pub summary: String,
    pub detail: String,
    pub severity: u8,
}

pub fn sender_info(missing: bool, report: Option<&checks::Report>) -> Option<SenderInfo> {
    use checks::SenderNotice;
    let mut summary = Vec::new();
    let mut detail = Vec::new();
    let mut severity = 0;
    if missing {
        summary.push("ⓘ  Sender verification is incomplete".to_owned());
        detail.push("Thurn found no trusted DMARC result. This can happen with forwarded mail. It doesn’t mean the sender failed a check.".to_owned());
    }
    for finding in report.into_iter().flat_map(|r| &r.findings) {
        if finding.level == 0 {
            detail.push(finding.text.clone());
            continue;
        }
        match finding.sender_notice() {
            Some(SenderNotice::FirstContact(from)) => {
                summary.push(format!("✉  First email from {from}"));
                detail.push("Thurn hasn’t seen earlier correspondence with this sender in your local mail history.".into());
            }
            Some(SenderNotice::Unconfirmed(domain)) => {
                summary.push(format!("ⓘ  Your server couldn’t verify {domain}"));
                detail.push("Your mail server returned no conclusive result for this sender domain. Check the address before replying or opening links.".into());
            }
            Some(SenderNotice::Failed) => {
                summary.push("✘  Your mail server reported a failed sender check".into());
                detail.push(finding.text.clone());
            }
            None => continue,
        }
        severity = severity.max(finding.level);
    }
    if summary.is_empty() { return None; }
    Some(SenderInfo {
        summary: thurn_base::visible_text(&summary.join("\n")).into_owned(),
        detail: thurn_base::visible_text(&detail.join("\n\n")).into_owned(),
        severity,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_omits_inline_payload_but_keeps_attachment_metadata() -> anyhow::Result<()> {
        let s = crate::headless::Session::new(1)?;
        let raw = b"From: sender@example.org\r\nList-Id: test.example\r\nContent-Type: multipart/related; boundary=b\r\n\r\n--b\r\nContent-Type: text/html\r\n\r\n<p>Hello</p><img src=\"cid:logo\">\r\n--b\r\nContent-Type: image/png; name=logo.png\r\nContent-ID: <logo>\r\nContent-Transfer-Encoding: base64\r\n\r\nYWJjZA==\r\n--b--\r\n";
        let mut cfg = (*s.app.cfg()).clone();
        cfg.filters.virus = crate::config::ClamMode::Off;
        let mut req = Request { paths: s.app.paths.clone(), cfg: Arc::new(cfg),
            history: s.app.contacts.history(), file: Some(Arc::new(raw.to_vec())),
            row: s.db.row(1)?.unwrap(), account: "first".into(), choice: Choice::Html,
            blitz: true, original: false, cancelled: Arc::new(AtomicBool::new(false)) };
        let clean = req.prepare()?.unwrap();
        assert!(matches!(clean.page, Some(Page::Html { ref inline, .. }) if inline.is_empty()));
        assert_eq!(clean.items[0].size, 4);
        assert_eq!(clean.list.unwrap().id.as_deref(), Some("test.example"));
        req.original = true;
        let original = req.prepare()?.unwrap();
        assert!(matches!(original.page, Some(Page::Html { ref inline, .. }) if inline.len() == 1 && inline[0].2 == b"abcd"));
        assert_eq!(original.items[0].size, clean.items[0].size);
        Ok(())
    }

    #[test]
    fn selection_bursts_wait_for_a_pause_then_reset() {
        let job = Job::default();
        let start = Instant::now();
        let delay = |ms| job.selection_delay(start + Duration::from_millis(ms));
        assert_eq!(delay(0), Duration::ZERO);
        for ms in [25, 75, 175, 275, 375] {
            job.cancel();
            assert_eq!(delay(ms), Duration::from_millis(135));
        }
        assert_eq!(delay(555), Duration::ZERO);
    }

    #[test]
    fn cancellation_is_scoped_to_one_pane() {
        let main = Job::default();
        let window = Job::default();
        let first = main.start();
        let independent = window.start();
        let next = main.start();
        assert!(first.load(Ordering::Acquire));
        assert!(!next.load(Ordering::Acquire));
        main.cancel();
        assert!(next.load(Ordering::Acquire));
        assert!(!independent.load(Ordering::Acquire));
        drop(window);
        assert!(independent.load(Ordering::Acquire));
    }

    #[test]
    fn sender_notices_distinguish_missing_results_and_failures() {
        use checks::{History, Seen, Trust, check};
        let show = |result: &str, seen| {
            let raw = format!("Authentication-Results: mx.test.example; {result}\r\nFrom: Alice <alice@bank.example>\r\n\r\nHello");
            let report = check(raw.as_bytes(), &Trust::Server("test.example".into()), &History::default(),
                Seen { address: Some(seen), domain: Some(seen) });
            sender_info(report.needs_dmarc_notice(), Some(&report))
        };
        let info = show("dkim=pass header.d=bank.example", 3).unwrap();
        assert!(info.severity < 2 && info.summary.contains("incomplete") && info.detail.contains("DMARC") && info.detail.contains("DKIM"));
        let info = show("dmarc=fail header.from=bank.example", 3).unwrap();
        assert!(info.severity >= 3 && info.summary.contains("failed") && info.detail.contains("bank.example"));
        let info = show("dmarc=pass header.from=bank.example", 0).unwrap();
        assert!(info.severity < 2 && info.summary.contains("First email"));
        assert!(show("dmarc=pass header.from=bank.example", 3).is_none());
    }
}

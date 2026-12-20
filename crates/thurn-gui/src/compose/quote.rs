//! Keep the two source alternatives only while the quoted block is intact.
use super::*;
use crate::richtext::RichEditor;
use thurn_core::compose::RichQuote;
use thurn_core::config::{ComposePrefs, Format, ReplyFormat};

pub(crate) struct Response {
    pub(super) original: OriginalMessage,
    pub(super) quote: Option<Box<RichQuote>>,
}

impl Compose {
    /// Wait for the isolated Clean pass before exposing an editable quote.
    /// Nothing can replace the user's edits after the window opens.
    pub(crate) fn respond(
        gui: &Rc<Gui>,
        mut draft: Draft,
        original: OriginalMessage,
        kind: Option<ReplyKind>,
    ) {
        let Some(mut source) = draft.rich_quote.take() else {
            Self::open(
                gui,
                draft,
                Some(Response {
                    original,
                    quote: None,
                }),
                kind,
            );
            return;
        };
        let weak = Rc::downgrade(gui);
        glib::spawn_future_local(async move {
            #[cfg(feature = "blitz")]
            let clean = crate::blitz::clean_quote(std::mem::take(&mut source.html)).await;
            #[cfg(not(feature = "blitz"))]
            let clean = None;
            let Some(gui) = weak.upgrade() else { return };
            // On timeout, rejection or worker failure, retain the readable text.
            let quote = clean.map(|html| {
                source.html = html;
                source
            });
            Self::open(&gui, draft, Some(Response { original, quote }), kind);
        });
    }
}

pub(super) fn start_rich(prefs: &ComposePrefs, draft: &Draft) -> bool {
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

pub(super) struct Quote {
    source: Box<RichQuote>,
    reply: bool,
    start: gtk::TextMark,
    end: gtk::TextMark,
    rendered: String,
}

impl Quote {
    pub(super) fn track(editor: &RichEditor, source: Box<RichQuote>, reply: bool) -> Option<Self> {
        let buf = editor.view.buffer();
        // Draft constructors leave a single newline after the quoted text.
        let mut end = buf.end_iter();
        end.backward_char();
        let mut start = end;
        start.backward_chars(source.plain.chars().count() as i32);
        if !start.starts_line() || buf.text(&start, &end, true) != source.plain {
            return None;
        }
        Some(Self {
            source,
            reply,
            start: buf.create_mark(None, &start, false),
            end: buf.create_mark(None, &end, true),
            rendered: String::new(),
        })
    }

    pub(super) fn intact(&self, editor: &RichEditor) -> Option<(i32, i32)> {
        let buf = editor.view.buffer();
        let a = buf.iter_at_mark(&self.start);
        let b = buf.iter_at_mark(&self.end);
        if !a.starts_line() || !b.ends_line() || a > b {
            return None;
        }
        let same = if editor.is_rich() {
            editor.html_lines(a.line()..b.line() + 1) == self.rendered
        } else {
            buf.text(&a, &b, true) == self.source.plain
        };
        same.then_some((a.line(), b.line()))
    }

    fn replace(&mut self, editor: &RichEditor, first: i32, last: i32) -> Option<()> {
        // The editor converts each paragraph in place in the line sequence.
        let buf = editor.view.buffer();
        let mut at = buf.iter_at_line(first)?;
        let mut end = buf.iter_at_line(last)?;
        if !end.ends_line() {
            end.forward_to_line_end();
        }
        buf.delete(&mut at, &mut end);
        let offset = at.offset();
        if editor.is_rich() {
            editor.insert_clean_quote(&mut at, &self.source.html);
            // The draft already has a newline after the quote. Carrying the
            // sender's trailing blank paragraphs forward grows every reply.
            let mut last = at;
            while last.offset() > offset && last.starts_line() {
                last.backward_char();
            }
            if last != at {
                buf.delete(&mut last, &mut at);
            }
            let mut start = buf.iter_at_offset(offset);
            if buf.slice(&start, &at, true).trim().is_empty() {
                // A remote-image-only or empty HTML part can have a useful text alternative.
                buf.delete(&mut start, &mut at);
                let plain = &self.source.plain;
                let text = if self.reply {
                    plain
                        .lines()
                        .map(|s| s.strip_prefix("> ").unwrap_or(s))
                        .collect::<Vec<_>>()
                        .join("\n")
                } else {
                    plain.clone()
                };
                buf.insert(&mut at, &text);
            }
            if self.reply {
                buf.apply_tag_by_name("quote", &buf.iter_at_offset(offset), &at);
            }
            self.rendered = editor.html_lines(first..at.line() + 1);
        } else {
            buf.insert(&mut at, &self.source.plain);
        }
        buf.move_mark(&self.start, &buf.iter_at_offset(offset));
        buf.move_mark(&self.end, &at);
        Some(())
    }
}

pub(super) fn switch(editor: &RichEditor, quote: &mut Option<Quote>, rich: bool) {
    if editor.is_rich() == rich {
        return;
    }
    let lines = quote.as_ref().and_then(|q| q.intact(editor));
    editor.set_rich(rich);
    if let Some(q) = quote
        && lines.and_then(|(a, b)| q.replace(editor, a, b)).is_none()
    {
        // A user edit always wins, including when only the link destination changed.
        *quote = None;
    }
}

#[cfg(test)]
fn response(g: &Rc<Gui>, draft: Draft, raw: &[u8], kind: Option<ReplyKind>) -> Rc<Compose> {
    let n = g.send_queue.composers.borrow().len();
    Compose::respond(
        g,
        draft,
        OriginalMessage {
            account: "first".into(),
            folder_role: None,
            raw: raw.to_vec(),
        },
        kind,
    );
    crate::live::tests::wait(|| g.send_queue.composers.borrow().len() > n);
    g.send_queue.composers.borrow()[n].clone()
}

#[cfg(test)]
#[test]
#[ignore = "requires GTK, a temporary THURN_HOME and THURN_TEST_BLITZ_BIN"]
fn quoted_formats() -> anyhow::Result<()> {
    let (_app, g, _db, _, _) = crate::live::tests::test_mailboxes()?;
    let raw = concat!(
        "From: Sender <sender@example.net>\r\nTo: first@example.org\r\nSubject: Report\r\n",
        "MIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=parts\r\n\r\n",
        "--parts\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n",
        "This is the plain report for Tuesday.\r\nSecond paragraph.\r\n",
        "--parts\r\nContent-Type: text/html; charset=utf-8\r\n\r\n",
        "<style>.hidden{display:none}.important{font-weight:bold}</style>",
        "<div class=hidden>Hidden preview</div><div style=\"opacity:0\">Tracking</div>",
        "<h2>Summary</h2><table><tr><th>Day</th><td>Tuesday</td></tr></table>",
        "<p>This is the <span class=important>rich report</span> for Tuesday.</p>",
        "<p><a href=\"https://example.org/report\">Second paragraph.</a></p>",
        "<script>hidden()</script><img src=\"https://example.org/track\">\r\n--parts--\r\n"
    )
    .as_bytes();
    let open = |draft, kind| response(&g, draft, raw, kind);
    let reply = ReplyKind::Sender;
    let c = open(
        Draft::reply(&g.cfg(), "first", None, raw, reply)?,
        Some(reply),
    );
    assert_eq!(c.format.selected(), 1);
    let buf = c.editor.view.buffer();
    buf.insert(&mut buf.start_iter(), "Réponse\n");
    buf.insert(&mut buf.end_iter(), "Below");
    for _ in 0..2 {
        let d = c.collect();
        let mime = thurn_render::bodies(&d.build()?.message);
        let html = mime.html.unwrap();
        assert!(
            html.contains("<blockquote") && html.contains("<b>rich report</b>"),
            "{html}"
        );
        assert!(html.contains("href=\"https://example.org/report\""));
        assert!(html.contains("<b>Summary</b>") && html.contains("<b>Day</b>"));
        assert!(!html.contains("hidden()") && !html.contains("/track"));
        assert!(!html.contains("Hidden preview") && !html.contains("Tracking"));
        assert!(html.contains("Réponse") && html.contains("Below"));
        assert!(mime.text.unwrap().contains("> This is the rich report"));
        c.format.set_selected(0);
        let d = c.collect();
        let mime = thurn_render::bodies(&d.build()?.message);
        assert!(mime.html.is_none() && d.inline.is_empty());
        let plain = mime.text.unwrap();
        assert!(
            plain.contains("> This is the plain report") && plain.contains("Below"),
            "{plain}"
        );
        assert!(plain.contains("Réponse") && !plain.contains("rich report"));
        c.format.set_selected(1);
    }
    let (mut a, mut b) = buf
        .start_iter()
        .forward_search("rich report", gtk::TextSearchFlags::empty(), None)
        .unwrap();
    buf.delete(&mut a, &mut b);
    c.format.set_selected(0);
    crate::live::tests::click_dialog("Use Plain Text");
    crate::live::tests::wait(|| !c.editor.is_rich());
    c.format.set_selected(1);
    let edited = c.collect().body;
    assert!(
        !edited.contains("rich report") && !edited.contains("plain report"),
        "{edited}"
    );
    let selected = Draft::reply_quoting(&g.cfg(), "first", None, raw, reply, Some("Tuesday."))?;
    let c = open(selected, Some(reply));
    let html = c.collect().html.unwrap();
    assert!(html.contains("Tuesday.") && !html.contains("report"));
    assert_eq!(c.editor.view.buffer().cursor_position(), 0);
    std::sync::Arc::make_mut(&mut g.cfg.borrow_mut()).compose.reply_below_selection = true;
    for format in [ReplyFormat::Plain, ReplyFormat::Rich] {
        std::sync::Arc::make_mut(&mut g.cfg.borrow_mut()).compose.reply_format = format;
        let d = Draft::reply_quoting(&g.cfg(), "first", None, raw, reply, Some("Résumé\nTuesday."))?;
        let c = open(d, Some(reply));
        let buf = c.editor.view.buffer();
        let initial = c.format.selected();
        for index in [initial, 1 - initial, initial] {
            c.format.set_selected(index);
            let at = buf.iter_at_mark(&buf.get_insert());
            assert!(at.starts_line() && at.line() == 4);
        }
        buf.insert_at_cursor("My reply");
        let mime = thurn_render::bodies(&c.collect().build()?.message);
        let text = mime.text.unwrap();
        assert_eq!(text.lines().skip(1).collect::<Vec<_>>(), ["> Résumé", "> Tuesday.", "", "My reply"]);
        if format == ReplyFormat::Rich {
            let html = mime.html.unwrap();
            assert!(html.find("</blockquote>").unwrap() < html.find("My reply").unwrap());
        }
        let full = open(Draft::reply(&g.cfg(), "first", None, raw, reply)?, Some(reply));
        assert_eq!(full.editor.view.buffer().cursor_position(), 0);
    }
    std::sync::Arc::make_mut(&mut g.cfg.borrow_mut())
        .compose
        .reply_format = ReplyFormat::Plain;
    let c = open(Draft::forward(&g.cfg(), "first", raw)?, None);
    assert_eq!(c.format.selected(), 0);
    let buf = c.editor.view.buffer();
    buf.insert(&mut buf.start_iter(), "For review\n");
    c.format.set_selected(1);
    let d = c.collect();
    let html = d.html.unwrap();
    assert!(!html.contains("Hidden preview") && !html.contains("Tracking"));
    assert!(html.contains("For review") && html.contains("Forwarded message"));
    assert!(
        !html.contains("<blockquote") && html.contains("<b>rich report</b>"),
        "{html}"
    );
    c.format.set_selected(0);
    let (mut a, mut b) = buf
        .start_iter()
        .forward_search("plain report", gtk::TextSearchFlags::empty(), None)
        .unwrap();
    buf.delete(&mut a, &mut b);
    c.format.set_selected(1);
    assert!(!c.collect().html.unwrap().contains("rich report"));
    let text = b"From: sender@example.net\r\nSubject: Text\r\n\r\nA <plain> message";
    let d = Draft::reply(&g.cfg(), "first", None, text, reply)?;
    assert!(!start_rich(&ComposePrefs::default(), &d));
    std::sync::Arc::make_mut(&mut g.cfg.borrow_mut())
        .compose
        .reply_format = ReplyFormat::Rich;
    let c = open(d, Some(reply));
    assert!(
        c.collect()
            .html
            .unwrap()
            .contains("A &lt;plain&gt; message")
    );
    assert!(!start_rich(
        &g.cfg().compose,
        &Draft::new(&g.cfg(), "first")?
    ));
    Ok(())
}

#[cfg(test)]
#[test]
#[ignore = "requires GTK, a temporary THURN_HOME and THURN_TEST_BLITZ_BIN"]
fn quoted_inline_images() -> anyhow::Result<()> {
    let (_app, g, _db, _, _) = crate::live::tests::test_mailboxes()?;
    let raw = concat!(
        "From: sender@example.net\r\nSubject: Photo\r\nMIME-Version: 1.0\r\n",
        "Content-Type: multipart/related; boundary=parts\r\n\r\n",
        "--parts\r\nContent-Type: text/html\r\n\r\n",
        "Photo<br><img src=\"cid:photo@example.net\" alt=\"Blue sky\"><img width=1 src=\"cid:photo@example.net\" alt=Pixel>\r\n",
        "--parts\r\nContent-Type: image/png\r\nContent-ID: <photo@example.net>\r\n",
        "Content-Disposition: inline\r\nContent-Transfer-Encoding: base64\r\n\r\n",
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=\r\n",
        "--parts--\r\n"
    ).as_bytes();
    let d = Draft::forward(&g.cfg(), "first", raw)?;
    let c = response(&g, d, raw, None);
    c.to.set_text("friend@example.org");
    for rich in [true, false, true] {
        c.format.set_selected(u32::from(rich));
        let d = c.collect();
        assert!(d.carried.is_empty() && d.inline.is_empty());
        let sent = d.build()?.message;
        assert!(thurn_render::inline_parts(&sent).is_empty());
        let html = thurn_render::bodies(&sent).html;
        assert_eq!(html.is_some(), rich);
        if let Some(html) = html {
            assert!(
                html.contains("Blue sky") && !html.contains("Pixel") && !html.contains("<img"),
                "{html}"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
#[ignore = "requires GTK, a temporary THURN_HOME and THURN_TEST_BLITZ_BIN"]
fn quoted_thread() -> anyhow::Result<()> {
    let (_app, g, _db, _, _) = crate::live::tests::test_mailboxes()?;
    let mut raw = concat!(
        "From: sender@example.net\r\nSubject: Notes\r\nContent-Type: text/html\r\n\r\n",
        "<table role=presentation><tr><td><div><div>First\r\n  line</div></div></td></tr>",
        "<tr><td><a href=\"https://example.org/notes\">Read notes</a></td></tr></table>"
    )
    .as_bytes()
    .to_vec();
    for i in 0..3 {
        let kind = ReplyKind::Sender;
        let d = Draft::reply(&g.cfg(), "first", None, &raw, kind)?;
        let c = response(&g, d, &raw, Some(kind));
        c.to.set_text("other@example.net");
        let buf = c.editor.view.buffer();
        buf.insert(&mut buf.start_iter(), &format!("Round {i}"));
        let d = c.collect();
        let html = d.html.as_deref().unwrap();
        assert_eq!(html.matches("First line").count(), 1, "{html}");
        assert_eq!(html.matches("https://example.org/notes").count(), 1);
        assert!(
            !html.contains("<table") && !html.contains("<div><br></div><div><br></div>"),
            "{html}"
        );
        assert_eq!(html.matches("Round ").count(), i + 1);
        raw = d.build()?.message;
    }
    // Rejected HTML must use the plain alternative, not a second HTML parser.
    let deep = "<div>".repeat(200);
    let raw = format!(
        "From: sender@example.net\r\nContent-Type: multipart/alternative; boundary=x\r\n\r\n--x\r\nContent-Type: text/plain\r\n\r\nPlain fallback\r\n--x\r\nContent-Type: text/html\r\n\r\n{deep}<b>Unsafe alternative</b>\r\n--x--\r\n"
    );
    let d = Draft::forward(&g.cfg(), "first", raw.as_bytes())?;
    let c = response(&g, d, raw.as_bytes(), None);
    let html = c.collect().html.unwrap();
    assert!(
        html.contains("Plain fallback") && !html.contains("Unsafe alternative"),
        "{html}"
    );
    Ok(())
}

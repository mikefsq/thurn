//! Runs only in the isolated renderer. No windowing, URL loader or navigation handler.
use super::{colors::Palette, protocol::*, sanitize::Sanitizer};
use anyhow::{Result, ensure};
use anyrender_vello_cpu::VelloCpuImageRenderer;
use blitz_dom::{DocumentConfig, NodeId, Point};
use blitz_html::HtmlDocument;
use blitz_traits::{
    net::{NetHandler, NetProvider, Request},
    shell::Viewport,
};
use std::{
    io::{self, Write},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

#[derive(Default)]
struct Images {
    pixels: AtomicU64,
    inline: std::collections::HashMap<String, Vec<u8>>,
}

impl Images {
    fn image(&self, url: &str) -> Option<Vec<u8>> {
        let bytes = if let Some(id) = url.strip_prefix("cid:") {
            self.inline.get(&id.trim_matches(['<', '>']).to_ascii_lowercase())?.clone()
        } else {
            let data = data_url::DataUrl::process(url).ok()?;
            if data.mime_type().type_ != "image" {
                return None;
            }
            data.decode_to_vec().ok()?.0
        };
        let (w, h) =
            image::ImageReader::new(io::Cursor::new(&bytes)).with_guessed_format().ok()?.into_dimensions().ok()?;
        let pixels = u64::from(w) * u64::from(h);
        if w > 8192 || h > 8192 || pixels > 16_000_000 {
            return None;
        }
        self.pixels
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                n.checked_add(pixels).filter(|&sum| sum <= 32_000_000)
            })
            .ok()?;
        Some(bytes)
    }
}

impl NetProvider for Images {
    fn fetch(&self, _: usize, request: Request, handler: Box<dyn NetHandler>) {
        let url = request.url.to_string();
        if request.headers.get("accept").is_some_and(|v| v.as_bytes().starts_with(b"image/"))
            && let Some(bytes) = self.image(&url)
        {
            handler.bytes(url, bytes.into());
        } else {
            handler.error(url, "Blocked image".into());
        }
    }
}

type Span = (NodeId, std::ops::Range<usize>);

#[derive(Default)]
struct Drag {
    unit: Unit,
    anchor: Option<Span>,
    focus: Option<Span>,
}

struct Page {
    drag: Drag,
    doc: HtmlDocument,
    clean_links: Option<Vec<(String, String)>>,
    sanitizer: Sanitizer,
    palette: Option<Palette>,
    query: Option<regex::Regex>,
    index: usize,
    fixed: bool,
}

impl Page {
    // Run the stream filter and fallback conversion under the worker's limits,
    // before Blitz sees a document. Never send rejected HTML back to the GUI.
    fn prepare(mut page: Input, out: &mut impl Write) -> Result<Option<Self>> {
        let text_mode = page.mode == Mode::Text;
        let raw = if text_mode { page.alternative.take() } else { Some(std::mem::take(&mut page.source)) };
        let html = raw.as_deref().and_then(thurn_render::blitz::filter);
        if page.mode == Mode::Quote {
            let filtered = html.ok_or_else(|| anyhow::anyhow!("Rejected quote"))?;
            let clean = Self::clean(&filtered, "")?;
            write_bytes(out, clean.as_bytes(), MAX_PAGE)?;
            out.flush()?;
            return Ok(None);
        }
        if let Some(raw) = raw.filter(|_| html.is_none() && page.source.is_empty()) {
            let text = mail_parser::decoders::html::html_to_text(&raw);
            Fallback { rejected: true, text, links: vec![] }.write(out)?;
            return Ok(None);
        }
        let body = if text_mode {
            // Thurn chooses the same text as Reply before Blitz lays out the escaped result.
            let text = (!page.source.is_empty()).then(|| std::mem::take(&mut page.source));
            thurn_render::quotable_body(&thurn_render::Bodies { text, html })
        } else {
            page.source = html.unwrap_or_default();
            thurn_render::html_to_text(&page.source, 110)
        };
        let text = body.plain_text();
        if text_mode {
            page.source.clone_from(&text);
        }
        let fallback =
            Fallback { rejected: false, text, links: body.links.into_iter().map(|l| (l.text, l.url)).collect() };
        if !fallback.write(out)? {
            return Ok(None);
        }
        Self::from_filtered(page).map(Some)
    }

    #[cfg(test)]
    fn new(page: Input) -> Self {
        Self::prepare(page, &mut io::sink()).unwrap().unwrap()
    }

    /// Both the reader and composer resolve visibility before dropping sender
    /// styles. No network provider, image decoding or display theme is needed for quotes.
    fn clean(source: &str, css: &str) -> Result<String> {
        let mut page = Self::parse(source, DocumentConfig::default());
        page.sanitizer.layout(
            &mut page.doc,
            Viewport { window_size: (800, 600), ..Default::default() },
            None,
        );
        super::clean::document(&page.doc, css)
    }

    fn from_filtered(page: Input) -> Result<Self> {
        let Input { mode, source, css, images, .. } = page;
        Ok(match mode {
            Mode::Original => {
                let images = Images { inline: images, ..Default::default() };
                Self::parse(&source, DocumentConfig { net_provider: Some(Arc::new(images)), ..Default::default() })
            }
            Mode::Clean | Mode::Quote => {
                let clean = Self::clean(&source, &css)?;
                let mut page = Self::parse(&clean, DocumentConfig::default());
                let mut links = Vec::new();
                for (_, node) in page.doc.tree().iter() {
                    if let Some(href) = node.attr("href".into()) {
                        ensure!(links.len() < MAX_LINKS && href.len() <= 16384);
                        links.push((node.text_content().trim().to_owned(), href.to_owned()));
                    }
                }
                page.clean_links = Some(links);
                page
            }
            Mode::Text => Self::plain(&source, &css),
        })
    }

    fn plain(text: &str, css: &str) -> Self {
        // Tabular plain text should have as much room as the window permits.
        let aligned = text.contains('\t') || text.lines().filter(|line| line.contains("    ")).take(2).count() == 2;
        let extra = if aligned { "body{max-width:none}" } else { "" };
        let html = format!(
            "<!doctype html><meta charset=utf-8><style>body{{margin:8px 12px;line-height:1.4}}pre{{margin:0;font:inherit;white-space:pre-wrap;overflow-wrap:anywhere}}{css}{extra}</style><body><pre>{}</pre>",
            super::literal(text)
        );
        Self::parse(&html, DocumentConfig::default())
    }

    fn parse(html: &str, config: DocumentConfig) -> Self {
        let doc = HtmlDocument::from_html(html, config);
        Self {
            doc,
            drag: Drag::default(),
            palette: None,
            clean_links: None,
            sanitizer: Sanitizer::default(),
            query: None,
            index: 0,
            fixed: false,
        }
    }

    fn link(&self, x: f32, y: f32) -> Option<(String, String)> {
        let mut n = self.doc.get_node(self.doc.element_from_point(x, y)?)?;
        loop {
            if let Some(el) = n.element_data()
                && &*el.name.local == "a"
            {
                return Some((n.attr("href".into())?.into(), n.text_content()));
            }
            n = n.parent_node()?;
        }
    }

    // Use the engine's shaped clusters and Unicode boundaries. A direct
    // text hit is already relative to the inline layout. A hit on the
    // surrounding box still includes the vertical alignment offset.
    fn span(&self, x: f32, y: f32, unit: Unit) -> Option<Span> {
        use parley::editing::Selection;
        let hit = self.doc.hit(x, y)?;
        let node = self.doc.get_node(hit.node_id)?.inline_root_ancestor()?;
        let data = node.element_data()?.inline_layout_data.as_ref()?;
        let layout = &data.layout;
        let x = hit.x * layout.scale();
        let y = (hit.y - if hit.is_text { 0. } else { data.block_offset }) * layout.scale();
        let selection = match unit {
            Unit::Character => Selection::from_point(layout, x, y),
            Unit::Word => Selection::word_from_point(layout, x, y),
            Unit::Line => Selection::line_from_point(layout, x, y),
        };
        let range = selection.text_range();
        (!data.text.is_empty() && data.text.get(range.clone()).is_some()).then_some((node.id, range))
    }

    fn begin(&mut self, x: f32, y: f32, unit: Unit) -> bool {
        let anchor = self.span(x, y, unit);
        self.drag = Drag { unit, focus: anchor.clone(), anchor };
        let had = self.doc.has_text_selection();
        if let Some((id, range)) = &self.drag.anchor {
            self.doc.set_text_selection(*id, range.start, *id, range.end);
            had || !range.is_empty()
        } else {
            self.doc.clear_text_selection();
            had
        }
    }

    fn extend(&mut self, x: f32, y: f32) -> bool {
        // A gap between paragraphs has no text hit. Keep the last valid
        // range and frame until the pointer reaches text again.
        let Some(focus) = self.span(x, y, self.drag.unit) else { return false };
        if self.drag.focus.as_ref() == Some(&focus) {
            return false;
        }
        let Some((first, anchor)) = &self.drag.anchor else {
            return self.begin(x, y, self.drag.unit);
        };
        let (last, end) = &focus;
        let reverse = if self.drag.unit == Unit::Character {
            false
        } else if first == last {
            end.start < anchor.start
        } else {
            // Anonymous blocks and table cells need layout order, not node IDs.
            self.text_runs()
                .into_iter()
                .find(|(id, _)| id == first || id == last)
                .is_some_and(|(id, _)| id == *last)
        };
        let (a, b) = if reverse { (anchor.end, end.start) } else { (anchor.start, end.end) };
        self.doc.set_text_selection(*first, a, *last, b);
        self.drag.focus = Some(focus);
        true
    }

    // Walk layout boxes, including anonymous inline roots. Blitz selection
    // offsets refer to shaped text, not DOM text nodes.
    fn text_runs(&self) -> Vec<(NodeId, &str)> {
        let mut stack = vec![self.doc.root_element().id];
        let mut runs = vec![];
        while let Some(id) = stack.pop() {
            let Some(n) = self.doc.get_node(id) else { continue };
            if let Some(t) = n.element_data().and_then(|e| e.inline_layout_data.as_ref())
                && !t.text.is_empty()
            {
                runs.push((id, t.text.as_str()));
            }
            if let Some(children) = n.layout_children.borrow().as_ref() {
                stack.extend(children.iter().rev().copied());
            }
        }
        runs
    }

    // Blitz joins inline roots with spaces. Each root is a separate block;
    // its shaped text already contains hard breaks and excludes soft wraps.
    fn selected_text(&self, ranges: impl IntoIterator<Item = (NodeId, usize, usize)>) -> Option<String> {
        let mut text = String::new();
        for (id, start, end) in ranges {
            let data = self.doc.get_node(id)?.element_data()?.inline_layout_data.as_ref()?;
            let mut chars = data.text.get(start..end)?.char_indices()
                .filter(|(i, _)| !data.is_inline_box_char(start + i))
                .map(|(_, c)| c);
            let Some(first) = chars.next() else { continue };
            if !text.is_empty() {
                text.push('\n');
            }
            text.push(first);
            text.extend(chars);
        }
        (!text.is_empty()).then_some(text)
    }

    fn find(&mut self, dir: Option<bool>, reply: &mut Reply) {
        self.doc.clear_text_selection();
        let Some(re) = self.query.as_ref() else { return };
        let hits: Vec<_> = self
            .text_runs()
            .into_iter()
            .flat_map(|(id, t)| re.find_iter(t).map(move |m| (id, m.range())))
            .take(1000)
            .collect();
        if hits.is_empty() {
            return;
        }
        let count = hits.len();
        self.index = match dir {
            None => 0,
            Some(true) => (self.index + 1) % count,
            Some(false) => (self.index + count - 1) % count,
        };
        let (id, range) = &hits[self.index];
        self.doc.set_text_selection(*id, range.start, *id, range.end);
        reply.matches = count as u32;
        if let Some(rect) = self.doc.get_client_bounding_rect(*id) {
            let y = self
                .doc
                .get_node(*id)
                .and_then(|n| n.element_data()?.inline_layout_data.as_ref())
                .and_then(|t| t.layout.lines().find(|line| line.text_range().contains(&range.start)))
                .map_or(0., |line| line.metrics().baseline as f64);
            reply.reveal =
                Some(((rect.y + self.doc.viewport_scroll().y + y) * self.doc.viewport().zoom as f64) as u32);
        }
    }

    fn handle(&mut self, a: Area, ev: Event) -> Result<(Reply, Vec<u8>)> {
        let (w, h) = a.dimensions()?;
        let changed = if let Event::Colors(palette) = ev {
            self.palette = palette;
            self.doc.clear_text_selection();
            true
        } else {
            false
        };
        let vp = Viewport {
            window_size: (w, h),
            hidpi_scale: a.scale as f32,
            zoom: a.zoom,
            color_scheme: self.palette.map(Palette::scheme).unwrap_or_default(),
        };
        if changed || self.doc.viewport() != &vp {
            self.sanitizer.layout(&mut self.doc, vp, self.palette);
            // Viewport-anchored boxes would appear once in every cached tile.
            use style::computed_values::position::T as Position;
            self.fixed = self
                .doc
                .tree()
                .iter()
                .any(|(_, node)| matches!(node.position(), Position::Fixed | Position::Sticky));
        }
        let root = self.doc.root_element();
        let mut reply = Reply {
            clean_links: self.clean_links.take(),
            fixed: self.fixed,
            extent: ((root.scroll_width() * a.zoom).ceil() as u32, (root.scroll_height() * a.zoom).ceil() as u32),
            ..Default::default()
        };
        let z = f64::from(a.zoom);
        self.doc.set_viewport_scroll(Point { x: a.x as f64 / z, y: a.y as f64 / z });
        let read_selection = !matches!(ev, Event::Draw | Event::All);
        match ev {
            Event::Click(x, y) | Event::Hover(x, y) => {
                reply.link = self.link(x / a.zoom, y / a.zoom);
                return Ok((reply, vec![]));
            }
            Event::Draw | Event::Colors(_) => (),
            Event::Begin(x, y, unit) => reply.unchanged = !self.begin(x / a.zoom, y / a.zoom, unit),
            Event::Extend(x, y) => reply.unchanged = !self.extend(x / a.zoom, y / a.zoom),
            Event::All => {
                let runs = self.text_runs();
                if let (Some(&(first, _)), Some(&(last, text))) = (runs.first(), runs.last()) {
                    let end = text.len();
                    // Blitz can lose a selection ending in an anonymous block
                    // (e.g. a link after a paragraph). Copy the same layout runs.
                    reply.selection = self.selected_text(runs.into_iter().map(|(id, s)| (id, 0, s.len())));
                    self.doc.set_text_selection(first, 0, last, end);
                }
            }
            Event::Find(term) => {
                self.query = if term.is_empty() {
                    None
                } else {
                    regex::RegexBuilder::new(&regex::escape(&term)).case_insensitive(true).build().ok()
                };
                self.find(None, &mut reply);
            }
            Event::Next(dir) => self.find(Some(dir), &mut reply),
        }
        if reply.unchanged {
            return Ok((reply, vec![]));
        }
        if read_selection {
            reply.selection = self.selected_text(self.doc.get_text_selection_ranges());
        }
        let buf = anyrender::render_to_buffer::<VelloCpuImageRenderer, _>(
            |scene| blitz_paint::paint_scene(scene, &mut self.doc, 1.0, w, h, 0, 0),
            w,
            h,
        );
        Ok((reply, buf))
    }
}

pub fn run() -> Result<()> {
    // Limit the helper before parsing untrusted markup. A crash or exceeded
    // limit closes the pipe and makes the parent display its text fallback.
    super::sandbox::restrict()?;
    let (mut input, mut out) = (io::stdin().lock(), io::stdout().lock());
    let Some(mut page) = Page::prepare(Input::read(&mut input)?, &mut out)? else { return Ok(()) };
    loop {
        let (area, event) = serde_json::from_slice(&read_bytes(&mut input, 65536)?)?;
        let (reply, mut pixels) = page.handle(area, event)?;
        opaque_rgb(&mut pixels);
        write_bytes(&mut out, &serde_json::to_vec(&reply)?, MAX_REPLY)?;
        out.write_all(&pixels)?;
        out.flush()?;
        drop(pixels);
        release_when_idle();
    }
}

fn release_when_idle() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // Requests and replies are serialized: stdin has no buffered next
        // request when a reply finishes. Input wakes poll immediately, so
        // active scrolling retains allocator pages for the next tile.
        // Trim once after a quiet second, then block in the ordinary read.
        let mut input = libc::pollfd { fd: libc::STDIN_FILENO, events: libc::POLLIN, revents: 0 };
        // SAFETY: input is one initialized pollfd. malloc_trim only releases
        // unused allocator pages in this isolated worker, not live tiles,
        // the document, or the GUI's allocations.
        unsafe {
            if libc::poll(&mut input, 1, 1000) == 0 {
                libc::malloc_trim(0);
            }
        }
    }
}

/// GTK has always composited the premultiplied frame over a white canvas.
/// Do that in place before IPC: neither the pipe nor the scroll cache needs
/// the alpha channel, and conversion needs no second frame-sized allocation.
fn opaque_rgb(pixels: &mut Vec<u8>) {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("ssse3") {
        // SAFETY: checked the required CPU feature; the helper bounds every
        // load/store against the original RGBA allocation before truncating.
        unsafe { opaque_rgb_ssse3(pixels) };
        return;
    }
    opaque_rgb_portable(pixels);
}

fn opaque_rgb_portable(pixels: &mut Vec<u8>) {
    // Vello's premultiplied channels are <= alpha, so adding the white
    // contribution cannot carry between these three byte lanes.
    let rgb = |p: u32| (p & 0x00ff_ffff) + (255 - (p >> 24)) * 0x0001_0101;
    let count = pixels.len() / 4;
    // Pack four pixels at a time. Reading the complete group first makes
    // overlapping in-place writes safe and avoids per-channel copies.
    for i in 0..count / 4 {
        let src = &pixels[16 * i..16 * i + 16];
        let [a, b, c, d] = [0, 4, 8, 12].map(|j| rgb(u32::from_le_bytes(src[j..j + 4].try_into().unwrap())));
        let packed = [a | (b << 24), (b >> 8) | (c << 16), (c >> 16) | (d << 8)];
        for (j, word) in packed.into_iter().enumerate() {
            pixels[12 * i + 4 * j..12 * i + 4 * j + 4].copy_from_slice(&word.to_le_bytes());
        }
    }
    for i in (count / 4 * 4)..count {
        let [r, g, b, a]: [u8; 4] = pixels[4 * i..4 * i + 4].try_into().unwrap();
        let white = 255 - a;
        pixels[3 * i..3 * i + 3].copy_from_slice(&[
            r.saturating_add(white), g.saturating_add(white), b.saturating_add(white),
        ]);
    }
    pixels.truncate(count * 3);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn opaque_rgb_ssse3(pixels: &mut Vec<u8>) {
    use std::arch::x86_64::*;
    let count = pixels.len() / 4;
    let alpha = _mm_setr_epi8(3, 3, 3, 3, 7, 7, 7, 7, 11, 11, 11, 11, 15, 15, 15, 15);
    let rgb = _mm_setr_epi8(0, 1, 2, 4, 5, 6, 8, 9, 10, 12, 13, 14, -1, -1, -1, -1);
    for i in 0..count / 4 {
        // SAFETY: each load is a complete four-pixel group. The 16-byte
        // store starts at 12*i <= 16*i, so it fits the original allocation
        // and cannot overwrite the next unread group. Its four surplus
        // bytes are overwritten by the next group/tail or truncated.
        unsafe {
            let rgba = _mm_loadu_si128(pixels.as_ptr().add(16 * i).cast());
            let white = _mm_xor_si128(_mm_shuffle_epi8(rgba, alpha), _mm_set1_epi8(-1));
            let packed = _mm_shuffle_epi8(_mm_adds_epu8(rgba, white), rgb);
            _mm_storeu_si128(pixels.as_mut_ptr().add(12 * i).cast(), packed);
        }
    }
    for i in (count / 4 * 4)..count {
        let [r, g, b, a]: [u8; 4] = pixels[4 * i..4 * i + 4].try_into().unwrap();
        let white = 255 - a;
        pixels[3 * i..3 * i + 3].copy_from_slice(&[
            r.saturating_add(white), g.saturating_add(white), b.saturating_add(white),
        ]);
    }
    pixels.truncate(count * 3);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgb_frames_preserve_white_canvas_compositing() {
        let mut rgba = Vec::new();
        let mut expected = Vec::new();
        for alpha in 0..=255u8 {
            for color in 0..=alpha {
                rgba.extend_from_slice(&[color, alpha, 0, alpha]);
                expected.extend_from_slice(&[color + (255 - alpha), 255, 255 - alpha]);
            }
        }
        let mut portable = rgba.clone();
        opaque_rgb_portable(&mut portable);
        assert_eq!(portable, expected);
        let allocation = rgba.as_ptr();
        opaque_rgb(&mut rgba);
        assert_eq!(rgba, expected);
        assert_eq!(rgba.as_ptr(), allocation, "conversion must not allocate a second frame");
        for count in 0..8 {
            let mut tail = [20, 40, 60, 128].repeat(count);
            let mut portable = tail.clone();
            opaque_rgb(&mut tail);
            opaque_rgb_portable(&mut portable);
            assert_eq!(tail, [147, 167, 187].repeat(count));
            assert_eq!(tail, portable);
        }
    }

    #[test]
    fn selecting_words_lines_and_crossing_paragraph_gaps() -> Result<()> {
        let html = "<p><b>Café</b> alpha</p><p>Beta end</p>";
        for input in [
            Input::text(thurn_render::Bodies { text: Some("Café alpha\n\nBeta end".into()), html: None }),
            Input::html(html.into(), false, vec![]),
            Input::html(html.into(), true, vec![]),
        ] {
            let plain = input.mode == Mode::Text;
            let mut page = Page::new(input);
            assert_eq!(page.doc.query_selector("pre").unwrap().is_some(), plain);
            for scale in [1, 2] {
                let a = Area { width: 380, height: 220, x: 0, y: 0, scale, zoom: 1.25 };
                let z = a.zoom;
                page.handle(a, Event::Draw)?;
                let x = 20.;
                let y_for = |word: &str| {
                    let rows: Vec<_> = (0..160)
                        .filter(|&y| {
                            page.span(x, y as f32, Unit::Word).is_some_and(|(id, r)| {
                                let node = page.doc.get_node(id).unwrap();
                                let data = node.element_data().unwrap().inline_layout_data.as_ref().unwrap();
                                &data.text[r] == word
                            })
                        })
                        .collect();
                    assert!(!rows.is_empty(), "{word} scale {scale}");
                    rows[rows.len() / 2] as f32 * z
                };
                let y = y_for("Café");
                let bottom = y_for("Beta");
                let x = x * z;
                let selected = page.handle(a, Event::Begin(x, y, Unit::Word))?.0;
                assert_eq!(selected.selection.as_deref(), Some("Café"));
                let forward = page.handle(a, Event::Extend(x, bottom))?.0.selection.unwrap();
                assert_eq!(forward, if plain { "Café alpha\n\nBeta" } else { "Café alpha\nBeta" });
                page.handle(a, Event::Begin(x, bottom, Unit::Word))?;
                assert_eq!(page.handle(a, Event::Extend(x, y))?.0.selection, Some(forward));
                let line = page.handle(a, Event::Begin(x, y, Unit::Line))?.0.selection.unwrap();
                assert_eq!(line.trim(), "Café alpha");
                page.handle(a, Event::Begin(x, y, Unit::Character))?;
                let prior = page.handle(a, Event::Extend(95., y))?.0.selection.unwrap();
                let (gap, pixels) =
                    page.handle(a, Event::Extend(if plain { 1. } else { x }, (y + bottom) / 2.))?;
                assert!(gap.unchanged && pixels.is_empty());
                assert_eq!(page.selected_text(page.doc.get_text_selection_ranges()), Some(prior));
                let both = page.handle(a, Event::Extend(150., bottom))?.0.selection.unwrap();
                assert!(both.contains("alpha") && both.contains("Beta end"), "{both:?}");
                let (release, pixels) = page.handle(a, Event::Extend(150., bottom))?;
                assert!(release.unchanged && pixels.is_empty());
                assert!(page.handle(a, Event::Begin(x, y, Unit::Character))?.0.selection.is_none());
            }
        }
        Ok(())
    }

    #[test]
    fn html_selection_keeps_hard_breaks_only() -> Result<()> {
        let html = "<p>One <b>long</b> line that wraps in narrow windows<br>Two</p><div>Three</div>";
        for clean in [false, true] {
            let mut page = Page::new(Input::html(html.into(), clean, vec![]));
            for width in [130, 640] {
                let a = Area { width, height: 320, x: 0, y: 0, scale: 1, zoom: 1. };
                let text = page.handle(a, Event::All)?.0.selection.unwrap();
                assert_eq!(text, "One long line that wraps in narrow windows\nTwo\nThree");
            }
        }
        Ok(())
    }

    const DARK: Palette = Palette { bg: [32, 36, 39], fg: [224, 225, 226], link: [112, 183, 255] };

    #[test]
    fn original_tracks_the_theme_and_can_restore_the_sender_sheet() -> Result<()> {
        let html = r##"<style>
            body { background:white; color:black }
            @media (prefers-color-scheme: dark) { #brand { background:#8931db } }
            @media (max-width: 400px) { #cell { background:#ededed!important } }
            </style>
            <table bgcolor="#ffffff"><tr><td id="cell" style="background-color:#fafafa;color:#111">
            <strong>Message</strong> <a href="https://example.org">Read more</a>
            <div id="brand" style="width:90px;height:28px"></div>
            <div style="color:white;background-color:#125aca;width:140px;border:3px solid #ccc">Button</div>
            <p style="border-left:4px solid #ddd">Quote</p></td></tr></table>"##;
        let mut page = Page::new(Input::html(html.into(), true, vec![]));
        let a = Area { width: 600, height: 320, x: 0, y: 0, scale: 1, zoom: 1. };
        let has = |buf: &[u8], [r, g, b]: [u8; 3]| buf.as_chunks::<4>().0.contains(&[r, g, b, 255]);
        let sender = page.handle(a, Event::Draw)?.1;
        assert!(has(&sender, [250; 3]));
        for width in [600, 360, 600] {
            let (_, pixels) = page.handle(Area { width, ..a }, Event::Colors(Some(DARK)))?;
            assert_eq!(&pixels[..3], &DARK.bg);
            assert!(has(&pixels, DARK.fg));
            assert!(has(&pixels, DARK.link));
            assert!(has(&pixels, [137, 49, 219]), "sender's dark-mode media query");
            assert!(has(&pixels, [18, 90, 202]), "button background");
            assert!(!has(&pixels, [250; 3]) && !has(&pixels, [237; 3]));
            assert!(!has(&pixels, [221; 3]), "border");
        }
        let light = Palette { bg: [247, 249, 251], fg: [25; 3], link: [0, 60, 140] };
        let (_, pixels) = page.handle(a, Event::Colors(Some(light)))?;
        assert_eq!(&pixels[..3], &light.bg);
        assert!(!has(&pixels, [137, 49, 219]));
        let restored = page.handle(a, Event::Colors(None))?.1;
        assert!(sender == restored, "the override must restore the unmodified original");
        Ok(())
    }

    #[test]
    fn both_modes_keep_nested_links_but_only_original_paints_images() -> Result<()> {
        let html = r#"<p><a href="https://example.org/"><strong>Invoice</strong></a></p>
            <img src="cid:logo"><img src="https://example.org/pixel">"#;
        let mut png = io::Cursor::new(vec![]);
        image::RgbaImage::from_pixel(24, 24, image::Rgba([255, 0, 0, 255]))
            .write_to(&mut png, image::ImageFormat::Png)?;
        let parts = [("logo".into(), "image/png".into(), png.into_inner())];
        for original in [false, true] {
            let mut input = Input::html(html.into(), original, parts.to_vec());
            input.css = "body{color:green}".into();
            let mut bytes = vec![];
            input.write(&mut bytes)?;
            let input = Input::read(&mut bytes.as_slice())?;
            assert_eq!(input.source.as_bytes(), html.as_bytes());
            assert_eq!(input.images.contains_key("logo"), original);
            let mut page = Page::new(input);
            for scale in [1, 2] {
                let a = Area { width: 360, height: 200, x: 0, y: 0, scale, zoom: 1.25 };
                let (_, pixels) =
                    page.handle(a, if original { Event::Colors(Some(DARK)) } else { Event::Draw })?;
                assert_eq!(pixels.len(), (360 * 200 * 4 * scale * scale) as usize);
                assert_eq!(
                    pixels.as_chunks::<4>().0.iter().filter(|p| **p == [255, 0, 0, 255]).count() > 200,
                    original
                );
                if !original {
                    assert!(page.doc.query_selector("img").unwrap().is_none());
                    assert!(page.text_runs().iter().any(|(_, s)| s.contains("Invoice")));
                }
                let id = page.doc.query_selector("strong").unwrap().unwrap();
                let rect = page.doc.get_client_bounding_rect(id).unwrap();
                let x = (rect.x + rect.width / 2.) as f32 * a.zoom;
                let y = (rect.y + rect.height / 2.) as f32 * a.zoom;
                for event in [Event::Hover(x, y), Event::Click(x, y)] {
                    let (r, pixels) = page.handle(a, event)?;
                    assert_eq!(r.link, Some(("https://example.org/".into(), "Invoice".into())));
                    assert!(pixels.is_empty());
                }
            }
        }
        Ok(())
    }

    #[test]
    fn reading_width_constrains_prose_and_allows_wide_content() -> Result<()> {
        use thurn_base::config::ReadingWidth::{self, *};
        let measure = |html: &str, width, viewport, selector: &str| -> Result<_> {
            let mut input = Input::html(html.into(), false, vec![]);
            input.css = format!("body{{font-size:16px}}{}", crate::line_width_css(ReadingWidth::columns(width)));
            let mut page = Page::new(input);
            page.handle(Area { width: viewport, height: 300, x: 0, y: 0, scale: 1, zoom: 1. }, Event::Draw)?;
            let id = page.doc.query_selector(selector).unwrap().unwrap();
            Ok(page.doc.get_client_bounding_rect(id).unwrap().width)
        };
        let body = |width| measure("<p>Text</p>", width, 1200, "body");
        for (text, width) in [("Paragraph", Narrow), ("a    b\nc    d", Full), ("a\tb", Full)] {
            let mut page = Page::plain(text, &format!("body{{font-size:16px}}{}", crate::line_width_css(Narrow.columns())));
            page.handle(Area { width: 1200, height: 300, x: 0, y: 0, scale: 1, zoom: 1. }, Event::Draw)?;
            let id = page.doc.query_selector("body").unwrap().unwrap();
            assert_eq!(page.doc.get_client_bounding_rect(id).unwrap().width, body(width)?);
        }
        assert!(body(Narrow)? < body(Standard)? && body(Standard)? < body(Wide)? && body(Wide)? < body(Full)?);
        assert!(measure("<p>Text</p>", Wide, 320, "body")? <= 320.);
        for block in ["<pre>  a   b</pre>", "<table><tr><th>A</th><th>B</th></tr><tr><td>1</td><td>2</td></tr></table>"] {
            let html = format!("<p>Intro</p>{block}");
            assert_eq!(measure(&html, Narrow, 1200, "body")?, body(Full)?);
            assert!(measure(&html, Narrow, 1200, "p")? <= body(Narrow)?);
        }
        Ok(())
    }

    #[test]
    fn clean_reflows_mail_but_keeps_semantics_and_real_tables() -> Result<()> {
        let html = r#"<style>.promo{color:red;font:36px serif;position:fixed}
          .hide{display:none}.important{font-weight:bold;font-style:italic}</style>
          <div class=hide>Preheader</div><div style="height:0;overflow:hidden">Teaser</div>
          <p style="opacity:0">Tracking</p><p style="visibility:hidden">Preview</p>
          <table role="presentation" width="1200"><tr><td>
          <h2 class=promo>Summary</h2><p>Read <span class=important>carefully</span>.</p>
          <ul><li>First</li><li>Second</li></ul><blockquote>Quoted text</blockquote>
          <table><tr><th>Food</th><th>Cost</th></tr><tr><td>Tea</td><td>5</td></tr></table>
          <img width=1 height=1 alt="Pixel"><img src="cid:ignored" alt="Photo">
          </td></tr></table>"#;
        let mut input = Input::html(html.into(), false, vec![]);
        input.css = "body{color:#e0e0e0;background:#101010;font-size:16px}".into();
        let mut page = Page::new(input);
        for selector in ["h2", "p span strong em", "ul li", "blockquote", "table th", "table td"] {
            assert!(page.doc.query_selector(selector).unwrap().is_some(), "{selector}");
        }
        assert!(page.doc.query_selector("table table, img, [style], [class], [width]").unwrap().is_none());
        for width in [360, 960] {
            let a = Area { width, height: 640, x: 0, y: 0, scale: 1, zoom: 1. };
            let (reply, _) = page.handle(a, Event::Draw)?;
            assert!(!reply.fixed && reply.extent.0 <= width);
            let text = page.text_runs().into_iter().map(|(_, s)| s).collect::<Vec<_>>().join(" ");
            for word in ["Summary", "carefully", "First", "Second", "Quoted", "Food", "Tea", "Photo"] {
                assert!(text.contains(word), "{text}");
            }
            for hidden in ["Preheader", "Teaser", "Tracking", "Preview", "Pixel"] {
                assert!(!text.contains(hidden), "{text}");
            }
            let heading = page.doc.query_selector("h2").unwrap().unwrap();
            let style = page.doc.get_node(heading).unwrap().primary_styles().unwrap();
            assert!(style.get_font().font_size.computed_size().px() > 16.);
        }
        Ok(())
    }

    #[test]
    fn clean_inspects_actual_destinations_and_preserves_visible_urls() -> Result<()> {
        let html = r#"<p><a href="https://other.example/?a=1&amp;b=2"><b>https://bank.example/</b></a></p>
            <a href="mailto:person@example.org"><img alt="Contact us" src="cid:button"></a>
            <a href="https://example.org/tickets"><img src="cid:tickets"></a>
            <a style="display:none" href="https://hidden.example/">Hidden</a>
            <p>Visit https://example.org/help</p><a href="javascript:bad()">Blocked</a>"#;
        let mut page = Page::new(Input::html(html.into(), false, vec![]));
        let a = Area { width: 640, height: 400, x: 0, y: 0, scale: 1, zoom: 1. };
        let first = page.handle(a, Event::Draw)?.0;
        let menu = inspect_links(first.clean_links.unwrap())?;
        assert!(page.handle(a, Event::Draw)?.0.clean_links.is_none());
        assert!(menu.iter().any(|l| l.url == "https://other.example/?a=1&b=2" && !l.warnings.is_empty()));
        let links: Vec<_> = menu.iter().map(|link| (link.url.as_str(), link.text.clone())).collect();
        assert_eq!(links.len(), 4, "{links:?}");
        assert!(links.contains(&("https://example.org/tickets", "View link".into())));
        assert!(links.contains(&("mailto:person@example.org", "Contact us".into())));
        assert!(links.contains(&("https://example.org/help", "https://example.org/help".into())));
        let id = page.doc.query_selector("b").unwrap().unwrap();
        let rect = page.doc.get_client_bounding_rect(id).unwrap();
        let (url, label) = page.link((rect.x + 2.) as f32, (rect.y + 2.) as f32).unwrap();
        assert_eq!(url, "https://other.example/?a=1&b=2");
        assert_eq!(label, "https://bank.example/");
        assert!(!thurn_render::links::inspect(1, &label, &url).warnings.is_empty());
        Ok(())
    }

    #[test]
    fn clean_uses_blitz_layout_and_text_uses_only_the_literal_part() -> Result<()> {
        let html = r#"<style>.x{display:none}</style><p class=x>hidden by sender CSS</p><script>secret()</script><p hidden>secret</p><p>Other <strong>body</strong></p><p>&lt;img src=x&gt;</p>"#;
        let plain = "Cannot display HTML <b>hello</b> & goodbye\nhttps://example.org/";
        for (input, expected) in [
            (Input::text(thurn_render::Bodies { text: Some(plain.into()), html: None }), plain),
            (Input::html(html.into(), false, vec![]), "Other body\n<img src=x>"),
        ] {
            let mut bytes = vec![];
            input.write(&mut bytes)?;
            let mut page = Page::new(Input::read(&mut bytes.as_slice())?);
            let a = Area { width: 640, height: 320, x: 0, y: 0, scale: 1, zoom: 1. };
            page.handle(a, Event::Draw)?;
            let runs = page.text_runs().into_iter().map(|(_, s)| s).collect::<Vec<_>>().join("\n");
            assert!(page.doc.query_selector("img, b").unwrap().is_none());
            assert_eq!(page.doc.query_selector("strong").unwrap().is_some(), expected != plain);
            assert_eq!(runs, expected);
            assert_eq!(page.doc.query_selector("a").unwrap().is_some(), expected == plain);
        }
        Ok(())
    }

    #[test]
    fn text_reads_the_same_alternative_as_reply() -> Result<()> {
        let html = "<p>Read <a href='https://example.org/'>this link</a> now.</p>";
        for (plain, expected) in [
            ("Plain body", "Plain body"),
            ("Heading\r\n&#8199;&#847; &#8199;&#847; &#8199;&#847; \r\n\r\nDetails", "Heading\n\nDetails"),
            ("View in your browser", "Read this link now."),
            ("", "Read this link now."),
        ] {
            let raw = format!(
                "Content-Type: multipart/alternative; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\n{plain}\r\n--b\r\nContent-Type: text/html\r\n\r\n{html}\r\n--b--\r\n"
            );
            let mut packet = vec![];
            Input::text(thurn_render::bodies(raw.as_bytes()).for_display()).write(&mut packet)?;
            let mut response = vec![];
            let mut page = Page::prepare(Input::read(&mut packet.as_slice())?, &mut response)?.unwrap();
            let reply = thurn_render::quotable_text(raw.as_bytes());
            assert_eq!(reply, expected);
            let fallback: Fallback = serde_json::from_slice(&read_bytes(&mut response.as_slice(), MAX_REPLY)?)?;
            assert_eq!(fallback.text, reply);
            let area = Area { width: 640, height: 320, x: 0, y: 0, scale: 1, zoom: 1. };
            page.handle(area, Event::Draw)?;
            assert_eq!(page.handle(area, Event::All)?.0.selection.as_deref(), Some(expected));
        }
        Ok(())
    }

    #[test]
    fn newsletter_and_notification_cells_survive_both_html_modes() -> Result<()> {
        let html = r#"<style>.stack { display:block !important } .hide { display:none !important }</style>
            <table><tr><td style="display: block"><p>Newsletter</p></td></tr>
            <tr><td style="display:block!important"><table><tr><th class="stack">Alert</th></tr>
            <tr><td class="stack"><p>Build failed</p></td></tr></table></td></tr>
            <tr><td class="hide" style="display:block">Hidden</td></tr>
            <tr><td>Footer</td></tr></table>"#;
        for original in [false, true] {
            let mut page = Page::new(Input::html(html.into(), original, vec![]));
            for width in [700, 360] {
                let a = Area { width, height: 320, x: 0, y: 0, scale: 1, zoom: 1. };
                page.handle(a, Event::Draw)?;
                let text = page.text_runs().into_iter().map(|(_, s)| s).collect::<Vec<_>>().join(" ");
                assert_eq!(
                    text.split_whitespace().collect::<Vec<_>>(),
                    ["Newsletter", "Alert", "Build", "failed", "Footer"]
                );
                assert_eq!(page.handle(a, Event::Find("Build failed".into()))?.0.matches, 1);
            }
        }
        Ok(())
    }

    #[test]
    fn cell_repair_respects_responsive_visibility() -> Result<()> {
        let html = r#"<style>td { display:block } @media (max-width:500px) { td { display:none } }</style>
            <table><tr><td>Desktop</td></tr></table>"#;
        let mut page = Page::new(Input::html(html.into(), true, vec![]));
        for width in [700, 360, 700] {
            let a = Area { width, height: 320, x: 0, y: 0, scale: 1, zoom: 1. };
            let (r, _) = page.handle(a, Event::Find("Desktop".into()))?;
            assert_eq!(r.matches, u32::from(width > 500));
        }
        Ok(())
    }

    #[test]
    fn viewport_anchored_content_requires_fresh_frames() -> Result<()> {
        let mut page = Page::new(Input::html("<div style='position:fixed'>Pinned</div>".into(), true, vec![]));
        let area = Area { width: 360, height: 220, x: 0, y: 0, scale: 1, zoom: 1. };
        assert!(page.handle(area, Event::Draw)?.0.fixed);
        Ok(())
    }

    #[test]
    fn filter_precedes_layout_and_fallback_and_rejects_excess_depth() -> Result<()> {
        for original in [false, true] {
            let mut out = Vec::new();
            let html = r#"<iframe srcdoc="hidden"></iframe><a href="https://example.org/">Invoice</a>
                <a href="javascript:bad()">More</a><script>secret()</script>"#;
            let page = Page::prepare(Input::html(html.into(), original, vec![]), &mut out)?.unwrap();
            let body: Fallback = serde_json::from_slice(&read_bytes(&mut out.as_slice(), MAX_REPLY)?)?;
            assert!(!body.rejected && body.text.contains("Invoice") && !body.text.contains("secret"));
            assert_eq!(body.links, [("Invoice".into(), "https://example.org/".into())]);
            assert!(page.doc.query_selector("iframe, script").unwrap().is_none());
            out.clear();
            let deep = format!("{}Still readable", "<div>".repeat(200));
            assert!(Page::prepare(Input::html(deep, original, vec![]), &mut out)?.is_none());
            let body: Fallback = serde_json::from_slice(&read_bytes(&mut out.as_slice(), MAX_REPLY)?)?;
            assert!(body.rejected && body.text.contains("Still readable") && body.links.is_empty());
        }
        Ok(())
    }

    #[test]
    fn oversized_inline_part_does_not_cost_the_message() -> Result<()> {
        let parts = vec![
            ("large".into(), "image/png".into(), vec![0; MAX_PAGE]),
            ("small".into(), "image/png".into(), vec![1, 2, 3]),
        ];
        let mut out = vec![];
        Input::html("Readable".into(), true, parts).write(&mut out)?;
        let page = Input::read(&mut out.as_slice())?;
        assert_eq!(page.source, "Readable");
        assert_eq!(page.images.len(), 1);
        assert_eq!(page.images["small"], [1, 2, 3]);
        Ok(())
    }

    #[test]
    fn refuse_external_resources_and_oversized_packets() {
        for url in [
            "https://example.org/test.png",
            "file:///tmp/image",
            "data:text/plain,hello",
            "data:image/svg+xml,%3Csvg/%3E",
        ] {
            assert!(Images::default().image(url).is_none());
        }
        assert!(read_bytes(&mut u32::MAX.to_le_bytes().as_slice(), MAX_REPLY).is_err());
        let a = Area { width: 4000, height: 4000, x: 0, y: 0, scale: 1, zoom: 1. };
        assert!(a.dimensions().is_err());
        assert!(Area { width: u32::MAX, scale: 2, ..a }.dimensions().is_err());
    }
}

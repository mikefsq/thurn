//! Lays out the visible paragraphs of a Doc and paints them into an image. Units are device pixels.
use crate::rich_doc::{BIG, BOLD, Doc, ITALIC, Pos, QUOTE, SHARED, SMALL, STRIKE, Style, UNDERLINE};
use anyrender::{AntiAliasing, Glyph, GlyphPixelSnap, ImageRenderer, PaintScene};
use anyrender_vello_cpu::VelloCpuImageRenderer;
use kurbo::{Affine, BezPath, Rect, RoundedRectRadii, Stroke, Vec2};
use parley::{Affinity, Cursor, FontContext, FontFamily, FontStyle, FontWeight, Layout, LayoutContext, LineHeight, OverflowWrap,
    PositionedLayoutItem, Selection, StyleProperty, VerticalAlign};
use peniko::{Color, Fill, ImageBrush};
use std::{borrow::Cow, cell::RefCell, ops::Range};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Ink { #[default] None, Color([u8; 4]), Picture(usize) }

thread_local! {
    static FONTS: RefCell<(FontContext, LayoutContext<Ink>)> = Default::default();
}

/// Size and colours from the window. Lengths are logical.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Look {
    pub width: f32,
    pub height: f32,
    pub scale: f32,
    pub font: f32,
    pub ink: [u8; 4],
    pub selection: [u8; 4],
}

struct Row { height: f32, layout: Option<Layout<Ink>> }

#[derive(Default)]
pub struct View {
    pub look: Look,
    rows: Vec<Row>,
    /// Device pixels hidden above the viewport.
    pub scroll: f32,
    /// Input method text shown at a position, not yet in the Doc.
    pub preedit: Option<(Pos, String)>,
    painter: Option<(u32, u32, VelloCpuImageRenderer)>,
}

const SIDE: f32 = 10.;
const TOP: f32 = 8.;
const INDENT: f32 = 28.;
const QUOTED: [u8; 4] = [0x80, 0x80, 0x80, 255];
const LINK: [u8; 4] = [0x3a, 0x7b, 0xd5, 255];
const MISSPELLED: Color = Color::from_rgba8(230, 51, 51, 255);
/// Layouts kept for paragraphs out of sight. Heights stay for all.
const KEEP: usize = 300;

fn color([r, g, b, a]: [u8; 4]) -> Color { Color::from_rgba8(r, g, b, a) }

/// Only a protected multi-line share has a card. Typed text and old single-line
/// draft markers keep their normal layout. No URL is part of the document.
#[derive(Clone, Copy, PartialEq)]
enum CardLine { Title, Expiry, Download, Checksum }

impl CardLine {
    fn at(doc: &Doc, line: usize) -> Option<Self> {
        let p = &doc.paras[line];
        if !doc.rich || !p.spans.first()?.1.has(SHARED) { return None; }
        let index = doc.paras[..line].iter().rev().take_while(|p| p.end.has(SHARED)).count();
        match index {
            0 if p.end.has(SHARED) => Some(Self::Title),
            1 => Some(Self::Expiry),
            2 if !p.end.has(SHARED) || line + 1 < doc.paras.len() => Some(Self::Download),
            3 => Some(Self::Checksum),
            _ => None,
        }
    }

    // Same logical dimensions as share_html. Includes the border and outer margin.
    fn inset(self) -> f32 { if self == Self::Download { 31. } else { 17. } }
    fn above(self) -> f32 { match self { Self::Title => 25., Self::Download => 14., _ => 0. } }
    fn below(self, last: bool) -> f32 {
        (if self == Self::Download { 14. } else { 0. }) + if last { 25. } else { 0. }
    }
}

impl View {
    pub fn set_look(&mut self, look: Look, doc: &Doc) {
        if self.look == look { return; }
        // Same text at the top after a resize.
        let line = self.line_at(self.scroll);
        let top = self.top(line);
        self.look = look;
        self.reset(doc);
        if self.scroll > 0. { self.scroll += self.top(line) - top; }
    }

    /// Forget every layout.
    pub fn reset(&mut self, doc: &Doc) {
        self.preedit = None;
        self.rows = doc.paras.iter().map(|p| Row { height: self.guess(p.text.len()), layout: None }).collect();
        self.measure_cards(doc, 0..doc.paras.len());
    }

    fn guess(&self, bytes: usize) -> f32 {
        let font = self.look.font * self.look.scale;
        let lines = (bytes as f32 * font * 0.5 / self.inner_width().max(1.)).ceil().max(1.);
        (font * 1.2).round() * lines
    }

    fn inner_width(&self) -> f32 { ((self.look.width - 2. * SIDE) * self.look.scale).max(20.) }

    /// `old` paragraphs from `line` became `new` ones.
    pub fn splice(&mut self, doc: &Doc, line: usize, old: usize, new: usize) {
        // Its position may not exist any more.
        if let Some((at, _)) = self.preedit.take() { self.touch(at.line); }
        let rows: Vec<_> = doc.paras[line..line + new].iter().map(|p| Row { height: self.guess(p.text.len()), layout: None }).collect();
        self.rows.splice(line..line + old, rows);
        self.measure_cards(doc, line..line + new);
        self.touch(line + new);
    }

    /// The caret after a newly inserted card must scroll by its full height
    /// before the first paint, including padding and any wrapped lines.
    pub fn measure_cards(&mut self, doc: &Doc, lines: Range<usize>) {
        if !doc.rich || self.look.scale <= 0. { return; }
        for line in lines {
            if CardLine::at(doc, line).is_some() { self.row(doc, line); }
        }
    }

    /// Layout is stale. The quote state of a line also depends on the line before.
    pub fn touch(&mut self, line: usize) {
        if let Some(row) = self.rows.get_mut(line) { row.layout = None; }
    }

    fn top(&self, line: usize) -> f32 {
        TOP * self.look.scale + self.rows[..line].iter().map(|r| r.height).sum::<f32>()
    }

    fn line_at(&self, y: f32) -> usize {
        let mut top = TOP * self.look.scale;
        for (i, row) in self.rows.iter().enumerate() {
            top += row.height;
            if y < top { return i; }
        }
        self.rows.len().saturating_sub(1)
    }

    pub fn content_height(&self) -> f32 { self.top(self.rows.len()) + TOP * self.look.scale }

    pub fn page(&self) -> f32 { self.look.height * self.look.scale }

    pub fn clamp_scroll(&mut self) {
        self.scroll = self.scroll.min(self.content_height() - self.page()).max(0.).round();
    }

    fn card_width(&self) -> f32 { self.inner_width().min(514. * self.look.scale) }

    fn above(&self, doc: &Doc, line: usize) -> f32 {
        CardLine::at(doc, line).map_or(0., |part| part.above() * self.look.scale)
    }

    fn indent(&self, doc: &Doc, line: usize) -> f32 {
        if let Some(part) = CardLine::at(doc, line) { return (SIDE + part.inset()) * self.look.scale; }
        (if doc.line_is_quote(line) { INDENT } else { SIDE }) * self.look.scale
    }

    fn row(&mut self, doc: &Doc, line: usize) -> &Layout<Ink> {
        if self.rows[line].layout.is_none() {
            let layout = self.build(doc, line);
            let padding = CardLine::at(doc, line).map_or(0., |part| {
                (part.above() + part.below(!doc.paras[line].end.has(SHARED))) * self.look.scale
            });
            self.rows[line] = Row { height: layout.height().ceil() + padding, layout: Some(layout) };
        }
        self.rows[line].layout.as_ref().unwrap()
    }

    fn build(&self, doc: &Doc, line: usize) -> Layout<Ink> {
        let p = &doc.paras[line];
        let mut text = Cow::Borrowed(p.text.as_str());
        let mut runs: Vec<(Range<usize>, Style)> = p.runs().map(|(r, s)| (r, s.clone())).collect();
        if let Some((at, preedit)) = self.preedit.as_ref().filter(|(at, _)| at.line == line) {
            text.to_mut().insert_str(at.byte, preedit);
            for (r, _) in &mut runs {
                if r.start >= at.byte { r.start += preedit.len(); }
                if r.end > at.byte { r.end += preedit.len(); }
            }
            runs.push((at.byte..at.byte + preedit.len(), Style::of(UNDERLINE)));
        }
        let part = CardLine::at(doc, line);
        let layout = self.shape(doc, part, &text, &runs, &[]);
        if !text.contains('\t') { return layout; }
        // Tab stops need the widths before each tab. Shape again with them.
        let stop = self.look.font * if doc.rich { 0.28 } else { 0.6 } * 8.;
        let mut shift = 0.;
        let gaps: Vec<_> = text.match_indices('\t').map(|(i, _)| {
            let x = |byte| Cursor::from_byte_index(&layout, byte, Affinity::Downstream).geometry(&layout, 0.).x0 as f32 / self.look.scale;
            let (from, to) = (x(i) + shift, x(i + 1) + shift);
            let gap = ((to / stop).floor() + 1.) * stop - to;
            shift += gap;
            (i, if to >= from { gap } else { 0. })
        }).collect();
        self.shape(doc, part, &text, &runs, &gaps)
    }

    fn shape(&self, doc: &Doc, part: Option<CardLine>, text: &str, runs: &[(Range<usize>, Style)], tabs: &[(usize, f32)]) -> Layout<Ink> {
        FONTS.with_borrow_mut(|(fonts, context)| {
            let Look { scale, font, ink, .. } = self.look;
            let mut b = context.ranged_builder(fonts, text, scale, true);
            let family = if part.is_some() { "Arial, Helvetica, sans-serif" }
                else if doc.rich { "system-ui, sans-serif" } else { "Menlo, Consolas, monospace" };
            b.push_default(StyleProperty::FontFamily(FontFamily::Source(Cow::Borrowed(family))));
            let (font, ink) = match part {
                Some(CardLine::Title) => (14., [34, 34, 34, 255]),
                Some(CardLine::Expiry) => (14., [85, 85, 85, 255]),
                Some(CardLine::Download) => (14., [255; 4]),
                Some(CardLine::Checksum) => (12., [102, 102, 102, 255]),
                None => (font, ink),
            };
            if part.is_some() { b.push_default(StyleProperty::LineHeight(LineHeight::Absolute(font * 1.5))); }
            b.push_default(StyleProperty::FontSize(font));
            b.push_default(StyleProperty::Brush(Ink::Color(ink)));
            b.push_default(StyleProperty::OverflowWrap(OverflowWrap::Anywhere));
            let mut quoted = false;
            for (r, s) in runs {
                let mut push = |property| b.push(property, r.clone());
                if s.has(QUOTE) { push(StyleProperty::Brush(Ink::Color(QUOTED))); quoted |= r.start == 0; }
                if s.has(BOLD) { push(StyleProperty::FontWeight(FontWeight::BOLD)); }
                if s.has(SHARED) && !matches!(part, Some(CardLine::Expiry | CardLine::Checksum)) { push(StyleProperty::FontWeight(FontWeight::SEMI_BOLD)); }
                if s.has(ITALIC) { push(StyleProperty::FontStyle(FontStyle::Italic)); }
                if s.has(UNDERLINE) || s.link.is_some() { push(StyleProperty::Underline(true)); }
                if s.has(STRIKE) { push(StyleProperty::Strikethrough(true)); }
                if s.has(BIG) { push(StyleProperty::FontSize(font * 1.4)); }
                if s.has(SMALL) { push(StyleProperty::FontSize(font * 0.85)); }
                if s.link.is_some() { push(StyleProperty::Brush(Ink::Color(LINK))); }
                if let Some(i) = s.picture {
                    // A tiny character with the picture's advance and line height, so carets and hits need no special case.
                    let (w, h) = self.picture_size(doc, i);
                    push(StyleProperty::Brush(Ink::Picture(i)));
                    push(StyleProperty::Underline(false));
                    push(StyleProperty::Strikethrough(false));
                    push(StyleProperty::FontSize(1.));
                    push(StyleProperty::LetterSpacing(w));
                    push(StyleProperty::LineHeight(LineHeight::Absolute(h)));
                    push(StyleProperty::VerticalAlign(VerticalAlign::length(h / 2.)));
                }
            }
            for (i, _) in text.match_indices('\t') {
                b.push(StyleProperty::Brush(Ink::None), i..i + 1);
                if let Some((_, gap)) = tabs.iter().find(|(at, _)| *at == i) { b.push(StyleProperty::LetterSpacing(*gap), i..i + 1); }
            }
            let mut layout = b.build(text);
            let indent = if quoted { INDENT } else { SIDE };
            let width = part.map_or_else(|| self.inner_width() - (indent - SIDE) * scale,
                |part| self.card_width() - 2. * part.inset() * scale);
            layout.break_all_lines(Some(width.max(1.)));
            layout
        })
    }

    /// Logical size, no wider than the text.
    fn picture_size(&self, doc: &Doc, picture: usize) -> (f32, f32) {
        let image = &doc.pictures[picture].image.0;
        let (w, h) = (image.width as f32, image.height as f32);
        let k = ((self.inner_width() / self.look.scale - INDENT) / w).min(1.);
        (w * k, h * k)
    }

    /// Position under a point of the content.
    pub fn hit(&mut self, doc: &Doc, x: f32, y: f32) -> (Pos, Affinity) {
        if y < 0. { return (Pos::default(), Affinity::Downstream); }
        let line = self.line_at(y);
        let mut top = self.top(line);
        // The first layout of a line can change its height.
        let mut line = line;
        loop {
            self.row(doc, line);
            if y < top + self.rows[line].height || line + 1 == self.rows.len() { break; }
            top += self.rows[line].height;
            line += 1;
        }
        let x = x - self.indent(doc, line);
        let y = y - top - self.above(doc, line);
        let c = Cursor::from_point(self.row(doc, line), x, y);
        (doc.clamp(Pos { line, byte: c.index() }), c.affinity())
    }

    fn cursor(&mut self, doc: &Doc, at: Pos, affinity: Affinity) -> Cursor { Cursor::from_byte_index(self.row(doc, at.line), at.byte, affinity) }

    /// Caret in content pixels.
    pub fn caret(&mut self, doc: &Doc, at: Pos, affinity: Affinity) -> Rect {
        let mut shown = at;
        if let Some((p, text)) = &self.preedit && *p == at { shown.byte += text.len(); }
        let c = self.cursor(doc, shown, affinity);
        let mut r = c.geometry(self.row(doc, at.line), 0.);
        // Next to a picture the caret stays as tall as the line, elsewhere it follows the text.
        if r.y1 <= r.y0 { r.y1 = r.y0 + f64::from(self.look.font * self.look.scale * 1.2); }
        Rect::new(r.x0, r.y0, r.x1, r.y1) + Vec2::new(self.indent(doc, at.line).into(), (self.top(at.line) + self.above(doc, at.line)).into())
    }

    /// Next position to the left or right.
    pub fn step(&mut self, doc: &Doc, at: Pos, affinity: Affinity, right: bool) -> (Pos, Affinity) {
        let c = self.cursor(doc, at, affinity);
        let layout = self.row(doc, at.line);
        let next = if right { c.next_visual(layout) } else { c.previous_visual(layout) };
        if next.index() != at.byte { return (Pos { line: at.line, byte: next.index() }, next.affinity()); }
        let forward = right != layout.is_rtl();
        (if forward && at.line + 1 < doc.paras.len() { Pos { line: at.line + 1, byte: 0 } }
        else if !forward && at.line > 0 { doc.line_end(at.line - 1) }
        else { at }, Affinity::Downstream)
    }

    /// Cluster end for Delete or start for Backspace, in reading order.
    pub fn neighbour(&mut self, doc: &Doc, at: Pos, forward: bool) -> Pos {
        let c = self.cursor(doc, at, Affinity::Downstream);
        let layout = self.row(doc, at.line);
        let cluster = if forward { c.downstream_cluster(layout) } else { c.upstream_cluster(layout) };
        match cluster.map(|c| c.text_range()) {
            Some(r) => Pos { line: at.line, byte: if forward { r.end } else { r.start } },
            None if forward && at.line + 1 < doc.paras.len() => Pos { line: at.line + 1, byte: 0 },
            None if !forward && at.line > 0 => doc.line_end(at.line - 1),
            None => at,
        }
    }

    /// Start or end of the displayed line.
    pub fn line_edge(&mut self, doc: &Doc, at: Pos, affinity: Affinity, end: bool) -> (Pos, Affinity) {
        let c = self.cursor(doc, at, affinity);
        let layout = self.row(doc, at.line);
        let s = Selection::new(c, c);
        let c = if end { s.line_end(layout, false) } else { s.line_start(layout, false) }.focus();
        (Pos { line: at.line, byte: c.index() }, c.affinity())
    }

    /// Scroll so that the box is inside the page.
    pub fn reveal(&mut self, r: Rect) {
        let edge = TOP * self.look.scale;
        let (top, bottom) = (r.y0 as f32 - edge, r.y1 as f32 + edge);
        if bottom - top > self.page() || top < self.scroll { self.scroll = top; }
        else if bottom > self.scroll + self.page() { self.scroll = bottom - self.page(); }
        self.clamp_scroll();
    }

    /// Paint the viewport.
    pub fn paint(&mut self, doc: &Doc, selected: Option<(Pos, Pos)>, downloads: &mut Vec<(Rect, String)>) -> slint::Image {
        let (w, h) = ((self.look.width * self.look.scale).ceil() as u32, self.page().ceil() as u32);
        // The painter counts in u16.
        if w == 0 || h == 0 || w > 16000 || h > 16000 { return slint::Image::default(); }
        self.clamp_scroll();
        let first = self.line_at(self.scroll);
        let mut last = first;
        let mut y = self.top(first);
        while y < self.scroll + self.page() && last < doc.paras.len() {
            let guessed = self.rows[last].height;
            self.row(doc, last);
            // Scrolling up into a line of unknown height must not move the lines below it.
            if last == first && y < self.scroll { self.scroll = (self.scroll + self.rows[last].height - guessed).max(y); }
            y += self.rows[last].height;
            last += 1;
        }
        self.clamp_scroll();
        if self.rows.iter().filter(|r| r.layout.is_some()).count() > KEEP {
            for (i, row) in self.rows.iter_mut().enumerate() { if i < first || i >= last { row.layout = None; } }
        }
        let mut painter = self.painter.take().filter(|p| p.0 == w && p.1 == h).unwrap_or_else(|| (w, h, VelloCpuImageRenderer::new(w, h)));
        painter.2.reset();
        let mut pixels = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(w, h);
        painter.2.render(|scene| {
            let mut y = self.top(first) - self.scroll;
            for line in first..last {
                if let Some(part) = CardLine::at(doc, line) {
                    self.paint_card(scene, doc, line, part, y, downloads);
                }
                self.paint_line(scene, doc, line, y + self.above(doc, line), selected);
                y += self.rows[line].height;
            }
        }, pixels.make_mut_bytes());
        self.painter = Some(painter);
        slint::Image::from_rgba8_premultiplied(pixels)
    }

    /// Paint only the visible rows, including when the top of a tall card has scrolled away.
    fn paint_card(&self, scene: &mut impl PaintScene, doc: &Doc, line: usize, part: CardLine, y: f32, downloads: &mut Vec<(Rect, String)>) {
        let k = f64::from(self.look.scale);
        let first = part == CardLine::Title;
        let last = !doc.paras[line].end.has(SHARED);
        let left = f64::from(SIDE) * k;
        let top = f64::from(y).round() + if first { 12. * k } else { 0. };
        let bottom = f64::from(y + self.rows[line].height).round() - if last { 12. * k } else { 0. };
        let mut fill = |rect: Rect, radii: RoundedRectRadii, ink| {
            scene.fill(Fill::NonZero, Affine::IDENTITY, color(ink), None, &rect.to_rounded_rect(radii), AntiAliasing::Enabled);
        };
        for (inset, ink) in [(0., [208, 215, 222, 255]), (k, [246, 248, 250, 255])] {
            let radius = 6. * k - inset;
            let a = if first { radius } else { 0. };
            let b = if last { radius } else { 0. };
            let rect = Rect::new(left + inset, top + if first { inset } else { 0. },
                left + f64::from(self.card_width()) - inset, bottom - if last { inset } else { 0. });
            fill(rect, RoundedRectRadii::new(a, a, b, b), ink);
        }
        if part == CardLine::Download {
            let layout = self.rows[line].layout.as_ref().unwrap();
            let x = left + 17. * k;
            let y = f64::from(y) + 8. * k;
            let rect = Rect::new(x, y, x + f64::from(layout.width()) + 28. * k, y + f64::from(layout.height().ceil()) + 12. * k);
            fill(rect, RoundedRectRadii::from(4. * k), [47, 111, 222, 255]);
            let block = doc.paras[line - 2..=line + usize::from(!last)].iter().map(|p| p.text.as_str()).collect::<Vec<_>>().join("\n");
            downloads.push((Affine::scale(1. / k).transform_rect_bbox(rect), block));
        }
    }

    fn paint_line(&self, scene: &mut impl PaintScene, doc: &Doc, line: usize, y: f32, selected: Option<(Pos, Pos)>) {
        let layout = self.rows[line].layout.as_ref().expect("visible line has a layout");
        let at = Affine::translate((f64::from(self.indent(doc, line)), f64::from(y)));
        let fill = |scene: &mut _, brush: Color, r: Rect| PaintScene::fill(scene, Fill::NonZero, at, brush, None, &r, AntiAliasing::Enabled);
        let boxes = |from: usize, to: usize| {
            let c = |byte, affinity| Cursor::from_byte_index(layout, byte, affinity);
            Selection::new(c(from, Affinity::Downstream), c(to, Affinity::Upstream)).geometry(layout)
        };
        if let Some((a, b)) = selected.filter(|(a, b)| a.line <= line && line <= b.line) {
            let ink = color(self.look.selection);
            let from = if a.line == line { a.byte } else { 0 };
            let to = if b.line == line { b.byte } else { doc.paras[line].text.len() };
            for (r, _) in boxes(from, to) { fill(scene, ink, Rect::new(r.x0, r.y0, r.x1, r.y1)); }
            if b.line > line {
                // A selected line end shows as a small box.
                let r = Cursor::from_byte_index(layout, to, Affinity::Upstream).geometry(layout, self.look.font * self.look.scale * 0.3);
                fill(scene, ink, Rect::new(r.x0, r.y0, r.x1, r.y1));
            }
        }
        let snap = if self.look.scale < 1.5 { GlyphPixelSnap::Hinted } else { GlyphPixelSnap::Baseline };
        for item in layout.lines().flat_map(|l| l.items().collect::<Vec<_>>()) {
            let PositionedLayoutItem::GlyphRun(glyphs) = item else { continue };
            let run = glyphs.run();
            match glyphs.style().brush {
                Ink::None => {}
                Ink::Picture(i) => {
                    let (w, h) = self.picture_size(doc, i);
                    let k = f64::from(self.look.scale);
                    let image = &doc.pictures[i].image.0;
                    let size = Affine::scale_non_uniform(f64::from(w) * k / f64::from(image.width), f64::from(h) * k / f64::from(image.height));
                    for g in glyphs.positioned_glyphs() {
                        let y = f64::from(glyphs.baseline()) - f64::from(h) * k / 2.;
                        scene.draw_image(ImageBrush { image, sampler: Default::default() }, at * Affine::translate((f64::from(g.x).round(), y.round())) * size);
                    }
                }
                Ink::Color(ink) => {
                    let synthesis = run.synthesis();
                    let slant = synthesis.skew().map(|angle| Affine::skew(-f64::from(angle).to_radians().tan(), 0.));
                    let weight = if synthesis.embolden() { f64::from(run.font_size()) * 0.02 } else { 0. };
                    let coords: Vec<i16> = run.normalized_coords().iter().map(|c| c.to_bits()).collect();
                    scene.draw_glyphs(run.font(), run.font_size(), snap, &coords, Vec2::new(weight, weight), Fill::NonZero, color(ink), 1.,
                        at, slant, glyphs.positioned_glyphs().map(|g| Glyph { id: g.id as _, x: g.x, y: g.y }), AntiAliasing::Enabled);
                    let metrics = run.font_metrics();
                    let style = glyphs.style();
                    for (on, offset, size) in [(&style.underline, metrics.underline_offset, metrics.underline_size),
                        (&style.strikethrough, metrics.strikethrough_offset, metrics.strikethrough_size)] {
                        if on.is_none() { continue; }
                        let top = f64::from(glyphs.baseline() - offset).round();
                        let x = f64::from(glyphs.offset());
                        fill(scene, color(ink), Rect::new(x, top, x + f64::from(glyphs.advance()), top + f64::from(size).round().max(1.)));
                    }
                }
            }
        }
        if CardLine::at(doc, line).is_some() { return; }
        for bad in &doc.paras[line].bad {
            let step = 2. * f64::from(self.look.scale);
            for (r, _) in boxes(bad.start, bad.end) {
                let mut wave = BezPath::new();
                let bottom = r.y1 - step / 2.;
                wave.move_to((r.x0, bottom));
                let mut x = r.x0;
                let mut up = true;
                while x < r.x1 {
                    x = (x + step).min(r.x1);
                    wave.line_to((x, if up { bottom - step } else { bottom }));
                    up = !up;
                }
                scene.stroke(&Stroke::new(f64::from(self.look.scale)), at, MISSPELLED, None, &wave, AntiAliasing::Enabled);
            }
        }
    }
}

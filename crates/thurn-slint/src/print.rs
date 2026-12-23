//! Plain text pages to a printer or a PDF file.
use crate::{Gui, windows::Frame};
use krilla::{Document, geom::Point, page::PageSettings, text::{Font, GlyphId, KrillaGlyph}};
use parley::{FontContext, FontFamily, GenericFamily, Layout, LayoutContext, OverflowWrap, StyleProperty};
use std::{collections::HashMap, ops::Range, path::{Path, PathBuf}, rc::Rc};
use thurn_app::{jobs, runtime};

const MARGIN: f32 = 36.;
#[cfg(any(test, not(target_os = "macos")))]
const A4: (f32, f32) = (595.28, 841.89);

impl Gui {
    /// Print dialog of the system. Each document starts on a new page.
    pub fn print_text(&self, parent: Option<&Rc<Frame>>, documents: Vec<String>) {
        let (g, parent) = (self.rc(), parent.cloned());
        let (dir, paper) = (self.paths.tmp(), paper());
        runtime::spawn(async move {
            let result = jobs::work("print", move || {
                let pdf = pdf(&documents, paper)?;
                std::fs::create_dir_all(&dir)?;
                let path = dir.join(format!("print-{}.pdf", thurn_mail::compose::random_hex(6)?));
                thurn_base::platform::filesystem::replace_private(&path, &pdf)?;
                anyhow::Ok(path)
            }).await;
            let error = match result {
                Ok(Ok(path)) => dialog(parent.as_ref(), &path).await.err(),
                Ok(Err(e)) => Some(e),
                Err(e) => Some(anyhow::anyhow!(e)),
            };
            if let Some(e) = error { g.status(&format!("Could not print. {e:#}"), true); }
        });
    }

    pub fn export_pdf(&self, documents: Vec<String>, path: PathBuf) {
        let (g, paper) = (self.rc(), paper());
        runtime::spawn(async move {
            let result = jobs::work("pdf", move || {
                std::fs::write(&path, pdf(&documents, paper)?)?;
                anyhow::Ok(path)
            }).await;
            match result {
                Ok(Ok(path)) => g.status(&format!("Saved {}", path.display()), false),
                Ok(Err(e)) => g.status(&format!("Not saved: {e:#}"), true),
                Err(_) => g.status("Save interrupted", true),
            }
        });
    }
}

/// Portrait paper size in points.
fn paper() -> (f32, f32) {
    #[cfg(target_os = "macos")]
    return crate::system::macos::paper();
    // shortcut: Windows has no such variables and gets A4, read LOCALE_IPAPERSIZE when Letter users ask
    #[cfg(not(target_os = "macos"))]
    {
        let locale = ["LC_ALL", "LC_PAPER", "LANG"].iter().find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty())).unwrap_or_default();
        if ["_US", "_CA", "_MX", "_PH"].iter().any(|c| locale.contains(c)) { (612., 792.) } else { A4 }
    }
}

/// Rows of lines per page. No line is cut in two.
fn paginate(lines: impl Iterator<Item = (f32, f32)>, height: f32) -> Vec<Range<usize>> {
    let (mut pages, mut first, mut start, mut count) = (vec![], 0, 0., 0);
    for (i, (top, bottom)) in lines.enumerate() {
        if i > first && bottom - start > height {
            pages.push(first..i);
            (first, start) = (i, top);
        }
        count = i + 1;
    }
    pages.push(first..count);
    pages
}

fn pdf(documents: &[String], (width, height): (f32, f32)) -> anyhow::Result<Vec<u8>> {
    let (mut fonts, mut layouts) = (FontContext::default(), LayoutContext::<()>::new());
    let mut embedded = HashMap::new();
    let mut out = Document::new();
    let size = || PageSettings::from_wh(width, height).ok_or_else(|| anyhow::anyhow!("Unknown paper size"));
    for text in documents {
        let text = text.replace('\0', "�");
        let mut builder = layouts.ranged_builder(&mut fonts, &text, 1., false);
        builder.push_default(StyleProperty::FontFamily(FontFamily::from(GenericFamily::SansSerif)));
        builder.push_default(StyleProperty::FontSize(10.));
        builder.push_default(StyleProperty::OverflowWrap(OverflowWrap::Anywhere));
        let mut layout: Layout<()> = builder.build(&text);
        layout.break_all_lines(Some(width - 2. * MARGIN));
        let lines: Vec<_> = layout.lines().collect();
        let place = |l: &parley::Line<'_, ()>| (l.metrics().block_min_coord, l.metrics().block_max_coord);
        for rows in paginate(lines.iter().map(place), height - 2. * MARGIN) {
            let mut page = out.start_page_with(size()?);
            let mut surface = page.surface();
            let top = lines.get(rows.start).map_or(0., |l| place(l).0);
            for line in &lines[rows] {
                let y = MARGIN + line.metrics().baseline - top;
                let mut x = MARGIN + line.metrics().offset;
                for run in line.runs() {
                    let font = run.font().clone();
                    let (data, id) = font.data.into_raw_parts();
                    let Some(face) = embedded.entry((id, font.index)).or_insert_with(|| Font::new(data.into(), font.index)).clone() else { continue };
                    let (start, points) = (x, run.font_size());
                    let mut glyphs: Vec<KrillaGlyph> = Vec::new();
                    for cluster in run.visual_clusters() {
                        if cluster.is_ligature_continuation() {
                            if let Some(last) = glyphs.last_mut() { last.text_range.end = cluster.text_range().end; }
                            continue;
                        }
                        for g in cluster.glyphs() {
                            glyphs.push(KrillaGlyph::new(GlyphId::new(g.id), g.advance / points, g.x / points, g.y / points, 0., cluster.text_range(), None));
                            x += g.advance;
                        }
                    }
                    surface.draw_glyphs(Point::from_xy(start, y), &glyphs, face, &text, points, false);
                }
            }
            surface.finish();
            page.finish();
        }
    }
    out.finish().map_err(|e| anyhow::anyhow!("PDF: {e:?}"))
}

#[cfg(target_os = "macos")]
async fn dialog(parent: Option<&Rc<Frame>>, path: &Path) -> anyhow::Result<()> {
    if let Some(parent) = parent { parent.present(); }
    anyhow::ensure!(crate::system::macos::print(path), "No printer dialog");
    Ok(())
}

/// The portal shows the dialog of the desktop. Without a portal the PDF viewer prints.
#[cfg(all(unix, not(target_os = "macos")))]
async fn dialog(_: Option<&Rc<Frame>>, path: &Path) -> anyhow::Result<()> {
    if let Err(e) = crate::system::linux::print(path).await {
        log::warn!("Print portal: {e}");
        thurn_store::attachments::open_path(path)?;
    }
    Ok(())
}

/// The PDF viewer of the user prints it.
#[cfg(windows)]
async fn dialog(_: Option<&Rc<Frame>>, path: &Path) -> anyhow::Result<()> { thurn_base::platform::launch::print_path(path) }

#[test]
fn wrapped_lines_fill_portrait_pages() -> anyhow::Result<()> {
    let rows = |n: usize| (0..n).map(|i| (i as f32 * 12., (i + 1) as f32 * 12.));
    assert_eq!(paginate(rows(11), 60.), [0..5, 5..10, 10..11]);
    assert_eq!(paginate(rows(0), 60.).first(), Some(&(0..0)));
    // One line taller than the page still ends up somewhere.
    assert_eq!(paginate([(0., 100.), (100., 112.)].into_iter(), 60.), [0..1, 1..2]);
    let text = thurn_app::export::print_message(format!("Subject: =?utf-8?Q?Test_=C3=A9?=\r\nContent-Type: text/plain\r\n\r\nTax season\r\n{}\r\nFind out when", "&#8199;&#847;".repeat(150)).as_bytes());
    assert!(text.contains("Subject: Test é") && !text.contains("&#") && text.contains("Find out when"));
    let pdf = pdf(&[text, "wrapped words \0".repeat(3000), "Agenda".into()], A4)?;
    if let Some(dir) = std::env::var_os("THURN_SHOT_DIR") { std::fs::write(Path::new(&dir).join("print.pdf"), &pdf)?; }
    let raw = String::from_utf8_lossy(&pdf);
    let boxes: Vec<_> = raw.match_indices("/MediaBox").collect();
    assert!(pdf.starts_with(b"%PDF") && boxes.len() >= 5, "{} pages", boxes.len());
    Ok(())
}

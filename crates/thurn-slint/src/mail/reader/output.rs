//! Source window, saved .eml files, print and PDF.
use super::{find::{hits, step}, pane::{MONO, Pane}};
use crate::{Gui, clipboard::copy_text, ui::mail::{Hit, SourceWindow}, windows::Frame};
use slint::ComponentHandle;
use std::{path::PathBuf, rc::Rc, sync::Arc};
use thurn_app::{export, jobs, runtime};
use thurn_store::store::{Row, Store};

const EML_TITLE: &str = "Save Original EML with All Headers and Attachments";
/// Longer source text makes the view slow.
const SHOWN: usize = 2 << 20;

#[derive(Clone, Copy, PartialEq)]
pub enum Output { Print, Pdf, Eml }

/// What the window shows. True when the text was cut.
fn source_text(raw: &[u8], headers: bool) -> (String, bool) {
    let text = String::from_utf8_lossy(&raw[..raw.len().min(SHOWN)]).replace("\r\n", "\n").replace('\0', "�");
    if headers { (text.split("\n\n").next().unwrap_or_default().to_owned(), false) } else { (text, raw.len() > SHOWN) }
}

/// Raw headers or source of one message.
pub fn show_source(g: &Rc<Gui>, parent: &Rc<Frame>, row: Row, headers: bool, wanted: impl Fn(&Gui) -> bool + 'static) {
    let (g, parent) = (g.clone(), parent.clone());
    runtime::spawn(async move {
        let file = g.files.borrow().get(&row.id).cloned();
        let raw = match file {
            Some(raw) => raw,
            None => match g.load_raw(&row, false).await { Some(raw) => Arc::new(raw), None => return },
        };
        if parent.is_open() && wanted(&g) { source_window(&g, &parent, row, raw, headers); }
    });
}

fn source_window(g: &Rc<Gui>, parent: &Rc<Frame>, row: Row, raw: Arc<Vec<u8>>, headers: bool) {
    let Ok(w) = SourceWindow::new() else { return };
    let (text, cut) = source_text(&raw, headers);
    let partial = row.id >= 0 && g.store.is_partial(row.id).unwrap_or(true);
    w.set_heading(format!("{} — {}", if headers { "Headers" } else { "Source" }, row.subject).into());
    w.set_text(text.into());
    w.set_cut(cut);
    w.set_mono(MONO.into());
    w.set_save_label(if partial { "Download and Save Full EML…" } else { "Save Full EML…" }.into());
    let weak = w.as_weak();
    w.on_copy_all(move || if let Some(w) = weak.upgrade() { copy_text(&w.get_text()); });
    let weak = w.as_weak();
    w.on_find(move |term, from| {
        let hit = weak.upgrade().and_then(|w| step(&hits(&w.get_text(), &term), (0, from.max(0) as usize), true));
        hit.map_or(Hit { start: -1, end: -1 }, |(a, b)| Hit { start: a as i32, end: b as i32 })
    });
    let frame = Rc::downgrade(&g.open(&w, Some(parent)));
    let g = g.weak();
    w.on_save(move || {
        let (Some(g), Some(frame)) = (g.upgrade(), frame.upgrade()) else { return };
        if partial { return g.output_messages(&frame, vec![row.id], &row.subject, Output::Eml); }
        let (raw, name) = (raw.clone(), format!("{}.eml", export::file_name(&row.subject)));
        runtime::spawn(async move {
            if let Some(path) = g.save_file(Some(&frame), EML_TITLE, &name, &[]).await { save(&g, path, move || Ok(raw)).await; }
        });
    });
}

async fn save(g: &Gui, path: PathBuf, read: impl FnOnce() -> anyhow::Result<Arc<Vec<u8>>> + Send + 'static) {
    let result = jobs::work("save-message", move || {
        std::fs::write(&path, &**read()?)?;
        anyhow::Ok(path)
    }).await;
    match result {
        Ok(Ok(path)) => g.status(&format!("Saved {}", path.display()), false),
        Ok(Err(e)) => g.status(&format!("Not saved: {e:#}"), true),
        Err(_) => g.status("Save interrupted", true),
    }
}

impl Gui {
    /// The ids stay fixed, whatever the list selects while a dialog is open.
    pub fn output_messages(&self, parent: &Rc<Frame>, ids: Vec<i64>, subject: &str, output: Output) {
        if ids.is_empty() { return self.status("Select a message first", false); }
        let (g, frame, subject) = (self.rc(), parent.clone(), subject.to_owned());
        if output == Output::Eml {
            return self.app.with_complete_messages(ids, move |_, ids| if frame.is_open() { save_messages(g, frame, ids, subject); });
        }
        let pdf = output == Output::Pdf;
        let action = if pdf { "Export as PDF" } else { "Print" };
        let scope = if ids.len() == 1 { "this message".to_owned() } else { format!("{} messages", ids.len()) };
        runtime::spawn(async move {
            let detail = "Plain text with From, To, Cc, Date and Subject. Attachments and HTML formatting are omitted.";
            let yes = if pdf { "Choose File…" } else { "Print…" };
            if g.choose(Some(&frame), &format!("{action} — {scope}?"), detail, &["Cancel", yes], None).await != 1 { return; }
            let mut path = None;
            if pdf {
                let name: String = subject.chars().take(60).map(|c| if c.is_alphanumeric() || c == ' ' { c } else { '_' }).collect();
                path = g.save_file(Some(&frame), "Export as PDF", &format!("{}.pdf", name.trim()), &[("PDF", &["pdf"])]).await;
                if path.is_none() { return; }
            }
            g.clone().app.with_complete_messages(ids, move |_, ids| print(g, frame, ids, path));
        });
    }
}

fn print(g: Rc<Gui>, frame: Rc<Frame>, ids: Vec<i64>, path: Option<PathBuf>) {
    let file = ids.first().and_then(|id| g.files.borrow().get(id).cloned());
    let paths = g.paths.clone();
    runtime::spawn(async move {
        let (pages, skipped) = match jobs::work("pages", move || export::pages(&paths, &ids, file.as_ref())).await {
            Ok(Ok(output)) => output,
            Ok(Err(e)) => return g.status(&format!("{e:#}"), true),
            Err(_) => return g.status("Could not prepare messages for printing", true),
        };
        if skipped { g.status("Encrypted messages that can't be read were left out", true); }
        if pages.is_empty() || !frame.is_open() { return; }
        match path { Some(path) => g.export_pdf(pages, path), None => g.print_text(Some(&frame), pages) }
    });
}

fn save_messages(g: Rc<Gui>, frame: Rc<Frame>, ids: Vec<i64>, subject: String) {
    runtime::spawn(async move {
        let paths = g.paths.clone();
        if let [id] = ids[..] {
            let file = g.files.borrow().get(&id).cloned();
            let Some(path) = g.save_download(Some(&frame), EML_TITLE, &format!("{}.eml", export::file_name(&subject))).await else { return };
            return save(&g, path, move || match file {
                Some(raw) => Ok(raw),
                None => Store::open_reader(&paths)?.load_complete_body(id)?.map(Arc::new).ok_or_else(|| anyhow::anyhow!("Message unavailable")),
            }).await;
        }
        let title = format!("Save {} Original EML Files with All Headers and Attachments", ids.len());
        let Some(dir) = g.pick_folder(Some(&frame), &title, Some(&thurn_store::attachments::download_dir())).await else { return };
        match jobs::work("save-messages", move || export::save_all(&paths, &ids, &dir)).await {
            Ok(Ok(())) => g.status("Messages saved", false),
            Ok(Err(e)) => g.status(&format!("Save interrupted: {e:#}"), true),
            Err(_) => g.status("Save interrupted", true),
        }
    });
}

/// The message of a pane, for its own menu. Commands of the window act on the same one.
impl Pane {
    pub fn row(&self) -> Option<Row> { self.target.borrow().clone() }
}

#[test]
fn source_is_cut_and_headers_end_at_the_first_blank_line() {
    let raw = b"Subject: A\r\nX: \0\r\n\r\nBody\r\n\r\nMore";
    assert_eq!(source_text(raw, true), ("Subject: A\nX: �".into(), false));
    assert_eq!(source_text(raw, false), ("Subject: A\nX: �\n\nBody\n\nMore".into(), false));
    let (text, cut) = source_text(&vec![b'a'; SHOWN + 1], false);
    assert!(cut && text.len() == SHOWN);
}

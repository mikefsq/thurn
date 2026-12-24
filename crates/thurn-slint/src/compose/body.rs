//! Message text: quote, signature, shared-file lines, format, and files that land in it.
use super::window::{Compose, SendState};
use crate::{Gui, rich_editor::Pasted};
use slint::ComponentHandle;
use std::{path::PathBuf, rc::Rc};
use thurn_app::{outgoing::start_rich, runtime};
use thurn_mail::compose::{Draft, RichQuote};

crate::rich_host!(crate::ui::compose => ComposeWindow);

impl Compose {
    pub(super) fn load_body(self: &Rc<Self>, g: &Gui, source: Option<Box<RichQuote>>) {
        let cfg = g.cfg();
        {
            let d = self.draft.borrow();
            self.editor.load_draft(&d, source, self.kind.get().is_some(), start_rich(&cfg.compose, &d));
        }
        self.editor.check_spelling(&g.paths.data_dir, cfg.compose.spell.as_deref());
        let weak = Rc::downgrade(self);
        self.ui.global::<crate::ui::compose::RichText>().on_download(move |block| {
            let Some(c) = weak.upgrade() else { return };
            let Some(g) = c.gui.upgrade() else { return };
            let d = c.draft.borrow();
            let Some(file) = d.shared.iter().find(|p| p.draft_block() == block.as_str()) else { return };
            match file.download_url(&g.paths, &d.account) {
                Ok(url) => g.open_link_in(Some(&c.frame), url),
                Err(e) => c.say(&e.to_string(), true),
            }
        });
        let weak = Rc::downgrade(self);
        self.editor.on_attach(move |pasted| {
            let Some(c) = weak.upgrade() else { return };
            match pasted {
                Pasted::Picture(name, content_type, data) => c.carry(name, content_type, data),
                Pasted::File(path) => {
                    // One question for all files of a paste.
                    c.arriving.borrow_mut().push(path);
                    if c.arriving.borrow().len() == 1 {
                        runtime::spawn(async move { let paths = c.arriving.take(); c.add_files(paths); });
                    }
                }
            }
        });
    }

    pub(super) fn collect_body(&self, d: &mut Draft) {
        d.body = self.editor.to_plain();
        if !d.body.ends_with('\n') { d.body.push('\n'); }
        let rich = self.editor.is_rich();
        d.html = rich.then(|| self.editor.to_html());
        d.inline = if rich { self.editor.inline_parts() } else { vec![] };
    }

    /// Plain and HTML form of the sender's signature.
    fn signature(&self) -> Option<(String, String)> {
        let cfg = self.gui.upgrade()?.cfg();
        let d = self.draft.borrow();
        let (plain, html) = cfg.signature_for(cfg.account(&d.account).ok()?.identity(&d.from.email)?)?;
        Some((plain.to_string(), html?.to_string()))
    }

    pub(super) fn richen_signature(&self) {
        if let Some((plain, html)) = self.signature() { self.editor.richen_signature(&plain, &html); }
    }

    pub(super) fn place_reply_cursor(&self) { self.editor.place_cursor(self.draft.borrow().reply_line); }

    pub(super) fn format_picked(self: &Rc<Self>) {
        let rich = self.ui.get_format() == 1;
        if rich == self.editor.is_rich() { return; }
        if rich || !self.editor.loses_formatting() { return self.change_format(rich); }
        self.ui.set_format(1);
        let (Some(g), weak) = (self.gui.upgrade(), Rc::downgrade(self)) else { return };
        g.confirm_in(Some(&self.frame), "Switch to plain text?",
            "This removes formatting and replaces inline pictures with text. File attachments stay attached.",
            "Use Plain Text", move || if let Some(c) = weak.upgrade() {
                c.change_format(false);
                c.ui.set_format(0);
            });
    }

    fn change_format(&self, rich: bool) {
        let signature = self.signature();
        let d = &mut *self.draft.borrow_mut();
        self.editor.change_format(rich, d.reply_line, signature.as_ref().map(|(p, h)| (p.as_str(), h.as_str())), &mut d.shared);
    }

    /// Pictures go into rich text at the caret, everything else into the attachment list.
    pub(super) fn drop_files(self: &Rc<Self>, paths: Vec<PathBuf>) {
        if self.state.get() != SendState::Editing { return; }
        if self.editor.is_rich() { self.editor.take_files(paths.iter().map(PathBuf::as_path)); } else { self.add_files(paths); }
    }
}

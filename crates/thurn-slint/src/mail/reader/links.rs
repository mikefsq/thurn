//! Links of the shown view, unsubscribe addresses, and text that keeps its styles.
use super::pane::{Pane, model, on};
use crate::{clipboard::copy_text, ui::mail::{Link, Unsubscribe}};
use slint::{Image, SharedString, StyledText};
use std::{cell::RefCell, rc::Rc};
use thurn_mail::compose::{Draft, ListInfo, parse_addrs, parse_mailto};
use thurn_render::{Kind, Rendered, links::inspect};

#[derive(Default)]
pub struct State {
    /// Unsubscribe addresses and the folder of their message.
    ways: RefCell<(i64, Vec<String>)>,
}

pub fn connect(pane: &Rc<Pane>) {
    pane.ui.on_copy_text(|text| copy_text(&text));
    on!(pane, on_open_link, |p, link| p.open_link(&link));
    on!(pane, on_draft_unsubscribe, |p, i| p.draft_unsubscribe(i as usize));
}

fn openable(link: &thurn_render::Link) -> bool {
    let scheme = link.target.split_once("://").map(|(s, _)| s.to_ascii_lowercase());
    !link.host.is_empty() && matches!(scheme.as_deref(), Some("http" | "https"))
}

/// Leads with the parsed host, never with a part of the sender's text.
fn card(link: &thurn_render::Link) -> Link {
    let host = if link.host.is_empty() { "No web host" } else { &link.host };
    Link {
        title: if link.n == 0 { host.into() } else { format!("[{}]  {host}", link.n).into() },
        warnings: model(link.warnings.iter().map(SharedString::from)),
        label: if link.text.is_empty() || link.text == link.target { SharedString::new() }
            else { format!("Link text: {}", thurn_base::terminal_text(&link.text, false)).into() },
        target: link.target.as_str().into(),
        unwrapped: if link.wrappers.is_empty() { SharedString::new() } else { format!("Unwrapped from {}", link.wrappers.join(", ")).into() },
        can_open: openable(link),
    }
}

impl Pane {
    pub fn set_links(&self, links: Vec<thurn_render::Link>) {
        self.ui.set_links_label(match links.len() { 0 => "No links in this view".into(), 1 => "1 Link".into(), n => format!("{n} Links").into() });
        self.ui.set_links_warn(links.iter().any(|l| !l.warnings.is_empty()));
        self.ui.set_links(model(links.iter().map(card)));
    }

    /// Clicked in the page. Opening it needs another click.
    pub fn show_link(&self, uri: &str, label: &str, x: f32, y: f32) {
        self.ui.set_link(card(&inspect(0, label, uri)));
        self.ui.set_link_x(x);
        self.ui.set_link_y(y);
        self.ui.set_link_rev(self.ui.get_link_rev() + 1);
    }

    pub fn hover_link(&self, link: Option<(&str, &str)>) {
        self.ui.set_over_link(link.is_some());
        let Some(g) = self.gui.upgrade() else { return };
        let Some((uri, label)) = link else { return g.status("", false) };
        let link = inspect(0, label, uri);
        let warning = link.warnings.first().map(|w| format!("   ⚠ {w}")).unwrap_or_default();
        g.status(&format!("→ {}{warning}", link.target), !warning.is_empty());
    }

    fn open_link(&self, link: &Link) {
        let Some(g) = self.gui.upgrade() else { return };
        let link = inspect(0, "", &link.target);
        if !openable(&link) { return; }
        let target = link.target.clone();
        if link.warnings.is_empty() { return g.open_link_in(self.frame.upgrade().as_ref(), &target); }
        let (gui, frame) = (g.weak(), self.frame.clone());
        g.confirm_in(self.frame.upgrade().as_ref(), &format!("Open a link to {}?", link.host), &link.warnings.join("\n"), "Open Link", move || {
            if let Some(g) = gui.upgrade() { g.open_link_in(frame.upgrade().as_ref(), &target); }
        });
    }

    pub fn set_unsubscribe(&self, folder: i64, list: Option<ListInfo>) {
        let list = list.unwrap_or_default();
        self.ui.set_list_id(list.id.unwrap_or_default().into());
        self.ui.set_unsubscribe(model(list.unsubscribe.iter().map(|way| match parse_mailto(way) {
            Some((address, ..)) => Unsubscribe { email: true, text: format!("Email {address}").into(), target: SharedString::new() },
            None => {
                let link = inspect(0, "", way);
                let warning = link.warnings.first().map(|w| format!("\n⚠ {w}")).unwrap_or_default();
                Unsubscribe { email: false, text: format!("Web page: {}{warning}", link.target).into(), target: link.target.into() }
            }
        })));
        self.links.ways.replace((folder, list.unsubscribe));
    }

    fn draft_unsubscribe(&self, index: usize) {
        let Some(g) = self.gui.upgrade() else { return };
        let (folder, way) = { let ways = self.links.ways.borrow(); (ways.0, ways.1.get(index).cloned()) };
        let Some((address, subject, body)) = way.as_deref().and_then(parse_mailto) else { return };
        let Some(account) = g.mail_account_for(Some(folder)) else { return };
        match Draft::new(&g.cfg(), &account) {
            Ok(mut d) => {
                d.to = parse_addrs(&address);
                d.subject = if subject.is_empty() { "unsubscribe".into() } else { subject };
                if !body.is_empty() { d.body = body; }
                g.compose_draft(d);
            }
            Err(e) => g.status(&format!("{e:#}"), true),
        }
    }
}

/// Text that Markdown shows as it is. Blank lines and indents stay.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut start = true;
    for c in text.chars() {
        match c {
            '\n' => out.push_str(if start { "\u{a0}\\\n" } else { "\\\n" }),
            '\r' | '\0' => {}
            ' ' | '\t' if start => out.push('\u{a0}'),
            c if c.is_ascii_punctuation() => { out.push('\\'); out.push(c); }
            c => out.push(c),
        }
        start = c == '\n' || start && matches!(c, ' ' | '\t');
    }
    out
}

pub fn markdown(text: &str) -> StyledText {
    StyledText::from_markdown(text).unwrap_or_else(|e| {
        log::warn!("styled text: {e}");
        StyledText::from_plain_text(text)
    })
}

pub fn styled(body: &Rendered) -> StyledText {
    let mut out = String::new();
    for line in &body.lines {
        if line.iter().all(|(t, _)| t.trim().is_empty()) { out.push('\u{a0}'); }
        for (i, (text, kind)) in line.iter().enumerate() {
            let shown = if i == 0 { escape(text) } else { escape(&format!(".{text}"))[2..].to_owned() };
            let solid = !text.is_empty() && text.trim() == text;
            out.push_str(&match kind {
                Kind::Strong if solid => format!("**{shown}**"),
                Kind::Emphasis if solid => format!("*{shown}*"),
                Kind::Link(_) => format!("<u><font color=\"#3a7bd5\">{shown}</font></u>"),
                Kind::Image | Kind::Marker(_) => format!("<font color=\"#888888\">{shown}</font>"),
                _ => shown,
            });
        }
        out.push_str("\\\n");
    }
    if out.ends_with("\\\n") { out.truncate(out.len() - 2); }
    markdown(&out)
}

/// A logo needs only shapes. Scripts, embedded images, filters and DTDs never reach the parser.
pub fn logo(svg: &[u8]) -> Option<Image> {
    let text = std::str::from_utf8(svg).ok()?.to_ascii_lowercase();
    if ["<script", "<image", "<foreignobject", "<filter", "<!doctype", "<!entity"].iter().any(|t| text.contains(t)) { return None; }
    Image::load_from_svg_data(svg).ok()
}

impl Pane {
    pub fn open_links(&self) { self.ui.set_links_rev(self.ui.get_links_rev() + 1); }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logos_render_and_risky_svg_is_refused() {
        assert!(logo(br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 10"><rect width="20" height="10" fill="#c00"/></svg>"##).is_some());
        for risky in [
            r#"<svg xmlns="http://www.w3.org/2000/svg"><image href="https://tracker.example/p.png"/></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><FILTER id="f"/></svg>"#,
            r#"<!DOCTYPE svg [<!ENTITY a "aaaa">]><svg xmlns="http://www.w3.org/2000/svg">&a;</svg>"#,
        ] {
            assert!(logo(risky.as_bytes()).is_none(), "{risky}");
        }
    }

    #[test]
    fn sender_text_never_becomes_markup() {
        let raw = "<b>x</b> **y** [z](https://example.org) & # 1. `c`\n\n   > quote\n- item";
        let body = thurn_render::text_to_rendered(raw);
        assert!(StyledText::from_markdown(&escape(raw)).is_ok());
        let plain = |t: StyledText| format!("{t:?}");
        for shown in [plain(markdown(&escape(raw))), plain(styled(&body))] {
            assert!(shown.contains("<b>x</b> **y** ") && shown.contains("> quote") && shown.contains("- item"), "{shown}");
        }
    }
}

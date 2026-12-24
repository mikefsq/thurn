//! Reflow the visible DOM as text with semantic formatting. The source has
//! already passed the Blitz stream filter. Never copy sender CSS or image URLs.
use super::protocol::MAX_PAGE;
use anyhow::{Result, ensure};
use blitz_dom::{CopyStyleGetters, Node};
use blitz_html::HtmlDocument;
use std::fmt::Write;
use style::computed_values::{overflow_x::T as Overflow, visibility::T as Visibility};
use style::values::{computed::font::FontStyle, specified::box_::Display};
use thurn_render::browser::{allowed_link, escape};

const CSS: &str = "
body { margin: 8px 12px; line-height: 1.45; overflow-wrap: anywhere }
p,ul,ol,dl,pre,table { margin: 0 0 .75em }
h1,h2,h3,h4,h5,h6 { margin: .75em 0 .35em; line-height: 1.2 }
h1 { font-size: 1.5em } h2 { font-size: 1.3em } h3 { font-size: 1.15em }
h4,h5,h6 { font-size: 1em }
a { text-decoration: underline }
ul,ol { padding-left: 1.6em }
blockquote { margin: .5em 0 .75em .25em; padding-left: .8em; border-left: 3px solid }
pre,code { font-family: monospace } pre { white-space: pre-wrap }
table { border-collapse: collapse }
th,td { padding: .2em .8em .2em 0; text-align: left; vertical-align: top }
th { border-bottom: 1px solid }
";

pub(super) fn document(doc: &HtmlDocument, theme: &str) -> Result<String> {
    serialize(doc, theme, visible)
}

pub(super) fn styled_document(doc: &HtmlDocument, theme: &str) -> Result<String> {
    serialize(doc, theme, styled_visible)
}

fn serialize(doc: &HtmlDocument, theme: &str, visible: fn(&Node) -> bool) -> Result<String> {
    let mut out = format!("<!doctype html><meta charset=utf-8><style>{CSS}{theme}</style><body>");
    if let Some(body) = doc.find_body_node() {
        append(body, false, false, 0, &mut out, visible)?;
    }
    // Only data tables and real preformatted blocks survive the Clean pass.
    // Give them the whole pane, keeping ordinary paragraphs at the chosen measure.
    if !theme.is_empty() && (out.contains("<table>") || out.contains("<pre>")) {
        let style_end = out.find("</style>").unwrap();
        out.insert_str(style_end, "body{max-width:none}");
    }
    ensure!(out.len() <= MAX_PAGE);
    Ok(out)
}

fn tag(node: &Node) -> &str {
    node.element_data().map_or("", |e| &*e.name.local)
}

// Mail generators commonly nest one-cell presentation tables around a real
// grid. Judge each table by its own rows, never by rows in a descendant table.
fn data_table(table: &Node) -> bool {
    if let Some(role) = table.attr("role".into()) {
        if role.eq_ignore_ascii_case("presentation") || role.eq_ignore_ascii_case("none") {
            return false;
        }
        if role.eq_ignore_ascii_case("table") || role.eq_ignore_ascii_case("grid") {
            return true;
        }
    }
    let mut rows = 0;
    let mut pending = table.children.to_vec();
    while let Some(id) = pending.pop() {
        let node = table.with(id);
        match tag(node) {
            "thead" | "th" | "caption" => return true,
            "tbody" | "tfoot" => pending.extend(&node.children),
            "tr" => {
                let mut cells = 0;
                for &id in &node.children {
                    match tag(node.with(id)) {
                        "th" => return true,
                        "td" => cells += 1,
                        _ => {}
                    }
                }
                if cells > 1 {
                    rows += 1;
                }
            }
            _ => {}
        }
    }
    rows >= 2
}

fn styled_visible(node: &Node) -> bool {
    let Some(style) = node.primary_styles() else { return false };
    node.attr("hidden".into()).is_none()
        && style.clone_display() != Display::None
        && style.get_inherited_box().visibility == Visibility::Visible
        && style.get_effects().opacity > 0.
}

// Serialization uses geometry only to reject zero-sized clipped boxes. Walk
// exactly the visible DOM branches it visits; hidden preheaders must not force
// shaping and layout of an otherwise purely style-based Clean conversion.
pub(super) fn needs_layout(doc: &HtmlDocument) -> bool {
    let Some(body) = doc.find_body_node() else { return false };
    let mut pending = vec![body];
    while let Some(node) = pending.pop() {
        if matches!(tag(node), "" | "style" | "head" | "col" | "colgroup") || !styled_visible(node) {
            continue;
        }
        let style = node.primary_styles().unwrap();
        if (style.clone_overflow_x() == Overflow::Hidden || style.clone_overflow_y() == Overflow::Hidden) && !bordered_block(node) {
            return true;
        }
        pending.extend(node.children.iter().map(|&id| node.with(id)));
    }
    false
}

// A painted border gives a block's border box a positive minimum size,
// even with width/height/max-size zero. Restrict this inference to ordinary
// block/table flow; malformed table children and other formatting contexts
// still take the full layout path rather than guessing whether a box exists.
fn bordered_block(node: &Node) -> bool {
    if node.display_style() != Some(Display::Block) { return false; }
    let Some(style) = node.primary_styles() else { return false };
    let b = style.get_border();
    let x = (!b.border_left_style.none_or_hidden() && b.border_left_width.0.to_f32_px() > 0.)
        || (!b.border_right_style.none_or_hidden() && b.border_right_width.0.to_f32_px() > 0.);
    let y = (!b.border_top_style.none_or_hidden() && b.border_top_width.0.to_f32_px() > 0.)
        || (!b.border_bottom_style.none_or_hidden() && b.border_bottom_width.0.to_f32_px() > 0.);
    if !x || !y { return false; }
    let mut child = node;
    while let Some(parent) = child.parent_node().filter(|p| p.is_element()) {
        if child.position().is_absolutely_positioned() { return false; }
        let Some(display) = child.display_style() else { return false };
        let valid = match parent.display_style() {
            Some(Display::Block | Display::TableCell) => matches!(display, Display::Block | Display::Table | Display::InlineTable),
            Some(Display::Table | Display::InlineTable) => matches!(display,
                Display::TableRow | Display::TableRowGroup | Display::TableHeaderGroup | Display::TableFooterGroup),
            Some(Display::TableRowGroup | Display::TableHeaderGroup | Display::TableFooterGroup) => display == Display::TableRow,
            Some(Display::TableRow) => display == Display::TableCell,
            _ => false,
        };
        if !valid { return false; }
        child = parent;
    }
    true
}

fn visible(node: &Node) -> bool {
    if !styled_visible(node) { return false; }
    let style = node.primary_styles().unwrap();
    let size = node.final_layout().size;
    !(style.clone_overflow_y() == Overflow::Hidden && size.height == 0.)
        && !(style.clone_overflow_x() == Overflow::Hidden && size.width == 0.)
}

fn decorative(node: &Node) -> bool {
    ["width", "height"]
        .iter()
        .any(|&k| node.attr(k.into()).is_some_and(|v| matches!(v.trim(), "0" | "0px" | "1" | "1px")))
        || node.attr("role".into()).is_some_and(|r| matches!(r, "presentation" | "none"))
}

fn append(node: &Node, grid: bool, in_link: bool, depth: usize, out: &mut String, visible: fn(&Node) -> bool) -> Result<()> {
    ensure!(depth <= 160 && out.len() <= MAX_PAGE);
    if let Some(text) = node.text_data() {
        // A layout cell may have a zero font size but still contain children
        // that restore it. Only omit the direct text in that case.
        if !node
            .parent_node()
            .and_then(Node::primary_styles)
            .is_some_and(|s| s.get_font().font_size.computed_size().px() == 0.)
        {
            // A URL used as an anchor label must keep its actual destination,
            // even when the label looks like a different clickable address.
            if in_link {
                out.push_str(&escape(&text.content));
            } else {
                out.push_str(&super::literal(&text.content));
            }
        }
        return Ok(());
    }
    let name = tag(node);
    if matches!(name, "" | "style" | "head" | "col" | "colgroup") || !visible(node) {
        return Ok(());
    }
    let Some(style) = node.primary_styles() else { return Ok(()) };
    let display = style.clone_display();
    let grid = if name == "table" { data_table(node) } else { grid };
    let href = node.attr("href".into()).filter(|href| name == "a" && allowed_link(href));
    let output_tag = match name {
        "img" => {
            if decorative(node) {
                return Ok(());
            }
            if let Some(alt) = node.attr("alt".into()).filter(|t| !t.trim().is_empty()) {
                out.push_str(&escape(alt));
            }
            return Ok(());
        }
        "br" | "hr" | "wbr" => {
            write!(out, "<{name}>")?;
            return Ok(());
        }
        "table" | "thead" | "tbody" | "tfoot" | "caption" | "tr" | "th" | "td" if !grid => "div",
        "table" | "thead" | "tbody" | "tfoot" | "caption" | "tr" | "th" | "td" | "p" | "div" | "blockquote"
        | "ol" | "ul" | "li" | "dt" | "dd" | "dl" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "pre" | "code"
        | "strong" | "em" | "b" | "i" | "s" | "strike" | "del" | "ins" | "sub" | "sup" | "u" | "q" | "cite"
        | "bdi" | "bdo" => name,
        "a" if href.is_some() => "a",
        _ if matches!(display, Display::Block | Display::Flex | Display::Grid) => "div",
        _ => "span",
    };
    write!(out, "<{output_tag}")?;
    if let Some(href) = href {
        write!(out, " href=\"{}\"", escape(href))?;
    }
    if matches!(output_tag, "td" | "th" | "ol" | "li") {
        for attr in ["colspan", "rowspan", "start", "value"] {
            if let Some(n) = node.attr(attr.into()).and_then(|v| v.parse::<i32>().ok()) {
                write!(out, " {attr}=\"{n}\"")?;
            }
        }
    }
    if let Some(dir @ ("rtl" | "ltr" | "auto")) = node.attr("dir".into()) {
        write!(out, " dir=\"{dir}\"")?;
    }
    out.push('>');
    let font = style.get_font();
    let bold = matches!(output_tag, "span" | "a" | "p") && font.font_weight.is_bold();
    let italic = matches!(output_tag, "span" | "a" | "p") && font.font_style != FontStyle::NORMAL;
    if bold {
        out.push_str("<strong>");
    }
    if italic {
        out.push_str("<em>");
    }
    let start = out.len();
    for &child in &node.children {
        append(node.with(child), grid, in_link || output_tag == "a", depth + 1, out, visible)?;
    }
    // Keep image-only actions usable without loading the image or inventing a destination.
    if output_tag == "a"
        && out[start..].trim().is_empty()
        && node.children.iter().any(|&id| {
            let child = node.with(id);
            tag(child) == "img" && visible(child) && !decorative(child)
        })
    {
        out.push_str("View link");
    }
    if italic {
        out.push_str("</em>");
    }
    if bold {
        out.push_str("</strong>");
    }
    write!(out, "</{output_tag}>")?;
    Ok(())
}

//! Offline HTML mail renderer, no windowing toolkit. The parent process sends
//! a document to a sandboxed worker with reusable system fonts. The worker returns pixels, a bounded text
//! fallback, link metadata, interaction results and Clean HTML for the composer.
mod clean;
mod colors;
mod engine;
mod protocol;
mod profile;
mod sandbox;
mod sanitize;
mod tiles;
mod worker;
pub use worker::{Worker, Document};

pub use colors::{Palette, readable};
pub use engine::run;
pub use protocol::{Area, Event, Input, Mode, Pipes, Reply, TextBody, Unit, inspect_links};
pub use tiles::Tiles;

pub fn line_width_css(columns: Option<i32>) -> String {
    columns.map_or_else(String::new, |n| {
        // Relative units follow the reader zoom. Keep the left edge aligned with the header.
        format!("body,p,ul,ol{{max-width:{}em}}", n / 2)
    })
}

/// Escape literal text before handing it to the HTML layout engine. Link
/// destinations still pass through the reader's inspection popover.
fn literal(text: &str) -> String {
    use thurn_render::{browser::escape, links::find_in_text};
    let mut out = String::new();
    let mut start = 0;
    for (a, b) in find_in_text(text) {
        out.push_str(&escape(&text[start..a]));
        let url = escape(&text[a..b]);
        let scheme = if url.get(..4).is_some_and(|s| s.eq_ignore_ascii_case("www.")) { "http://" } else { "" };
        out.push_str(&format!(r#"<a href="{scheme}{url}">{url}</a>"#));
        start = b;
    }
    out.push_str(&escape(&text[start..]));
    out
}

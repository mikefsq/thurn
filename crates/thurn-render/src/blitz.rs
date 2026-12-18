//! Blitz mail input. Run only in the isolated worker, before either HTML parser.
//! Keep mail layout and ordinary CSS. Only links for inspection and local
//! raster images have URL attributes in the output.
use lol_html::{HtmlRewriter, MemorySettings, Settings, element, text};
use std::{cell::Cell, rc::Rc};

const MAX_DEPTH: usize = 128;
const MAX_ELEMENTS: usize = 50_000;
const MAX_CSS: usize = 1024 * 1024;
const MAX_OUTPUT: usize = 16 << 20;

fn image_source(src: &str) -> bool {
    if src.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("cid:")) {
        return src.len() <= 4096;
    }
    let Some((mime, _)) = src.split_once([',', ';']) else { return false };
    mime.len() <= 32
        && matches!(
            mime.to_ascii_lowercase().as_str(),
            "data:image/png" | "data:image/jpeg" | "data:image/gif" | "data:image/webp"
        )
}

/// None means the HTML exceeded a limit or could not be safely rewritten.
/// Never retry the original input in a different HTML viewer.
pub fn filter(html: &str) -> Option<String> {
    let depth = Rc::new(Cell::new(0usize));
    let mut elements = 0;
    let mut sheet = String::new();
    let bytes = Cell::new(MAX_CSS);
    let tokens = Cell::new(150_000);
    let css = |source: &str| -> Result<String, &'static str> {
        bytes.set(bytes.get().checked_sub(source.len()).ok_or("CSS size limit")?);
        let mut budget = tokens.get();
        let (safe, _) = crate::css::filter(source, Some(&mut budget)).ok_or("CSS complexity limit")?;
        tokens.set(budget);
        Ok(safe)
    };
    let settings = Settings::new()
        .with_memory_settings(MemorySettings::new().with_max_allowed_memory_usage(8 << 20))
        .append_element_content_handler(element!("*", |el| {
            elements += 1;
            if elements > MAX_ELEMENTS || el.attributes().len() > 128 {
                return Err("HTML complexity limit".into());
            }
            if el.can_have_content() {
                let depth = depth.clone();
                if depth.get() >= MAX_DEPTH {
                    return Err("HTML depth limit".into());
                }
                depth.set(depth.get() + 1);
                el.on_end_tag(lol_html::end_tag!(move |_| {
                    depth.set(depth.get() - 1);
                    Ok(())
                }))?;
            }
            let tag = el.tag_name();
            match tag.as_str() {
                "script" | "noscript" | "iframe" | "frame" | "frameset" | "object" | "embed" | "svg" | "math"
                | "applet" | "template" | "canvas" | "audio" | "video" | "input" | "select" | "textarea"
                | "link" | "base" | "meta" | "title" | "xmp" | "plaintext" | "noembed" | "noframes" => {
                    el.remove();
                    return Ok(());
                }
                "html" | "head" | "body" | "style" | "a" | "img" | "table" | "thead" | "tbody" | "tfoot"
                | "tr" | "td" | "th" | "col" | "colgroup" | "caption" | "p" | "div" | "span" | "br" | "wbr"
                | "hr" | "blockquote" | "center" | "font" | "b" | "strong" | "u" | "i" | "em" | "s" | "strike"
                | "del" | "ins" | "pre" | "code" | "sub" | "sup" | "small" | "big" | "ol" | "ul" | "li" | "dl"
                | "dd" | "dt" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "section" | "main" | "article"
                | "header" | "footer" | "aside" | "address" | "figure" | "figcaption" | "mark" | "abbr"
                | "cite" | "q" | "bdi" | "bdo" => {}
                _ => {
                    el.remove_and_keep_content();
                    return Ok(());
                }
            }
            // Some senders repeat namespace declarations. Remove every copy of
            // filtered attributes and only restore the first accepted value.
            let mut names: Vec<_> = el.attributes().iter().map(|a| a.name()).collect();
            names.sort_unstable();
            names.dedup();
            for name in &names {
                match name.as_str() {
                    "style" => {
                        let raw = el.get_attribute(name).unwrap_or_default();
                        let safe = css(&html_escape::decode_html_entities(&raw))?;
                        el.remove_attribute(name);
                        el.set_attribute(name, &safe.replace('&', "&amp;"))?;
                    }
                    "href" | "src" => {
                        let raw = el.get_attribute(name).unwrap_or_default();
                        el.remove_attribute(name);
                        let v = raw.trim();
                        if (name == "href" && tag == "a" && v.len() <= 16384 && crate::browser::allowed_link(v))
                            || (name == "src" && tag == "img" && image_source(v))
                        {
                            el.set_attribute(name, v)?;
                        }
                    }
                    "id" | "class" | "dir" | "lang" | "hidden" | "role" | "title" | "alt" | "width" | "height"
                    | "align" | "valign" | "border" | "bgcolor" | "cellpadding" | "cellspacing" | "color"
                    | "face" | "size" | "nowrap" | "value" | "start" | "media" => {}
                    "colspan" | "rowspan" | "span" => {
                        if !el.get_attribute(name).is_some_and(|s| s.parse::<u32>().is_ok_and(|n| n <= 1024)) {
                            el.remove_attribute(name);
                        }
                    }
                    _ => el.remove_attribute(name),
                }
            }
            Ok(())
        }))
        .append_element_content_handler(text!("style", |t| {
            if sheet.len() + t.as_str().len() > bytes.get() {
                return Err("CSS size limit".into());
            }
            sheet.push_str(t.as_str());
            if t.last_in_text_node() {
                t.set_str(css(&sheet)?.replace("</", "<\\/"));
                sheet.clear();
            } else {
                t.remove();
            }
            Ok(())
        }));
    let mut output = Vec::new();
    let mut overflow = false;
    let mut rewriter = HtmlRewriter::new(settings, |chunk: &[u8]| {
        if output.len() + chunk.len() > MAX_OUTPUT {
            overflow = true;
        } else if !overflow {
            output.extend_from_slice(chunk);
        }
    });
    rewriter.write(html.as_bytes()).ok()?;
    rewriter.end().ok()?;
    if overflow {
        return None;
    }
    String::from_utf8(output).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mail_keeps_layout_and_local_images_without_active_content() {
        let html = r#"<html xmlns="a" xmlns="b"><head><base href="https://bad/"><link rel="stylesheet" href="https://bad/">
            <meta http-equiv="refresh" content="0;url=https://bad/">
            <style>@im\70ort 'https://bad/';@font-face{font-family:bad;src:local('bad')}
            p{color:red;background:u\72l(https://bad/)}</style></head>
            <body onload="bad()"><form action="https://bad/"><input><button>keep me</button></form>
            <script>bad()</script><noscript><img src="https://bad/"></noscript><iframe srcdoc="bad"></iframe><object data="bad"></object>
            <svg><image href="bad"/></svg><table><tr><td onclick="bad()" style="display: block; background:u&#114;l(bad)">Body</td></tr></table>
            <a href="javascript:bad()">Label</a><a href="https://example.org/?x=1&amp;y=2" HREF="javascript:bad()">ok</a>
            <img src="cid:logo" srcset="bad"><img src="https://bad/" width="42">
            <img src="data:image/png;base64,AA=="><img src="data:image/svg+xml,bad"></body></html>"#;
        let result = filter(html).unwrap();
        for wanted in [
            "color:red",
            "display: block",
            "<table>",
            "keep me",
            "Body",
            "Label",
            "https://example.org/?x=1&amp;y=2",
            "cid:logo",
            "data:image/png",
            "width=\"42\"",
        ] {
            assert!(result.contains(wanted), "{wanted} missing in {result}");
        }
        for blocked in [
            "bad",
            "<meta",
            "<link",
            "<form",
            "<input",
            "<button",
            "<svg",
            "<iframe",
            "<object",
            "<script",
            "javascript:",
            "@font-face",
            "srcset",
            "onclick",
            "onload",
        ] {
            assert!(!result.contains(blocked), "{blocked} in {result}");
        }
    }

    #[test]
    fn limit_markup_and_css_before_layout() {
        assert!(filter(&"<div>".repeat(MAX_DEPTH + 1)).is_none());
        assert!(filter(&"<br>".repeat(MAX_ELEMENTS + 1)).is_none());
        assert!(filter(&format!("<style>{}</style>", "x".repeat(MAX_CSS + 1))).is_none());
        assert!(filter(&format!("<style>{}</style>", "p{{}}".repeat(60_000))).is_none());
        assert!(filter(&format!("<p style='{}'>text</p>", "calc(".repeat(80))).is_none());
        assert!(filter(&"<p>mail</p>".repeat(500)).is_some());
    }
}

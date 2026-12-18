//! Generate a browser copy of an HTML message. Display link destinations as text, inline
//! CID images, and strip remote images, scripts, frames, forms, external styles, and
//! fonts. The Content Security Policy allows embedded images, embedded fonts, and inline styles.
//! The referrer policy is no-referrer.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// Build a standalone browser page from HTML and the MIME parts returned by `inline_parts`.
pub fn sanitize(html: &str, title: &str, inline: &[(String, String, Vec<u8>)]) -> String {
    let clean = clean(html, inline, false, true);
    format!(
        "<!DOCTYPE html>\n<html><head><meta charset=\"utf-8\">\
         <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; img-src data:; style-src 'unsafe-inline'; font-src data:; form-action 'none'; base-uri 'none'\">\
         <meta name=\"referrer\" content=\"no-referrer\"><title>{}</title><style>{}</style>\
         <style>.thurn-url{{font:12px monospace;color:#555;background:#f2f2f2;padding:0 3px;word-break:break-all}}\
         .thurn-banner{{font:13px sans-serif;background:#fff6d5;border:1px solid #e0c870;padding:6px 10px;margin-bottom:12px}}\
         .thurn-img{{font:12px monospace;color:#777;border:1px dashed #bbb;padding:0 3px}}</style></head><body>\
         <div class=\"thurn-banner\">Remote content is blocked and links are disabled. \
         Copy a displayed link address to visit it.</div>\n{}\n</body></html>\n",
        escape(title),
        style_sheets(html),
        clean
    )
}

/// Build the Original view. Keep link destinations available for inspection in the app.
pub fn for_viewer(html: &str, inline: &[(String, String, Vec<u8>)]) -> String {
    let styles = style_sheets(html);
    // Email templates often set the surrounding cell's font size to zero.
    #[cfg(target_os = "macos")]
    let styles = format!("{styles}\nimg[alt]:not([src]){{font:13px -apple-system,sans-serif!important}}");
    format!(
        "<!DOCTYPE html>\n<html><head><meta charset=\"utf-8\">\
         <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; img-src data:; style-src 'unsafe-inline'; font-src data:; form-action 'none'; base-uri 'none'\">\
         <meta name=\"referrer\" content=\"no-referrer\"><style>{}</style>\
         <style>.thurn-img{{font:12px monospace;color:#777;border:1px dashed #bbb;padding:0 3px}}</style></head><body>\n{}\n</body></html>\n",
        styles,
        clean(html, inline, true, true)
    )
}

/// Reduce third-party HTML to the elements the draft editor understands.
pub fn for_editor(html: &str) -> String {
    ammonia::Builder::default()
        .tags("b strong i em u s strike span a blockquote ul ol li div p br img".split_whitespace().collect())
        .add_clean_content_tags(["title"])
        .tag_attributes([("a", ["href"].into_iter().collect()), ("span", ["style"].into_iter().collect()),
            ("li", ["value"].into_iter().collect()), ("img", ["src", "alt"].into_iter().collect())].into_iter().collect())
        .generic_attributes(Default::default())
        .url_schemes(["http", "https", "mailto", "cid"].into_iter().collect())
        .url_relative(ammonia::UrlRelative::Deny)
        .link_rel(None)
        .attribute_filter(|_, attr, v| match attr {
            "style" if !matches!(v.trim().trim_end_matches(';'), "font-size:1.4em" | "font-size:.85em") => None,
            "src" if !v.starts_with("cid:") => None,
            "href" if !allowed_link(v) => None,
            _ => Some(Cow::Borrowed(v)),
        }).clean(html).to_string()
}

/// Recover sender stylesheets for Original view and strip resource references.
fn style_sheets(html: &str) -> String {
    let mut css = String::new();
    let mut sheet = String::new();
    let _ = lol_html::rewrite_str(
        html,
        lol_html::RewriteStrSettings::new().append_element_content_handler(lol_html::text!("style", |t| {
            sheet.push_str(t.as_str());
            if t.last_in_text_node() {
                let (safe, _) = crate::css::inert(&sheet);
                if !css.is_empty() { css.push_str("</style><style>"); }
                css.push_str(&safe.replace("</", "<\\/"));
                sheet.clear();
            }
            Ok(())
        })),
    );
    css
}

/// Build the Clean view from message structure and the supplied theme CSS.
pub fn for_clean(html: &str, inline: &[(String, String, Vec<u8>)], css: &str) -> String {
    format!(
        "<!DOCTYPE html>\n<html><head><meta charset=\"utf-8\">\
         <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; img-src data:; style-src 'unsafe-inline'; form-action 'none'; base-uri 'none'\">\
         <meta name=\"referrer\" content=\"no-referrer\"><style>{CLEAN_CSS}{css}</style></head><body>\n{}\n</body></html>\n",
        simplify(html, inline)
    )
}

/// Build a printable message with headers and a black-on-white body.
pub fn for_print(raw: &[u8]) -> String {
    for_print_many(&[raw])
}

/// Start each printed message on a fresh page.
pub fn for_print_many(raws: &[&[u8]]) -> String {
    let pages = raws.iter().map(|r| print_page(r)).collect::<String>();
    print_document(&pages)
}

/// Wrap pages produced by print_page in one printable document.
pub fn print_document(pages: &str) -> String {
    format!(
        "<!DOCTYPE html>\n<html><head><meta charset=\"utf-8\">\
         <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; img-src data:; style-src 'unsafe-inline'\">\
         <style>{CLEAN_CSS}body{{color:#000;background:#fff;font:11pt sans-serif;margin:0}}a{{color:#000}}\
         table.head{{margin-bottom:12px;border-bottom:1px solid #999;width:100%}}table.head th{{text-align:right;color:#555;font-weight:normal;width:5em;padding-right:8px}}\
         pre{{font:10pt monospace}}.page+.page{{break-before:page}}</style></head><body>{}</body></html>\n",
        pages
    )
}

/// Headers and body alternatives for one printed message.
pub fn print_page(raw: &[u8]) -> String {
    let msg = mail_parser::MessageParser::default().parse_headers(raw);
    let addr = |a: Option<&mail_parser::Address>| {
        a.map(|a| {
            a.iter()
                .map(|x| match (x.name(), x.address()) {
                    (Some(n), Some(e)) => format!("{n} <{e}>"),
                    (n, e) => n.or(e).unwrap_or("").to_string(),
                })
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
    };
    let m = msg.as_ref();
    let date = m.and_then(|m| m.date()).map(|d| d.to_rfc822()).unwrap_or_default();
    let mut head = String::new();
    for (k, v) in [
        ("From", addr(m.and_then(|m| m.from()))),
        ("To", addr(m.and_then(|m| m.to()))),
        ("Cc", addr(m.and_then(|m| m.cc()))),
        ("Date", date),
        ("Subject", m.and_then(|m| m.subject()).unwrap_or("").to_string()),
    ] {
        if !v.is_empty() {
            head.push_str(&format!("<tr><th>{k}</th><td>{}</td></tr>", escape(&v)));
        }
    }
    let b = crate::bodies(raw);
    let body = match (b.html, b.text) {
        (Some(h), _) => simplify(&h, &crate::inline_parts(raw)),
        (None, Some(t)) => format!("<pre>{}</pre>", escape(&t)),
        _ => String::new(),
    };
    format!("<div class=\"page\"><table class=\"head\">{head}</table>\n{body}\n</div>")
}

/// Flatten layout tables while preserving grids for tabular data.
const CLEAN_CSS: &str = "body{margin:8px 12px;line-height:1.4;overflow-wrap:anywhere}\
img{max-width:100%;height:auto}\
table:has(table),table:has(table)>tbody,table:has(table)>tbody>tr,table:has(table)>tbody>tr>td,\
table:has(table)>tr,table:has(table)>tr>td,td:only-child{display:block;width:auto}\
table{border-collapse:collapse}td,th{padding:1px 8px 1px 0;vertical-align:top;text-align:left}\
blockquote{margin:4px 0 4px 2px;padding-left:10px;border-left:3px solid;opacity:.8}\
pre{white-space:pre-wrap}h1{font-size:1.4em}h2{font-size:1.25em}h3,h4,h5,h6{font-size:1.1em}\
p{margin:0 0 .7em}";

/// Recognize line breaks that would disappear when inline styles are stripped.
fn is_block_style(style: &str) -> bool {
    style.split(';').filter_map(|d| d.split_once(':')).any(|(k, v)| {
        k.trim().eq_ignore_ascii_case("display")
            && matches!(v.trim().trim_end_matches("!important").trim().to_ascii_lowercase().as_str(), "block" | "flex" | "table" | "list-item" | "grid")
    })
}

/// Identify hidden content before stripping CSS. A zero font size alone is common in layout tables.
fn hidden_style(style: &str) -> bool {
    let decls: Vec<(String, String)> = style
        .split(';')
        .filter_map(|d| d.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().trim_end_matches("!important").trim().to_ascii_lowercase()))
        .collect();
    let get = |k: &str| decls.iter().rev().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    let zero = |v: Option<&str>| v.is_some_and(|v| v.trim_end_matches(|c: char| c.is_ascii_alphabetic() || c == '%').parse::<f64>().is_ok_and(|n| n == 0.0));
    get("display") == Some("none")
        || get("visibility") == Some("hidden")
        || zero(get("opacity"))
        // Preheaders often use a zero-sized box with clipped overflow.
        || (get("overflow") == Some("hidden") && (zero(get("max-height")) || zero(get("height")) || zero(get("max-width")) || zero(get("width"))))
}

fn simplify(html: &str, inline: &[(String, String, Vec<u8>)]) -> String {
    // Remove hidden preheaders before stripping the styles that conceal them.
    let visible = lol_html::rewrite_str(
        html,
        lol_html::RewriteStrSettings::new().append_element_content_handler(lol_html::element!("*[style], *[hidden]", |el| {
            let style = el.get_attribute("style").unwrap_or_default();
            if el.has_attribute("hidden") || hidden_style(&style) {
                el.remove();
            } else if is_block_style(&style) && ["span", "font", "strong", "b", "em", "i", "label", "small", "big"].contains(&el.tag_name().as_str()) {
                // Preserve the line break after removing display CSS.
                el.set_tag_name("div")?;
            } else if is_block_style(&style) && el.tag_name() == "a" {
                el.before("<br>", lol_html::html_content::ContentType::Html);
                el.after("<br>", lol_html::html_content::ContentType::Html);
            }
            Ok(())
        })),
    )
    .unwrap_or_else(|_| html.to_string());
    let cleaned = clean(&visible, inline, true, false);
    let tags: HashSet<&str> = [
        "a", "b", "strong", "i", "em", "u", "s", "strike", "del", "ins", "sub", "sup", "code", "pre", "kbd", "br", "hr", "p", "div",
        "span", "blockquote", "q", "cite", "ul", "ol", "li", "dl", "dt", "dd", "h1", "h2", "h3", "h4", "h5", "h6", "table", "thead",
        "tbody", "tfoot", "tr", "td", "th", "caption",
    ]
    .into_iter()
    .collect();
    let attrs: HashMap<&str, HashSet<&str>> = [
        ("a", ["href"].into_iter().collect()),
        ("td", ["colspan", "rowspan"].into_iter().collect()),
        ("th", ["colspan", "rowspan"].into_iter().collect()),
    ]
    .into_iter()
    .collect();
    ammonia::Builder::default()
        .tags(tags)
        .tag_attributes(attrs)
        .generic_attributes(HashSet::new())

        .url_schemes(["data", "http", "https", "mailto"].into_iter().collect())
        .url_relative(ammonia::UrlRelative::Deny)
        .link_rel(None)
        .clean(&cleaned)
        .to_string()
}

/// Keep inspectable links for the app or print destinations beside their labels.
/// Layout mode reserves space for blocked remote images.
fn clean(html: &str, inline: &[(String, String, Vec<u8>)], keep_links: bool, keep_layout: bool) -> String {
    use base64::Engine;
    let cids: HashMap<String, String> = inline
        .iter()
        .filter(|(_, ct, _)| ct.starts_with("image/"))
        .map(|(id, ct, data)| {
            (id.to_ascii_lowercase(), format!("data:{ct};base64,{}", base64::engine::general_purpose::STANDARD.encode(data)))
        })
        .collect();
    let rewritten = rewrite(html, &cids, !keep_links, keep_layout).unwrap_or_default();

    let schemes: HashSet<&str> =
        if keep_links { ["data", "http", "https", "mailto"].into_iter().collect() } else { ["data"].into_iter().collect() };
    ammonia::Builder::default()
        .url_schemes(schemes)
        .url_relative(ammonia::UrlRelative::Deny)
        .link_rel(None)
        .add_generic_attributes(["style", "class", "align", "valign", "bgcolor", "width", "height", "border", "cellpadding", "cellspacing", "color", "face", "size", "dir"])
        .attribute_filter(move |_el, attr, value| match attr {
            // CSS can trigger a network request even on an element without a src attribute.
            "style" => (!crate::css::inert(value).1).then_some(Cow::Borrowed(value)),
            "href" => (keep_links && allowed_link(value)).then_some(Cow::Borrowed(value)),
            "src" if !value.trim().to_ascii_lowercase().starts_with("data:") => None,
            _ => Some(Cow::Borrowed(value)),
        })
        .clean(&rewritten)
        .to_string()
}


/// Reserve the remote image’s dimensions with an embedded SVG.
fn placeholder(w: u32, h: u32, host: &str) -> String {
    let text = if w >= 90 && h >= 14 {
        let xml = host.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('\'', "&apos;");
        format!("<text x='4' y='{}' font-family='sans-serif' font-size='10' fill='%23999'>{xml}</text>", (h / 2 + 4).min(14))
    } else {
        String::new()
    };
    let svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' width='{w}' height='{h}'><rect x='0.5' y='0.5' width='{}' height='{}' fill='%23f4f4f4' stroke='%23c8c8c8' stroke-dasharray='3'/>{text}</svg>",
        w.saturating_sub(1).max(1),
        h.saturating_sub(1).max(1)
    );
    format!("data:image/svg+xml,{}", svg.replace(' ', "%20").replace('"', "%22").replace('#', "%23"))
}

fn allowed_link(value: &str) -> bool {
    let v = value.trim().to_ascii_lowercase();
    v.starts_with("http://") || v.starts_with("https://") || v.starts_with("mailto:")
}

fn rewrite(html: &str, cids: &HashMap<String, String>, disable_links: bool, keep_layout: bool) -> Result<String, lol_html::errors::RewritingError> {
    use lol_html::html_content::ContentType;
    use lol_html::{RewriteStrSettings, element, rewrite_str};
    let n = std::cell::Cell::new(0usize);
    rewrite_str(
        html,
        RewriteStrSettings::new()
            .append_element_content_handler(element!("a[href]", |el| {
                    if !disable_links {
                        return Ok(());
                    }
                    let href = el.get_attribute("href").unwrap_or_default();
                    el.remove_attribute("href");
                    if allowed_link(&href) {
                        n.set(n.get() + 1);
                        let info = crate::links::inspect(n.get(), "", &href);
                        let shown = if info.target != href.trim() { format!("{} → {}", href.trim(), info.target) } else { info.target.clone() };
                        el.after(&format!(" <span class=\"thurn-url\">[{}] {}</span>", n.get(), escape(&shown)), ContentType::Html);
                    }
                    Ok(())
                }))
            .append_element_content_handler(element!("img", |el| {
                    el.remove_attribute("srcset");
                    let src = el.get_attribute("src").unwrap_or_default();
                    let low = src.trim().to_ascii_lowercase();
                    if let Some(id) = low.strip_prefix("cid:") {
                        match cids.get(id.trim_matches(['<', '>'])) {
                            Some(data) => el.set_attribute("src", data)?,
                            None => el.remove_attribute("src"),
                        }
                    } else if !low.starts_with("data:image/") {
                        el.remove_attribute("src");
                        if !low.is_empty() {
                            let host = url::Url::parse(src.trim()).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default();
                            let note = format!("[image from {host} not loaded]");
                            #[cfg(target_os = "macos")]
                            if !disable_links && let Some(alt) = el.get_attribute("alt").filter(|a| !a.trim().is_empty()) {
                                if keep_layout {
                                    // WKWebView paints the original alt in the image box only
                                    // when there is no replacement image. Keep the full label
                                    // in the tooltip too, in case the box is too small.
                                    el.set_attribute("title", &format!("{alt} — {note}"))?;
                                } else {
                                    // Clean strips img tags. lol_html returns encoded entities,
                                    // so escape literal brackets without double-encoding '&'.
                                    let text = alt.replace('<', "&lt;").replace('>', "&gt;");
                                    el.replace(&text, ContentType::Html);
                                }
                                return Ok(());
                            }
                            if keep_layout {
                                // Honor the template dimensions so blocking an image preserves its layout.
                                let style = el.get_attribute("style").unwrap_or_default().to_ascii_lowercase().replace(' ', "");
                                let css = |p: &str| {
                                    style.split(';').find_map(|d| d.strip_prefix(&format!("{p}:"))).and_then(|v| v.strip_suffix("px")?.parse::<f32>().ok()).map(|v| v as u32)
                                };
                                let attr = |a: &str| el.get_attribute(a).and_then(|v| v.trim().trim_end_matches("px").parse::<u32>().ok());
                                let px = |a: &str| css(a).or_else(|| attr(a));
                                let (w, h) = match (px("width"), px("height")) {
                                    (Some(w), Some(h)) => (w, h),
                                    (Some(w), None) => (w, (w / 4).clamp(1, 60)),
                                    (None, Some(h)) => ((h * 3).min(200), h),
                                    (None, None) => (24, 16),
                                };
                                el.set_attribute("src", &placeholder(w.min(2000), h.min(2000), &host))?;
                                el.set_attribute("alt", &note)?;
                                el.set_attribute("title", &note)?;
                            } else {
                                el.remove();
                            }
                        }
                    }
                    Ok(())
                })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_html_cannot_run_scripts() {
        let html = r#"<meta http-equiv="refresh" content="0;url=https://tracker.invalid/">
            <p>Readable</p><script>document.title='bad'</script>
            <img src="https://tracker.invalid/i" onerror="document.title='bad'">
            <iframe src="https://tracker.invalid/frame"></iframe>
            <a href="javascript:alert(1)" onclick="alert(2)">Link</a>"#;
        for page in [for_viewer(html, &[]), for_clean(html, &[], ""), sanitize(html, "", &[])] {
            let page = page.to_ascii_lowercase();
            assert!(page.contains("readable") && page.contains("default-src 'none'"));
            for bad in ["<script", "onerror", "onclick", "javascript:", "<iframe", "refresh", "//tracker.invalid"] {
                assert!(!page.contains(bad), "retained {bad} in {page}");
            }
        }
    }

    #[test]
    fn escaped_css_loads_and_editor_input() {
        for css in [r"u\72l(https://bad.example)",r#"\69mage-set("https://bad.example" 1x)"#,
                    r#"var(--x, -webkit-image-set("https://bad.example" 1x))"#,r"\55 RL('https://bad.example')"] {
            let html = format!(r#"<style>@\69mport "https://bad.example"; .ok{{color:red;background:{css}}}</style><b style="background:{}">ok</b>"#, css.replace('"',"&quot;"));
            for out in [sanitize(&html,"",&[]),for_viewer(&html,&[])] {
                assert!(!out.contains("bad.example") && out.contains("color:red"),"{out}");
            }
        }
        let out = for_editor(r#"<title>bad</title><style>bad</style><!-- bad --><script>bad</script>
            <a href="javascript:bad">ok</a><img src="https://bad"><img src="cid:keep"><b>&#x41;&#66;</b>"#);
        assert_eq!(for_editor(&out), out);
        assert!(!out.contains("bad") && out.contains("cid:keep") && out.contains("<b>AB</b>"),"{out}");
    }

    #[test]
    fn style_sheet_cannot_close_the_style_element() {
        let out = style_sheets(r#"<style>p::after{content:"</strong>"}</style>"#);
        assert!(!out.contains("</"), "{out}");
        let out = for_viewer("<style>p{color:red}</style><script>bad()</script><style>q{color:blue}</style>", &[]);
        assert!(!out.contains("bad()") && out.contains("q{color:blue}"));
    }

    #[test]
    fn style_errors_are_local_to_one_sheet() {
        let html = "<style>a{color:red})</style><style>p{background:url(bad url)}</style><style>b{color:blue}</style>";
        let out = for_viewer(html, &[]);
        assert!(out.contains("a{color:red}") && out.contains("b{color:blue}") && !out.contains("bad url"), "{out}");
    }

    #[test]
    fn viewer_keeps_web_links_only() {
        let html = r#"<p><a href="https://bank.example/x">bank</a> <a href="javascript:alert(1)">js</a>
            <a href="mailto:a@b.example">mail</a> <img src="https://t.example/p.gif"><img src="cid:i1">
            <script>x()</script><p style="background:url(https://t.example/b.png)">s</p>"#;
        let out = for_viewer(html, &[("i1".into(), "image/png".into(), vec![1, 2, 3])]);
        assert!(out.contains("href=\"https://bank.example/x\"") && out.contains("href=\"mailto:a@b.example\""), "{out}");
        for bad in ["javascript:", "<script", "src=\"https://", "url(", "Remote content is blocked"] {
            assert!(!out.contains(bad), "{bad} survived:\n{out}");
        }
        assert!(out.contains("src=\"data:image/png;base64,AQID\"") && out.contains("Content-Security-Policy"));
    }

    #[test]
    fn remote_images_keep_their_size() {
        let html = r#"<table><tr><td><img src="https://service.govdelivery.com/a.png" width="120" height="40"></td><td>text</td></tr></table>"#;
        let out = for_viewer(html, &[]);
        assert!(!out.contains("https://service"), "nothing remote:\n{out}");
        assert!(out.contains("width=\"120\"") && out.contains("data:image/svg+xml,") && out.contains("width='120'"), "{out}");
        assert!(out.contains("title=\"[image from service.govdelivery.com not loaded]\""), "{out}");
        let clean = for_clean(html, &[], "");
        assert!(!clean.contains("<img") && !clean.contains("not loaded"), "{clean}");
        let out = for_viewer(r#"<img src="https://x.example/b.png" style="width: 600px; height:200px">"#, &[]);
        assert!(out.contains("width='600'") && out.contains("height='200'"), "{out}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn blocked_images_show_sender_alt_without_a_request() {
        let html = r#"<a href="https://account.example/"><img alt="Google" width="74" height="24"
            src="https://images.example/logo.png" srcset="https://images.example/large.png 2x"></a>"#;
        let original = for_viewer(html, &[]);
        assert!(original.contains("alt=\"Google\"") && original.contains("width=\"74\"") && original.contains("height=\"24\""));
        assert!(original.contains("title=\"Google — [image from images.example not loaded]\""));
        let clean = for_clean(html, &[], "");
        assert!(clean.contains(r#"<a href="https://account.example/">Google</a>"#), "{clean}");
        for view in [&original, &clean] {
            assert!(!view.contains("src=") && !view.contains("srcset=") && !view.contains("https://images.example"));
        }
        let decorative = r#"<img alt="" src="https://images.example/blank.png">"#;
        assert!(for_viewer(decorative, &[]).contains("data:image/svg+xml,"));
        assert!(!for_clean(decorative, &[], "").contains("<img"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn blocked_image_alt_is_text_and_entities_decode_once() {
        let html = r#"<img src="https://images.example/a" alt='Tea &amp; coffee &lt;3 <b>label</b> &quot;一&quot;'>"#;
        let clean = for_clean(html, &[], "");
        assert!(clean.contains("Tea &amp; coffee &lt;3 &lt;b&gt;label&lt;/b&gt; \"一\""), "{clean}");
        let original = for_viewer(html, &[]);
        assert!(original.contains("Tea &amp; coffee") && !original.contains("&amp;amp;"));
        assert!(!original.contains("src=\"https://"));
    }

    #[test]
    fn print_page() {
        let raw = b"From: A <a@x.example>\r\nTo: b@y.example\r\nSubject: Hi <there>\r\nContent-Type: text/plain\r\n\r\nline <1>\r\n";
        let out = for_print(raw);
        assert!(out.contains("<th>Subject</th><td>Hi &lt;there&gt;</td>") && out.contains("<pre>line &lt;1&gt;"), "{out}");
    }

    #[test]
    fn style_sheets_kept_inert() {
        let html = r#"<style>@import "https://t.example/a.css";
            .hdr{background:#1a5fb4 URL(https://t.example/bg.png) no-repeat;color:#fff} p{width:expression(alert(1))}</style>
            <style>.x{color:red}</style></head><body><div class=hdr>h</div>"#;
        let out = for_viewer(html, &[]);
        assert!(out.contains(".hdr{background:#1a5fb4 none no-repeat;color:#fff}") && out.contains(".x{color:red}"), "{out}");
        for bad in ["t.example", "@import", "expression("] {
            assert!(!out.contains(bad), "{bad} survived:\n{out}");
        }
    }

    #[test]
    fn block_spans_stay_lines() {
        let html = r#"<div><span style="display: block">BALANCE DUE</span><span style="display:block;font-size:36px">$15,701.94</span></div>"#;
        let out = for_clean(html, &[], "");
        assert!(out.contains("<div>BALANCE DUE</div><div>$15,701.94</div>"), "{out}");
    }

    #[test]
    fn hidden_styles() {
        for h in ["display:none", "DISPLAY: none !important", "visibility:hidden", "opacity:0", "max-height:0;overflow:hidden", "height:0px; overflow:hidden; width:0"] {
            assert!(hidden_style(h), "{h} hides");
        }
        for v in ["font-size:0px;padding:20px", "font-size:0;line-height:0;display:inline-block", "opacity:0.8", "mso-hide:all", "max-height:0px", "font-size:0.9em", "display:block"] {
            assert!(!hidden_style(v), "{v} doesn't hide");
        }
    }

    #[test]
    fn clean_keeps_structure_only() {
        let html = r#"<span style="display:none">preheader junk</span><table><tr><td><table><tr><td style="color:#fff;font:9px Comic">
            <h1 class=x>Hi</h1><p><b>bold</b> <a href="https://a.example/" style="color:red">link</a></p>
            <img src="https://t.example/p.gif"><img src="cid:i1"></td></tr></table></td></tr></table><script>x()</script>"#;
        let out = for_clean(html, &[("i1".into(), "image/png".into(), vec![1, 2, 3])], "body{color:#eee}");
        for bad in ["preheader", "Comic", "color:#fff", "class=\"x\"", "<script", "src=\"https://", "style=\"", "<img", "not loaded"] {
            assert!(!out.contains(bad), "{bad} survived:\n{out}");
        }
        for good in ["<h1>Hi</h1>", "<b>bold</b>", "href=\"https://a.example/\"", "body{color:#eee}", "Content-Security-Policy"] {
            assert!(out.contains(good), "{good} missing:\n{out}");
        }
    }

    #[test]
    fn nothing_can_load_or_navigate() {
        let html = r#"<html><head><link rel=stylesheet href="https://cdn.example/s.css"><script>alert(1)</script>
            <meta http-equiv="refresh" content="0;url=https://evil.example/"><base href="https://evil.example/"></head>
            <body onload="steal()"><p style="background:url(https://track.example/bg.png)">styled</p>
            <p style="color:red">red</p>
            <a href="https://nam12.safelinks.protection.outlook.com/?url=https%3A%2F%2Fevil.example%2F&amp;data=1">Your bank</a>
            <img src="https://track.example/pixel.gif" width=1 height=1>
            <img src="cid:logo@x"><iframe src="https://evil.example/"></iframe>
            <form action="https://evil.example/"><input name=p></form></body></html>"#;
        let out = sanitize(html, "t <x>", &[("logo@x".into(), "image/png".into(), vec![137, 80, 78, 71])]);
        for bad in ["<script", "alert(", "stylesheet", "refresh", "<base", "onload", "url(", "<iframe", "<form", "href=", "src=\"https://"] {
            assert!(!out.contains(bad), "{bad} survived:\n{out}");
        }
        assert!(out.contains("Content-Security-Policy") && out.contains("no-referrer"));
        assert!(out.contains("[1] https://nam12.safelinks") && out.contains("→ https://evil.example/"), "{out}");
        assert!(out.contains("[image from track.example not loaded]"));
        assert!(out.contains("src=\"data:image/png;base64,iVBORw==\""), "cid image inlined:\n{out}");
        assert!(out.contains("style=\"color:red\"") && out.contains("<title>t &lt;x&gt;</title>"));
    }
}

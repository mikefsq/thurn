//! Brand logos the account's server checked on arrival (`checks::brand_logo`).

use gtk::{gdk, glib, prelude::*};

/// Logo size in the message header, in logical pixels.
pub(crate) const SIZE: i32 = 36;

/// Render a logo for the header. A logo needs only shapes: refuse scripts,
/// embedded images, filters and DTDs rather than give them to the parser.
pub(crate) fn render(svg: &[u8]) -> Option<gdk::Texture> {
    let text = std::str::from_utf8(svg).ok()?.to_ascii_lowercase();
    if ["<script", "<image", "<foreignobject", "<filter", "<!doctype", "<!entity"].iter().any(|t| text.contains(t)) {
        return None;
    }
    use resvg::usvg;
    // Never load files or embedded images, even if a reference slips past the check above.
    let nothing = usvg::Resolvers {
        image_href: usvg::ImageHrefResolver { resolve_data: Box::new(|_, _, _, _| None), resolve_string: Box::new(|_, _, _| None) },
    };
    let tree = usvg::Tree::from_data(svg, &usvg::Options::default(), &nothing).ok()?;
    // Twice the header size keeps the logo sharp on high-density screens.
    let px = (SIZE * 2) as u32;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(px, px)?;
    let size = tree.size();
    let scale = (px as f32 / size.width()).min(px as f32 / size.height());
    let (dx, dy) = ((px as f32 - size.width() * scale) / 2.0, (px as f32 - size.height() * scale) / 2.0);
    resvg::render(&tree, resvg::tiny_skia::Transform::from_row(scale, 0.0, 0.0, scale, dx, dy), &mut pixmap.as_mut());
    let bytes = glib::Bytes::from_owned(pixmap.take());
    let texture = gdk::MemoryTexture::new(px as i32, px as i32, gdk::MemoryFormat::R8g8b8a8Premultiplied, &bytes, px as usize * 4);
    Some(texture.upcast())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logos_render_and_risky_svg_is_refused() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 10"><rect width="20" height="10" fill="#c00"/></svg>"##;
        let texture = render(svg).unwrap();
        assert_eq!((texture.width(), texture.height()), (SIZE * 2, SIZE * 2));
        for risky in [
            r#"<svg xmlns="http://www.w3.org/2000/svg"><image href="https://tracker.example/p.png"/></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><script>alert(1)</script></svg>"#,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><FILTER id="f"/></svg>"#,
            r#"<!DOCTYPE svg [<!ENTITY a "aaaa">]><svg xmlns="http://www.w3.org/2000/svg">&a;</svg>"#,
            "not svg",
        ] {
            assert!(render(risky.as_bytes()).is_none(), "{risky}");
        }
    }
}

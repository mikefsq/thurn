//! Resolve the sender's cascade first, including dark-mode media queries.
//! Change paper and ink together, without touching raster images or layout.
use blitz_dom::{CopyStyleGetters, Node};
use blitz_traits::shell::ColorScheme;
use serde::{Deserialize, Serialize};
use std::fmt::Write;
use style::color::{AbsoluteColor, ColorSpace};

type Rgb = [u8; 3];

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Palette {
    pub bg: Rgb,
    pub fg: Rgb,
    pub link: Rgb,
}

impl Palette {
    pub fn scheme(self) -> ColorScheme {
        if luma(self.bg) < luma(self.fg) { ColorScheme::Dark } else { ColorScheme::Light }
    }
}

fn rgba(c: &AbsoluteColor) -> (Rgb, f32) {
    let [r, g, b, a] = *c.to_color_space(ColorSpace::Srgb).raw_components();
    ([r, g, b].map(|x| (x * 255.).round() as u8), a)
}

fn blend(a: Rgb, b: Rgb, t: f32) -> Rgb {
    std::array::from_fn(|i| (a[i] as f32 * (1. - t) + b[i] as f32 * t).round() as u8)
}

fn luma(rgb: Rgb) -> f32 {
    let [r, g, b] = rgb.map(|n| {
        let v = n as f32 / 255.;
        if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
    });
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

fn contrast(a: Rgb, b: Rgb) -> f32 {
    let (a, b) = (luma(a) + 0.05, luma(b) + 0.05);
    a.max(b) / a.min(b)
}

pub(crate) fn readable(fg: Rgb, bg: Rgb) -> Rgb {
    let end = if luma(bg) > 0.179 { [0; 3] } else { [255; 3] };
    (0..10).map(|i| blend(fg, end, i as f32 / 10.)).find(|&c| contrast(c, bg) >= 4.5).unwrap_or(end)
}

fn neutral(rgb: Rgb) -> bool {
    rgb.iter().max().unwrap() - rgb.iter().min().unwrap() <= 24
}

fn set(css: &mut String, property: &str, [r, g, b]: Rgb) {
    let _ = write!(css, ";{property}:#{r:02x}{g:02x}{b:02x}!important");
}

#[derive(Clone, Copy)]
pub(super) struct Surface {
    before: Rgb,
    after: Rgb,
    link: bool,
    painted: bool,
}

impl Default for Surface {
    fn default() -> Self {
        Self { before: [255; 3], after: [255; 3], link: false, painted: false }
    }
}

impl Surface {
    pub fn adapt(self, node: &Node, palette: Palette, css: &mut String) -> Self {
        let Some(style) = node.primary_styles() else { return self };
        let current = style.clone_color();
        let (fg, alpha) = rgba(&current);
        let (bg, opacity) = rgba(&style.get_background_color().resolve_to_absolute(&current));
        let tag = node.element_data().map_or("", |e| &*e.name.local);
        let link = self.link || tag == "a";
        let before = blend(self.before, bg, opacity);
        let root = tag == "html";
        let painted = self.painted || opacity > 0.;
        // A borderless dark CTA can be the same shade as a page background.
        let paper = !matches!(tag, "a" | "img") && neutral(bg) && (bg[1] >= 210 || bg[1] <= 54);
        let after = if root || (opacity >= 0.9 && paper) {
            set(css, "background-color", palette.bg);
            palette.bg
        } else {
            blend(self.after, bg, opacity)
        };
        // Keep intentionally invisible preheaders invisible. Explicit ink on
        // colored islands also prevents inheriting a newly lightened parent.
        if alpha > 0. && tag != "img" {
            let ink = if painted && before != after && contrast(fg, before) < 1.1 {
                after
            } else if contrast(fg, after) >= 4.5 {
                fg
            } else if link {
                readable(palette.link, after)
            } else if neutral(fg) {
                readable(palette.fg, after)
            } else {
                readable(fg, after)
            };
            if ink != fg || (self.after != after && opacity > 0.) {
                set(css, "color", ink);
            }
        }
        let border = style.get_border();
        let widths = node.final_layout().border;
        for (side, width, color) in [
            ("border-top-color", widths.top, &border.border_top_color),
            ("border-bottom-color", widths.bottom, &border.border_bottom_color),
            ("border-left-color", widths.left, &border.border_left_color),
            ("border-right-color", widths.right, &border.border_right_color),
        ] {
            if width > 0. && before != after {
                let (line, alpha) = rgba(&color.resolve_to_absolute(&current));
                if alpha > 0. && neutral(line) {
                    set(css, side, blend(after, palette.fg, 0.4));
                }
            }
        }
        Self { before, after, link, painted }
    }
}

#[test]
fn low_contrast_colors_adjust_to_the_current_paper() {
    for bg in [[255; 3], [32, 33, 36], [117; 3], [118; 3]] {
        for fg in [bg, [52, 156, 240], [236, 155, 43]] {
            let ink = readable(fg, bg);
            assert!(contrast(ink, bg) >= 4.5);
            if contrast(fg, bg) >= 4.5 { assert_eq!(ink, fg); }
        }
    }
}

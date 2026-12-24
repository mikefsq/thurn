//! One replaceable document per renderer. The parent determines all texture dimensions.
//! Bound the document, text fallback, interaction messages and packed RGB pixels.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    io::{Read, Write},
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Stdio},
};

pub const MAX_PAGE: usize = 16 << 20;
pub const MAX_REPLY: usize = 2 << 20;
pub(super) const MAX_LINKS: usize = 2048;

/// Sent before layout, so a failed or stalled renderer can still show text.
/// Only pass the original labels and destinations. The reader computes all
/// link warnings itself and never accepts a verdict from the worker.
#[derive(Serialize, Deserialize)]
pub(super) struct Fallback {
    pub rejected: bool,
    pub text: String,
    pub links: Vec<(String, String)>,
}

impl Fallback {
    fn limit_text(&mut self, max: usize) {
        if self.text.len() > max {
            self.text.truncate(self.text.floor_char_boundary(max));
            self.text.push_str("\n[Message preview truncated]");
        }
    }

    pub fn write(mut self, out: &mut impl Write) -> Result<bool> {
        self.limit_text(MAX_REPLY / 2);
        // Don't present clickable HTML with a silently incomplete link report.
        if self.links.len() > MAX_LINKS {
            self.rejected = true;
            self.links.clear();
        }
        let mut data = serde_json::to_vec(&self)?;
        if data.len() > MAX_REPLY {
            self.rejected = true;
            self.links.clear();
            self.limit_text(MAX_REPLY / 8);
            data = serde_json::to_vec(&self)?;
        }
        write_bytes(out, &data, MAX_REPLY)?;
        out.flush()?;
        Ok(!self.rejected)
    }

    fn validated(self) -> Result<TextBody> {
        ensure!(!self.text.contains('\0'));
        let links = inspect_links(self.links)?;
        Ok(TextBody { text: self.text, links })
    }
}

/// Validated fallback text, without rebuilding styled spans.
pub struct TextBody {
    pub text: String,
    pub links: Vec<thurn_render::Link>,
}

impl TextBody {
    pub fn rendered(self) -> thurn_render::Rendered {
        thurn_render::Rendered { lines: vec![vec![(self.text, thurn_render::Kind::Plain)]], links: self.links }
    }
}

pub fn inspect_links(raw: Vec<(String, String)>) -> Result<Vec<thurn_render::Link>> {
    use thurn_render::{browser::allowed_link, links::inspect};
    ensure!(raw.len() <= MAX_LINKS);
    let mut links = Vec::new();
    for (label, url) in raw {
        if url.len() <= 16384 && !label.contains('\0') && !url.contains('\0') && allowed_link(&url) {
            links.push(inspect(links.len() + 1, &label, &url));
        }
    }
    Ok(links)
}

#[test]
fn oversized_fallback_is_bounded_and_does_not_approve_html() -> Result<()> {
    let mut out = Vec::new();
    let body = Fallback {
        rejected: false,
        text: "€".repeat(MAX_REPLY / 2),
        links: vec![("link".into(), "https://example.org/".into()); MAX_LINKS + 1],
    };
    assert!(!body.write(&mut out)?);
    let body: Fallback = serde_json::from_slice(&read_bytes(&mut out.as_slice(), MAX_REPLY)?)?;
    assert!(body.rejected && body.links.is_empty() && body.text.ends_with("[Message preview truncated]"));
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Area {
    pub width: u32,
    pub height: u32,
    pub x: u32,
    pub y: u32,
    pub scale: u32,
    pub zoom: f32,
}

impl Area {
    pub fn dimensions(self) -> Result<(u32, u32)> {
        ensure!((1..=4).contains(&self.scale) && (0.1..=10.).contains(&self.zoom));
        let w = self.width.checked_mul(self.scale).unwrap_or_default();
        let h = self.height.checked_mul(self.scale).unwrap_or_default();
        ensure!((1..=8192).contains(&w) && (1..=8192).contains(&h) && w * h <= 12_000_000);
        Ok((w, h))
    }
}

#[derive(Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub enum Unit {
    #[default]
    Character,
    Word,
    Line,
}

#[derive(Serialize, Deserialize)]
pub enum Event {
    Draw,
    Colors(Option<super::colors::Palette>),
    Hover(f32, f32),
    Click(f32, f32),
    Begin(f32, f32, Unit),
    Extend(f32, f32),
    All,
    Find(String),
    Next(bool),
}

#[derive(Default, Serialize, Deserialize)]
pub struct Reply {
    // Only the first Clean frame supplies a replacement for the fallback's link list.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clean_links: Option<Vec<(String, String)>>,
    pub fixed: bool,
    pub unchanged: bool,
    pub extent: (u32, u32),
    pub link: Option<(String, String)>,
    pub selection: Option<String>,
    pub matches: u32,
    pub reveal: Option<u32>,
}

pub fn write_bytes(out: &mut impl Write, bytes: &[u8], max: usize) -> Result<()> {
    ensure!(bytes.len() <= max);
    out.write_all(&(bytes.len() as u32).to_le_bytes())?;
    out.write_all(bytes)?;
    Ok(())
}

pub fn read_bytes(input: &mut impl Read, max: usize) -> Result<Vec<u8>> {
    let mut len = [0; 4];
    input.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    ensure!(len <= max);
    let mut bytes = vec![0; len];
    input.read_exact(&mut bytes)?;
    Ok(bytes)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    Original,
    Clean,
    Text,
    /// Return the Clean document once, without painting or accepting events.
    Quote,
}

#[derive(Clone)]
pub struct Input {
    pub mode: Mode,
    pub source: String,
    pub alternative: Option<String>,
    pub css: String,
    pub images: std::collections::HashMap<String, Vec<u8>>,
}

impl Input {
    pub fn html(source: String, original: bool, inline: Vec<(String, String, Vec<u8>)>) -> Self {
        let mode = if original { Mode::Original } else { Mode::Clean };
        let images = inline
            .into_iter()
            .filter(|(id, mime, _)| original && !id.is_empty() && mime.starts_with("image/"))
            .map(|(id, _, bytes)| (id.to_ascii_lowercase(), bytes))
            .collect();
        Self { mode, source, alternative: None, css: String::new(), images }
    }

    pub fn text(bodies: thurn_render::Bodies) -> Self {
        let source = bodies.text.unwrap_or_default();
        // Don't retain an oversized alternative for theme changes.
        let alternative =
            bodies.html.filter(|html| source.is_empty() || source.len() + html.len() <= MAX_PAGE);
        Self { mode: Mode::Text, source, alternative, css: String::new(), images: Default::default() }
    }

    /// Clean document for the composer.
    pub fn quote(source: String) -> Self {
        Self { mode: Mode::Quote, ..Self::html(source, false, Vec::new()) }
    }

    pub fn fits(&self) -> bool {
        self.source.len() + self.alternative.as_ref().map_or(0, String::len) <= MAX_PAGE
    }

    pub(super) fn write(self, out: &mut impl Write) -> Result<()> {
        write_bytes(out, &serde_json::to_vec(&(self.mode, self.css))?, 65536)?;
        write_bytes(out, self.source.as_bytes(), MAX_PAGE)?;
        let mut remaining = MAX_PAGE - self.source.len();
        if self.mode == Mode::Text {
            return write_bytes(out, self.alternative.unwrap_or_default().as_bytes(), remaining);
        }
        for (id, data) in self.images {
            // An oversized attachment must not prevent the rest of the mail from rendering.
            if id.is_empty() || id.len() > 4096 || id.len() + data.len() > remaining {
                continue;
            }
            write_bytes(out, id.as_bytes(), remaining.min(4096))?;
            remaining -= id.len();
            write_bytes(out, &data, remaining)?;
            remaining -= data.len();
        }
        write_bytes(out, &[], 0)
    }

    pub fn read(input: &mut impl Read) -> Result<Self> {
        let (mode, css) = serde_json::from_slice(&read_bytes(input, 65536)?)?;
        let source = String::from_utf8(read_bytes(input, MAX_PAGE)?)?;
        let mut remaining = MAX_PAGE - source.len();
        let mut images = std::collections::HashMap::new();
        if mode == Mode::Text {
            let html = String::from_utf8(read_bytes(input, remaining)?)?;
            let alternative = (!html.is_empty()).then_some(html);
            return Ok(Self { mode, source, alternative, css, images });
        }
        loop {
            let id = String::from_utf8(read_bytes(input, remaining.min(4096))?)?;
            if id.is_empty() {
                break;
            }
            remaining -= id.len();
            let data = read_bytes(input, remaining)?;
            remaining -= data.len();
            images.insert(id, data);
        }
        Ok(Self { mode, source, alternative: None, css, images })
    }
}

pub struct Pipes(ChildStdin, ChildStdout);

impl Pipes {
    pub fn launch(binary: &Path) -> Result<(Child, Self)> {
        let profiling = std::env::var_os("THURN_PROFILE").as_deref() == Some(std::ffi::OsStr::new("1"));
        let mut command = super::sandbox::command(binary);
        command.arg("--blitz-worker");
        if profiling { command.arg("--profile-renderer"); }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if profiling { Stdio::inherit() } else { Stdio::null() })
            .spawn()?;
        let pipes = Self(child.stdin.take().unwrap(), child.stdout.take().unwrap());
        Ok((child, pipes))
    }

    /// Blocks until worker replies. Caller keeps deadline and kills worker.
    pub fn quote(&mut self, page: Input) -> Result<String> {
        self.0.write_all(b"L")?;
        page.write(&mut self.0)?;
        let html = String::from_utf8(read_bytes(&mut self.1, MAX_PAGE)?)?;
        ensure!(!html.contains('\0'));
        Ok(html)
    }

    pub fn initialize(&mut self, page: Input) -> Result<(bool, Option<thurn_render::Rendered>)> {
        let (accepted, body) = self.initialize_text(page)?;
        Ok((accepted, body.map(TextBody::rendered)))
    }

    pub fn initialize_text(&mut self, page: Input) -> Result<(bool, Option<TextBody>)> {
        self.0.write_all(b"L")?;
        page.write(&mut self.0)?;
        let fallback: Fallback = serde_json::from_slice(&read_bytes(&mut self.1, MAX_REPLY)?)?;
        Ok((!fallback.rejected, Some(fallback.validated()?)))
    }

    /// Acknowledge startup only after font discovery, without accepting markup.
    pub fn warm(&mut self) -> Result<()> { self.control(b'W') }
    pub fn clear(&mut self) -> Result<()> { self.control(b'C') }
    fn control(&mut self, command: u8) -> Result<()> {
        self.0.write_all(&[command])?;
        self.0.flush()?;
        let mut ack = [0];
        self.1.read_exact(&mut ack)?;
        ensure!(ack == [command], "Invalid renderer acknowledgement");
        Ok(())
    }

    pub fn transact(&mut self, area: Area, event: &Event) -> Result<(Reply, Vec<u8>)> {
        let (w, h) = area.dimensions()?;
        self.0.write_all(b"F")?;
        write_bytes(&mut self.0, &serde_json::to_vec(&(area, event))?, 65536)?;
        let reply: Reply = serde_json::from_slice(&read_bytes(&mut self.1, MAX_REPLY)?)?;
        ensure!(reply.extent.0 <= 1_000_000 && reply.extent.1 <= 1_000_000);
        if let Some((url, label)) = &reply.link {
            ensure!(url.len() <= 65536 && label.len() <= 65536 && !url.contains('\0') && !label.contains('\0'));
        }
        ensure!(!reply.selection.as_deref().is_some_and(|s| s.contains('\0')));
        let mut pixels = Vec::new();
        if reply.unchanged {
            ensure!(matches!(event, Event::Begin(..) | Event::Extend(..)));
        } else if !matches!(event, Event::Hover(..) | Event::Click(..)) {
            pixels.resize((w * h * 3) as usize, 0);
            self.1.read_exact(&mut pixels)?;
        }
        Ok((reply, pixels))
    }
}

#[test]
fn fallback_text_moves_without_rebuilding_spans_and_still_validates() {
    let text = String::from("one\ntwo");
    let allocation = text.as_ptr();
    let body = Fallback { rejected: false, text, links: vec![] }.validated().unwrap();
    assert_eq!(body.text.as_ptr(), allocation);
    assert_eq!(body.text, "one\ntwo");
    assert!(Fallback { rejected: false, text: "bad\0text".into(), links: vec![] }.validated().is_err());
}

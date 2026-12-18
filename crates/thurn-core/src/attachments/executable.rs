//! Desktop handlers can interpret a file even if it has no execute bits.
//! Check metadata for the UI and the actual decoded file before handing it off.
use std::io::Read;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Restriction { LaunchFormat, LaunchType, LaunchContent, NameMismatch }

impl Restriction {
    pub const fn explain(self) -> &'static str {
        "This attachment could run code. You can save it, but Thurn won't open it."
    }
}

// Use the same policy on shared volumes. Macro-enabled Office formats
// are save-only regardless of the local Office macro settings.
#[rustfmt::skip]
const EXTENSIONS: &[&str] = &[
    // Windows programs, installers, shortcuts, scripts and disk images
    "exe", "com", "scr", "pif", "cpl", "dll", "ocx", "sys", "msi", "msp", "mst",
    "msix", "msixbundle", "appx", "appxbundle", "appinstaller", "application", "appref-ms", "gadget",
    "lnk", "url", "scf", "inf", "reg", "msc", "diagcab", "settingcontent-ms", "library-ms",
    "search-ms", "searchconnector-ms", "chm", "hlp", "hta",
    "bat", "cmd", "ps1", "psm1", "psd1", "ps1xml", "ps2", "ps2xml", "psc1", "psc2",
    "js", "jse", "vb", "vbs", "vbe", "ws", "wsf", "wsh", "wsc", "sct", "xll",
    "iso", "img", "vhd", "vhdx",
    // macOS
    "app", "command", "tool", "terminal", "workflow", "action", "scpt", "scptd", "applescript",
    "pkg", "mpkg", "dmg", "webloc", "inetloc", "fileloc", "prefpane", "saver", "kext",
    // Unix
    "desktop", "kdelnk", "appimage", "run", "elf", "so", "flatpak", "flatpakref", "flatpakrepo",
    "deb", "rpm", "snap", "sh", "bash", "dash", "zsh", "fish", "ksh", "csh", "tcsh", "nu",
    // Interpreted files and Office macros
    "jar", "jnlp", "class", "py", "pyw", "pyc", "pyz", "pl", "perl", "rb", "php", "lua", "tcl", "mjs", "cjs",
    "docm", "dotm", "xlsm", "xltm", "xlam", "pptm", "potm", "ppam", "sldm", "ppsm", "xlsb",
];

fn restricted_name(name: &str) -> bool {
    let name = name
        .trim_end_matches(|c: char| c == '.' || c.is_whitespace())
        .to_ascii_lowercase();
    let ext = name.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("");
    EXTENSIONS.contains(&ext)
}

fn restricted_type(content_type: &str) -> bool {
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let Some(("application" | "text", subtype)) = mime.split_once('/') else {
        return false;
    };
    let kind = subtype.strip_prefix("x-").unwrap_or(subtype);
    #[rustfmt::skip]
    const TYPES: &[&str] = &[
        "executable", "sharedlib", "dosexec", "msdownload", "msdos-program", "msi",
        "appimage", "vnd.appimage", "iso9660-appimage", "vnd.flatpak", "vnd.flatpak.ref", "vnd.flatpak.repo",
        "desktop", "kdelnk", "ms-shortcut", "internet-shortcut", "vnd.microsoft.windows.shortcut",
        "ms-installer", "vnd.microsoft.portable-executable", "apple-diskimage", "iso9660-image",
        "vnd.ms-htmlhelp", "hta", "apple-installer+xml", "registry", "ms-application",
        "java", "java-archive", "java-jnlp-file", "sh", "bash", "csh", "zsh", "ksh",
        "shell", "shellscript", "fishscript", "nuscript", "script",
        "python", "python2", "python3", "python-bytecode", "perl", "ruby", "php", "httpd-php",
        "lua", "tcl", "javascript", "ecmascript", "jscript", "vbscript", "powershell", "bat", "msdos-batch",
    ];
    kind.contains(".macroenabled.") || kind.ends_with("-executable") || kind.starts_with("script.") || TYPES.contains(&kind)
}

fn looks_executable(bytes: &[u8]) -> bool {
    // Native binaries, DOS/PE, Java class, Mach-O and Windows shortcuts.
    if matches!(
        bytes,
        [0x7f, b'E', b'L', b'F', ..]
            | [b'M', b'Z', ..]
            | [0xca, 0xfe, 0xba, 0xbe, ..]
            | [0xfe, 0xed, 0xfa, 0xce | 0xcf, ..]
            | [0xce | 0xcf, 0xfa, 0xed, 0xfe, ..]
            | [0x4c, 0, 0, 0, 1, 0x14, 2, 0, ..]
    ) {
        return true;
    }
    if bytes.get(0x8001..0x8006) == Some(b"CD001")
        || [b"ITSF".as_slice(), b"xar!", b"vhdxfile", b"conectix"].iter().any(|m| bytes.starts_with(m))
    {
        return true;
    }
    let mut wide = bytes.strip_prefix(b"\xff\xfe").unwrap_or(bytes);
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes).trim_ascii_start();
    while matches!(wide, [9..=13 | 32, 0, ..]) { wide = &wide[2..]; }
    if bytes.starts_with(b"#!") || ["REGEDIT4", "Windows Registry Editor"].iter().any(|s|
        bytes.starts_with(s.as_bytes()) || wide.iter().copied().take(s.len()*2).eq(s.bytes().flat_map(|b| [b, 0]))) {
        return true;
    }
    // A desktop entry may start with comments and blank lines.
    bytes
        .split(|&b| b == b'\n')
        .map(<[u8]>::trim_ascii)
        .find(|line| !line.is_empty() && !line.starts_with(b"#"))
        .is_some_and(|line| {
            line.eq_ignore_ascii_case(b"[Desktop Entry]")
                || line.eq_ignore_ascii_case(b"[KDE Desktop Entry]")
                || line.eq_ignore_ascii_case(b"[InternetShortcut]")
        })
}

const PREFIX_LEN: usize = 0x8006;

pub fn save_only(name: &str, content_type: &str) -> bool {
    restricted_name(name) || restricted_type(content_type)
}

pub fn open_restriction(original: &str, name: &str, content_type: &str, data: &[u8]) -> Option<Restriction> {
    use Restriction::*;
    match (restricted_name(original), restricted_name(name)) {
        (true, true) => Some(LaunchFormat),
        (false, false) if restricted_type(content_type) => Some(LaunchType),
        (false, false) => looks_executable(&data[..data.len().min(PREFIX_LEN)]).then_some(LaunchContent),
        _ => Some(NameMismatch),
    }
}

pub(crate) fn check(original: &str, name: &str, content_type: &str, data: impl Read) -> anyhow::Result<()> {
    let mut prefix = Vec::new();
    data.take(PREFIX_LEN as u64).read_to_end(&mut prefix)?;
    if let Some(reason) = open_restriction(original, name, content_type, &prefix) {
        anyhow::bail!("{}", reason.explain());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_policy() {
        for ext in EXTENSIONS {
            let name = format!("a.{}. ", ext.to_ascii_uppercase());
            assert!(save_only(&name, "application/octet-stream"), "{name}");
        }
        for ext in ["pdf","png","jpg","txt","docx","xlsx","zip","mp4","tar.gz","html"] {
            assert!(!save_only(&format!("a.{ext}"), "application/octet-stream"));
        }
        let mut iso = vec![0; PREFIX_LEN];
        iso[0x8001..].copy_from_slice(b"CD001");
        let wide: Vec<_> = "\u{feff} Windows Registry Editor".encode_utf16().flat_map(u16::to_le_bytes).collect();
        for data in [b"ITSF".as_slice(), b"xar!", b"vhdxfile", b"conectix", b" REGEDIT4", &wide, &iso] {
            assert_eq!(open_restriction("a.pdf", "a.pdf", "application/pdf", data), Some(Restriction::LaunchContent));
        }
        for (a,b) in [("x.exe","x"), ("x","x.exe")] {
            assert_eq!(open_restriction(a,b,"application/pdf",b""), Some(Restriction::NameMismatch));
        }
        assert!(save_only("x.txt","application/vnd.ms-word.document.macroEnabled.12"));
    }

    #[test]
    fn check_name_and_mime_independently() {
        for name in [
            "invoice.pdf.SH ",
            "open.Desktop",
            "run.AppImage",
            "link.lnk",
            "file.JAR",
            "file.py",
            "file.exe.",
        ] {
            assert!(save_only(name, "application/pdf"), "{name}");
        }
        for mime in [
            "Text/X-ShellScript; charset=utf-8",
            "application/x-pie-executable",
            "application/x-desktop",
            "application/javascript",
        ] {
            assert!(save_only("image.jpg", mime), "{mime}");
        }
        for (name, mime) in [
            ("photo.png", "image/png"),
            ("report.pdf", "application/pdf"),
            ("notes.txt", "text/plain"),
            ("diagram.ps", "application/postscript"),
            ("data.bin", "application/octet-stream"),
        ] {
            assert!(!save_only(name, mime), "{name}");
        }
    }

    #[test]
    fn check_renamed_files_without_trusting_headers() {
        for data in [
            b"\x7fELF".as_slice(),
            b"MZ\x90",
            b"#!/bin/sh",
            b"\xef\xbb\xbf# note\r\n\r\n[Desktop Entry]\r\nType=Link",
            b"[InternetShortcut]\n",
        ] {
            assert!(looks_executable(data));
        }
        for data in [
            b"%PDF-1.7".as_slice(),
            b"\x89PNG\r\n",
            b"An example:\n[Desktop Entry]\n",
        ] {
            assert!(!looks_executable(data));
        }
    }
}

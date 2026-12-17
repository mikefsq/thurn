//! Linux desktop handlers can interpret a file even if it has no execute bits.
//! Check metadata for the UI and the actual decoded file before handing it off.
use std::io::Read;

pub fn save_only(name: &str, content_type: &str) -> bool {
    let name = name
        .trim_end_matches(|c: char| c == '.' || c.is_whitespace())
        .to_ascii_lowercase();
    let ext = name.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("");
    #[rustfmt::skip]
    const EXTENSIONS: &[&str] = &[
        "desktop", "kdelnk", "lnk", "url", "webloc", "application", "jnlp",
        "appimage", "run", "elf", "so", "flatpak", "flatpakref", "flatpakrepo",
        "exe", "com", "scr", "msi", "msp", "dll", "cpl", "pif", "hta",
        "jar", "class", "app", "command", "scpt", "applescript",
        "sh", "bash", "dash", "zsh", "fish", "ksh", "csh", "tcsh", "nu",
        "py", "pyw", "pyc", "pyz", "pl", "perl", "rb", "php", "lua", "tcl",
        "js", "mjs", "cjs", "jse", "vbs", "vbe", "wsf", "wsh",
        "bat", "cmd", "ps1", "psm1", "psd1",
    ];
    if EXTENSIONS.contains(&ext) {
        return true;
    }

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
        "java", "java-archive", "java-jnlp-file", "sh", "bash", "csh", "zsh", "ksh",
        "shell", "shellscript", "fishscript", "nuscript", "script",
        "python", "python2", "python3", "python-bytecode", "perl", "ruby", "php", "httpd-php",
        "lua", "tcl", "javascript", "ecmascript", "jscript", "vbscript", "powershell", "bat", "msdos-batch",
    ];
    kind.ends_with("-executable") || kind.starts_with("script.") || TYPES.contains(&kind)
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
    let bytes = bytes
        .strip_prefix(b"\xef\xbb\xbf")
        .unwrap_or(bytes)
        .trim_ascii_start();
    if bytes.starts_with(b"#!") {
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

/// Inspect the decoded mail part or the downloaded calendar file at handoff.
pub(crate) fn check(
    original: &str,
    name: &str,
    content_type: &str,
    data: impl Read,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        !save_only(original, content_type) && !save_only(name, ""),
        "{}",
        super::SAVE_ONLY
    );
    let mut prefix = Vec::new();
    data.take(8192).read_to_end(&mut prefix)?;
    anyhow::ensure!(!looks_executable(&prefix), "{}", super::SAVE_ONLY);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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

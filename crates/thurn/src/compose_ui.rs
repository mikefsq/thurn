//! Edit a message in $EDITOR and confirm before sending. The TUI suspends its screen
//! while the editor runs.

use anyhow::{Context, Result, bail};
use crate::terminal::{print, println};
use thurn_core::Paths;
use thurn_core::compose::{Draft, random_hex};
use thurn_core::config::Config;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

pub enum Decision {
    Send(Draft),
    Postpone(Draft),
    Abort,
}

pub(crate) fn run_editor(path: &Path) -> Result<()> {
    let editor = std::env::var("VISUAL").or_else(|_| std::env::var("EDITOR")).unwrap_or_else(|_| if cfg!(windows) { "notepad.exe".into() } else { "vi".into() });
    // Pass the filename as a shell argument so spaces and metacharacters stay literal.
    #[cfg(windows)]
    let status = thurn_core::configured_command(&editor)?.arg(path).status().context("starting editor")?;
    #[cfg(unix)]
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("{editor} \"$1\""))
        .arg("sh")
        .arg(path)
        .status()
        .with_context(|| format!("starting editor {editor:?}"))?;
    if !status.success() {
        bail!("editor {editor:?} exited with {status}");
    }
    Ok(())
}

/// End of input cancels the send prompt.
const EOF: &str = "\u{4}";

pub(crate) fn ask(prompt: &str) -> String {
    print!("{prompt}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line).unwrap_or(0) == 0 {
        return EOF.into();
    }
    line.trim().to_string()
}

pub(crate) fn private_file(dir: &Path) -> Result<PathBuf> {
    #[cfg(windows)]
    thurn_core::private_draft_directory(dir)?;
    #[cfg(unix)]
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir.join(format!("draft-{}.txt", random_hex(6)?)))
}

fn summary(d: &Draft) {
    let list = |v: &[thurn_core::compose::Addr]| v.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", ");
    println!();
    println!("  Account: {}", d.account);
    println!("  From:    {}", d.from);
    println!("  To:      {}", list(&d.to));
    if !d.cc.is_empty() {
        println!("  Cc:      {}", list(&d.cc));
    }
    if !d.bcc.is_empty() {
        println!("  Bcc:     {}", list(&d.bcc));
    }
    println!("  Subject: {}", d.subject);
    let sec = &d.security;
    let what = match (sec.sign, sec.encrypt) {
        (false, false) => "none".to_string(),
        (true, false) => "signed".to_string(),
        (false, true) => "encrypted".to_string(),
        (true, true) => "signed and encrypted".to_string(),
    };
    let proto = if sec.sign || sec.encrypt { format!(" ({})", sec.protocol.label()) } else { String::new() };
    let auto = if sec.auto { if sec.encrypt { "  — every recipient has a key" } else { "  — not encrypted: a recipient has no key (k looks)" } } else { "" };
    println!("  Security: {what}{proto}{auto}");
    for a in &d.attachments {
        println!("  Attach:  {}", a.display());
    }
    for c in &d.carried {
        println!("  Attach:  {} (from the original, {} KB)", c.name, c.data.len().div_ceil(1024));
    }
    println!("  Text:    {} lines", d.body.lines().count());
    println!();
}

/// Disclose the lookup destination before requesting missing recipient keys.
fn find_keys(cfg: &Config, draft: &mut Draft) {
    use thurn_core::crypto::{self, Protocol};
    if draft.security.protocol != Protocol::Pgp {
        println!("  Key lookup here supports OpenPGP. For S/MIME, import the recipient’s certificate.");
        return;
    }
    let missing = match crypto::missing_keys(Protocol::Pgp, &draft.recipients()) {
        Ok(m) => m,
        Err(e) => return println!("  {e:#}"),
    };
    if missing.is_empty() {
        return println!("  Every recipient already has a key.");
    }
    println!("  Asking each address's own mail domain (WKD), then {}:", cfg.keyserver());
    println!("  they learn that someone looked up these addresses.");
    if !ask(&format!("  Look up {}? [y/N] ", missing.join(", "))).eq_ignore_ascii_case("y") {
        return;
    }
    for (who, res) in crypto::fetch_keys(&missing, cfg.keyserver()) {
        match res {
            Ok(fprs) => println!("  {who}: imported {}", fprs.join(", ")),
            Err(e) => println!("  {who}: {e:#}"),
        }
    }
    let recipients = draft.recipients();
    draft.security.resolve(&recipients);
}

/// Keep the draft editable until the user sends, postpones or discards it.
pub fn edit_loop(cfg: &Config, paths: &Paths, mut draft: Draft) -> Result<(Decision, PathBuf)> {
    let path = private_file(&paths.tmp())?;
    let mut text = draft.to_text();
    let result = loop {
        std::fs::write(&path, &text)?;
        run_editor(&path).with_context(|| format!("Draft text retained in {}", path.display()))?;
        text = std::fs::read_to_string(&path)?;
        if let Err(e) = draft.apply_text(cfg, &text) {
            println!();
            println!("  Problem: {e:#}");
            if matches!(ask("  Edit again? [Y/n] ").as_str(), "n" | "N" | EOF) {
                break Decision::Abort;
            }
            continue;
        }
        summary(&draft);
        let decision = loop {
            match ask("  y = send, e = edit, s = security, k = find keys, p = postpone, q = discard > ").as_str() {
                "s" | "S" => {
                    draft.security.cycle();
                    summary(&draft);
                }
                "k" | "K" => {
                    find_keys(cfg, &mut draft);
                    summary(&draft);
                }
                // Let the passphrase prompt use the terminal before the TUI takes it over.
                "y" | "Y" if draft.forgotten_attachment().is_some_and(|w| {
                    !matches!(ask(&format!("  It says “{w}” but nothing is attached. Send anyway? [y/N] ")).as_str(), "y" | "Y")
                }) => {}
                "y" | "Y" => match draft.check().and_then(|()| thurn_core::crypto::unlock(&draft.security, &draft.from.email)) {
                    Ok(()) => break Some(Decision::Send(draft.clone())),
                    Err(e) => println!("  Cannot send: {e:#}"),
                },
                "e" | "E" => break None,
                "p" | "P" => break Some(Decision::Postpone(draft.clone())),
                EOF => break Some(Decision::Abort),
                "q" | "Q" => {
                    if matches!(ask("  Discard this message? [y/N] ").as_str(), "y" | "Y" | EOF) {
                        break Some(Decision::Abort);
                    }
                }
                _ => {}
            }
        };
        if let Some(d) = decision {
            break d;
        }
    };
    Ok((result, path))
}

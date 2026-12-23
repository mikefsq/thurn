//! Edit a message in $EDITOR and confirm before sending. The TUI suspends its screen
//! while the editor runs.

use anyhow::{Context, Result, bail};
use crate::terminal::{print, println};
use thurn_app::config::Config;
use thurn_base::{Paths, PrivateText};
use thurn_mail::compose::Draft;
use thurn_ical::vcard::Card;
use std::io::{BufRead, Write};
use std::path::Path;

pub enum Decision {
    Send(Draft),
    Postpone(Draft),
    Abort,
}

pub(crate) fn run_editor(path: &Path) -> Result<()> {
    let editor = std::env::var("VISUAL").or_else(|_| std::env::var("EDITOR")).unwrap_or_else(|_| if cfg!(windows) { "notepad.exe".into() } else { "vi".into() });
    // Pass the filename as a shell argument so spaces and metacharacters stay literal.
    #[cfg(windows)]
    let status = thurn_base::configured_command(&editor)?.arg(path).status().context("starting editor")?;
    #[cfg(unix)]
    let _signals = [EditorSignal::catch(libc::SIGINT)?, EditorSignal::catch(libc::SIGQUIT)?];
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

/// Let the editor handle terminal interrupts. A caught signal resets to its
/// default disposition on exec, unlike SIG_IGN which the editor would inherit.
#[cfg(unix)]
struct EditorSignal(libc::c_int, libc::sigaction);

#[cfg(unix)]
impl EditorSignal {
    fn catch(signal: libc::c_int) -> std::io::Result<Self> {
        extern "C" fn ignore(_: libc::c_int) {}
        // SAFETY: both actions live through sigaction, and the handler is a
        // static C function that performs no work. Only the UI launches editors.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            let mut old = std::mem::zeroed();
            libc::sigemptyset(&mut action.sa_mask);
            action.sa_sigaction = ignore as *const () as libc::sighandler_t;
            action.sa_flags = libc::SA_RESTART;
            if libc::sigaction(signal, &action, &mut old) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(Self(signal, old))
        }
    }
}

#[cfg(unix)]
impl Drop for EditorSignal {
    fn drop(&mut self) {
        // SAFETY: restore the action returned by sigaction for this signal.
        unsafe { libc::sigaction(self.0, &self.1, std::ptr::null_mut()); }
    }
}

fn edit(file: &PrivateText) -> Result<String> {
    run_editor(file.path())?;
    Ok(file.read()?)
}

pub(crate) fn edit_text(paths: &Paths, ext: &str, text: &str) -> Result<String> {
    edit(&PrivateText::create(paths, "edit", ext, text)?)
}

pub(crate) fn edit_contact(paths: &Paths, old: &Card) -> Result<Option<Card>> {
    let text = edit_text(paths, "vcf", &old.to_string().replace("\r\n", "\n"))?;
    edited_card(old, &text)
}

fn edited_card(old: &Card, text: &str) -> Result<Option<Card>> {
    let card = thurn_ical::vcard::parse(text).context("that isn't a vCard any more; nothing saved")?;
    Ok((&card != old).then_some(card))
}

fn summary(d: &Draft) {
    let list = |v: &[thurn_mail::compose::Addr]| v.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", ");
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
    for f in &d.shared {
        println!("  Shared: {} ({})", thurn_base::terminal_text(f.name(), false), f.link_label());
    }
    for a in &d.attachments {
        println!("  Attach:  {}", a.display());
    }
    for a in &d.unresolved {
        println!("  Missing: {} (listed by the saved draft; attach it again or remove it)", a.display());
    }
    for c in &d.carried {
        println!("  Attach:  {} (from the original, {} KB)", c.name, c.data.len().div_ceil(1024));
    }
    println!("  Text:    {} lines", d.body.lines().count());
    println!();
}

/// Disclose the lookup destination before requesting missing recipient keys.
fn find_keys(cfg: &Config, draft: &mut Draft) {
    use thurn_mail::crypto::{self, Protocol};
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
    crypto::resolve(&mut draft.security, &recipients);
}

/// Keep the draft editable until the user sends, postpones or discards it.
pub fn edit_loop(cfg: &Config, paths: &Paths, mut draft: Draft) -> Result<(Decision, PrivateText)> {
    let file = PrivateText::create(paths, "draft", "txt", &draft.to_text())?;
    let result = loop {
        // Reopen the editor's last version without truncating or recreating it.
        let text = match edit(&file) {
            Ok(text) => text,
            Err(e) if file.path().symlink_metadata().is_ok_and(|m| m.is_file()) => {
                return Err(e.context(format!("Draft text retained in {}", file.keep().display())));
            }
            Err(e) => return Err(e),
        };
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
                "y" | "Y" => match draft.check().and_then(|()| thurn_mail::crypto::unlock(&draft.security, &draft.from.email)) {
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
    Ok((result, file))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn untrusted_paths_are_shell_arguments() -> Result<()> {
        // Isolate VISUAL and the editor's signal handlers from other tests.
        if std::env::var_os("THURN_TEST_EDITOR_CHILD").is_none() {
            let dir = tempfile::tempdir()?;
            let run = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", "compose_ui::tests::untrusted_paths_are_shell_arguments"])
                .env("THURN_TEST_EDITOR_CHILD", "1").env("VISUAL", "printf edited >")
                .current_dir(dir.path()).output()?;
            assert!(run.status.success() && String::from_utf8_lossy(&run.stdout).contains("1 passed"), "{run:?}");
            return Ok(());
        }
        for name in ["$(touch MARKER)", "`touch MARKER`", r#""; touch MARKER; ""#] {
            run_editor(Path::new(name))?;
            assert_eq!(std::fs::read(name)?, b"edited");
            assert!(!Path::new("MARKER").exists());
        }
        Ok(())
    }

    #[test]
    fn edited_card_classifies() -> Result<()> {
        let old = Card::new("person", "Original");
        let editor_text = old.to_string().replace("\r\n", "\n");
        assert!(edited_card(&old, &editor_text)?.is_none());
        assert!(edited_card(&old, "garbage").is_err());
        let changed = edited_card(&old, &editor_text.replace("Original", "Updated"))?.unwrap();
        assert_eq!(changed.name(), "Updated");
        Ok(())
    }
}

use super::*;
use crate::terminal::{print, println};

// Only the thread that entered the TUI owns the terminal. A worker panic or
// a panic while suspended in the editor must not switch the user's screen.
thread_local! { static TERM_ACTIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }

pub(super) fn term_init() -> Result<ratatui::DefaultTerminal> {
    use ratatui::crossterm::{execute, terminal};
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| { term_restore(); previous(info); }));
    });
    terminal::enable_raw_mode()?;
    TERM_ACTIVE.set(true);
    let mut out = std::io::stdout();
    let result = execute!(out, terminal::EnterAlternateScreen, event::EnableMouseCapture)
        .and_then(|()| ratatui::Terminal::new(ratatui::backend::CrosstermBackend::new(out)));
    Ok(result.inspect_err(|_| term_restore())?)
}

pub(super) fn term_restore() {
    if TERM_ACTIVE.replace(false) {
        let _ = ratatui::crossterm::execute!(std::io::stdout(), event::DisableMouseCapture, ratatui::crossterm::cursor::Show);
        let _ = ratatui::try_restore();
    }
}

pub(super) fn suspended<T>(term: &mut ratatui::DefaultTerminal, action: impl FnOnce() -> T) -> Result<T> {
    with_terminal(term, term_restore, action, term_init)
}

fn with_terminal<T, R>(term: &mut T, restore: impl FnOnce(), action: impl FnOnce() -> R, init: impl FnOnce() -> Result<T>) -> Result<R> {
    restore();
    let value = action();
    *term = init()?;
    Ok(value)
}

impl App {
    pub(super) fn poll_external(&mut self, term: &mut ratatui::DefaultTerminal) -> Result<()> {
        if let Some(p) = &mut self.people {
            p.tick();
            if let Some(e) = p.take_editor() {
                let result = suspended(term, || crate::compose_ui::edit_contact(&self.paths, &e.card))?;
                p.edited(e, result);
            }
        }
        if std::mem::take(&mut self.external_edit)
            && let Some(c) = &mut self.composer
        {
            let result = suspended(term, || -> Result<thurn_core::compose::Draft> {
                let mut d = c.draft();
                let edited = crate::compose_ui::edit_text(&self.paths, "txt", &d.to_text())?;
                d.apply_text(&self.cfg, &edited)?;
                Ok(d)
            })?;
            match result {
                Ok(d) => c.reload(d),
                Err(e) => c.say(format!("{e:#}"), true),
            }
        }
        if let Some(d) = self.send_after_unlock.take() {
            let unlocked = suspended(term, || {
                println!("Signing — GnuPG may ask for your passphrase…");
                thurn_core::crypto::unlock(&d.security, &d.from.email)
            })?;
            match unlocked {
                Ok(()) => self.send_now(d),
                Err(e) => {
                    if let Some(c) = &mut self.composer {
                        c.say(format!("{e:#}"), true);
                    }
                }
            }
        }
        if let Some(id) = self.unlock.take() {
            suspended(term, || {
                println!("Decrypting — GnuPG may ask for your passphrase…");
                if let Ok(Some(raw)) = self.store.load_body(id) {
                    let _ = thurn_core::crypto::open(&raw);  // GnuPG's agent caches the passphrase between operations.
                }
            })?;
            self.status.clear();
            self.soft(|a| a.show_preview(true));
        }
        if let Some(keys) = self.fetch_keys.take() {
            suspended(term, || {
                let ks = self.cfg.keyserver().to_string();
                println!();
                println!("Look up the signer's key {} on {ks}?", keys.join(", "));
                println!("The keyserver learns that someone looked up this key.");
                print!("[y/N] ");
                let _ = std::io::Write::flush(&mut std::io::stdout());
                let mut answer = String::new();
                let _ = std::io::stdin().read_line(&mut answer);
                if answer.trim().eq_ignore_ascii_case("y") {
                    for (who, res) in thurn_core::crypto::fetch_keys(&keys, &ks) {
                        match res {
                            Ok(f) => println!("{who}: imported {}", f.join(", ")),
                            Err(e) => println!("{who}: {e:#}"),
                        }
                    }
                    print!("Press Enter to return to thurn ");
                    let _ = std::io::Write::flush(&mut std::io::stdout());
                    let _ = std::io::stdin().read_line(&mut String::new());
                }
            })?;
            self.soft(|a| a.show_preview(true));
        }
        Ok(())
    }
}

#[test]
fn suspended_restores_and_reinits() -> Result<()> {
    for result in [Ok(()), Err("editor failed")] {
        let order = std::cell::RefCell::new(String::new());
        let mut active = 1;
        let outcome = with_terminal(&mut active, || order.borrow_mut().push('r'),
            || { order.borrow_mut().push('f'); result }, || { order.borrow_mut().push('i'); Ok(2) })?;
        assert_eq!(order.into_inner(), "rfi");
        assert_eq!(active, 2);
        assert_eq!(outcome, result);
    }
    let mut active = 1;
    let order = std::cell::RefCell::new(String::new());
    let error = with_terminal(&mut active, || order.borrow_mut().push('r'),
        || order.borrow_mut().push('f'), || {
            order.borrow_mut().push('i');
            anyhow::bail!("init failed")
        }).unwrap_err();
    assert_eq!(order.into_inner(), "rfi");
    assert_eq!(active, 1);
    assert_eq!(error.to_string(), "init failed");
    Ok(())
}

#[test]
#[ignore = "changes terminal modes and panics deliberately, run in a disposable terminal"]
fn panic_while_suspended() -> Result<()> {
    use ratatui::crossterm::terminal::is_raw_mode_enabled;
    let mut term = term_init()?;
    assert!(TERM_ACTIVE.get() && is_raw_mode_enabled()?);
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        suspended(&mut term, || {
            assert!(!TERM_ACTIVE.get() && !is_raw_mode_enabled().unwrap());
            panic!("editor")
        })
    }));
    // Reject a panic from the assertion itself. The installed hook must
    // leave the editor's terminal alone while Thurn is suspended.
    assert_eq!(panic.unwrap_err().downcast_ref::<&str>(), Some(&"editor"));
    assert!(!TERM_ACTIVE.get() && !is_raw_mode_enabled()?);
    Ok(())
}

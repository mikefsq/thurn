//! Unlock the credential vault before recovery and sync.
use crate::ui::dialogs::{Frame, VaultDialog};
use slint::{CloseRequestResponse, ComponentHandle};
use thurn_app::jobs;
use thurn_auth::secrets::{self, MasterPassword};
use thurn_base::Paths;

/// False when the user wants to quit.
pub async fn prepare(paths: &Paths) -> anyhow::Result<bool> {
    let create = !secrets::has_vault(paths)?;
    // A profile without desktop keyring access can run unattended, so it gets no question.
    if create && (!secrets::enabled() || jobs::work("keyring", secrets::available).await.unwrap_or(false)) { return Ok(true); }
    let paths = paths.clone();
    prompt(VaultDialog::new()?, create, move |password| secrets::open_vault(&paths, password, create)).await
}

enum Reply { Submit, Skip, Close }

async fn prompt(dialog: VaultDialog, create: bool, open: impl Fn(MasterPassword) -> anyhow::Result<()> + Clone + Send + 'static) -> anyhow::Result<bool> {
    let (tx, rx) = async_channel::unbounded();
    let reply = |reply: fn() -> Reply| { let tx = tx.clone(); move || { let _ = tx.try_send(reply()); } };
    dialog.set_create(create);
    dialog.on_submit(reply(|| Reply::Submit));
    dialog.on_skip(reply(|| Reply::Skip));
    dialog.global::<Frame>().on_close(reply(|| Reply::Close));
    let close = reply(|| Reply::Close);
    dialog.window().on_close_requested(move || { close(); CloseRequestResponse::KeepWindowShown });
    dialog.show()?;
    dialog.invoke_focus_password();
    let say = |text: &str, failed| { dialog.set_failed(failed); dialog.set_status(text.into()); };
    let proceed = loop {
        match rx.recv().await? {
            Reply::Submit => {}
            Reply::Skip => break create,
            Reply::Close => break false,
        }
        let password = MasterPassword::new(dialog.get_password().into());
        if create && password.as_str() != dialog.get_again().as_str() {
            dialog.set_again("".into());
            say("The passwords don’t match. Repeat the master password.", true);
            dialog.invoke_focus_again();
            continue;
        }
        dialog.set_password("".into());
        dialog.set_again("".into());
        dialog.set_busy(true);
        say(if create { "Creating vault…" } else { "Unlocking…" }, false);
        let open = open.clone();
        let opened = jobs::work("vault", move || open(password)).await.map_err(|_| anyhow::anyhow!("Credential store interrupted"))?;
        // The window cannot close while the vault opens.
        while rx.try_recv().is_ok() {}
        let Err(e) = opened else { break true };
        dialog.set_busy(false);
        say(&format!("{e:#}"), true);
        dialog.invoke_focus_password();
    };
    dialog.set_password("".into());
    dialog.set_again("".into());
    dialog.hide()?;
    Ok(proceed)
}

#[test]
fn prompt_retries_and_unlocks() -> anyhow::Result<()> {
    use std::{cell::Cell, rc::Rc};
    let s = crate::testing::Session::new(0)?;
    let ask = |create| -> anyhow::Result<_> {
        let (dialog, done) = (VaultDialog::new()?, Rc::new(Cell::new(None)));
        let (d, set) = (dialog.clone_strong(), done.clone());
        thurn_app::runtime::spawn(async move {
            set.set(prompt(d, create, |p| { anyhow::ensure!(p.as_str() == "right password", "wrong"); Ok(()) }).await.ok());
        });
        s.settle();
        Ok((dialog, done))
    };
    let (d, done) = ask(true)?;
    s.shot(&d, "vault-create");
    d.set_password("right password".into());
    s.click(&d, "Create Vault");
    assert!(d.get_failed() && d.get_status().contains("don’t match") && done.get().is_none());
    // The keyboard is in the second field now.
    s.key(&d, "x", &[]);
    assert!(d.get_again() == "x" && d.get_password() == "right password");
    d.set_password("other".into());
    d.set_again("other".into());
    s.click(&d, "Create Vault");
    s.wait(|| d.get_status() == "wrong");
    assert!(d.get_password().is_empty() && !d.get_busy());
    d.set_password("right password".into());
    d.set_again("right password".into());
    s.click(&d, "Create Vault");
    s.wait(|| done.get() == Some(true));
    assert!(!d.window().is_visible());

    for (create, button, proceed) in [(true, "Skip for Now", true), (false, "Quit", false)] {
        let (d, done) = ask(create)?;
        s.click(&d, button);
        s.wait(|| done.get() == Some(proceed));
    }
    let (d, done) = ask(true)?;
    s.key(&d, slint::platform::Key::Escape, &[]);
    s.wait(|| done.get() == Some(false));
    Ok(())
}

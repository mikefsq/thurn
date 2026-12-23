use crate::{Gui, ui::tools::{AssignKeyWindow, KeyAction, KeyRow, KeysWindow}, windows::Frame};
use slint::ComponentHandle;
use std::{cell::RefCell, path::PathBuf, rc::{Rc, Weak}};
use thurn_app::{jobs, keys::{can_assign, grouped, identities, key_state, when}};
use thurn_mail::crypto::{self, KeyInfo, Protocol};

struct Keys {
    gui: Weak<Gui>,
    window: slint::Weak<KeysWindow>,
    frame: Weak<Frame>,
    pgp: RefCell<Vec<KeyInfo>>,
    smime: RefCell<Vec<KeyInfo>>,
}

#[cfg(test)]
thread_local! {
    /// Stands in for the user's own keyring, which a test must not read.
    pub static KEYRING: RefCell<Option<Vec<KeyInfo>>> = const { RefCell::new(None) };
}

async fn list(p: Protocol) -> anyhow::Result<Vec<KeyInfo>> {
    #[cfg(test)]
    if let Some(keys) = KEYRING.with_borrow(Clone::clone) { return Ok(keys.into_iter().filter(|k| k.protocol == p).collect()); }
    gpg(move || crypto::list_keys(p)).await
}

/// GnuPG can wait for a passphrase or a server.
async fn gpg<T: Send + 'static>(task: impl FnOnce() -> anyhow::Result<T> + Send + 'static) -> anyhow::Result<T> {
    jobs::work("keys", task).await.unwrap_or_else(|e| Err(anyhow::anyhow!(e)))
}

pub fn open(gui: &Gui) {
    let Ok(w) = KeysWindow::new() else { return };
    let frame = gui.open(&w, None);
    let keys = Rc::new(Keys { gui: gui.weak(), window: w.as_weak(), frame: Rc::downgrade(&frame), pgp: Default::default(), smime: Default::default() });
    keys.fill(Protocol::Pgp);
    keys.fill(Protocol::Smime);
    w.on_act(move |smime, action| {
        let p = if smime { Protocol::Smime } else { Protocol::Pgp };
        match action {
            KeyAction::Import => keys.import(p),
            KeyAction::LookUp => keys.look_up(),
            KeyAction::Export => keys.export(p),
            KeyAction::Delete => keys.delete(p),
            KeyAction::Assign => keys.assign(p),
            KeyAction::Refresh => keys.fill(p),
        }
    });
}

fn row(gui: &Gui, k: &KeyInfo) -> KeyRow {
    let uses = [(k.can_sign, "signs"), (k.can_encrypt, "encrypts")].into_iter().filter_map(|(on, word)| on.then_some(word)).collect::<Vec<_>>().join(", ");
    let expires = k.expires.map_or_else(|| "never expires".into(), |t| format!("expires {}", when(t)));
    let assigned: Vec<_> = identities(&gui.cfg(), k).into_iter().filter(|id| id.assigned).map(|id| id.label).collect();
    KeyRow {
        name: k.uids.first().cloned().unwrap_or_default().into(),
        state: format!("{} · {}", key_state(k), if k.secret { "Private key available" } else { "Public only" }).into(),
        bad: k.revoked || k.expired || k.disabled,
        more: super::model(k.uids.iter().skip(1).map(Into::into)),
        info: format!("{}   ·   made {}   ·   {expires}   ·   {uses}", grouped(&k.fingerprint), when(k.created)).into(),
        assigned: if assigned.is_empty() { Default::default() } else { format!("Assigned to {}", assigned.join(", ")).into() },
        can_assign: can_assign(k),
        can_delete: !k.secret,
    }
}

impl Keys {
    fn say(&self, text: &str, error: bool) {
        if let Some(w) = self.window.upgrade() {
            w.set_status(text.into());
            w.set_status_error(error);
        }
    }

    fn known(&self, p: Protocol) -> &RefCell<Vec<KeyInfo>> { if p == Protocol::Pgp { &self.pgp } else { &self.smime } }

    fn selected(&self, p: Protocol) -> Option<KeyInfo> {
        let w = self.window.upgrade()?;
        let i = if p == Protocol::Pgp { w.get_pgp_current() } else { w.get_smime_current() };
        self.known(p).borrow().get(usize::try_from(i).ok()?).cloned()
    }

    fn fill(self: &Rc<Self>, p: Protocol) {
        let this = self.clone();
        thurn_app::runtime::spawn(async move { this.reload(p).await; });
    }

    async fn reload(&self, p: Protocol) {
        let keys = list(p).await.unwrap_or_else(|e| { self.say(&format!("{e:#}"), true); vec![] });
        let (Some(g), Some(w)) = (self.gui.upgrade(), self.window.upgrade()) else { return };
        let rows = super::model(keys.iter().map(|k| row(&g, k)));
        self.known(p).replace(keys);
        if p == Protocol::Pgp {
            w.set_pgp_current(-1);
            w.set_pgp(rows);
            w.set_pgp_loaded(true);
        } else {
            w.set_smime_current(-1);
            w.set_smime(rows);
            w.set_smime_loaded(true);
        }
    }

    fn import(self: &Rc<Self>, p: Protocol) {
        let this = self.clone();
        thurn_app::runtime::spawn(async move {
            let (Some(g), frame) = (this.gui.upgrade(), this.frame.upgrade()) else { return };
            let Some(path) = g.pick_file(frame.as_ref(), "Import into GnuPG", &[]).await else { return };
            let file: PathBuf = path.clone();
            match gpg(move || crypto::import_keys(p, &std::fs::read(&file)?)).await {
                Ok((new, same)) => this.say(&format!("{}: {new} new, {same} already here", path.display()), false),
                Err(e) => this.say(&format!("{e:#}"), true),
            }
            this.reload(p).await;
        });
    }

    fn export(self: &Rc<Self>, p: Protocol) {
        let Some(k) = self.selected(p) else { return };
        let this = self.clone();
        thurn_app::runtime::spawn(async move {
            let (Some(g), frame) = (this.gui.upgrade(), this.frame.upgrade()) else { return };
            let name = format!("{}.{}", k.fingerprint, if p == Protocol::Pgp { "asc" } else { "pem" });
            let Some(path) = g.save_file(frame.as_ref(), "Export Public Material Only", &name, &[]).await else { return };
            let file = path.clone();
            match gpg(move || Ok(std::fs::write(&file, crypto::export_key(p, &k.fingerprint)?)?)).await {
                Ok(()) => this.say(&format!("saved {} (the public part only)", path.display()), false),
                Err(e) => this.say(&format!("{e:#}"), true),
            }
        });
    }

    fn delete(self: &Rc<Self>, p: Protocol) {
        let (Some(k), Some(g)) = (self.selected(p).filter(|k| !k.secret), self.gui.upgrade()) else { return };
        let who = k.uids.first().unwrap_or(&k.fingerprint);
        let this = self.clone();
        g.confirm_in(self.frame.upgrade().as_ref(), &format!("Delete the key for {who}?"),
            "Import the key again to encrypt mail to this recipient or verify their signatures.", "Delete Key", move || {
            thurn_app::runtime::spawn(async move {
                match gpg(move || crypto::delete_key(p, &k.fingerprint)).await {
                    Ok(()) => this.say("deleted", false),
                    Err(e) => this.say(&format!("{e:#}"), true),
                }
                this.reload(p).await;
            });
        });
    }

    fn look_up(self: &Rc<Self>) {
        let Some(g) = self.gui.upgrade() else { return };
        let server = g.cfg().keyserver().to_string();
        let notice = format!("Enter an email address or fingerprint. GnuPG queries the email domain first and may send the address to {server}. Fingerprints go directly to that server. Matching keys are imported.");
        let this = self.clone();
        g.ask_text(self.frame.upgrade().as_ref(), "Look Up a Key", &notice, "", "Look Up", move |what| {
            this.say(&format!("asking for {what}…"), false);
            let (this, server) = (this.clone(), server.clone());
            thurn_app::runtime::spawn(async move {
                let results = match gpg(move || Ok(crypto::fetch_keys(&[what], &server))).await {
                    Ok(results) => results,
                    Err(e) => return this.say(&format!("{e:#}"), true),
                };
                for (who, result) in results {
                    match result {
                        Ok(prints) => this.say(&format!("{who}: imported {}", prints.join(", ")), false),
                        Err(e) => this.say(&format!("{who}: {e:#}"), true),
                    }
                }
                this.reload(Protocol::Pgp).await;
            });
        });
    }

    fn assign(&self, p: Protocol) {
        if let (Some(g), Some(frame), Some(k)) = (self.gui.upgrade(), self.frame.upgrade(), self.selected(p).filter(can_assign)) {
            assign(&g, &frame, k);
        }
    }
}

fn assign(gui: &Gui, parent: &Rc<Frame>, key: KeyInfo) {
    let items = identities(&gui.cfg(), &key);
    if items.is_empty() { return gui.alert_in(Some(parent), "Add a sending identity in Settings first.", ""); }
    let Ok(w) = AssignKeyWindow::new() else { return };
    w.set_key(format!("{}\n{}", key.uids.first().map_or("", String::as_str), grouped(&key.fingerprint)).into());
    w.set_identities(super::model(std::iter::once("(None)".into()).chain(items.iter().map(|i| i.label.as_str().into()))));
    let frame = Rc::downgrade(&gui.open_modal(&w, Some(parent)));
    let g = gui.weak();
    w.on_review(move |i| {
        let (Some(g), Some(id)) = (g.upgrade(), items.get(i as usize)) else { return };
        if let Some(f) = frame.upgrade() { f.close(); }
        g.review_key(&id.account, id.index, &id.address, key.clone());
    });
}

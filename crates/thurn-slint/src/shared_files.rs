//! Actions on files in S3 storage: links inside a message and the Stored Files window.
//! Messages show them with `SharedLinks` from ui/common/shared-links.slint.
use crate::{Gui, clipboard::copy_text, ui::dialogs::LinkDialog, windows::Frame};
use std::rc::{Rc, Weak};
use thurn_app::{jobs, sidebar::size_text, stored_files::{Op, change}};
use thurn_mail::{send::block_on, sharing::{Accounts, Link, Object, State, Storage}};

crate::screen!(crate::ui::dialogs => LinkDialog);

/// What the message view shows for one link. Copy it into the area's own SharedFile.
pub struct LinkRow {
    pub label: String,
    pub tip: String,
    pub downloadable: bool,
    pub sent: bool,
    pub status: String,
    pub managed: bool,
    pub writable: bool,
}

pub fn rows(gui: &Gui, links: &[Link]) -> Vec<LinkRow> {
    if links.is_empty() { return vec![]; }
    let accounts = Accounts::load(&gui.paths).ok();
    links.iter().map(|link| LinkRow {
        label: format!("{} · {} · {}", link.name, size_text(link.size as usize), link.host()),
        tip: format!("{}\n{}\nSHA-256: {}", link.name, link.host(), link.sha256),
        downloadable: link.downloadable(),
        sent: link.sent,
        status: if link.storage().is_none() { "Storage unavailable" } else if link.legacy { "Legacy link" } else { &link.expiry }.into(),
        managed: link.storage().is_some() && !link.legacy,
        writable: accounts.as_ref().and_then(|a| a.find(link.storage()?).ok()).is_some_and(|s| !s.read_only),
    }).collect()
}

/// Run one `run(index, op)` of SharedLinks. `status` replaces the text next to the file, `busy` its controls.
pub fn run_link(gui: &Gui, parent: &Rc<Frame>, link: Link, op: &str, status: impl Fn(&str, bool) + 'static, busy: impl Fn(bool) + 'static) {
    let (g, parent, op) = (gui.rc(), parent.clone(), op.to_owned());
    busy(true);
    thurn_app::runtime::spawn(async move {
        if op == "save" { save_link(&g, &parent, link).await; } else {
            let panel = Panel { gui: g.weak(), parent: Rc::downgrade(&parent), say: Rc::new(status), reload: None };
            panel.run(Source::Mail(link), &op).await;
        }
        busy(false);
    });
}

async fn save_link(g: &Gui, parent: &Rc<Frame>, link: Link) {
    let Some(path) = g.save_file(Some(parent), &format!("Download from {}", link.host()), &link.name, &[]).await else { return };
    let (paths, cfg) = (g.paths.clone(), g.cfg());
    g.status("Downloading and checking SHA-256…", false);
    match work(move || block_on(link.save(&paths, &cfg, &path))).await {
        Ok(None) => g.status("Saved. SHA-256 matches the email.", false),
        Ok(Some(warning)) => g.status(warning, true),
        Err(e) => g.status(&format!("{e:#}"), true),
    }
}

pub async fn work<T: Send + 'static>(task: impl FnOnce() -> anyhow::Result<T> + Send + 'static) -> anyhow::Result<T> {
    // Test credentials exist only on the thread of the test.
    if cfg!(test) { return task(); }
    jobs::work("storage", task).await.unwrap_or_else(|_| Err(anyhow::anyhow!("Storage operation interrupted")))
}

pub enum Source {
    Mail(Link),
    /// Storage account and file.
    Bucket(String, Object),
}

/// Shows a status text. True for an error.
pub type Say = Rc<dyn Fn(&str, bool)>;

/// Window that runs the actions and shows their results.
#[derive(Clone)]
pub struct Panel {
    pub gui: Weak<Gui>,
    pub parent: Weak<Frame>,
    pub say: Say,
    /// Read the file list again.
    pub reload: Option<Rc<dyn Fn()>>,
}

/// Operation names in FileMenu.
fn op(name: &str) -> Option<Op> {
    Some(match name {
        "check" => Op::Check,
        "copy" => Op::Copy,
        "hash" => Op::Hash,
        "renew" => Op::Renew,
        "revoke" => Op::Revoke,
        "delete" => Op::Delete,
        "download" => Op::Download,
        _ => return None,
    })
}

impl Panel {
    pub fn say(&self, text: &str, error: bool) { (self.say)(text, error); }

    pub async fn run(&self, source: Source, name: &str) {
        let Some(op) = op(name) else { return };
        if let Err(e) = self.execute(source, op).await { self.say(&format!("{e:#}"), true); }
    }

    async fn execute(&self, source: Source, op: Op) -> anyhow::Result<()> {
        let (Some(g), Some(parent)) = (self.gui.upgrade(), self.parent.upgrade()) else { return Ok(()) };
        if op == Op::Hash {
            copy_text(match &source { Source::Bucket(_, o) => &o.sha256, Source::Mail(l) => &l.sha256 });
            self.say("SHA-256 copied.", false);
            return Ok(());
        }
        self.say("Checking storage…", false);
        let paths = g.paths.clone();
        let (id, obj, status) = match source {
            Source::Bucket(id, o) => { let status = o.status(); (id, o, status) }
            Source::Mail(link) => work(move || block_on(async move {
                let (_, obj) = link.resolve(&paths).await?;
                let status = link.status(&obj);
                Ok((link.storage().unwrap_or_default().to_owned(), obj, status))
            })).await?,
        };
        self.say(&status, false);
        let mut days = 0;
        match op {
            Op::Check => return Ok(()),
            Op::Download => {
                let Some(dest) = g.save_file(Some(&parent), "Save & Verify", &obj.name, &[]).await else { return Ok(()) };
                let (paths, cfg) = (g.paths.clone(), g.cfg());
                self.say("Downloading and checking SHA-256…", false);
                let warning = work(move || block_on(async move { Storage::connect(&paths, &id)?.save(&obj, &paths, &cfg, &dest).await })).await?;
                self.say(warning.unwrap_or("Saved. SHA-256 matches."), warning.is_some());
                return Ok(());
            }
            Op::Renew => match ask_days(&g, &parent, &obj).await {
                Some(n) => days = n,
                None => return Ok(()),
            },
            Op::Revoke | Op::Delete if !confirm(&g, &parent, op, &obj.name).await => return Ok(()),
            _ => {}
        }
        self.say("Contacting storage…", false);
        let paths = g.paths.clone();
        let link = work(move || change(&paths, &id, &obj, op, days)).await?;
        if let Some(url) = &link { copy_text(url); }
        self.say(match op {
            Op::Renew => "New link copied.",
            Op::Copy => "Current link copied.",
            Op::Delete => "Stored file deleted.",
            _ => "Revoked. File retained.",
        }, false);
        if op != Op::Copy && let Some(reload) = &self.reload { reload(); }
        Ok(())
    }
}

/// Lifetime of a new link in days. None after Cancel.
async fn ask_days(g: &Gui, parent: &Rc<Frame>, obj: &Object) -> Option<u32> {
    let dialog = LinkDialog::new().ok()?;
    dialog.set_heading(match obj.state() {
        State::Revoked => "Share this revoked file again?",
        State::Active => "Replace the current link?",
        _ => "Create a share link?",
    }.into());
    let warning = if obj.state() == State::Active { "The old link will stop working in every email.\n" } else { "" };
    dialog.set_detail(format!("{}\n{}\n{warning}How many days should the link last?", obj.name, obj.status()).into());
    let (tx, rx) = async_channel::bounded(1);
    let frame = g.open_modal(&dialog, Some(parent));
    let f = Rc::downgrade(&frame);
    dialog.on_accepted(move |days| {
        let _ = tx.try_send(days as u32);
        if let Some(f) = f.upgrade() { f.close(); }
    });
    drop((dialog, frame));
    rx.recv().await.ok()
}

pub async fn confirm(g: &Gui, parent: &Rc<Frame>, op: Op, name: &str) -> bool {
    let (label, detail) = if op == Op::Delete {
        ("Delete", "This removes the stored files and invalidates their links. Bucket versioning or retention rules may preserve older copies.")
    } else {
        ("Revoke", "All previous links to these files will stop working. The files stay in storage.")
    };
    g.choose(Some(parent), &format!("{label} {name}?"), detail, &["Cancel", label], None).await == 1
}

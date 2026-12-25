//! Actions on files in S3 storage: links inside a message and the Stored Files window.
//! Messages show them with `SharedLinks` from ui/common/shared-links.slint.
use crate::{Gui, clipboard::copy_text, ui::dialogs::LinkDialog, windows::Frame};
use std::rc::{Rc, Weak};
use thurn_app::stored_files::{Op, renewal_prompt};
use thurn_mail::sharing::{Accounts, Link, Object};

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
        label: format!("{} · {} · {}", link.name, link.size_label, link.host()),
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
    match work(move || Source::Mail(link).download(&paths, &cfg, &path)).await {
        Ok(None) => g.status("Saved. SHA-256 matches the email.", false),
        Ok(Some(warning)) => g.status(warning, true),
        Err(e) => g.status(&format!("{e:#}"), true),
    }
}

pub use thurn_app::stored_files::{Source, work};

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
        let outcome = source.run(
            &g, op, |message, error| self.say(message, error),
            async |name| Ok(g.save_file(Some(&parent), "Save & Verify", name, &[]).await),
            async |obj| ask_days(&g, &parent, obj).await,
            async |op, name| confirm(&g, &parent, op, name).await,
        ).await?;
        if let Some(text) = outcome.clipboard { copy_text(&text); }
        if outcome.reload && let Some(reload) = &self.reload { reload(); }
        Ok(())
    }
}

/// Lifetime of a new link in days. None after Cancel.
async fn ask_days(g: &Gui, parent: &Rc<Frame>, obj: &Object) -> Option<u32> {
    let dialog = LinkDialog::new().ok()?;
    let (heading, detail) = renewal_prompt(obj);
    dialog.set_heading(heading.into());
    dialog.set_detail(detail.into());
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

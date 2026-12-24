//! Attachments, links to shared files and the storage menu.
use super::window::{Compose, SendState};
use crate::ui::compose as area;
use slint::{ModelRc, VecModel};
use std::{path::{Path, PathBuf}, rc::Rc};
use thurn_app::{jobs, outgoing::{Added, sort_files}, runtime, sidebar::size_text};
use thurn_mail::{compose::Carried, sharing::{Accounts, Mode, Pending, Settings}};

/// What the tile at an index stands for. Tiles come in this order.
enum Source { File(usize), Shared(usize), Unresolved(usize), Carried(usize) }

fn file_name(path: &Path) -> String { path.file_name().unwrap_or_default().to_string_lossy().into_owned() }

impl Compose {
    fn source(&self, index: i32) -> Option<Source> {
        let d = self.draft.borrow();
        let mut i = index as usize;
        for (count, source) in [
            (d.attachments.len(), Source::File as fn(usize) -> Source), (d.shared.len(), Source::Shared),
            (d.unresolved.len(), Source::Unresolved), (d.carried.len(), Source::Carried),
        ] {
            if i < count { return Some(source(i)); }
            i -= count;
        }
        None
    }

    pub(super) fn show_files(&self) {
        let settings = self.show_storage();
        let d = self.draft.borrow();
        let tile = |name: String, size: Option<u64>| area::Attachment {
            name: name.into(),
            size: size.map_or("missing".into(), |n| size_text(n as usize)).into(),
            missing: size.is_none(),
            ..Default::default()
        };
        let files = d.attachments.iter().map(|p| area::Attachment {
            can_share: settings.is_some(),
            ..tile(file_name(p), std::fs::metadata(p).ok().filter(|m| m.is_file()).map(|m| m.len()))
        });
        let shared = d.shared.iter().map(|f| {
            let place = settings.as_ref().filter(|s| s.id == f.storage()).map_or("Check storage", |s| &s.name);
            let expiry = f.expiry_date();
            area::Attachment {
                link: format!("{} · {place}", f.link_label()).into(),
                can_unshare: f.original().is_some(),
                can_renew: expiry.is_some(),
                renew: f.renew(),
                renew_tip: expiry.map(|date| format!("Current link expires {date}. Renewing disables it in every previous email.")).unwrap_or_default().into(),
                ..tile(f.name().into(), Some(f.size()))
            }
        });
        // Paths from a saved draft are never read. The user attaches each again.
        let unresolved = d.unresolved.iter().map(|p| tile(file_name(p), None));
        let carried = d.carried.iter().map(|c| tile(c.name.clone(), Some(c.data.len() as u64)));
        let tiles: Vec<_> = files.chain(shared).chain(unresolved).chain(carried).collect();
        drop(d);
        self.ui.set_attachments(ModelRc::new(VecModel::from(tiles)));
    }

    fn files_changed(&self) {
        self.recovery.changed.set(true);
        self.show_files();
    }

    pub(super) fn attach(self: &Rc<Self>) {
        let (Some(g), weak) = (self.gui.upgrade(), Rc::downgrade(self)) else { return };
        let frame = self.frame.clone();
        runtime::spawn(async move {
            let paths = g.pick_files(Some(&frame), "Attach Files", &[]).await;
            if let Some(c) = weak.upgrade() { c.add_files(paths); }
        });
    }

    pub(super) fn share_local(self: &Rc<Self>) {
        let (Some(g), weak) = (self.gui.upgrade(), Rc::downgrade(self)) else { return };
        if self.state.get() != SendState::Editing { return; }
        let frame = self.frame.clone();
        runtime::spawn(async move {
            let paths = g.pick_files(Some(&frame), "Share Files", &[]).await;
            let Some(c) = weak.upgrade().filter(|_| !paths.is_empty()) else { return };
            match c.show_storage() {
                Some(settings) => c.prepare_links(paths, settings, None),
                None => c.say("Check File Sharing settings for this sender.", true),
            }
        });
    }

    /// Clipboard picture without a place in the text.
    pub(super) fn carry(&self, mut name: String, content_type: String, data: Vec<u8>) {
        let kb = data.len().div_ceil(1024);
        let taken = |n: &str| self.draft.borrow().carried.iter().any(|c| c.name == n);
        if taken(&name) {
            let (stem, ext) = name.rsplit_once('.').unwrap_or((&name, ""));
            name = (2..).map(|i| format!("{stem} {i}.{ext}")).find(|n| !taken(n)).unwrap();
        }
        self.draft.borrow_mut().carried.push(Carried { name: name.clone(), content_type, data });
        self.files_changed();
        self.say(&format!("attached {name} ({kb} KB)"), false);
    }

    pub(super) fn add_files(self: &Rc<Self>, paths: Vec<PathBuf>) {
        if self.state.get() != SendState::Editing || paths.is_empty() { return; }
        let Some(g) = self.gui.upgrade() else { return };
        let c = self.clone();
        let rules = Accounts::load(&g.paths).and_then(|a| Ok((a.rule(&self.account()).mode, self.storage(&a)?)));
        let (mode, settings) = match rules {
            Ok(rules) => rules,
            Err(e) => {
                self.set_state(SendState::Confirming);
                runtime::spawn(async move {
                    let detail = format!("{e}\n\nAttach these files directly without uploading or creating links?");
                    let answer = g.choose(Some(&c.frame), "File sharing settings are unavailable", &detail, &["Cancel", "Attach Normally"], None).await;
                    c.edit_again();
                    if answer != 1 { return; }
                    if paths.iter().all(|p| p.is_file()) { c.finish_files(paths, vec![], None); }
                    else { c.say("Select existing files to attach.", true); }
                });
                return;
            }
        };
        let Added { attach: mut normal, share: mut shared, missing } = sort_files(paths, mode, settings.as_ref());
        for path in missing { self.say(&format!("Not a file: {}", path.display()), true); }
        let Some(s) = settings.as_ref().filter(|_| mode == Mode::Ask && !shared.is_empty()) else { return self.finish_files(normal, shared, settings) };
        let detail = format!("{} file(s) meet the {} MB threshold and may exceed mail delivery limits. Share via {} instead? Anyone with the link can download until it expires. Active links keep their expiration. New links last {} day(s).",
            shared.len(), s.threshold_mb, s.name, s.days);
        self.set_state(SendState::Confirming);
        runtime::spawn(async move {
            let answer = g.choose(Some(&c.frame), "Share large attachments as links?", &detail, &["Cancel", "Attach Normally", "Share as Link"], None).await;
            c.edit_again();
            match answer {
                1 => normal.append(&mut shared),
                2 => {}
                _ => return,
            }
            c.finish_files(normal, shared, settings);
        });
    }

    fn finish_files(self: &Rc<Self>, normal: Vec<PathBuf>, shared: Vec<PathBuf>, settings: Option<Settings>) {
        {
            let mut d = self.draft.borrow_mut();
            d.unresolved.retain(|p| !normal.contains(p));
            d.attachments.extend(normal);
        }
        self.files_changed();
        if !shared.is_empty() && let Some(s) = settings { self.prepare_links(shared, s, None); }
    }

    /// Copy files for upload. `replace` is the attachment that becomes a link.
    fn prepare_links(self: &Rc<Self>, files: Vec<PathBuf>, settings: Settings, replace: Option<usize>) {
        let Some(g) = self.gui.upgrade() else { return };
        if self.state.get() != SendState::Editing { return; }
        self.set_state(SendState::Preparing);
        self.say("Preparing a private copy for sharing…", false);
        let c = self.clone();
        runtime::spawn(async move {
            let (paths, work) = (g.paths.clone(), files.clone());
            let result = jobs::work("share-files", move || thurn_mail::send::block_on(Pending::prepare(&paths, &settings, &work))).await;
            c.edit_again();
            match result.unwrap_or_else(|_| Err(anyhow::anyhow!("File preparation stopped"))) {
                Ok((links, notices)) => {
                    if !notices.is_empty() {
                        c.set_state(SendState::Confirming);
                        let answer = g.choose(Some(&c.frame), "Use the stored files?", &notices.join("\n"), &["Cancel", "Use Stored Files"], None).await;
                        c.edit_again();
                        if answer != 1 { return c.say("Sharing cancelled.", false); }
                    }
                    {
                        let mut d = c.draft.borrow_mut();
                        if let Some(i) = replace { d.attachments.remove(i); }
                        d.unresolved.retain(|u| !files.contains(u));
                    }
                    if let Err(e) = c.include_stored(&c.account(), links) { c.say(&e.to_string(), true); }
                }
                Err(e) => {
                    if replace.is_none() { c.draft.borrow_mut().unresolved.extend(files); }
                    c.say(&format!("Could not prepare shared files: {e:#}"), true);
                    c.files_changed();
                }
            }
        });
    }

    pub(super) fn include_stored(&self, account: &str, files: Vec<Pending>) -> anyhow::Result<()> {
        anyhow::ensure!(self.state.get() == SendState::Editing && self.account() == account, "Sender changed. Select the files again.");
        let added = {
            let shared = &mut self.draft.borrow_mut().shared;
            let before = shared.len();
            for file in files {
                if !shared.iter().any(|old| old.same_file(&file)) { shared.push(file); }
            }
            shared.len() - before
        };
        if added > 0 {
            self.editor.place_shares(&mut self.draft.borrow_mut().shared);
            self.editor.focus();
        }
        self.files_changed();
        self.say(if added == 0 { "Already included." } else { "Active links keep their expiration. New links are created when sent." }, false);
        Ok(())
    }

    // ---- tiles

    pub(super) fn share_file(self: &Rc<Self>, index: i32) {
        let Some(Source::File(i)) = self.source(index) else { return };
        let path = self.draft.borrow().attachments[i].clone();
        if let Some(settings) = self.show_storage() { self.prepare_links(vec![path], settings, Some(i)); }
    }

    pub(super) fn unshare_file(self: &Rc<Self>, index: i32) {
        let Some(Source::Shared(i)) = self.source(index) else { return };
        let Some(path) = self.draft.borrow().shared[i].original().map(Path::to_owned) else { return };
        let file = self.draft.borrow_mut().shared.remove(i);
        self.editor.remove_share(&file);
        self.draft.borrow_mut().attachments.push(path);
        self.files_changed();
    }

    pub(super) fn renew_file(self: &Rc<Self>, index: i32, on: bool) {
        let Some(Source::Shared(i)) = self.source(index) else { return };
        self.draft.borrow_mut().shared[i].set_renew(on);
        self.say(if on { "Sending will invalidate the old link in every previous email." } else { "The existing link will keep its expiration." }, false);
        self.files_changed();
    }

    pub(super) fn remove_file(self: &Rc<Self>, index: i32) {
        let Some(source) = self.source(index) else { return };
        let mut d = self.draft.borrow_mut();
        let mut gone = None;
        match source {
            Source::File(i) => { d.attachments.remove(i); }
            Source::Shared(i) => gone = Some(d.shared.remove(i)),
            Source::Unresolved(i) => { d.unresolved.remove(i); }
            Source::Carried(i) => { d.carried.remove(i); }
        }
        drop(d);
        if let Some(file) = gone { self.editor.remove_share(&file); }
        self.files_changed();
    }

    // ---- storage

    pub(super) fn storage(&self, accounts: &Accounts) -> anyhow::Result<Option<Settings>> {
        let (d, chosen) = (self.draft.borrow(), self.storage_override.borrow());
        let used = || d.shared.first().map(Pending::storage).filter(|s| !s.is_empty());
        accounts.sending(&d.account, chosen.as_deref().or_else(used))
    }

    /// Update the Share File menu. None while sharing is not set up for this sender.
    fn show_storage(&self) -> Option<Settings> {
        let found = self.gui.upgrade().and_then(|g| Accounts::load(&g.paths).ok())
            .and_then(|a| Some((self.storage(&a).ok().flatten()?, a)));
        let choices: Vec<&Settings> = match &found {
            Some((_, a)) if a.rule(&self.account()).allow_switch => a.storage.iter().filter(|s| a.sending(&self.account(), Some(&s.id)).is_ok_and(|s| s.is_some())).collect(),
            _ => vec![],
        };
        self.ui.set_storage(found.as_ref().map_or("", |(s, _)| &s.name).into());
        self.ui.set_storages(ModelRc::new(VecModel::from_iter(choices.iter().map(|s| area::StorageChoice {
            name: s.name.as_str().into(),
            current: found.as_ref().is_some_and(|(used, _)| used.id == s.id),
        }))));
        self.storages.replace(choices.iter().map(|s| s.id.clone()).collect());
        found.map(|(s, _)| s)
    }

    pub(super) fn use_storage(self: &Rc<Self>, index: i32) {
        let id = self.storages.borrow().get(index as usize).cloned();
        if id.is_some() && self.state.get() == SendState::Editing { self.change_storage(&self.account(), id.as_deref(), None); }
    }

    /// Files must never move to other storage without a yes. `sender` is the From entry that asked.
    pub(super) fn change_storage(self: &Rc<Self>, account: &str, id: Option<&str>, sender: Option<i32>) {
        let Some(g) = self.gui.upgrade() else { return };
        let mut shares = self.draft.borrow().shared.clone();
        let settings = (|| {
            let s = Accounts::load(&g.paths)?.sending(account, id)?
                .ok_or_else(|| anyhow::anyhow!("File sharing is disabled for this sender. Remove shared files before switching."))?;
            for file in &mut shares { file.change_storage(&g.paths, &s)?; }
            anyhow::Ok(s)
        })();
        let s = match settings {
            Ok(s) => s,
            Err(e) => return self.say(&e.to_string(), true),
        };
        let id = id.map(str::to_owned);
        if shares.is_empty() {
            self.storage_override.replace(id);
            return self.show_files();
        }
        self.set_state(SendState::Confirming);
        let c = self.clone();
        runtime::spawn(async move {
            let answer = g.choose(Some(&c.frame), &format!("Share {} file(s) using {}?", shares.len(), s.name),
                &format!("{}\nExisting links keep their expiration. New links last {} day(s).", s.target(), s.days), &["Cancel", "Change"], None).await;
            c.edit_again();
            if answer != 1 { return; }
            c.storage_override.replace(id);
            c.draft.borrow_mut().shared = shares;
            if let Some(index) = sender {
                c.ui.set_sender(index);
                c.apply_sender();
            }
            c.files_changed();
        });
    }

    pub(super) fn share_stored(self: &Rc<Self>) {
        if self.state.get() != SendState::Editing { return; }
        match (self.gui.upgrade(), self.show_storage()) {
            (Some(g), Some(s)) => super::stored::pick(&g, self, &s),
            _ => self.say("Check File Sharing settings for this sender.", true),
        }
    }
}

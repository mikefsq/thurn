use super::*;

impl Gui {
    pub(super) fn set_attachments(&self, p: &preview::Preview, id: i64, items: Vec<thurn_store::attachments::Attachment>,
                       hash: String, decrypted: bool, scan: Option<reader::ScanBanner>) {
        p.clear_attachments();
        p.attachments.set_sensitive(true);
        p.attachments.set_tooltip_text(None);
        if items.is_empty() { return; }
        p.save_all.set_visible(items.len() > 1);
        let partial = items.iter().any(|a| a.on_server);
        if !partial && self.cfg().filters.virus != thurn_app::config::ClamMode::Off {
            let has_verdict = matches!(scan, None | Some(reader::ScanBanner::Blocked(_)));
            self.bind_rescan(p, id, has_verdict);
            if scan.is_none() { p.attachments.set_tooltip_text(Some("Scanned")); }
        }
        let items = Rc::new(items);
        if let Some(banner) = scan {
            self.scan_banner(p, id, hash.clone(), banner, partial, items.clone());
        }
        let total: usize = items.iter().map(|a| a.size).sum();
        let mut files: Vec<_> = items.iter().filter(|a| !a.content_type.to_ascii_lowercase().starts_with("image/")).collect();
        files.sort_by_key(|a| std::cmp::Reverse(a.size));
        let names: Vec<&str> = files.iter().take(3).map(|a| a.name.as_str()).collect();
        let count = if items.len() == 1 { "1 attachment".to_string() } else { format!("{} attachments", items.len()) };
        let more = if files.len() > 3 { ", …" } else { "" };
        let named = if names.is_empty() { String::new() } else { format!(": {}{more}", names.join(", ")) };
        let summary = format!("{count} · {}{named}", preview::size_text(total));
        let fb = p.attachments.clone();
        let weak = self.weak.clone();
        p.attach_bar.prepare(&summary, move || {
            let Some(g) = weak.upgrade() else { return };
            g.populate_attachments(&fb, id, &items, (!decrypted).then_some(hash));
        });
    }

    pub(super) fn populate_attachments(&self, fb: &gtk::FlowBox, id: i64, items: &[thurn_store::attachments::Attachment], drag_hash: Option<String>) {
        let parent = fb.root().and_downcast::<gtk::Window>().unwrap_or_else(|| self.window.clone().upcast());
        for a in items {
            let (g1, g2, g3) = (self.weak.clone(), self.weak.clone(), self.weak.clone());
            let (index, name, on_server) = (a.index, a.name.clone(), a.on_server);
            let open_name = name.clone();
            let parent = parent.downgrade();
            let open_parent = parent.clone();
            let hash = drag_hash.clone();
            let tile = preview::attachment_tile(
                &a.name,
                &a.content_type,
                a.size,
                a.on_server,
                move || {
                    if let (Some(g), Some(parent)) = (g1.upgrade(), open_parent.upgrade()) {
                        g.access_attachment(&parent, id, index, &open_name, on_server, false);
                    }
                },
                move || {
                    if let (Some(g), Some(parent)) = (g2.upgrade(), parent.upgrade()) {
                        g.access_attachment(&parent, id, index, &name, on_server, true);
                    }
                },
                move || {
                    let g = g3.upgrade()?;
                    let Some(hash) = hash.clone() else {
                        g.set_status("decrypted attachments aren't written to disk for dragging; use Save As", true);
                        return None;
                    };
                    g.drag_file(id, index, on_server, hash)
                },
            );
            fb.bind_property("tooltip-text", &tile, "tooltip-text").sync_create().build();
            fb.append(&tile);
        }
    }

    pub(super) fn bind_rescan(&self, p: &preview::Preview, id: i64, visible: bool) {
        p.rescan.show("Rescan Attachments").set_visible(visible);
        let weak = self.weak.clone();
        let tiles = p.attachments.downgrade();
        p.rescan.bind(move |button| {
            let Some(g) = weak.upgrade() else { return };
            if g.start_scan(scans::Target::Message { id, fetch: false, batch: true }, true) {
                button.set_sensitive(false);
                button.set_label("Rescanning…");
                if let Some(tiles) = tiles.upgrade() {
                    tiles.set_tooltip_text(Some("Rescanning…"));
                    tiles.set_sensitive(false);
                }
            }
        });
    }

    pub(super) fn scan_banner(&self, p: &preview::Preview, id: i64, hash: String, banner: reader::ScanBanner, partial: bool,
                   items: Rc<Vec<thurn_store::attachments::Attachment>>) {
        let has_images = items.iter().any(|a| a.content_type.starts_with("image/"));
        p.scan.show("Attachments haven’t been scanned.", if partial { "Fetch and scan" } else { "Scan" });
        let bar = &p.scan.root;
        bar.set_css_classes(&["banner", "warn"]);
        let label = p.scan.label.clone();
        label.set_tooltip_text(None);
        let button = &p.scan.action.button;
        let blocked = move |store: &Store, hash: &str, sig: &str, bar: &gtk::Box, label: &gtk::Label| {
            let warning = thurn_mail::filters::malware_warning(store, id, Some(hash), sig, &items);
            bar.set_css_classes(&["banner", "bad"]);
            label.set_text(&format!("✘  Suspicious message. {warning}"));
            label.set_tooltip_text(Some(&warning));
        };
        p.banners.set_visible(true);
        let tiles = p.attachments.clone();
        match banner {
            reader::ScanBanner::Pending => {
                tiles.set_tooltip_text(Some(if partial { "Fetch and scan first" } else { "Scan first" }));
                tiles.set_sensitive(false);
            }
            reader::ScanBanner::Unavailable => {
                tiles.set_tooltip_text(Some("Unscanned · confirm first"));
                label.set_text("ClamAV is unavailable. Opening or saving an unscanned attachment requires confirmation.");
            }
            reader::ScanBanner::Blocked(signature) => {
                tiles.set_tooltip_text(Some("Blocked · threat detected"));
                tiles.set_sensitive(false);
                blocked(&self.store, &hash, &signature, bar, &label);
                button.set_visible(false);
            }
        }
        // Subscribe before checking the verdict again. Another window, the CLI
        // or a batch already in progress can finish between loading and display.
        let watch = Rc::new(preview::ScanWatch::default());
        let active = Rc::downgrade(&watch);
        let refresh = {
            let (weak, bar, button) = (self.weak.clone(), bar.downgrade(), button.downgrade());
            let rescan = p.rescan.button.downgrade();
            let label = label.clone();
            Rc::new(move || {
                if active.upgrade().is_none() { return true; }
                let (Some(bar), Some(g), Some(button)) = (bar.upgrade(), weak.upgrade(), button.upgrade()) else { return true };
                if bar.parent().is_none() || !bar.get_visible() { return true; }
                match g.store.malware_scan(&hash) {
                    Ok(Some(None)) => {
                        tiles.set_tooltip_text(Some("Scanned"));
                        tiles.set_sensitive(true);
                        bar.set_visible(false);
                        if has_images { g.refresh_scanned_message(id); }
                    }
                    Ok(Some(Some(sig))) => {
                        blocked(&g.store, &hash, &sig, &bar, &label);
                        tiles.set_tooltip_text(Some("Blocked · threat detected"));
                        tiles.set_sensitive(false);
                        button.set_visible(false);
                        if !partial && let Some(b) = rescan.upgrade() { b.set_visible(true); }
                        // A later attachment may also match. Keep listening until
                        // the user leaves this message or a rescan clears it.
                        return false;
                    }
                    _ => return false,
                }
                if !partial && let Some(b) = rescan.upgrade() { b.set_visible(true); }
                true
            })
        };
        watch.listen(self.paths.data_dir.join(Store::SCAN_SIGNAL), refresh.clone());
        if refresh() { return; }
        p.scan_watch.replace(Some(watch));
        let weak = self.weak.clone();
        let tiles = p.attachments.clone();
        p.scan.action.bind(move |button| {
            let Some(g) = weak.upgrade() else { return };
            if g.start_scan(scans::Target::Message { id, fetch: partial, batch: true }, false) {
                button.set_sensitive(false);
                tiles.set_tooltip_text(Some("Scanning…"));
                tiles.set_sensitive(false);
                label.set_text("Scanning attachments…");
            }
        });
    }

    pub(super) fn refresh_scanned_message(self: &Rc<Self>, id: i64) {
        if self.shown.get().is_some_and(|(s, _)| s == id) { self.show_selected_again(); }
        for w in self.windows.messages.borrow().iter().filter_map(std::rc::Weak::upgrade) { w.body_ready(self, id); }
    }

    // Move the original bytes to the worker and back. Never re-read the
    // message between checking it and exporting an attachment.
    pub(super) async fn check_attachment_verdict(&self, raw: Vec<u8>) -> anyhow::Result<(Vec<u8>, thurn_mail::filters::AttachmentAccess)> {
        let paths = self.paths.clone();
        gio::spawn_blocking(move || {
            let cfg = Config::load(&paths.config_file)?;
            let store = Store::open_reader(&paths)?;
            let access = thurn_mail::filters::attachment_access(&cfg, &paths, &store, &raw)?;
            Ok((raw, access))
        }).await.map_err(|_| anyhow::anyhow!("Attachment check interrupted"))?
    }

    pub(super) fn message_bytes(&self, id: i64, on_server: bool) -> Option<Vec<u8>> {
        if let Some(raw) = self.files.borrow().get(&id) {
            return Some(raw.as_ref().clone());
        }
        if on_server || (self.cfg().filters.virus != thurn_app::config::ClamMode::Off && self.store.is_partial(id).unwrap_or(false)) {
            if let Some(acct) = self.store.account_of(id).ok().flatten() {
                self.engine.send(&acct, Cmd::Complete(id));
            }
            self.set_status("downloading the attachment — try again in a moment", false);
            return None;
        }
        let raw = self.store.load_body(id).ok().flatten()?;
        // Keep decrypted message bytes in memory for display operations.
        let opened = thurn_mail::crypto::open_quiet(&raw);
        Some(opened.display.unwrap_or(raw))
    }

    pub(super) async fn confirm_attachment_access(&self, mut raw: Vec<u8>, parent: &gtk::Window, name: &str, action: &str) -> Option<Vec<u8>> {
        use thurn_mail::filters::AttachmentAccess;
        let mut confirmed = false;
        loop {
            match self.check_attachment_verdict(raw).await {
                Ok((bytes, access)) => {
                    if access == AttachmentAccess::Allowed || confirmed { return Some(bytes); }
                    if !dialogs::confirm_unscanned(parent, name, action).await { return None; }
                    // Check again for a detection or a scanner that came online during the prompt.
                    confirmed = true;
                    raw = bytes;
                }
                Err(e) => {
                    self.set_status(&format!("{e:#}"), true);
                    return None;
                }
            }
        }
    }

    pub(super) fn access_attachment(self: &Rc<Self>, parent: &gtk::Window, id: i64, index: usize, name: &str, on_server: bool, save: bool) {
        let Some(raw) = self.message_bytes(id, on_server) else { return };
        let (gui, parent, name) = (self.clone(), parent.clone(), name.to_owned());
        glib::spawn_future_local(async move {
            let result: anyhow::Result<()> = async {
                if save {
                    let dialog = gtk::FileDialog::builder().title("Save Attachment").initial_name(&name).modal(true).build();
                    dialog.set_initial_folder(Some(&gio::File::for_path(thurn_store::attachments::download_dir())));
                    let Ok(file) = dialog.save_future(Some(&parent)).await else { return Ok(()) };
                    let path = file.path().ok_or_else(|| anyhow::anyhow!("Choose a local destination for this file."))?;
                    let Some(raw) = gui.confirm_attachment_access(raw, &parent, &name, "Save").await else { return Ok(()) };
                    match thurn_store::attachments::save_as(&raw, index, &path)? {
                        Some(warning) => gui.set_status(warning, true),
                        None => gui.set_status(&format!("saved {}", path.display()), false),
                    }
                } else {
                    let Some(raw) = gui.confirm_attachment_access(raw, &parent, &name, "Open").await else { return Ok(()) };
                    let path = thurn_store::attachments::open(&raw, index, &gui.paths.tmp())?;
                    gui.set_status(&format!("opened {}", path.display()), false);
                }
                Ok(())
            }.await;
            if let Err(e) = result { gui.set_status(&format!("{e:#}"), true); }
        });
    }

    pub(super) fn drag_file(&self, id: i64, index: usize, on_server: bool, hash: String) -> Option<gdk::ContentProvider> {
        if on_server || (id >= 0 && self.cfg().filters.virus != thurn_app::config::ClamMode::Off &&
            self.store.is_partial(id).unwrap_or(true)) {
            if let Ok(Some(account)) = self.store.account_of(id) { self.engine.send(&account, Cmd::Complete(id)); }
            self.set_status("Downloading the attachment. Try again in a moment.", false);
            return None;
        }
        let file = self.files.borrow().get(&id).cloned();
        let paths = self.paths.clone();
        Some(lazy_drag::provider(self, move || {
            let store = Store::open_reader(&paths)?;
            let raw = match file {
                Some(raw) => raw,
                None => Arc::new(store.load_body(id)?.ok_or_else(|| anyhow::anyhow!("Message unavailable"))?),
            };
            let raw = thurn_mail::crypto::for_drag(&raw)?;
            anyhow::ensure!(store::digest(&raw) == hash, "Message changed. Reopen it before dragging.");
            let cfg = Config::load(&paths.config_file)?;
            use thurn_mail::filters::{attachment_access_with, AttachmentAccess};
            anyhow::ensure!(attachment_access_with(&cfg, &store, &raw, || false)? == AttachmentAccess::Allowed,
                            "Scan the message before dragging an attachment.");
            // Dragging never decrypts. Save As is the explicit path for decrypted files.
            Ok(vec![thurn_store::attachments::drag(&raw, index, &paths.tmp())?])
        }))
    }
}

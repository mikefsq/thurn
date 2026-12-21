use super::*;

pub(super) struct ListFeedback {
    root: gtk::Box,
    title: gtk::Label,
    detail: gtk::Label,
    clear: gtk::Button,
    retry: gtk::Button,
}

impl ListFeedback {
    pub(super) fn new(overlay: &gtk::Overlay) -> Self {
        let root = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(6)
            .halign(gtk::Align::Center).valign(gtk::Align::Center).visible(false).build();
        let label = || gtk::Label::builder().wrap(true).justify(gtk::Justification::Center)
            .max_width_chars(36).lines(2).ellipsize(gtk::pango::EllipsizeMode::End).build();
        let title = label();
        let detail = label();
        detail.add_css_class("dim");
        let clear = gtk::Button::with_label("Clear Filters");
        let retry = gtk::Button::with_label("Retry");
        root.append(&title);
        root.append(&detail);
        for button in [&clear, &retry] {
            button.set_halign(gtk::Align::Center);
            root.append(button);
        }
        overlay.add_overlay(&root);
        overlay.set_clip_overlay(&root, true);
        Self { root, title, detail, clear, retry }
    }

    pub(super) fn connect(&self, gui: &Rc<Gui>) {
        let weak = Rc::downgrade(gui);
        self.clear.connect_clicked(move |_| {
            let Some(g) = weak.upgrade() else { return };
            g.leave_saved_search();
            g.folder_state.restoring.set(true);
            g.search.set_text("");
            for (toggle, _) in &g.toggles { toggle.set_active(false); }
            g.folder_state.restoring.set(false);
            g.search.grab_focus();
            g.reload_rows();
        });
        let weak = Rc::downgrade(gui);
        self.retry.connect_clicked(move |_| {
            if let Some(g) = weak.upgrade() { g.reload_rows(); }
        });
    }

    fn show(&self, title: &str, detail: &str, clear: bool, retry: bool) {
        self.title.set_text(title);
        self.title.set_tooltip_text(Some(title));
        self.detail.set_text(detail);
        self.detail.set_visible(!detail.is_empty());
        self.clear.set_visible(clear);
        self.retry.set_visible(retry);
        self.root.set_visible(true);
    }

    pub(super) fn hide(&self) {
        self.root.set_visible(false);
    }
}

pub(super) struct RowState {
    pub(super) dirty: Cell<bool>,
    // Number of scheduled thread-cache retries and the next GTK deadline.
    pub(super) retry: Cell<Option<(usize, Instant)>>,
    pub(super) load: RefCell<Option<RowLoad>>,
    pub(super) context: RefCell<Option<(View, String)>>,
    pub(super) select_after_load: Cell<Option<i64>>,
    /// Last store change applied to the displayed list.
    pub(super) seq: Cell<i64>,
    pub(super) last_reload: Cell<Instant>,
    // Rows hidden before the server or Maildir confirms a move.
    pub(super) pending_removals: RefCell<Vec<i64>>,
    /// Ignore programmatic selection changes while refilling the list.
    pub(super) refilling: Cell<bool>,
    pub(super) opening_visible: Cell<bool>,
    pub(super) cache: RefCell<folder_cache::Cache>,
    pub(super) active: RefCell<Option<(FolderKey, Stamp)>>,
    pub(super) warm_queue: RefCell<folder_cache::Warmup>,
    pub(super) warm_load: Cell<bool>,
    pub(super) opening_cache: Arc<store::browse::OpeningCache>,
}

impl Default for RowState {
    fn default() -> Self {
        Self {
            dirty: Default::default(), retry: Default::default(),
            load: Default::default(), context: Default::default(),
            select_after_load: Default::default(), seq: Default::default(),
            last_reload: Cell::new(Instant::now()), pending_removals: Default::default(),
            refilling: Default::default(), opening_visible: Default::default(),
            cache: Default::default(), active: Default::default(),
            warm_queue: Default::default(), warm_load: Default::default(),
            opening_cache: Default::default(),
        }
    }
}

pub(super) struct RowLoad {
    pub(super) cancelled: Arc<AtomicBool>,
}

impl RowState {
    fn begin_load(&self) {
        self.retry.set(None);
        self.load.take();
    }

    pub(super) fn finish_load(&self, token: &Arc<AtomicBool>) -> bool {
        if !self.load.borrow().as_ref().is_some_and(|request| Arc::ptr_eq(&request.cancelled, token)) {
            return false;
        }
        self.load.take();
        if self.dirty.get() { crate::dispatch::wake(); }
        true
    }
}

#[test]
fn stale_load_keeps_current_request_and_changes() {
    let rows = RowState::default();
    let old = Arc::new(AtomicBool::new(false));
    rows.load.replace(Some(RowLoad { cancelled: old.clone() }));
    rows.begin_load();
    assert!(old.load(Ordering::Relaxed));
    rows.load.replace(Some(RowLoad { cancelled: Default::default() }));
    rows.dirty.set(true);
    assert!(!rows.finish_load(&old));
    assert!(rows.dirty.get() && rows.load.borrow().is_some());
}

impl Drop for RowLoad {
    fn drop(&mut self) { self.cancelled.store(true, Ordering::Relaxed); }
}

impl Gui {
    fn mailbox_label(&self) -> String {
        match self.view.get() {
            View::Unified(u) => u.label.to_owned(),
            View::Flagged(None) => "Flagged".into(),
            View::Flagged(Some(color)) => format!("Flagged · {}", color.name()),
            View::Vip(id) => self.folder_state.vips.borrow().iter().find(|v| v.id == id)
                .map(|v| v.address.clone()).unwrap_or_else(|| "VIP".into()),
            View::Folder(id) => self.list.mailboxes.borrow().get(&id).map(|m| m.name.clone()).unwrap_or_default(),
        }
    }

    pub(super) fn show_count(&self, n: usize) {
        let context = self.rows.context.borrow();
        let query = context.as_ref().map_or("", |(_, q)| q.as_str());
        let scoped = thurn_core::search::explicit_scope(query);
        let filtered = !self.search.text().trim().is_empty() || self.toggles.iter().any(|(t, _)| t.is_active());
        let label = if scoped { "Search results".to_owned() } else { self.mailbox_label() };
        let count = match n {
            0 if filtered => "No matches".to_owned(),
            0 => "Empty mailbox".to_owned(),
            1 => "1 message".to_owned(),
            _ => format!("{n} messages"),
        };
        self.count.set_text(&format!("{label} · {count}"));
        if n > 0 {
            self.feedback.hide();
        } else if !filtered {
            self.feedback.show(&format!("{label} is empty"), "", false, false);
        } else {
            let title = if scoped { "No matches in the selected search scope".to_owned() } else { format!("No matches in {label}") };
            let detail = if thurn_core::search::needs_body(query) { "Only downloaded content can be searched." } else { "" };
            self.feedback.show(&title, detail, true, false);
        }
    }

    pub(super) fn list_failed(&self, error: &anyhow::Error) {
        let q = self.query();
        let title = if q.is_empty() { "Couldn’t load messages" } else { "Search failed" };
        self.count.set_text(if self.rows.opening_visible.get() { "Full list unavailable" } else { title });
        if self.list.len() == 0 {
            let syntax = thurn_core::search::parse(&q).err();
            let detail = syntax.as_ref().map(ToString::to_string).unwrap_or_default();
            self.feedback.show(title, &detail, !q.is_empty(), syntax.is_none());
        }
        self.set_status(&format!("Message list: {error:#}"), true);
    }

    /// The query from the search box and the toggles.
    pub(super) fn query(&self) -> String {
        let mut q = self.cfg().resolve_search(self.search.text().trim());
        for (t, term) in &self.toggles {
            if t.is_active() {
                q.push(' ');
                q.push_str(term);
            }
        }
        if let View::Flagged(color) = self.view.get() {
            match color {
                None => q.insert_str(0, "is:flagged "),
                Some(c) => q.insert_str(0, &format!("flag:{} ", c.name())),
            }
        }
        if let View::Vip(id) = self.view.get() {
            q.insert_str(0, "is:vip ");
            if id != 0 {
                let vips = self.folder_state.vips.borrow();
                let address = vips.iter().find(|v| v.id == id).map_or("", |v| v.address.as_str());
                q.insert_str(0, &format!(r#"from-address:"{address}" "#));
            }
        }
        q.trim().to_string()
    }

    pub(super) fn update_mailbox_column(&self, everywhere: bool) {
        if let Some(c) = self.list.column("mailbox") {
            let on = self.mailbox_override.get().unwrap_or_else(|| {
                !self.column_enabled("account-color") && (everywhere || matches!(self.view.get(), View::Unified(_) | View::Vip(_) | View::Flagged(_)))
            });
            if let Some(a) = self.window.lookup_action("col-mailbox").and_downcast::<gio::SimpleAction>() {
                a.set_state(&on.to_variant());
            }
            if !self.layout.get().multiline { c.set_visible(on); }
        }
    }

    pub(super) fn reload_rows(&self) {
        self.load_rows(&[], None);
    }

    /// Omit pending moves and resolve explicit navigation on either load path.
    pub(super) fn load_rows(&self, hide: &[i64], target: Option<i64>) {
        self.rows.begin_load();
        if !self.rows.pending_removals.take().is_empty() {
            // Never cache a speculative view after leaving the folder.
            self.rows.active.take();
        }
        self.rows.pending_removals.borrow_mut().extend_from_slice(hide);
        let q = self.query();
        let context = (self.view.get(), q.clone());
        let switched = self.rows.context.borrow().as_ref() != Some(&context);
        if switched {
            self.rows.opening_visible.set(false);
            *self.rows.context.borrow_mut() = Some(context);
        }
        if switched || target.is_some() {
            self.rows.select_after_load.set(target);
        }
        let everywhere = thurn_core::search::explicit_scope(&q);
        self.update_mailbox_column(everywhere);
        let spec = self.folder_key(self.view_folders());
        let key = (q.is_empty() && hide.is_empty()).then(|| spec.clone());
        self.rows.dirty.set(false);
        if switched {
            let cached = key.as_ref().and_then(|k| self.rows.cache.borrow_mut().take(k));
            if let Some((previous, mut stamp)) = self.rows.active.take() {
                stamp.seq = self.rows.seq.get();
                self.rows.cache.borrow_mut().put(previous, self.list.save_view(), stamp);
            }
            self.rows.refilling.set(true);
            if let Some((view, mut stamp)) = cached {
                self.list.switch_view(Some(view), target.is_none());
                self.rows.seq.set(stamp.seq);
                let latest = self.store.change_seq().ok();
                let revision = self.store.folder_revision(&spec.folders).ok();
                let unchanged = revision == Some(stamp.revision);
                if unchanged && let Some(seq) = latest {
                    self.rows.seq.set(seq);
                }
                // Folder labels can change without a message log entry.
                let date_order = matches!(spec.sort, None | Some((thurn_core::store::browse::SortKey::Date, _)));
                if unchanged || (date_order && self.try_refresh_rows()) {
                    stamp.seq = self.rows.seq.get();
                    stamp.count = self.list.total();
                    if self.rows.retry.get().is_none() {
                        stamp.revision = revision.unwrap_or(stamp.revision);
                    }
                    self.show_count(stamp.count);
                    self.list_spinner.stop();
                    self.rows.last_reload.set(Instant::now());
                    *self.rows.active.borrow_mut() = Some((spec, stamp));
                    if let Some(id) = self.rows.select_after_load.take() {
                        self.list.go_to(id);
                    }
                    self.rows.refilling.set(false);
                    self.show_selected(false);
                    self.warm_next();
                    return;
                }
            }
            self.list.switch_view(None, false);
            self.rows.refilling.set(false);
            self.show_selected(false);
        }
        let loading = if q.is_empty() { "Loading messages…" } else { "Searching…" };
        self.count.set_text(loading);
        if self.list.len() > 0 {
            self.feedback.hide();
        } else if switched || !self.feedback.root.get_visible() || self.feedback.retry.get_visible() {
            self.feedback.show(loading, "", false, false);
        }
        self.list_spinner.start();
        *self.rows.load.borrow_mut() = Some(self.start_load(spec, key, q, everywhere, hide.to_vec(), switched));
    }

    pub(super) fn whole_list_ready(&self) -> bool {
        if self.rows.opening_visible.get() {
            self.set_status("This command needs the full message list.", false);
            return false;
        }
        true
    }

    pub(super) fn row_refresh_due(&self) -> Instant {
        self.rows.retry.get().map_or_else(|| self.rows.last_reload.get() + Duration::from_millis(700), |(_, due)| due)
    }

    /// Apply changes since the last list refresh. Rebuild when the current view cannot incorporate
    /// them in place.
    pub(crate) fn refresh_rows(&self) {
        if self.rows.load.borrow().is_some() { self.rows.dirty.set(true); return; }
        if self.rows.retry.get().is_some_and(|(_, due)| Instant::now() < due) { return; }
        self.rows.refilling.set(true);
        let top = self.list.near_top();
        let ok = self.query().is_empty() && self.try_refresh_rows();
        self.list.show_arrivals(top);
        self.rows.refilling.set(false);
        if !ok {
            self.reload_rows();
        } else if self.rows.retry.get().is_none() {
            self.show_selected(false);
        }
    }

    /// Replay changes on both active and recently parked models. The caller
    /// suppresses selection callbacks until all positions are consistent.
    pub(super) fn try_refresh_rows(&self) -> bool {
        let retries = self.rows.retry.take().map_or(0, |(n, _)| n);
        let pending = self.rows.pending_removals.take();
        if !pending.is_empty() {
            // An offline or rejected move need not write a change-log entry.
            let folders = self.view_folders();
            if pending.iter().any(|id| match self.store.folder_of(*id) {
                Ok(Some(folder)) => folders.contains(&folder),
                Ok(None) => false,
                Err(_) => true,
            }) && !self.list.unhide(&pending) {
                return false;
            }
        }
        if self.list.is_paged() {
            match self.list.refresh_paged(self.rows.seq.get()) {
                Ok(Some(seq)) => {
                    self.show_count(self.list.total());
                    self.rows.seq.set(seq);
                    self.rows.dirty.set(false);
                    self.rows.last_reload.set(Instant::now());
                    return true;
                }
                Ok(None) => {}
                Err(error) => {
                    if self.list.uses_shared_order()
                        && let Some(delay) = store::browse::thread_patch_retry(&error, retries)
                    {
                        // The failed transaction has rolled back. Keep the old
                        // model and sequence until the next successful refresh.
                        let due = Instant::now() + delay;
                        self.rows.retry.set(Some((retries + 1, due)));
                        self.rows.dirty.set(true);
                        self.wake_at(due);
                        return true;
                    }
                    log::warn!("Refreshing message pages: {error:#}");
                }
            }
            return false;
        }
        let t0 = Instant::now();
        let Ok(Some((seq, ids))) = self.store.changes_since(self.rows.seq.get(), 500) else { return false };
        self.rows.dirty.set(false);
        self.rows.last_reload.set(Instant::now());
        if ids.is_empty() {
            self.rows.seq.set(seq);
            return true;
        }
        // In-place updates locate each changed id in the displayed model. A
        // large burst is cheaper to rebuild off-thread than to scan it per id.
        if ids.len().saturating_mul(self.list.len() as usize) > 2_000_000 {
            return false;
        }
        let folders: HashSet<i64> = self.view_folders().into_iter().collect();
        let (mut rows, mut gone) = (vec![], vec![]);
        for id in ids {
            match self.store.row(id) {
                Ok(Some(r)) if folders.contains(&r.folder_id) => rows.push(r),
                Ok(_) => gone.push(id),
                Err(_) => return false,
            }
        }
        let n = (rows.len(), gone.len());
        let keep = self.list.selection_ids(false).unwrap_or_default();
        let ok = self.list.apply(rows, &gone, self.threaded.get());
        if ok {
            let now = self.list.selection_ids(false).unwrap_or_default();
            if now != keep {
                let still: Vec<i64> = keep.iter().copied().filter(|id| !gone.contains(id)).collect();
                self.list.select_ids(&still);
            }
        }
        if !ok {
            return false;
        }
        self.rows.seq.set(seq);
        self.show_count(self.list.total());
        log::debug!("refresh: {} changed, {} gone, in {:?}", n.0, n.1, t0.elapsed());
        true
    }
}

#[test]
#[ignore = "requires isolated GTK"]
fn search_feedback_tracks_the_active_mailbox() -> anyhow::Result<()> {
    use live::tests::{test_mailboxes, wait};
    let (_app, g, db, first, _) = test_mailboxes()?;
    let f = &g.feedback;
    wait(|| g.list.total() == 400 && g.rows.load.borrow().is_none());
    assert!(!f.root.get_visible());
    g.search.set_text("subject:nonexistent");
    g.toggles[0].0.set_active(true);
    assert_eq!(f.title.text(), "Searching…");
    wait(|| f.clear.is_mapped() && f.clear.width() > 0);
    assert_eq!(f.title.text(), "No matches in All Inboxes");
    assert!(g.folders.select_folder(first));
    wait(|| f.title.text() == "No matches in first");
    f.clear.emit_clicked();
    wait(|| g.list.total() == 200 && !f.root.get_visible());
    assert_eq!(g.view.get(), View::Folder(first));
    assert!(g.query().is_empty());
    g.search.set_text("is:invalid");
    wait(|| f.root.is_mapped() && f.title.text() == "Search failed");
    assert!(f.clear.get_visible() && f.detail.text().contains("invalid"));
    f.clear.emit_clicked();
    wait(|| g.list.total() == 200);
    let empty = db.upsert_folder("first", "Empty", None, None, true)?;
    g.reload_folders();
    wait(|| g.list.mailboxes.borrow().contains_key(&empty));
    assert!(g.folders.select_folder(empty));
    wait(|| f.title.text() == "first/Empty is empty" && f.root.is_mapped());
    assert!(!f.clear.get_visible() && !f.retry.get_visible());
    g.list_failed(&anyhow::anyhow!("read error"));
    assert!(f.retry.get_visible());
    f.retry.emit_clicked();
    wait(|| !f.retry.get_visible() && f.title.text() == "first/Empty is empty");
    Ok(())
}

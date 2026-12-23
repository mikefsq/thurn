use super::*;

impl Gui {
    /// Toggle the selected tag as a group. Clear it only when all selected messages already carry
    /// it.
    pub(crate) fn toggle_tag(&self, n: Option<usize>) {
        if self.large_selection() {
            self.bulk_selected(bulk::Change::Tag(n), false);
            return;
        }
        let rows = self.list.selected_all();
        if rows.is_empty() {
            return;
        }
        let tags = self.cfg().tags();
        let has = |r: &Row, k: &str| r.keywords.split_whitespace().any(|x| x == k);
        let changes: Vec<(String, bool)> = match n {
            Some(i) => {
                let Some(t) = tags.get(i) else { return };
                let k = t.keyword();
                let on = !rows.iter().all(|r| has(r, &k));
                vec![(k, on)]
            }
            None => tags.iter().map(|t| (t.keyword(), false)).collect(),
        };
        self.apply_tags(rows, &changes);
    }
}

impl Gui {
    pub(super) fn act(&self, target: thurn_core::actions::Target) {
        if self.large_selection() {
            self.bulk_selected(bulk::Change::Move(target), false);
        } else {
            self.act_rows(self.list.selected_all(), target);
        }
    }

    pub(super) fn drop_on_folder(self: &Rc<Self>, folder: i64, ids: Vec<i64>, moving: bool) {
        let Some(f) = self.folder_state.list.borrow().iter().find(|f| f.id == folder && f.selectable).cloned() else { return };
        self.transfer_to(ids, f, moving);
    }

    pub(super) fn hide_moving(&self, ids: &[i64]) {
        // Training can finish after a folder switch or a new selection.
        // The move and Undo belong to the original rows, focus belongs to the user.
        if !ids.iter().any(|&id| self.list.contains_id(id)) { return; }
        let gone: HashSet<_> = ids.iter().copied().collect();
        let moving_selection = self.list.selected().is_some_and(|r| gone.contains(&r.id));
        let next = if moving_selection {
            self.list.neighbor_after_removal(&gone).into_iter().collect()
        } else {
            self.list.selection_ids(false).unwrap_or_default().into_iter().filter(|id| !gone.contains(id)).collect::<Vec<_>>()
        };
        // When the last row goes away, GTK would move focus into the preview while
        // disposing the old row. Give focus to the folder pane while both still exist.
        if next.is_empty() && self.focus_in_list() {
            self.folders.view.grab_focus();
        }
        // Remove rows immediately while the background move proceeds.
        self.rows.refilling.set(true);
        let ok = self.list.apply(vec![], ids, self.threaded.get());
        self.rows.refilling.set(false);
        if ok && self.rows.load.borrow().is_none() {
            self.rows.pending_removals.borrow_mut().extend_from_slice(ids);
            self.show_count(self.list.total());
        } else {
            self.load_rows(ids, None);
        }
        if moving_selection || self.list.selection_ids(false).ok().as_ref() != Some(&next) { self.list.select_ids(&next); }
        self.set_status(&format!("working on {} message{}…", ids.len(), if ids.len() == 1 { "" } else { "s" }), false);
    }

    /// Provide local message IDs for internal drops and .eml files for external drops.
    pub(super) fn drag_content(&self, pos: u32) -> Option<gdk::ContentProvider> {
        if !self.list.selection.is_selected(pos) { self.list.selection.select_item(pos, true); }
        let selected = self.selected_ids(false);
        if selected.is_empty() { return None; }
        let ids: Vec<String> = selected.iter().map(i64::to_string).collect();
        let text = gdk::ContentProvider::for_value(&format!("{}{}", folders::DRAG_PREFIX, ids.join(",")).to_value());
        let paths = self.paths.clone();
        let files = lazy_drag::provider(self, move || {
            thurn_app::export::for_drag(&paths, &selected)
        });
        Some(gdk::ContentProvider::new_union(&[text, files]))
    }

    /// Mute / unmute the selected message's thread (new replies arrive read).
    pub(super) fn toggle_mute(&self) {
        if self.threaded.get() && !self.whole_list_ready() { return; }
        let Some(row) = self.list.selected() else { return };
        let thread = if self.threaded.get() { self.list.thread_of(row.id) } else { vec![row.clone()] };
        self.app.toggle_mute(&row, thread);
    }

    /// Block / unblock the selected message's sender (new mail goes to Spam).
    pub(super) fn toggle_block(self: &Rc<Self>) {
        let Some(row) = self.list.selected() else { return };
        let Some(addr) = self.unblock_sender(row.id) else { return };
        let ask = gtk::AlertDialog::builder()
            .message(format!("Block {addr}?"))
            .detail("New mail from this address goes to the Spam folder, and the spam filter learns from it. Unblock it the same way.")
            .buttons(["Cancel", "Block", "Block and Move This to Spam"])
            .cancel_button(0)
            .default_button(1)
            .build();
        let g = Rc::downgrade(self);
        ask.choose(Some(&self.window), gio::Cancellable::NONE, move |res| {
            let Some(g) = g.upgrade() else { return };
            if !matches!(res, Ok(1 | 2)) {
                return;
            }
            g.block_sender(row, &addr, res == Ok(2));
        });
    }

    /// Read / flag on all selected messages: set if any lacks it, else clear.
    pub(super) fn toggle_flag(&self, flag: u8) {
        if self.large_selection() {
            self.bulk_selected(bulk::Change::Flag(flag, None), false);
            return;
        }
        let rows = self.list.selected_all();
        let on = rows.iter().any(|r| r.flags & flag == 0);
        self.set_flags(rows, flag, on);
    }

    pub(super) fn view_in_browser(&self) {
        let Some(row) = self.list.selected() else { return };
        self.view_row_in_browser(&row);
    }
}

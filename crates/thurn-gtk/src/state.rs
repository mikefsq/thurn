use super::*;
pub(super) use thurn_app::ui_state::{OPTIONAL_COLUMNS, UiState};

pub(super) fn load_state(path: &std::path::Path) -> UiState {
    #[allow(unused_mut)]
    let mut state = UiState::load(path);
    #[cfg(target_os = "macos")]
    if state.interface_points.is_none() { state.interface_points = state.legacy_text_percent.and_then(macos::legacy_points); }
    state
}

impl Gui {
    pub(super) fn save_state(&self) {
        let mut hidden = Vec::new();
        let mut extra = Vec::new();
        for &(key, _) in menus::COLUMNS {
            let visible = self.column_enabled(key);
            if key == "mailbox" {
                match self.mailbox_override.get() {
                    Some(true) => extra.push(key.to_owned()),
                    Some(false) => hidden.push(key.to_owned()),
                    None => {}
                }
            } else if OPTIONAL_COLUMNS.contains(&key) {
                if visible { extra.push(key.to_owned()); }
            } else if !visible {
                hidden.push(key.to_owned());
            }
        }
        let cols = self.list.view.columns();
        let order = (0..cols.n_items())
            .filter_map(|i| cols.item(i).and_downcast::<gtk::ColumnViewColumn>())
            .filter_map(|c| self.list.columns.iter().find(|(_, x)| *x == c).map(|(k, _)| k.to_string()))
            .collect();
        let mut st = UiState {
            collapsed: self.collapsed_folders(),
            threads: self.threaded.get(),
            compose_headers: self.compose_headers.borrow().clone(),
            hidden,
            extra,
            order,
            zoom: self.zoom.get(),
            interface_points: self.interface_points.get(),
            #[cfg(target_os = "macos")]
            hide_menu_bar: !self.menubar.get_visible(),
            account_order: self.folders.account_order.borrow().clone(),
            excluded_accounts: self.folder_state.excluded.borrow().clone(),
            ..Default::default()
        };
        for (k, c) in &self.list.columns {
            st.widths.push((k.to_string(), self.list.preferred_width(k, c)));
        }
        if let Some(sorter) = self.list.view.sorter().and_downcast::<gtk::ColumnViewSorter>()
            && let Some(col) = sorter.primary_sort_column()
            && let Some((k, _)) = self.list.columns.iter().find(|(_, c)| *c == col)
        {
            st.sort = Some((k.to_string(), sorter.primary_sort_order() == gtk::SortType::Ascending));
        }
        st.layout = self.current_layout();
        st.size = Some((self.window.width(), self.window.height()));
        if let View::Folder(id) = self.view.get()
            && let Some(f) = self.folder_state.list.borrow().iter().find(|f| f.id == id)
        {
            st.view = Some((f.account.clone(), f.name.clone()));
        } else if let View::Unified(u) = self.view.get() && u != INBOX {
            st.unified = Some(u);
        } else if let View::Vip(id) = self.view.get() {
            st.vip = Some(id);
        } else if let View::Flagged(color) = self.view.get() {
            st.flagged = Some(color);
        }
        st.save(&self.state_path);
    }
}

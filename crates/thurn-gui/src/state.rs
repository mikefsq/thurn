use super::*;

/// Window layout and view settings, remembered in gui-state.
#[derive(Default)]
pub(super) struct UiState {
    pub(super) compose_headers: Vec<String>,
    pub(super) widths: Vec<(String, i32)>,
    pub(super) sort: Option<(String, bool)>,
    pub(super) layout: layout::Layout,
    pub(super) size: Option<(i32, i32)>,
    pub(super) collapsed: HashSet<Vec<String>>,
    pub(super) view: Option<(String, String)>,
    pub(super) unified: Option<Unified>,
    pub(super) vip: Option<i64>,
    pub(super) flagged: Option<Option<store::FlagColor>>,
    pub(super) threads: bool,
    pub(super) hidden: Vec<String>,
    /// Message text size (1.0 = as the theme has it).
    pub(super) zoom: f64,
    pub(super) interface_points: Option<i32>,
    #[cfg(target_os = "macos")]
    pub(super) hide_menu_bar: bool,
    pub(super) account_order: Vec<String>,
    pub(super) excluded_accounts: HashSet<String>,
    /// Optional columns switched on (Recipients, Size, Tags, Account, Account Color).
    pub(super) extra: Vec<String>,
    pub(super) order: Vec<String>,
}

pub(super) const OPTIONAL_COLUMNS: [&str; 5] = ["to", "size", "tags", "account", "account-color"];

impl UiState {
    pub(super) fn load(path: &std::path::Path) -> Self {
        let mut s = UiState { threads: true, zoom: 1.0, ..Default::default() };
        s.collapsed.insert(Vec::new());
        s.collapsed.insert(flagged::key(None));
        let Ok(text) = std::fs::read_to_string(path) else { return s };
        let mut layout_version = 1;
        for line in text.lines() {
            let Some((k, v)) = line.split_once(" = ") else { continue };
            match k {
                k if k.starts_with("width.") => {
                    if let Ok(w) = v.parse() {
                        s.widths.push((k[6..].to_string(), w));
                    }
                }
                "sort" => s.sort = v.split_once(' ').map(|(c, d)| (c.to_string(), d == "asc")),
                "pane.folders" => s.layout.folder_width = v.parse().ok(),
                "pane.preview" => s.layout.height = v.parse().ok(),
                "pane.width" => s.layout.width = v.parse().ok(),
                "pane.reading" => s.layout.pane = layout::Pane::parse(v).unwrap_or_default(),
                "pane.lines" => s.layout.preview_lines = v.parse().ok().filter(|n| *n <= 5).unwrap_or_default(),
                "pane.list" => s.layout.multiline = v == "multiline",
                "pane.hide_folders" => s.layout.folders_hidden = v == "true",
                "size" => s.size = v.split_once('x').and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?))),
                "collapsed" => {
                    s.collapsed.insert(v.split('\u{1f}').map(str::to_string).collect());
                }
                "view" => s.view = v.split_once('\u{1f}').map(|(a, n)| (a.to_string(), n.to_string())),
                "threads" => s.threads = v == "on",
                "hidden" => s.hidden = v.split(',').filter(|c| !c.is_empty()).map(str::to_string).collect(),
                "zoom" => s.zoom = v.parse::<f64>().ok().filter(|z| (0.5..=3.0).contains(z)).unwrap_or(1.0),
                #[cfg(target_os = "macos")]
                "interface_text_size" | "list_text_size" => s.interface_points = macos::legacy_points(v),
                "interface_points" => s.interface_points = v.parse().ok().filter(|n| (theme::MIN_PT..=theme::MAX_PT).contains(n)),
                #[cfg(target_os = "macos")]
                "hide_menu_bar" => s.hide_menu_bar = v == "true",
                "sidebar_account" => s.account_order.push(v.to_owned()),
                "unified.expanded" if v == "true" => { s.collapsed.remove(&Vec::new()); }
                "unified.view" => s.unified = Unified::child(v),
                "flagged.expanded" if v == "true" => { s.collapsed.remove(&flagged::key(None)); }
                "flagged.view" if v == "all" => s.flagged = Some(None),
                "flagged.view" => s.flagged = store::FlagColor::named(v).map(Some),
                "vip.view" => s.vip = v.parse().ok(),
                "unified.exclude" => { s.excluded_accounts.insert(v.to_owned()); }
                "compose.headers" => s.compose_headers = v.split(',').filter(|c| !c.is_empty()).map(str::to_owned).collect(),
                "columns" => s.extra = v.split(',').filter(|c| !c.is_empty()).map(str::to_string).collect(),
                "column_layout" => layout_version = v.parse::<u32>().unwrap_or(1),
                "order" => s.order = v.split(',').filter(|c| !c.is_empty()).map(str::to_string).collect(),
                _ => {}
            }
        }
        // Migrate the old three-slot column once. Keep later manual rearrangements.
        if layout_version < 2 {
            s.widths.retain(|(key, _)| key != "status");
            if !s.order.is_empty() {
                s.order.retain(|key| key != "status" && key != "attach");
                s.order.insert(0, "status".into());
                s.order.push("attach".into());
            }
        }
        // Bookend the saved layout without moving any user-arranged columns.
        if layout_version < 3 && !s.order.is_empty() {
            s.order.retain(|key| key != "flag" && key != "priority");
            s.order.insert(0, "flag".into());
            s.order.push("priority".into());
        }
        s
    }

    pub(super) fn save(&self, path: &std::path::Path) {
        let mut t = String::from("column_layout = 3\n");
        for (k, w) in &self.widths {
            t.push_str(&format!("width.{k} = {w}\n"));
        }
        if let Some((c, asc)) = &self.sort {
            t.push_str(&format!("sort = {c} {}\n", if *asc { "asc" } else { "desc" }));
        }
        t.push_str(&format!("pane.reading = {}\npane.list = {}\npane.hide_folders = {}\n",
            self.layout.pane.name(), if self.layout.multiline { "multiline" } else { "columns" }, self.layout.folders_hidden));
        t.push_str(&format!("pane.lines = {}\n", self.layout.preview_lines));
        if let Some(p) = self.layout.width {
            t.push_str(&format!("pane.width = {p}\n"));
        }
        if let Some(p) = self.layout.folder_width {
            t.push_str(&format!("pane.folders = {p}\n"));
        }
        if let Some(p) = self.layout.height {
            t.push_str(&format!("pane.preview = {p}\n"));
        }
        if let Some((w, h)) = self.size {
            t.push_str(&format!("size = {w}x{h}\n"));
        }
        if !self.collapsed.contains(&Vec::new()) {
            t.push_str("unified.expanded = true\n");
        }
        if !self.collapsed.contains(&flagged::key(None)) {
            t.push_str("flagged.expanded = true\n");
        }
        if let Some(color) = self.flagged {
            t.push_str(&format!("flagged.view = {}\n", color.map_or("all", store::FlagColor::name)));
        }
        if let Some(id) = self.vip { t.push_str(&format!("vip.view = {id}\n")); }
        if let Some(u) = self.unified {
            t.push_str(&format!("unified.view = {}\n", u.role));
        }
        let mut c: Vec<String> = self.collapsed.iter().filter(|k| !k.is_empty()).map(|k| k.join("\u{1f}")).collect();
        c.sort();
        for k in c {
            t.push_str(&format!("collapsed = {k}\n"));
        }
        if let Some((a, n)) = &self.view {
            t.push_str(&format!("view = {a}\u{1f}{n}\n"));
        }
        t.push_str(&format!("threads = {}\n", if self.threads { "on" } else { "off" }));
        t.push_str(&format!("hidden = {}\n", self.hidden.join(",")));
        t.push_str(&format!("zoom = {:.2}\n", self.zoom));
        if let Some(points) = self.interface_points {
            t.push_str(&format!("interface_points = {points}\n"));
        }
        #[cfg(target_os = "macos")]
        t.push_str(&format!("hide_menu_bar = {}\n", self.hide_menu_bar));
        for name in &self.account_order {
            t.push_str(&format!("sidebar_account = {name}\n"));
        }
        let mut excluded: Vec<_> = self.excluded_accounts.iter().collect();
        excluded.sort_unstable();
        for key in excluded {
            t.push_str(&format!("unified.exclude = {key}\n"));
        }
        t.push_str(&format!("compose.headers = {}\n", self.compose_headers.join(",")));
        t.push_str(&format!("columns = {}\n", self.extra.join(",")));
        if !self.order.is_empty() {
            t.push_str(&format!("order = {}\n", self.order.join(",")));
        }
        if thurn_core::save_ui_state(path, &t).is_err() {
            log::warn!(path:% = path.display(); "Cannot save UI state");
        }
    }
}

#[test]
pub(super) fn migrate_message_columns_once() -> std::io::Result<()> {
    let path = std::env::temp_dir().join(format!("thurn-columns-{}", glib::uuid_string_random()));
    std::fs::write(&path, "order = attach,from,status,subject,date\nwidth.status = 76\nwidth.from = 170\nhidden = attach\n")?;
    let mut state = UiState::load(&path);
    assert_eq!(state.order, ["flag", "status", "from", "subject", "date", "attach", "priority"]);
    assert_eq!(state.widths, [("from".into(), 170)]);
    assert_eq!(state.hidden, ["attach"]);
    assert!(!state.layout.multiline && !state.layout.folders_hidden);
    assert_eq!(state.layout.pane, layout::Pane::Bottom);
    state.order.swap(0, 6);
    state.widths.push(("status".into(), 42));
    state.save(&path);
    let saved = UiState::load(&path);
    std::fs::remove_file(path)?;
    assert_eq!(saved.order, state.order);
    assert_eq!(saved.widths, state.widths);
    Ok(())
}

#[test]
pub(super) fn desktop_layout_round_trips_independently_of_reader_zoom() -> std::io::Result<()> {
    let path = std::env::temp_dir().join(format!("thurn-layout-{}", glib::uuid_string_random()));
    let mut state = UiState::load(&path);
    assert_eq!(state.interface_points, None);
    state.account_order = vec!["Personal".into(), "Work, Studio".into()];
    state.vip = Some(17);
    state.interface_points = Some(14);
    state.zoom = 1.25;
    state.layout.pane = layout::Pane::Right;
    state.layout.multiline = true;
    state.layout.preview_lines = 4;
    state.layout.height = Some(340);
    state.layout.width = Some(393);
    state.layout.folders_hidden = true;
    state.save(&path);
    let saved = UiState::load(&path);
    std::fs::remove_file(path)?;
    assert_eq!(saved.account_order, state.account_order);
    assert_eq!(saved.vip, Some(17));
    assert_eq!(saved.interface_points, Some(14));
    assert_eq!(saved.zoom, 1.25);
    assert_eq!(saved.layout.pane, layout::Pane::Right);
    assert_eq!(saved.layout.preview_lines, 4);
    assert!(saved.layout.multiline && saved.layout.folders_hidden);
    assert_eq!((saved.layout.width, saved.layout.height), (Some(393), Some(340)));
    Ok(())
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

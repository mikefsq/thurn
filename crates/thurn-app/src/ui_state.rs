//! Window layout and view settings, remembered in gui-state.
use crate::{mailbox::{flagged, unified::Unified}, store};
use std::collections::HashSet;

pub const MIN_PT: i32 = 9;
pub const MAX_PT: i32 = 24;

/// Bundled application icon set. Unknown saved values fall back to Phosphor Duotone.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub enum IconSet {
    Adwaita,
    Breeze,
    Phosphor,
    Lucide,
    Tabler,
    Fluent,
    #[default]
    PhosphorDuotone,
    FluentColor,

}

impl IconSet {
    fn parse(value: &str) -> Self {
        match value { "adwaita" => Self::Adwaita, "breeze" => Self::Breeze, "phosphor" => Self::Phosphor, "lucide" => Self::Lucide, "tabler" => Self::Tabler, "fluent" => Self::Fluent, "phosphor-duotone" => Self::PhosphorDuotone, "fluent-color" => Self::FluentColor, _ => Self::default() }
    }

    fn name(self) -> &'static str {
        match self { Self::Adwaita => "adwaita", Self::Breeze => "breeze", Self::Phosphor => "phosphor", Self::Lucide => "lucide", Self::Tabler => "tabler", Self::Fluent => "fluent", Self::PhosphorDuotone => "phosphor-duotone", Self::FluentColor => "fluent-color" }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub enum Pane {
    #[default]
    Bottom,
    Right,
    Hidden,
}

impl Pane {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "bottom" => Some(Self::Bottom),
            "right" => Some(Self::Right),
            "hidden" => Some(Self::Hidden),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Bottom => "bottom",
            Self::Right => "right",
            Self::Hidden => "hidden",
        }
    }
}

#[derive(Clone, Copy, Default)]
pub struct Layout {
    pub pane: Pane,
    pub multiline: bool,
    pub preview_lines: u32,
    pub folders_hidden: bool,
    pub folder_width: Option<i32>,
    pub width: Option<i32>,
    pub height: Option<i32>,
}

#[derive(Default)]
pub struct UiState {
    pub compose_headers: Vec<String>,
    pub widths: Vec<(String, i32)>,
    pub sort: Option<(String, bool)>,
    pub layout: Layout,
    pub size: Option<(i32, i32)>,
    pub collapsed: HashSet<Vec<String>>,
    pub view: Option<(String, String)>,
    pub unified: Option<Unified>,
    pub vip: Option<i64>,
    pub flagged: Option<Option<store::FlagColor>>,
    pub threads: bool,
    pub hidden: Vec<String>,
    /// Message text size (1.0 = as the theme has it).
    pub zoom: f64,
    pub interface_points: Option<i32>,
    pub icon_set: IconSet,
    #[cfg(target_os = "macos")]
    pub hide_menu_bar: bool,
    pub account_order: Vec<String>,
    pub excluded_accounts: HashSet<String>,
    /// Optional columns switched on (Recipients, Size, Tags, Account, Account Color).
    pub extra: Vec<String>,
    pub order: Vec<String>,
}

/// Mail settings that can follow a user without copying window layout, account
/// identifiers, selected folders or database row IDs.
#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MailPreferences {
    pub threads: bool,
    pub compose_headers: Vec<String>,
}

impl UiState {
    pub fn mail_preferences(&self) -> MailPreferences {
        MailPreferences { threads: self.threads, compose_headers: self.compose_headers.clone() }
    }

    pub fn apply_mail_preferences(&mut self, prefs: MailPreferences) {
        self.threads = prefs.threads;
        self.compose_headers = prefs.compose_headers;
    }
}

pub(crate) const MAIL: &str = "mail.preferences.v1";

impl crate::App {
    /// Migrate the first mail client's legacy values once. A layout-only save must
    /// never restore preferences changed by another device since the window opened.
    pub fn load_mail_preferences(&self, state: &mut UiState) -> anyhow::Result<()> {
        if !self.services.mail { return Ok(()); }
        if let Some(text) = self.store.state("", MAIL)? {
            state.apply_mail_preferences(serde_json::from_str(&text)?);
        } else {
            self.store.set_state("", MAIL, Some(&serde_json::to_string(&state.mail_preferences())?))?;
        }
        self.threaded.set(state.threads);
        self.mail_snapshot.replace(Some(state.mail_preferences()));
        Ok(())
    }

    pub fn save_window(&self, state: &UiState, path: &std::path::Path) {
        if self.services.mail {
            let prefs = state.mail_preferences();
            let mut snapshot = self.mail_snapshot.borrow_mut();
            if let Some(previous) = snapshot.as_ref() && previous != &prefs {
                let saved = self.store.transaction(|db| {
                    let mut current: MailPreferences = serde_json::from_str(&db.state("", MAIL)?
                        .ok_or_else(|| anyhow::anyhow!("Missing mail preferences"))?)?;
                    if prefs.threads != previous.threads { current.threads = prefs.threads; }
                    if prefs.compose_headers != previous.compose_headers { current.compose_headers.clone_from(&prefs.compose_headers); }
                    db.set_state("", MAIL, Some(&serde_json::to_string(&current)?))
                });
                if saved.is_ok() { *snapshot = Some(prefs); }
                else { log::warn!("Could not save mail preferences"); }
            }
        }
        state.write(path, false);
    }
}

pub const OPTIONAL_COLUMNS: [&str; 5] = ["to", "size", "tags", "account", "account-color"];

impl UiState {
    pub fn load(path: &std::path::Path) -> Self {
        let mut s = UiState { threads: true, zoom: 1.0, ..Default::default() };
        s.collapsed.insert(Vec::new());
        s.collapsed.insert(flagged::key(None));
        let Ok(text) = std::fs::read_to_string(path) else { return s };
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
                "pane.reading" => s.layout.pane = Pane::parse(v).unwrap_or_default(),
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
                "icon_set" => s.icon_set = IconSet::parse(v),
                "interface_points" => s.interface_points = v.parse().ok().filter(|n| (MIN_PT..=MAX_PT).contains(n)),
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
                "order" => s.order = v.split(',').filter(|c| !c.is_empty()).map(str::to_string).collect(),
                _ => {}
            }
        }
        s
    }

    pub fn save(&self, path: &std::path::Path) { self.write(path, true); }

    fn write(&self, path: &std::path::Path, include_mail: bool) {
        let mut t = String::new();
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
        if include_mail { t.push_str(&format!("threads = {}\n", if self.threads { "on" } else { "off" })); }
        t.push_str(&format!("hidden = {}\n", self.hidden.join(",")));
        t.push_str(&format!("zoom = {:.2}\n", self.zoom));
        t.push_str(&format!("icon_set = {}\n", self.icon_set.name()));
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
        if include_mail { t.push_str(&format!("compose.headers = {}\n", self.compose_headers.join(","))); }
        t.push_str(&format!("columns = {}\n", self.extra.join(",")));
        if !self.order.is_empty() {
            t.push_str(&format!("order = {}\n", self.order.join(",")));
        }
        if crate::save_ui_state(path, &t).is_err() {
            log::warn!("Cannot save UI state");
        }
    }
}

#[test]
fn message_columns_preserve_saved_order_and_widths() -> std::io::Result<()> {
    let path = std::env::temp_dir().join(format!("thurn-columns-{}", uuid::Uuid::new_v4()));
    std::fs::write(&path, "order = attach,from,status,subject,date\nwidth.status = 76\nwidth.from = 170\nhidden = attach\n")?;
    let mut state = UiState::load(&path);
    assert_eq!(state.order, ["attach", "from", "status", "subject", "date"]);
    assert_eq!(state.widths, [("status".into(), 76), ("from".into(), 170)]);
    assert_eq!(state.hidden, ["attach"]);
    assert!(!state.layout.multiline && !state.layout.folders_hidden);
    assert_eq!(state.layout.pane, Pane::Bottom);
    state.order.swap(0, 4);
    state.widths[0].1 = 42;
    state.save(&path);
    let saved = UiState::load(&path);
    std::fs::remove_file(path)?;
    assert_eq!(saved.order, state.order);
    assert_eq!(saved.widths, state.widths);
    Ok(())
}

#[test]
fn desktop_layout_round_trips_independently_of_reader_zoom() -> std::io::Result<()> {
    let path = std::env::temp_dir().join(format!("thurn-layout-{}", uuid::Uuid::new_v4()));
    let mut state = UiState::load(&path);
    assert_eq!(state.interface_points, None);
    state.account_order = vec!["Personal".into(), "Work, Studio".into()];
    state.vip = Some(17);
    state.interface_points = Some(14);
    state.zoom = 1.25;
    state.layout.pane = Pane::Right;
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
    assert_eq!(saved.layout.pane, Pane::Right);
    assert_eq!(saved.layout.preview_lines, 4);
    assert!(saved.layout.multiline && saved.layout.folders_hidden);
    assert_eq!((saved.layout.width, saved.layout.height), (Some(393), Some(340)));
    Ok(())
}

#[test]
fn icon_set_round_trips_and_unknown_values_use_default() -> std::io::Result<()> {
    let path = std::env::temp_dir().join(format!("thurn-icons-{}", uuid::Uuid::new_v4()));
    assert_eq!(UiState::load(&path).icon_set, IconSet::PhosphorDuotone);
    for icons in [IconSet::Breeze, IconSet::Phosphor, IconSet::Lucide, IconSet::Tabler, IconSet::Fluent, IconSet::PhosphorDuotone, IconSet::FluentColor, IconSet::Adwaita] {
        let state = UiState { icon_set: icons, ..UiState::default() };
        state.save(&path);
        assert_eq!(UiState::load(&path).icon_set, icons);
    }
    std::fs::write(&path, "icon_set = future-icons\n")?;
    assert_eq!(UiState::load(&path).icon_set, IconSet::PhosphorDuotone);
    std::fs::remove_file(path)
}

#[test]
fn mail_preferences_leave_device_state_alone() {
    let source = UiState {
        threads: true, compose_headers: vec!["cc".into()],
        size: Some((1400, 900)), vip: Some(83), view: Some(("personal".into(), "Inbox".into())),
        ..Default::default()
    };
    let data = serde_json::to_string(&source.mail_preferences()).unwrap();
    assert!(!data.contains("personal") && !data.contains("size") && !data.contains("vip"));
    let mut target = UiState { size: Some((400, 800)), ..Default::default() };
    target.apply_mail_preferences(serde_json::from_str(&data).unwrap());
    assert_eq!(target.size, Some((400, 800)));
    assert!(target.threads && target.compose_headers == ["cc"]);
}

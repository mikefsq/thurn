//! Independent list and reading pane choices for the mail window.
use super::*;

#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub(super) enum Pane {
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
pub(super) struct Layout {
    pub pane: Pane,
    pub multiline: bool,
    pub preview_lines: u32,
    pub folders_hidden: bool,
    pub folder_width: Option<i32>,
    pub width: Option<i32>,
    pub height: Option<i32>,
}

impl Layout {
    pub fn apply(self, paned: &gtk::Paned) {
        let right = self.pane == Pane::Right;
        paned
            .end_child()
            .unwrap()
            .set_visible(self.pane != Pane::Hidden);
        if self.pane != Pane::Hidden {
            paned.set_orientation(if right {
                gtk::Orientation::Horizontal
            } else {
                gtk::Orientation::Vertical
            });
            paned.set_position(if right {
                self.width.unwrap_or(370)
            } else {
                self.height.unwrap_or(330)
            });
        }
    }
}

impl Gui {
    // GTK's position changes meaning when a Paned rotates. Only capture a
    // divider which the user can actually see and adjust.
    pub(super) fn current_layout(&self) -> Layout {
        let mut layout = self.layout.get();
        if !layout.folders_hidden {
            layout.folder_width = Some(self.folders_paned.position());
        }
        match layout.pane {
            Pane::Bottom => layout.height = Some(self.preview_paned.position()),
            Pane::Right => layout.width = Some(self.preview_paned.position()),
            Pane::Hidden => {}
        }
        layout
    }

    fn set_pane(&self, pane: Pane) {
        let mut layout = self.current_layout();
        let old = layout.pane;
        layout.pane = pane;
        self.layout.set(layout);
        layout.apply(&self.preview_paned);
        if pane == Pane::Hidden {
            self.shown.set(None);
            self.shown_at.set(None);
            self.preview.arm_read.set(false);
            self.preview.show_status("No message selected");
            #[cfg(feature = "blitz")]
            {
                use crate::html_api::HtmlApi as _;
                self.html.release();
            }
        } else if old == Pane::Hidden {
            self.show_selected(false);
        }
    }

    fn set_multiline(&self, multiline: bool) {
        let mut layout = self.layout.get();
        layout.multiline = multiline;
        self.layout.set(layout);
        if let Some(a) = self.window.lookup_action("reset-columns").and_downcast::<gio::SimpleAction>() {
            a.set_enabled(!multiline);
        }
        for &(key, _) in menus::COLUMNS {
            if let Some(a) = self
                .window
                .lookup_action(&format!("col-{key}"))
                .and_downcast::<gio::SimpleAction>()
            {
                a.set_enabled(!multiline);
            }
        }
        if let Some(a) = self
            .window
            .lookup_action("preview-lines")
            .and_downcast::<gio::SimpleAction>()
        {
            a.set_enabled(multiline);
        }
        self.list.snippets_for_layout(
            &self.paths,
            if multiline { layout.preview_lines } else { 0 },
        );
        self.list
            .set_multiline(multiline, |key| self.column_enabled(key));
    }

    pub(super) fn column_enabled(&self, key: &str) -> bool {
        self.window
            .action_state(&format!("col-{key}"))
            .and_then(|s| s.get::<bool>())
            .unwrap_or(key == "subject")
    }

    fn layout_choice(&self, name: &str, initial: &str, apply: fn(&Gui, &str) -> Option<()>) {
        let action = gio::SimpleAction::new_stateful(
            name,
            Some(glib::VariantTy::STRING),
            &initial.to_variant(),
        );
        let w = self.weak.clone();
        action.connect_activate(move |a, target| {
            let (Some(g), Some(target)) = (w.upgrade(), target) else {
                return;
            };
            if a.state().as_ref() != Some(target)
                && target.str().and_then(|s| apply(&g, s)).is_some()
            {
                a.set_state(target);
            }
        });
        self.window.add_action(&action);
    }

    pub(super) fn install_layout(&self) {
        let initial = self.layout.get();
        let pane = gio::SimpleAction::new_stateful(
            "folder-pane",
            None,
            &(!initial.folders_hidden).to_variant(),
        );
        let w = self.weak.clone();
        pane.connect_activate(move |a, _| {
            let Some(g) = w.upgrade() else { return };
            let mut layout = g.current_layout();
            layout.folders_hidden = !layout.folders_hidden;
            g.layout.set(layout);
            g.folders_paned
                .start_child()
                .unwrap()
                .set_visible(!layout.folders_hidden);
            if !layout.folders_hidden {
                g.folders_paned
                    .set_position(layout.folder_width.unwrap_or(250));
            }
            a.set_state(&(!layout.folders_hidden).to_variant());
        });
        self.window.add_action(&pane);
        let style = if initial.multiline {
            "multiline"
        } else {
            "columns"
        };
        self.layout_choice("reading-pane", initial.pane.name(), |g, value| {
            g.set_pane(Pane::parse(value)?);
            Some(())
        });
        self.layout_choice("message-list", style, |g, value| {
            match value {
                "columns" => g.set_multiline(false),
                "multiline" => g.set_multiline(true),
                _ => return None,
            }
            Some(())
        });
        self.layout_choice(
            "preview-lines",
            &initial.preview_lines.to_string(),
            |g, value| {
                let mut layout = g.layout.get();
                layout.preview_lines = value.parse().ok().filter(|n| *n <= 5)?;
                g.layout.set(layout);
                g.list.set_preview_lines(&g.paths, layout.preview_lines);
                Some(())
            },
        );
        if initial.multiline {
            self.set_multiline(true);
        } else if let Some(a) = self
            .window
            .lookup_action("preview-lines")
            .and_downcast::<gio::SimpleAction>()
        {
            a.set_enabled(false);
        }
    }
}

#[cfg(test)]
fn layout_actions(g: &Gui) -> impl Fn(&str, Option<&str>) + '_ {
    move |name, target| {
        gio::prelude::ActionGroupExt::activate_action(
            &g.window,
            name,
            target.map(|s| s.to_variant()).as_ref(),
        );
    }
}

#[test]
#[ignore = "requires isolated GTK"]
fn account_colors_follow_messages() -> anyhow::Result<()> {
    use crate::local_pim_test::find;
    use live::tests::{test_mailboxes, wait};
    let (_app, g, _db, first, second) = test_mailboxes()?;
    let action = layout_actions(&g);
    let stripe = |account: &str| {
        find(g.list.view.upcast_ref(), &|area: &gtk::DrawingArea| {
            area.has_css_class("account-stripe")
                && area.is_mapped()
                && area.width() >= 4
                && area.height() > 0
                && area.tooltip_text().as_deref() == Some(account)
        })
    };
    let visible = |key: &str| g.list.column(key).unwrap().is_visible();
    let check_stripe = |stripe: gtk::DrawingArea| {
        // The cell ends at the row separator. Only the text keeps its vertical padding.
        let row = stripe.parent().unwrap().parent().unwrap();
        assert_eq!(stripe.height(), row.height());
    };
    wait(|| g.rows.load.borrow().is_none() && g.list.total() == 400 && g.search.width() > 0);
    assert!(visible("mailbox") && !visible("account-color"));
    action("message-list", Some("multiline"));
    wait(|| stripe("first").is_some() && stripe("second").is_some());
    check_stripe(stripe("first").unwrap());
    let mut names = g.list.mailboxes.borrow().clone();
    for (id, name) in [(first, "first"), (second, "second")] {
        assert_eq!(
            names[&id].color,
            Some(gtk::gdk::RGBA::parse(g.cfg().account_color(name))?)
        );
    }
    assert_ne!(names[&first].color, names[&second].color);
    names.get_mut(&first).unwrap().account = "Work / Private".into();
    g.list.set_mailboxes(names);
    wait(|| stripe("Work / Private").is_some() && stripe("first").is_none());
    action("message-list", Some("columns"));
    assert!(visible("mailbox") && !visible("account-color"));
    action("col-account-color", None);
    wait(|| stripe("second").is_some());
    check_stripe(stripe("second").unwrap());
    assert!(!visible("mailbox") && visible("account-color"));
    assert!(
        UiState::load(&g.state_path)
            .extra
            .iter()
            .any(|key| key == "account-color")
    );
    action("col-mailbox", None);
    action("col-account-color", None);
    action("col-account-color", None);
    assert!(visible("mailbox") && visible("account-color"));
    Ok(())
}

#[test]
#[ignore = "requires isolated GTK"]
fn reset_columns_keeps_mail_context() -> anyhow::Result<()> {
    use live::tests::{test_mailboxes, wait};
    let (_app, g, ..) = test_mailboxes()?;
    let action = layout_actions(&g);
    wait(|| g.list.total() == 400 && g.rows.load.borrow().is_none());
    let date = g.list.column("date").unwrap();
    let mailbox = g.list.column("mailbox").unwrap();
    let subject = g.list.column("subject").unwrap();
    g.interface_points.set(Some(10));
    g.apply_text_sizes();
    wait(|| date.fixed_width() != 130);
    let old = date.fixed_width();
    g.interface_points.set(Some(14));
    g.apply_text_sizes();
    wait(|| date.fixed_width() > old);
    let wide = date.fixed_width();
    date.set_fixed_width(191);
    mailbox.set_fixed_width(177);
    g.list.view.insert_column(0, date);
    action("col-mailbox", None);
    action("col-size", None);
    action("col-account-color", None);
    action("message-list", Some("multiline"));
    assert!(!g.window.is_action_enabled("reset-columns"));
    action("message-list", Some("columns"));
    g.list.go_to(200);
    wait(|| g.list.selected().is_some_and(|r| r.id == 200));
    assert_eq!(date.fixed_width(), 191);
    let sort = g.list.sort_order();
    subject.set_fixed_width(165);
    action("reset-columns", None);
    wait(|| date.fixed_width() == wide && subject.fixed_width() > 165);
    assert_eq!(g.list.sort_order(), sort);
    assert_eq!(g.list.selected().unwrap().id, 200);
    assert!(mailbox.is_visible() && g.mailbox_override.get().is_none());
    assert_eq!(g.list.preferred_width("mailbox", mailbox), 140);
    assert_eq!(g.list.preferred_width("subject", subject), 420);
    let saved = UiState::load(&g.state_path);
    assert!(saved.extra.is_empty() && saved.hidden.is_empty());
    assert!(saved.order.iter().map(String::as_str).eq(g.list.columns.iter().map(|(k, _)| *k)));
    let mut sorts = std::collections::HashSet::new();
    for (key, column) in g.list.columns.iter().filter(|(k, _)| *k != "account-color") {
        g.list.view.sort_by_column(Some(column), gtk::SortType::Ascending);
        let (sort, ascending) = g.list.sort_order().unwrap();
        assert!(ascending && sorts.insert(format!("{sort:?}")), "{key}");
    }
    Ok(())
}

#[test]
#[ignore = "requires isolated GTK"]
fn mail_layouts_keep_selection_and_search() -> anyhow::Result<()> {
    use live::tests::{test_mailboxes, wait};
    let (_app, g, db, first, _) = test_mailboxes()?;
    let action = layout_actions(&g);
    wait(|| g.rows.load.borrow().is_none() && g.list.total() == 400 && g.search.width() > 0);
    let raw = b"From: Steve Smith <steve@example.com>\r\nSubject: Status update on our project\r\n\r\nHello there!";
    db.insert_headers(first, &[store::parse_header(201, raw, Some(201), 90, 0)])?;
    db.store_body(first, 201, raw)?;
    let id = db.max_message_id()?;
    g.reload_rows();
    wait(|| g.list.total() == 401);
    let mut cfg = (*g.cfg()).clone();
    cfg.view.mark_read_seconds = 30;
    g.apply_settings(cfg, false);
    let modes = g
        .search
        .next_sibling()
        .and_downcast::<gtk::Stack>()
        .unwrap();
    let is_mode = |name| modes.visible_child_name().as_deref() == Some(name);
    wait(|| is_mode("buttons"));
    let sort = g.list.sort_order();
    action("col-size", None);
    g.preview_paned.set_position(305);
    g.folders_paned.set_position(220);
    action("reading-pane", Some("hidden"));
    g.list.go_to(id);
    wait(|| g.list.selected().is_some_and(|r| r.id == id));
    assert!(g.shown.get().is_none() && g.shown_at.get().is_none());
    assert!(!g.window.is_action_enabled("preview-lines"));
    action("message-list", Some("multiline"));
    assert!(g.window.is_action_enabled("preview-lines"));
    action("preview-lines", Some("1"));
    wait(|| g.list.excerpt(id) == Some((1, "Hello there!".into())));
    action("preview-lines", Some("0"));
    wait(|| g.list.excerpt(id).is_none());
    action("preview-lines", Some("5"));
    wait(|| g.list.excerpt(id) == Some((5, "Hello there!".into())));
    let search_width = g.search.width();
    action("reading-pane", Some("right"));
    g.preview_paned.set_position(362);
    wait(|| g.shown_at.get().is_some() && g.preview.root.width() > 0);
    assert!(is_mode("buttons"));
    assert_eq!(g.search.width(), search_width);
    let bounds = |w: &gtk::Widget| w.compute_bounds(&g.window).unwrap();
    let search = bounds(g.search.upcast_ref());
    let preview = bounds(g.preview.root.upcast_ref());
    assert!(search.y() + search.height() <= preview.y());
    assert!(search.x() + search.width() > preview.x());
    assert!(!g.list.column("subject").unwrap().is_visible());
    assert_eq!(g.preview.subject.text(), "Status update on our project");
    action("reading-pane", Some("bottom"));
    wait(|| is_mode("buttons"));
    assert_eq!(g.preview_paned.position(), 305);
    action("reading-pane", Some("hidden"));
    assert!(g.shown.get().is_none() && g.shown_at.get().is_none());
    action("folder-pane", None);
    g.save_state();
    let saved = UiState::load(&g.state_path);
    assert_eq!(saved.layout.pane, Pane::Hidden);
    assert_eq!(saved.layout.preview_lines, 5);
    assert!(saved.layout.multiline && saved.layout.folders_hidden);
    assert_eq!(
        (
            saved.layout.width,
            saved.layout.height,
            saved.layout.folder_width
        ),
        (Some(362), Some(305), Some(220))
    );
    assert!(saved.extra.iter().any(|k| k == "size"));
    action("folder-pane", None);
    assert_eq!(g.folders_paned.position(), 220);
    action("message-list", Some("columns"));
    assert!(g.list.column("size").unwrap().is_visible());
    assert!(g.list.selected().is_some_and(|r| r.id == id));
    assert_eq!(g.list.sort_order(), sort);
    action("reading-pane", Some("right"));
    wait(|| g.preview.root.width() > 0 && g.search.width() == search_width);
    assert!(is_mode("buttons"));
    assert_eq!(g.preview_paned.position(), 362);
    g.search.set_text("project");
    // Only narrowing the whole mail area should collapse the filter buttons.
    g.folders_paned.set_position(g.folders_paned.width() - 370);
    wait(|| is_mode("menu"));
    let menu = modes
        .visible_child()
        .and_downcast::<gtk::MenuButton>()
        .unwrap();
    let options = menu.popover().unwrap().child().unwrap();
    let check = options
        .first_child()
        .and_downcast::<gtk::CheckButton>()
        .unwrap();
    check.set_active(true);
    assert_eq!(menu.label().as_deref(), Some("Filters (1)"));
    assert_eq!(g.query(), "project is:unread");
    action("reading-pane", Some("bottom"));
    g.folders_paned.set_position(220);
    wait(|| is_mode("buttons"));
    assert!(g.toggles[0].0.is_active());
    assert!(g.folders.select_folder(first));
    assert_eq!(g.query(), "project is:unread");
    wait(|| g.list.total() == 1 && g.rows.load.borrow().is_none());
    g.toggles[0].0.set_active(false);
    assert!(!check.is_active());
    action("folders-collapse", None);
    action("folders-expand", None);
    assert_eq!(g.view.get(), View::Folder(first));
    action("reading-pane", Some("hidden"));
    let mut cfg = (*g.cfg()).clone();
    cfg.view.mark_read_seconds = 1;
    g.apply_settings(cfg, false);
    wait(|| g.rows.load.borrow().is_none() && g.list.total() == 1);
    g.list.go_to(id);
    g.list.view.emit_by_name::<()>("activate", &[&0u32]);
    let w = g
        .windows
        .messages
        .borrow()
        .last()
        .unwrap()
        .upgrade()
        .unwrap();
    wait(|| w.pane().p.content.is_mapped());
    assert!(g.shown_at.get().is_none());
    assert_eq!(g.list.selected().unwrap().flags & store::SEEN, 0);
    wait(|| g.list.selected().unwrap().flags & store::SEEN != 0);
    w.window.close();
    g.window.close();
    Ok(())
}

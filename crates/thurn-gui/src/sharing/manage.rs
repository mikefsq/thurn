use super::*;
use crate::compose::Compose;
mod selection;
use selection::{Picker, share_controls, upload_button};
use std::cell::RefCell;
use thurn_core::send::block_on;

#[derive(Clone)]
pub(super) enum Source {
    Mail(Link),
    Bucket(String, Object),
}
#[derive(Clone, Copy, PartialEq)]
enum Op {
    Check,
    Copy,
    Hash,
    Renew,
    Revoke,
    Delete,
    Download,
}
#[derive(Clone)]
struct Panel {
    gui: std::rc::Weak<Gui>,
    parent: glib::WeakRef<gtk::Window>,
    status: gtk::Label,
    refresh: Option<glib::WeakRef<gtk::Button>>,
}
impl Panel {
    fn say(&self, t: &str, error: bool) {
        crate::dialogs::show_status(&self.status, t, error);
    }
    fn reload(&self) {
        if let Some(b) = self.refresh.as_ref().and_then(|b| b.upgrade()) {
            b.emit_clicked();
        }
    }
    async fn execute(&self, src: Source, op: Op) -> anyhow::Result<()> {
        let (Some(g), Some(parent)) = (self.gui.upgrade(), self.parent.upgrade()) else {
            return Ok(());
        };
        if op == Op::Hash {
            let hash = match src {
                Source::Bucket(_, o) => o.sha256,
                Source::Mail(l) => l.sha256,
            };
            parent.clipboard().set_text(&hash);
            self.say("SHA-256 copied.", false);
            return Ok(());
        }
        self.say("Checking storage…", false);
        let paths = g.paths.clone();
        let (id, obj, status) = match src {
            Source::Bucket(id, o) => (id, o.clone(), o.status()),
            Source::Mail(l) => {
                work(move || {
                    block_on(async move {
                        let (_, obj) = l.resolve(&paths).await?;
                        let status = l.status(&obj);
                        Ok((l.storage().unwrap().to_owned(), obj, status))
                    })
                })
                .await?
            }
        };
        self.say(&status, false);
        let mut days = None;
        match op {
            Op::Check => return Ok(()),
            Op::Download => {
                let dialog = gtk::FileDialog::builder()
                    .title("Save & Verify")
                    .initial_name(&obj.name)
                    .modal(true)
                    .build();
                let Ok(file) = dialog.save_future(Some(&parent)).await else {
                    return Ok(());
                };
                let dest = file
                    .path()
                    .ok_or_else(|| anyhow::anyhow!("Choose a local file"))?;
                let (paths, cfg) = (g.paths.clone(), g.cfg());
                self.say("Downloading and checking SHA-256…", false);
                let warning = work(move || {
                    block_on(async move {
                        Storage::connect(&paths, &id)?
                            .save(&obj, &paths, &cfg, &dest)
                            .await
                    })
                })
                .await?;
                self.say(
                    warning.unwrap_or("Saved. SHA-256 matches."),
                    warning.is_some(),
                );
                return Ok(());
            }
            Op::Renew => {
                let message = match obj.state() {
                    State::Revoked => "Share this revoked file again?",
                    State::Active => "Replace the current link?",
                    _ => "Create a share link?",
                };
                let dialog = gtk::Window::builder()
                    .transient_for(&parent)
                    .modal(true)
                    .title(message)
                    .build();
                let content = gtk::Box::new(gtk::Orientation::Vertical, 10);
                dialog.set_child(Some(&content));
                content.set_margin_start(16);
                content.set_margin_end(16);
                content.set_margin_top(12);
                content.set_margin_bottom(12);
                let warning = if obj.state() == State::Active {
                    "The old link will stop working in every email.\n"
                } else {
                    ""
                };
                content.append(
                    &gtk::Label::builder()
                        .wrap(true)
                        .max_width_chars(50)
                        .label(format!(
                            "{}\n{}\n{warning}How many days should the link last?",
                            obj.name,
                            obj.status()
                        ))
                        .build(),
                );
                let n = gtk::SpinButton::with_range(1., 7., 1.);
                n.set_value(7.);
                content.append(&n);
                let bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                bar.set_halign(gtk::Align::End);
                content.append(&bar);
                let (tx, rx) = async_channel::bounded(1);
                for (label, yes) in [("Cancel", false), ("Create & Copy Link", true)] {
                    let button = gtk::Button::with_label(label);
                    let tx = tx.clone();
                    button.connect_clicked(move |_| {
                        let _ = tx.try_send(yes);
                    });
                    bar.append(&button);
                }
                dialog.connect_close_request(move |_| {
                    let _ = tx.try_send(false);
                    glib::Propagation::Proceed
                });
                dialog.present();
                let action = rx.recv().await;
                days = Some(n.value_as_int() as u32);
                dialog.close();
                if !matches!(action, Ok(true)) {
                    return Ok(());
                }
            }
            Op::Revoke | Op::Delete if !confirm(&parent, op, &obj.name).await => return Ok(()),
            _ => {}
        }
        self.say("Contacting storage…", false);
        let paths = g.paths.clone();
        let value = work(move || {
            block_on(async move {
                let storage = Storage::connect(&paths, &id)?;
                match op {
                    Op::Copy => Ok(Some(storage.copy_link(&obj).await?)),
                    Op::Renew => Ok(Some(storage.renew(&obj, days.unwrap()).await?)),
                    Op::Revoke => {
                        storage.rotate(&obj, None).await?;
                        Ok(None)
                    }
                    Op::Delete => {
                        storage.delete(&obj).await?;
                        Ok(None)
                    }
                    _ => unreachable!(),
                }
            })
        })
        .await?;
        if let Some(url) = value {
            parent.clipboard().set_text(&url);
            self.say(
                if op == Op::Renew {
                    "New link copied."
                } else {
                    "Current link copied."
                },
                false,
            );
        } else {
            self.say(
                if op == Op::Delete {
                    "Stored file deleted."
                } else {
                    "Revoked. File retained."
                },
                false,
            );
        }
        if op != Op::Copy {
            self.reload();
        }
        Ok(())
    }
    fn menu(&self, src: Source, readonly: bool) -> gtk::MenuButton {
        let menu = gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text("Shared file actions")
            .build();
        let pop = gtk::Popover::new();
        let list = gtk::Box::new(gtk::Orientation::Vertical, 2);
        for (label, op) in [
            ("Save & Verify…", Op::Download),
            ("Copy Current Link", Op::Copy),
            ("Create New Link…", Op::Renew),
            ("Copy SHA-256", Op::Hash),
            ("Check Availability", Op::Check),
            ("Revoke Access…", Op::Revoke),
            ("Delete Stored File…", Op::Delete),
        ] {
            if matches!(
                (&src, op),
                (Source::Mail(_), Op::Download) | (Source::Bucket(..), Op::Check)
            ) {
                continue;
            }
            let b = gtk::Button::with_label(label);
            b.add_css_class("flat");
            if (readonly && !matches!(op, Op::Hash | Op::Check | Op::Download))
                || matches!(&src,Source::Bucket(_,o) if (op==Op::Copy&&o.state()!=State::Active)||(op==Op::Revoke && o.expires==0))
                || matches!(&src,Source::Mail(l) if op!=Op::Hash && (l.storage().is_none()||l.legacy))
            {
                b.set_sensitive(false);
            }
            let (panel, source, p, m) =
                (self.clone(), src.clone(), pop.downgrade(), menu.downgrade());
            b.connect_clicked(move |_| {
                if let Some(p) = p.upgrade() {
                    p.popdown()
                }
                let (panel, source, m) = (panel.clone(), source.clone(), m.clone());
                glib::spawn_future_local(async move {
                    if let Some(m) = m.upgrade() {
                        m.set_sensitive(false)
                    }
                    if let Err(e) = panel.execute(source, op).await {
                        panel.say(&format!("{e:#}"), true);
                    }
                    if let Some(m) = m.upgrade() {
                        m.set_sensitive(true)
                    }
                });
            });
            list.append(&b);
        }
        pop.set_child(Some(&list));
        menu.set_popover(Some(&pop));
        menu
    }
}

pub(super) fn sent_menu(gui: &Rc<Gui>, row: &gtk::Box, link: &Link, status: &gtk::Label) {
    let Some(parent) = row.root().and_downcast::<gtk::Window>() else {
        return;
    };
    let storage = Accounts::load(&gui.paths)
        .ok()
        .and_then(|a| a.find(link.storage()?).ok().cloned());
    let panel = Panel {
        gui: Rc::downgrade(gui),
        parent: parent.downgrade(),
        status: status.clone(),
        refresh: None,
    };
    row.append(&panel.menu(
        Source::Mail(link.clone()),
        storage.is_none_or(|s| s.read_only),
    ));
}

async fn confirm(parent: &gtk::Window, op: Op, name: &str) -> bool {
    let (label, detail) = if op == Op::Delete {
        (
            "Delete",
            "This removes the stored files and invalidates their links. Bucket versioning or retention rules may preserve older copies.",
        )
    } else {
        (
            "Revoke",
            "All previous links to these files will stop working. The files stay in storage.",
        )
    };
    matches!(
        gtk::AlertDialog::builder()
            .message(format!("{label} {name}?"))
            .detail(detail)
            .buttons(["Cancel", label])
            .cancel_button(0)
            .default_button(0)
            .build()
            .choose_future(Some(parent))
            .await,
        Ok(1)
    )
}

type Rows = Rc<RefCell<Vec<(gtk::CheckButton, Object)>>>;
fn matches_filter(name: &str, state: State, query: &str, filter: u32) -> bool {
    (query.is_empty() || name.to_lowercase().contains(query))
        && match filter {
            1 => state == State::Active,
            2 => state == State::Expired,
            3 => state == State::Revoked,
            4 => state == State::Private,
            _ => true,
        }
}

fn filter_rows(rows: &Rows, query: &str, filter: u32, count: &gtk::Label) {
    let query = query.trim().to_lowercase();
    let mut shown = 0;
    for (check, obj) in rows.borrow().iter() {
        let visible = matches_filter(&obj.name, obj.state(), &query, filter);
        if let Some(row) = check.ancestor(gtk::ListBoxRow::static_type()) {
            row.set_visible(visible);
        }
        if visible {
            shown += 1;
        } else {
            check.set_active(false);
        }
    }
    let total = rows.borrow().len();
    count.set_text(&match (shown, total) {
        (_, 0) => "No stored files".to_string(),
        (1, 1) => "1 file".to_string(),
        (n, total) if n == total => format!("{total} files"),
        _ => format!("{shown} of {total} files"),
    });
}

struct Table {
    list: gtk::ListBox,
    columns: [gtk::SizeGroup; 6],
    readonly: bool,
    picking: bool,
}

impl Table {
    fn new(readonly: bool, picking: bool, parent: &gtk::Box) -> Self {
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::None);
        let table = Self {
            list,
            columns: std::array::from_fn(|_| gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal)),
            readonly,
            picking,
        };
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        header.add_css_class("heading");
        if !readonly {
            table.cell(&header, 0, &gtk::Label::new(None));
        }
        header.append(
            &gtk::Label::builder()
                .label("File name")
                .xalign(0.)
                .hexpand(true)
                .width_chars(16)
                .build(),
        );
        for (i, text) in ["Size", "Uploaded", "Status", "Expires"]
            .into_iter()
            .enumerate()
        {
            table.label(&header, i + 1, text);
        }
        if !picking {
            table.cell(&header, 5, &gtk::Label::new(None));
        }
        parent.append(&header);
        parent.append(&table.list);
        table
    }

    fn cell(&self, row: &gtk::Box, col: usize, widget: &impl IsA<gtk::Widget>) {
        self.columns[col].add_widget(widget);
        row.append(widget);
    }

    fn label(&self, row: &gtk::Box, col: usize, text: &str) {
        let label = gtk::Label::builder()
            .label(text)
            .xalign(if col == 1 { 1. } else { 0. })
            .build();
        self.cell(row, col, &label);
    }

    fn render(&self, panel: &Panel, id: &str, rows: &Rows, items: Vec<Object>) {
        rows.borrow_mut().clear();
        self.list.remove_all();
        for obj in items {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            let check = gtk::CheckButton::new();
            check.set_visible(!self.readonly);
            check.update_property(&[gtk::accessible::Property::Label(&obj.name)]);
            self.cell(&row, 0, &check);
            let title = gtk::Label::builder()
                .label(&obj.name)
                .ellipsize(gtk::pango::EllipsizeMode::Middle)
                .width_chars(16)
                .hexpand(true)
                .xalign(0.)
                .build();
            title.set_tooltip_text(Some(&format!("{}\nSHA-256: {}", obj.name, obj.sha256)));
            row.append(&title);
            self.label(&row, 1, &crate::preview::size_text(obj.size as usize));
            self.label(&row, 2, &obj.uploaded_date());
            self.label(
                &row,
                3,
                match obj.state() {
                    State::Private => "Unshared",
                    State::Revoked => "Revoked",
                    State::Expired => "Expired",
                    State::Active => "Active",
                },
            );
            self.label(&row, 4, &obj.expiry_date());
            if !self.picking {
                let tools = gtk::Box::new(gtk::Orientation::Horizontal, 4);
                let download = gtk::Button::builder()
                    .icon_name("folder-download-symbolic")
                    .tooltip_text("Download and verify SHA-256…")
                    .build();
                let source = Source::Bucket(id.into(), obj.clone());
                let (p, src) = (panel.clone(), source.clone());
                download.connect_clicked(move |b| {
                    b.set_sensitive(false);
                    let (p, src, b) = (p.clone(), src.clone(), b.downgrade());
                    glib::spawn_future_local(async move {
                        if let Err(e) = p.execute(src, Op::Download).await {
                            p.say(&format!("{e:#}"), true);
                        }
                        if let Some(b) = b.upgrade() {
                            b.set_sensitive(true);
                        }
                    });
                });
                tools.append(&download);
                tools.append(&panel.menu(source, self.readonly));
                self.cell(&row, 5, &tools);
            }
            rows.borrow_mut().push((check, obj));
            self.list.append(&row);
        }
    }
}

pub(crate) fn open_stored_files(gui: &Rc<Gui>) {
    match Accounts::load(&gui.paths) {
        Ok(accounts) => match accounts.storage.first() {
            Some(first) => manage(gui, gui.window.upcast_ref(), &first.id),
            None => crate::settings::Settings::add_storage(gui),
        },
        Err(e) => gui.set_status(&format!("Cannot load file storage settings: {e:#}"), true),
    }
}

pub(crate) fn manage(gui: &Rc<Gui>, parent: &gtk::Window, id: &str) {
    open(gui, parent, id, None);
}

pub(crate) fn pick(gui: &Rc<Gui>, composer: &Rc<Compose>, id: &str) {
    open(gui, composer.window(), id, Some(Rc::downgrade(composer)));
}
fn open(gui: &Rc<Gui>, parent: &gtk::Window, id: &str, picker: Option<Picker>) {
    let Ok(accounts) = Accounts::load(&gui.paths) else {
        return;
    };
    let Ok(s) = accounts.find(id) else { return };
    let readonly = s.read_only;
    let picking = picker.is_some();
    let window = gtk::Window::builder()
        .title(format!(
            "{} — {}",
            if picking {
                "Share Stored File"
            } else {
                "Stored Files"
            },
            s.name
        ))
        .transient_for(parent)
        .modal(true)
        .default_width(960)
        .default_height(510)
        .build();
    let root = gtk::Box::new(gtk::Orientation::Vertical, 10);
    root.set_margin_start(12);
    root.set_margin_end(12);
    root.set_margin_top(12);
    root.set_margin_bottom(12);
    window.set_child(Some(&root));
    let top = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    if !picking && accounts.storage.len() > 1 {
        let names = accounts
            .storage
            .iter()
            .map(|v| v.name.as_str())
            .collect::<Vec<_>>();
        let selector = gtk::DropDown::from_strings(&names);
        selector.set_selected(accounts.storage.iter().position(|v| v.id == id).unwrap() as u32);
        let ids = accounts
            .storage
            .iter()
            .map(|v| v.id.clone())
            .collect::<Vec<_>>();
        let (g, w, parent) = (Rc::downgrade(gui), window.downgrade(), parent.downgrade());
        selector.connect_selected_notify(move |a| {
            if let (Some(g), Some(w), Some(parent), Some(next)) = (
                g.upgrade(),
                w.upgrade(),
                parent.upgrade(),
                ids.get(a.selected() as usize),
            ) {
                w.close();
                manage(&g, &parent, next);
            }
        });
        top.append(&selector);
    }
    let location = format!(
        "{} · {}{}",
        s.name,
        s.target(),
        if readonly { " · Read only" } else { "" }
    );
    let path = gtk::Label::builder()
        .label(&location)
        .tooltip_text(&location)
        .ellipsize(gtk::pango::EllipsizeMode::Middle)
        .hexpand(true)
        .xalign(0.)
        .build();
    top.append(&path);
    let refresh = gtk::Button::with_label("Refresh");
    top.append(&refresh);
    root.append(&top);
    let filters = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let search = gtk::SearchEntry::builder()
        .placeholder_text("Search file names")
        .hexpand(true)
        .build();
    let state =
        gtk::DropDown::from_strings(&["All files", "Active", "Expired", "Revoked", "Unshared"]);
    let count = gtk::Label::new(None);
    filters.append(&search);
    filters.append(&state);
    filters.append(&count);
    root.append(&filters);
    let content = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let table = Rc::new(Table::new(readonly, picking, &content));
    root.append(
        &gtk::ScrolledWindow::builder()
            .child(&content)
            .overlay_scrolling(false)
            .vexpand(true)
            .build(),
    );
    let status = gtk::Label::builder().xalign(0.).wrap(true).build();
    let panel = Panel {
        parent: window.downgrade(),
        gui: Rc::downgrade(gui),
        status: status.clone(),
        refresh: Some(refresh.downgrade()),
    };
    let rows = Rows::default();
    let apply = {
        let (rows, search, state, count) = (
            rows.clone(),
            search.downgrade(),
            state.downgrade(),
            count.clone(),
        );
        move || {
            if let (Some(search), Some(state)) = (search.upgrade(), state.upgrade()) {
                filter_rows(&rows, &search.text(), state.selected(), &count);
            }
        }
    };
    let update = apply.clone();
    search.connect_changed(move |_| update());
    let update = apply.clone();
    state.connect_selected_notify(move |_| update());
    if !readonly && !picking {
        top.append(&upload_button(&panel, s));
    }
    let actions = gtk::Box::new(gtk::Orientation::Vertical, 8);
    if !readonly {
        root.append(&actions);
        share_controls(&panel, &actions, &rows, &accounts, id, picker);
    }
    if !readonly && !picking {
        let pop = gtk::Popover::new();
        let bar = gtk::Box::new(gtk::Orientation::Vertical, 2);
        pop.set_child(Some(&bar));
        let menu = gtk::MenuButton::builder()
            .label("Actions")
            .popover(&pop)
            .build();
        if let Some(controls) = actions.first_child().and_downcast::<gtk::Box>() {
            menu.set_hexpand(true);
            menu.set_halign(gtk::Align::End);
            controls.append(&menu);
        }
        for (label, op, scope) in [
            ("Revoke Selected…", Op::Revoke, 0),
            ("Revoke All Shown…", Op::Revoke, 1),
            ("Delete Selected…", Op::Delete, 0),
            ("Delete Expired Shown…", Op::Delete, 2),
            ("Delete All Shown…", Op::Delete, 1),
        ] {
            let action = gtk::Button::with_label(label);
            action.add_css_class("flat");
            let popover = pop.downgrade();
            let destination = s.name.clone();
            let (p, rows, id) = (panel.clone(), rows.clone(), id.to_owned());
            action.connect_clicked(move |_| {
                if let Some(pop) = popover.upgrade() {
                    pop.popdown();
                }
                let Some(w) = p.parent.upgrade() else { return };
                let Some(gui) = p.gui.upgrade() else { return };
                let targets: Vec<_> = rows
                    .borrow()
                    .iter()
                    .filter(|(c, o)| {
                        c.ancestor(gtk::ListBoxRow::static_type())
                            .is_some_and(|r| r.get_visible())
                            && (op != Op::Revoke || o.expires != 0)
                            && match scope {
                                0 => c.is_active(),
                                2 => o.state() == State::Expired,
                                _ => true,
                            }
                    })
                    .map(|(_, o)| o.clone())
                    .collect();
                if targets.is_empty() {
                    return p.say("No matching files.", false);
                }
                let (p, id, paths, destination) = (
                    p.clone(),
                    id.clone(),
                    gui.paths.clone(),
                    destination.clone(),
                );
                glib::spawn_future_local(async move {
                    let total = targets.len();
                    if !confirm(&w, op, &format!("{total} file(s) in {destination}")).await {
                        return;
                    }
                    w.set_sensitive(false);
                    w.set_deletable(false);
                    p.say("Updating storage…", false);
                    let r = work(move || {
                        block_on(async move {
                            let storage = Storage::connect(&paths, &id)?;
                            for (i, obj) in targets.iter().enumerate() {
                                let result = if op == Op::Delete {
                                    storage.delete(obj).await
                                } else {
                                    storage.rotate(obj, None).await.map(|_| ())
                                };
                                result.map_err(|e| {
                                    anyhow::anyhow!("Stopped after {i} of {total} files. {e:#}")
                                })?;
                            }
                            Ok(())
                        })
                    })
                    .await;
                    w.set_sensitive(true);
                    w.set_deletable(true);
                    match r {
                        Ok(()) => p.say(&format!("Updated {total} files."), false),
                        Err(e) => p.say(&format!("{e:#}"), true),
                    }
                    p.reload();
                });
            });
            bar.append(&action);
        }
    }
    root.append(&status);
    let bar = actions;
    let id = id.to_owned();
    refresh.connect_clicked(move |button| {
        let Some(gui) = panel.gui.upgrade() else {
            return;
        };
        let (paths, id, p, rows, count, button, bar, table) = (
            gui.paths.clone(),
            id.clone(),
            panel.clone(),
            rows.clone(),
            count.clone(),
            button.clone(),
            bar.clone(),
            table.clone(),
        );
        let (filters, apply) = (filters.clone(), apply.clone());
        filters.set_sensitive(false);
        count.set_text("Loading stored files…");
        button.set_sensitive(false);
        bar.set_sensitive(false);
        table.list.set_sensitive(false);
        glib::spawn_future_local(async move {
            let key = id.clone();
            let result = work(move || {
                block_on(async move { Storage::connect(&paths, &key)?.inventory().await })
            })
            .await;
            button.set_sensitive(true);
            match result {
                Ok(files) => {
                    table.render(&p, &id, &rows, files);
                    apply();
                    filters.set_sensitive(true);
                    bar.set_sensitive(true);
                    table.list.set_sensitive(true);
                }
                Err(e) => {
                    count.set_text("Inventory unavailable");
                    p.say(&format!("{e:#}"), true)
                }
            }
        });
    });
    window.present();
    refresh.emit_clicked();
}

#[test]
fn inventory_filters_intersect() {
    for (i, state) in [
        State::Active,
        State::Expired,
        State::Revoked,
        State::Private,
    ]
    .into_iter()
    .enumerate()
    {
        assert!(matches_filter("Résumé.PDF", state, "", 0));
        for filter in 1..=4 {
            assert_eq!(
                matches_filter("Résumé.PDF", state, "résumé", filter),
                filter as usize == i + 1
            );
            assert!(!matches_filter("Résumé.PDF", state, "jpg", filter));
        }
    }
}

//! Account disclosure, calendar discovery and server-backed sharing.
use super::*;
use thurn_core::{config::Account, send::block_on};

const COLLAPSED: &str = "calendar.sidebar.collapsed";

pub(super) fn person_icon() -> gtk::DrawingArea {
    use std::f64::consts::TAU;
    let icon = gtk::DrawingArea::builder()
        .content_width(18)
        .content_height(18)
        .build();
    icon.set_draw_func(|w, cr, width, height| {
        cr.translate(f64::from(width) / 2.0, f64::from(height) / 2.0);
        cr.set_source_color(&w.color());
        cr.set_line_width(1.35);
        cr.arc(0., 0., 7.5, 0., TAU);
        let _ = cr.stroke();
        cr.arc(0., -2., 2.5, 0., TAU);
        let _ = cr.fill();
        cr.move_to(-5., 5.);
        cr.curve_to(-4., 0.5, 4., 0.5, 5., 5.);
        cr.curve_to(2., 8., -2., 8., -5., 5.);
        let _ = cr.fill();
    });
    icon
}

fn label(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .build()
}

fn details(name: &str, note: &str) -> gtk::Box {
    let column = gtk::Box::new(gtk::Orientation::Vertical, 2);
    column.set_hexpand(true);
    let title = label(name);
    title.add_css_class("heading");
    column.append(&title);
    let note = label(note);
    note.add_css_class("dim");
    column.append(&note);
    column
}

fn panel(parent: &gtk::Window, title: &str) -> (gtk::Window, gtk::Box) {
    let dialog = gtk::Window::builder()
        .title(title)
        .modal(true)
        .transient_for(parent)
        .destroy_with_parent(true)
        .default_width(510)
        .default_height(362)
        .build();
    let outer = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(14)
        .margin_top(16)
        .margin_bottom(14)
        .margin_start(16)
        .margin_end(16)
        .build();
    let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
    let scroll = gtk::ScrolledWindow::builder()
        .child(&body)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .min_content_height(100)
        .max_content_height(440)
        .propagate_natural_height(true)
        .vexpand(true)
        .build();
    outer.append(&scroll);
    let close = gtk::Button::builder()
        .label("Done")
        .halign(gtk::Align::End)
        .build();
    let d = dialog.downgrade();
    close.connect_clicked(move |_| {
        if let Some(d) = d.upgrade() {
            d.close();
        }
    });
    outer.append(&close);
    dialog.set_child(Some(&outer));
    body.append(&label("Loading…"));
    dialog.present();
    (dialog, body)
}

fn load<T: Send + 'static>(
    dialog: &gtk::Window,
    body: &gtk::Box,
    fetch: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
    show: impl FnOnce(&gtk::Window, &gtk::Box, T) + 'static,
) {
    let (dialog, body) = (dialog.downgrade(), body.downgrade());
    glib::spawn_future_local(async move {
        let result = gio::spawn_blocking(fetch).await;
        let (Some(dialog), Some(body)) = (dialog.upgrade(), body.upgrade()) else {
            return;
        };
        crate::dialogs::clear_box(&body);
        match result {
            Ok(Ok(value)) => show(&dialog, &body, value),
            Ok(Err(e)) => body.append(&label(&format!("{e:#}"))),
            Err(_) => body.append(&label("The calendar request was interrupted.")),
        }
    });
}

impl CalendarWin {
    pub(super) fn account_section(
        self: &Rc<Self>,
        parent: &gtk::Box,
        key: &str,
        title: &str,
        account: Option<&Account>,
    ) -> gtk::Box {
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        header.set_margin_top(7);
        let toggle = gtk::Button::builder()
            .css_classes(["flat", "cal-action"])
            .hexpand(true)
            .build();
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let open = !self
            .gui()
            .is_some_and(|g| g.store.state(key, COLLAPSED).ok().flatten().is_some());
        let icon = |open| {
            if open {
                "pan-down-symbolic"
            } else {
                "pan-end-symbolic"
            }
        };
        let arrow = gtk::Image::from_icon_name(icon(open));
        content.append(&arrow);
        content.append(
            &gtk::Label::builder()
                .label(title)
                .xalign(0.0)
                .hexpand(true)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .css_classes(["group"])
                .build(),
        );
        toggle.set_child(Some(&content));
        toggle.set_tooltip_text(Some(&format!("Expand or collapse {title}")));
        let rows = gtk::Box::new(gtk::Orientation::Vertical, 3);
        rows.set_visible(open);
        rows.set_margin_start(8);
        let (items, key, weak) = (rows.clone(), key.to_owned(), Rc::downgrade(self));
        toggle.connect_clicked(move |_| {
            let open = !items.get_visible();
            items.set_visible(open);
            arrow.set_icon_name(Some(icon(open)));
            if let Some(g) = weak.upgrade().and_then(|me| me.gui())
                && let Err(e) = g.store.set_state(&key, COLLAPSED, (!open).then_some("1"))
            {
                g.set_status(&format!("Could not save calendar layout: {e}"), true);
            }
        });
        header.append(&toggle);
        if let Some(account) = account {
            let browse = gtk::Button::builder()
                .label("Browse…")
                .tooltip_text(format!("Browse calendars for {title}"))
                .css_classes(["flat", "cal-action"])
                .build();
            let (weak, id) = (Rc::downgrade(self), account.name.clone());
            browse.connect_clicked(move |_| {
                if let Some(me) = weak.upgrade() {
                    me.browse(&id);
                }
            });
            header.append(&browse);
        }
        parent.append(&header);
        parent.append(&rows);
        rows
    }

    fn browse(self: &Rc<Self>, key: &str) {
        let Some(g) = self.gui() else { return };
        let Ok(acct) = g.cfg().pim_account(key) else {
            return;
        };
        let (dialog, body) = panel(
            &self.window,
            &format!("Browse Calendars — {}", self.account_label(key)),
        );
        let (paths, weak, id) = (g.paths.clone(), Rc::downgrade(self), key.to_owned());
        load(
            &dialog,
            &body,
            move || block_on(cal::browse(&acct, &paths)),
            move |dialog, body, found| {
                let Some(me) = weak.upgrade() else { return };
                if found.is_empty() {
                    body.append(&label("This account has no available event calendars."));
                }
                for c in found {
                    let saved = me
                        .cals
                        .borrow()
                        .iter()
                        .find(|cached| cached.account == id && cached.url == c.url)
                        .cloned();
                    let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
                    let account = if c.owner.is_empty() { "Unknown" } else { &c.owner };
                    let title = if c.details.service == cal::Service::Jmap { "Account" } else { "Owner" };
                    row.append(&details(&c.name, &format!("{title} · {account} · {}", c.details.access_label())));
                    let visible = saved
                        .as_ref()
                        .is_some_and(|s| !me.hidden.borrow().contains(&s.id));
                    let action = gtk::Button::builder()
                        .valign(gtk::Align::Center)
                        .label(if !c.subscribed {
                            "Subscribe"
                        } else if saved.is_none() {
                            "Add"
                        } else if !visible {
                            "Show"
                        } else {
                            "Added"
                        })
                        .sensitive(!visible || !c.subscribed)
                        .build();
                    let (weak, d, key) = (weak.clone(), dialog.downgrade(), id.clone());
                    action.connect_clicked(move |_| {
                        let Some(me) = weak.upgrade() else { return };
                        let Some(g) = me.gui() else { return };
                        let Ok(acct) = g.cfg().pim_account(&key) else {
                            return;
                        };
                        if let Some(d) = d.upgrade() {
                            d.close();
                        }
                        let _ = g.store.set_state(&key, COLLAPSED, None);
                        if let Some(s) = &saved {
                            me.show_calendar(s.id, true);
                            me.fill_side();
                            me.redraw();
                            if c.subscribed {
                                return;
                            }
                        }
                        let (paths, c) = (g.paths.clone(), c.clone());
                        me.run("Adding calendar", move || {
                            block_on(async {
                                if !c.subscribed {
                                    cal::subscribe(&acct, &paths, &c).await?;
                                }
                                let outcome = cal::sync(&acct, &paths).await?;
                                let store = thurn_core::store::Store::open(&paths)?;
                                anyhow::ensure!(
                                    store
                                        .calendars()?
                                        .iter()
                                        .any(|r| r.account == acct.name && r.url == c.url),
                                    "The server did not return this calendar during sync."
                                );
                                Ok::<_, anyhow::Error>(format!("Added {} ({outcome})", c.name))
                            })
                            .map_err(|e| format!("{e:#}"))
                        });
                    });
                    row.append(&action);
                    body.append(&row);
                }
            },
        );
    }

    pub(super) fn sharing(self: &Rc<Self>, calendar: &Calendar) {
        let Some(g) = self.gui() else { return };
        let Ok(acct) = g.cfg().pim_account(&calendar.account) else {
            return;
        };
        let (dialog, body) = panel(&self.window, &format!("Sharing — {}", calendar.name));
        let (paths, weak, c) = (g.paths.clone(), Rc::downgrade(self), calendar.clone());
        let fastmail = acct.fastmail_server();
        let source = c.clone();
        load(
            &dialog,
            &body,
            move || block_on(cal::sharing(&acct, &paths, &source)),
            move |dialog, body, list| {
                let Some(me) = weak.upgrade() else { return };
                let access = cal::Details { rights: list.rights.clone(), ..Default::default() }.access_label();
                body.append(&details(&c.name, &format!("Account · {}\nYour access · {access}", list.owner)));
                if !list.listed {
                    body.append(&label("The sharing list is unavailable. Check sharing in your provider’s settings."));
                    return;
                }
                let list = Rc::new(list);
                body.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
                body.append(&label(if list.people.is_empty() {
                    "The server reported no other grants."
                } else {
                    "Shared with"
                }));
                for person in &list.people {
                    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                    let mut note = person.access.label().to_string();
                    if person.can_reshare {
                        note.push_str(" · Can share");
                    }
                    if person.can_delete {
                        note.push_str(" · Can delete calendar");
                    }
                    if !person.email.is_empty() {
                        note.push_str(&format!("\n{}", person.email));
                    }
                    row.append(&details(&person.name, &note));
                    if !list.may_share || !person.identified {
                        body.append(&row);
                        continue;
                    }
                    let menu = gtk::MenuButton::builder()
                        .label("Access")
                        .valign(gtk::Align::Center)
                        .build();
                    let pop = gtk::Popover::new();
                    let items = gtk::Box::new(gtk::Orientation::Vertical, 2);
                    for access in [Some(cal::Access::View), Some(cal::Access::Edit), None] {
                        let action = gtk::Button::builder()
                            .label(access.map_or("Remove Access", cal::Access::label))
                            .css_classes(["flat"])
                            .build();
                        if access.is_none() {
                            action.add_css_class("error");
                        }
                        action.set_sensitive(
                            access != Some(person.access)
                                || person.can_reshare
                                || person.can_delete,
                        );
                        let (w, d, l, p, c, pop) = (
                            Rc::downgrade(&me),
                            dialog.downgrade(),
                            list.clone(),
                            person.clone(),
                            c.clone(),
                            pop.downgrade(),
                        );
                        action.connect_clicked(move |_| {
                            if let Some(pop) = pop.upgrade() {
                                pop.popdown();
                            }
                            if let (Some(me), Some(d)) = (w.upgrade(), d.upgrade()) {
                                me.confirm_share(
                                    &d,
                                    &c,
                                    l.clone(),
                                    Some(p.clone()),
                                    String::new(),
                                    access,
                                );
                            }
                        });
                        items.append(&action);
                    }
                    pop.set_child(Some(&items));
                    menu.set_popover(Some(&pop));
                    row.append(&menu);
                    body.append(&row);
                }
                if !list.may_share { return; }
                let has_directory = list.has_directory;
                if has_directory {
                    let add = gtk::Box::new(gtk::Orientation::Horizontal, 6);
                    let email = gtk::Entry::builder()
                        .placeholder_text("Email address")
                        .hexpand(true)
                        .build();
                    let role = gtk::DropDown::from_strings(&["View Only", "View & Edit"]);
                    let button = gtk::Button::with_label("Add");
                    add.append(&email);
                    add.append(&role);
                    add.append(&button);
                    let d = dialog.downgrade();
                    button.connect_clicked(move |_| {
                        if let (Some(me), Some(d)) = (weak.upgrade(), d.upgrade()) {
                            let access = if role.selected() == 0 {
                                cal::Access::View
                            } else {
                                cal::Access::Edit
                            };
                            me.confirm_share(
                                &d,
                                &c,
                                list.clone(),
                                None,
                                email.text().trim().into(),
                                Some(access),
                            );
                        }
                    });
                    body.append(&add);
                } else {
                    body.append(&label("Name lookup is unavailable. Use the calendar provider’s settings to confirm identities or add people by email."));
                }
                if fastmail {
                    body.append(&gtk::LinkButton::with_label(
                        "https://app.fastmail.com/settings/calendar?sessionpicker=1",
                        if has_directory {
                            "Manage sharing in Fastmail"
                        } else {
                            "Add people in Fastmail…"
                        },
                    ));
                }
            },
        );
    }

    fn confirm_share(
        self: &Rc<Self>,
        dialog: &gtk::Window,
        c: &Calendar,
        list: Rc<cal::Sharing>,
        person: Option<cal::Share>,
        email: String,
        access: Option<cal::Access>,
    ) {
        let Some(g) = self.gui() else { return };
        let Ok(acct) = g.cfg().pim_account(&c.account) else {
            return;
        };
        let name = person.as_ref().map_or(email.as_str(), |p| {
            if p.email.is_empty() {
                &p.name
            } else {
                &p.email
            }
        });
        let question = match access {
            Some(a) => format!("Give {name} {} access to {}?", a.label(), c.name),
            None => format!("Remove {name} from {}?", c.name),
        };
        let confirm = gtk::AlertDialog::builder()
            .message(question)
            .detail(format!("Owner · {}\nYour access · {}\n{}", list.owner, list.access.label(),
                if person
                    .as_ref()
                    .is_some_and(|p| p.can_reshare || p.can_delete)
                {
                    "This also removes permission to share or delete the calendar."
                } else {
                    "This changes calendar access on the server."
                },
            ))
            .buttons(["Cancel", if access.is_none() { "Remove" } else { "Share" }])
            .cancel_button(0)
            .default_button(0)
            .build();
        let (weak, d, paths) = (Rc::downgrade(self), dialog.downgrade(), g.paths.clone());
        confirm.choose(Some(dialog), gio::Cancellable::NONE, move |r| {
            let (Ok(1), Some(me), Some(d)) = (r, weak.upgrade(), d.upgrade()) else {
                return;
            };
            d.close();
            let original = (*list).clone();
            me.run("Updating calendar sharing", move || {
                block_on(cal::change_share(
                    &acct,
                    &paths,
                    &original,
                    person.as_ref(),
                    &email,
                    access,
                ))
                .map(|_| "Calendar sharing updated".into())
                .map_err(|e| format!("{e:#}"))
            });
        });
    }
}

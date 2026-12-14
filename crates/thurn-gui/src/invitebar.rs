//! Display invitations, responses, and cancellations in the message preview. User
//! actions send replies from the original recipient address.

use crate::Gui;
use crate::preview::Preview;
use gtk::glib;
use gtk::prelude::*;
use thurn_core::calendar::{self as cal, Calendar};
use thurn_core::invite::{self, Invite};
use std::cell::Cell;
use std::rc::Rc;

thread_local! {
    /// Reuse the last calendar when the invitation supplies no better default.
    static LAST_CAL: Cell<i64> = const { Cell::new(0) };
}

fn when(inv: &Invite) -> String {
    match (inv.start, inv.end) {
        (Some(s), Some(e)) if inv.all_day => {
            let last = (e - chrono::Duration::days(1)).date_naive();
            if last > s.date_naive() { format!("{} – {}", s.format("%a %-d %b"), last.format("%a %-d %b %Y")) } else { s.format("%a %-d %b %Y, all day").to_string() }
        }
        (Some(s), Some(e)) => format!("{} {}–{}", s.format("%a %-d %b %Y"), s.format("%H:%M"), e.format("%H:%M")),
        _ => String::new(),
    }
}

impl Gui {
    /// Hide the bar for messages without an actionable calendar part.
    pub(crate) fn set_invite(self: &Rc<Self>, p: &Preview, msg_account: Option<String>, prepared: Option<(invite::InvitationPreview, Vec<u8>)>) {
        let account = msg_account.unwrap_or_default();
        let Some((preview, headers)) = prepared else {
            while let Some(c) = p.invite.first_child() { p.invite.remove(&c); }
            p.invite.set_visible(false);
            return;
        };
        self.show_invitation(&p.invite, &account, &headers, preview, None);
    }

    fn show_invitation(self: &Rc<Self>, b: &gtk::Box, account: &str, raw: &[u8], preview: invite::InvitationPreview, selected: Option<i64>) {
        while let Some(c) = b.first_child() { b.remove(&c); }
        b.set_visible(true);
        let inv = match preview {
            invite::InvitationPreview::Complete(inv) => inv,
            invite::InvitationPreview::Incomplete(inv) => {
                let mut details = vec![inv.summary.clone(), when(&inv)];
                if inv.recurring { details.push("Repeating event".into()); }
                if let Some(org) = &inv.organizer { details.push(format!("Organizer: {}", org.addr())); }
                if !inv.location.is_empty() { details.push(inv.location); }
                details.retain(|line| !line.is_empty());
                b.append(&gtk::Label::builder().label(details.join(" · ")).xalign(0.0).wrap(true).build());
                b.append(&gtk::Label::builder().label("Calendar attachment is incomplete. Import and RSVP are unavailable.")
                    .xalign(0.0).wrap(true).css_classes(["dim", "caption"]).build());
                return;
            }
        };
        // External messages lack a receiving account. Wait for the user to choose one before
        // matching identities.
        if account.is_empty() {
            let head = gtk::Label::builder().xalign(0.0).wrap(true).build();
            head.set_markup(&format!("<b>{}</b> — this message is not in one of your accounts. Choose the account that received it:", glib::markup_escape_text(&inv.summary)));
            b.append(&head);
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            let raw: Rc<[u8]> = raw.into();
            for a in &self.cfg().accounts {
                let button = gtk::Button::with_label(&self.account_label(&a.name));
                let (gui, bar, name, raw) = (Rc::downgrade(self), b.downgrade(), a.name.clone(), raw.clone());
                let inv = inv.clone();
                button.connect_clicked(move |_| {
                    if let (Some(gui), Some(bar)) = (gui.upgrade(), bar.upgrade()) {
                        let mut selected = inv.clone();
                        selected.receiving_account = name.clone();
                        gui.show_invitation(&bar, &name, &raw, invite::InvitationPreview::Complete(selected), None);
                    }
                });
                row.append(&button);
            }
            b.append(&row);
            return;
        }
        let matches = match invite::existing(&self.pim_config(), &self.store, account, &inv.uid) {
            Ok(list) => list,
            Err(e) => { b.append(&gtk::Label::new(Some(&format!("Calendar lookup failed: {e}")))); return; }
        };
        if matches.len() > 1 && selected.is_none() && !matches!(inv.method.as_str(), "REQUEST" | "PUBLISH" | "") {
            b.append(&gtk::Label::new(Some("Choose the calendar for this invitation.")));
            let raw: Rc<[u8]> = raw.into();
            for (_, cal) in &matches {
                let button = gtk::Button::with_label(&format!("{} ({})", cal.name, cal.url));
                let (gui, bar, account, raw, id) = (Rc::downgrade(self), b.downgrade(), account.to_owned(), raw.clone(), cal.id);
                let inv = inv.clone();
                button.connect_clicked(move |_| {
                    if let (Some(gui), Some(bar)) = (gui.upgrade(), bar.upgrade()) {
                        gui.show_invitation(&bar, &account, &raw, invite::InvitationPreview::Complete(inv.clone()), Some(id));
                    }
                });
                b.append(&button);
            }
            return;
        }
        let mut candidates = matches.into_iter().filter(|(_, c)| selected.is_none_or(|id| id == c.id));
        let existing = candidates.next();
        if selected.is_some() && (candidates.next().is_some() || existing.is_none()) {
            let message = if existing.is_none() { "This event is no longer on that calendar." } else { "Multiple copies of this event were found on that calendar." };
            b.append(&gtk::Label::new(Some(message)));
            return;
        }
        let account = account.to_owned();
        let head = gtk::Label::builder().xalign(0.0).wrap(true).build();
        let what = glib::markup_escape_text(&inv.summary);
        let place = if inv.location.is_empty() { String::new() } else { format!(" · {}", glib::markup_escape_text(&inv.location)) };
        let org = inv.organizer.as_ref().map(|o| o.name.clone().unwrap_or(o.email.clone())).unwrap_or_default();
        let note = gtk::Label::builder().xalign(0.0).wrap(true).css_classes(["dim", "caption"]).build();
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let comment = inv.ical.children_named("VEVENT").next().map(|e| e.text("COMMENT")).unwrap_or_default();
        let said = if comment.trim().is_empty() { String::new() } else { format!("\n“{}”", glib::markup_escape_text(comment.trim())) };
        let comment_entry = || gtk::Entry::builder().placeholder_text("Comment (optional)").width_chars(22).build();
        match inv.method.as_str() {
            "COUNTER" => {
                let who = invite::proposer(&inv).map(|(p, _)| p.name.clone().unwrap_or(p.email)).unwrap_or_default();
                head.set_markup(&format!("<b>{}</b> proposes a new time for <b>{what}</b>: {}{said}", glib::markup_escape_text(&who), when(&inv)));
                match &existing {
                    Some((_, c)) => {
                        let calendar = c.id;
                        let ok = gtk::Button::with_label("Accept Proposal");
                        ok.add_css_class("suggested-action");
                        ok.set_tooltip_text(Some("Reschedule the event and notify attendees"));
                        let no = gtk::Button::with_label("Decline Proposal");
                        no.set_tooltip_text(Some("Keep the original time and notify the attendee"));
                        let say = comment_entry();
                        row.append(&ok);
                        row.append(&no);
                        row.append(&say);
                        note.set_text(&format!("In {}. Each button sends mail from the event's address.", c.name));
                        let (g, inv2) = (Rc::downgrade(self), inv.clone());
                        ok.connect_clicked(move |_| {
                            if let Some(g) = g.upgrade() {
                                let inv3 = inv2.clone();
                                g.invite_job("Moving the event", move |cfg, paths| thurn_core::send::block_on(invite::accept_counter(&cfg, &paths, &inv3, calendar)));
                            }
                        });
                        let (g, inv2) = (Rc::downgrade(self), inv.clone());
                        no.connect_clicked(move |_| {
                            if let Some(g) = g.upgrade() {
                                let (inv3, text) = (inv2.clone(), say.text().to_string());
                                g.invite_job("Declining the proposal", move |cfg, paths| thurn_core::send::block_on(invite::decline_counter(&cfg, &paths, &inv3, calendar, &text)));
                            }
                        });
                    }
                    None => note.set_text("Event not found in your calendars."),
                }
            }
            "DECLINECOUNTER" => {
                head.set_markup(&format!("<b>{}</b> keeps the time of <b>{what}</b> ({}){said}", glib::markup_escape_text(&org), when(&inv)));
                note.set_text("Your proposed time was declined. Nothing to do.");
            }
            "REPLY" => {
                let who: Vec<String> = inv.attendees.iter().filter(|a| inv.sender.as_ref().is_some_and(|s| s.eq_ignore_ascii_case(&a.email))).map(|a| format!("{} {}", a.name.clone().unwrap_or(a.email.clone()), a.status())).collect();
                head.set_markup(&format!("<b>{}</b> — your invitation <b>{what}</b>{said}", glib::markup_escape_text(&who.join(", "))));
                match &existing {
                    Some((_, c)) => {
                        let calendar = c.id;
                        let up = gtk::Button::with_label("Update Event");
                        up.set_tooltip_text(Some("Record the response in your calendar without sending mail"));
                        row.append(&up);
                        note.set_text(&format!("In {}.", c.name));
                        let (g, inv2) = (Rc::downgrade(self), inv.clone());
                        up.connect_clicked(move |_| {
                            if let Some(g) = g.upgrade() {
                                let inv3 = inv2.clone();
                                g.invite_job("Updating the event", move |cfg, paths| thurn_core::send::block_on(invite::apply_reply(&cfg, &paths, &inv3, calendar)));
                            }
                        });
                    }
                    None => note.set_text("Event not found in your calendars."),
                }
            }
            "CANCEL" => {
                head.set_markup(&format!("<b>{}</b> canceled <b>{what}</b> ({})", glib::markup_escape_text(&org), when(&inv)));
                match &existing {
                    Some((_, c)) => {
                        let calendar = c.id;
                        let rm = gtk::Button::with_label("Remove from Calendar");
                        rm.add_css_class("destructive-action");
                        row.append(&rm);
                        note.set_text(&format!("It's in {}. Nothing is sent.", c.name));
                        let (g, inv2) = (Rc::downgrade(self), inv.clone());
                        rm.connect_clicked(move |_| {
                            if let Some(g) = g.upgrade() {
                                let inv3 = inv2.clone();
                                g.invite_job("Removing the event", move |cfg, paths| thurn_core::send::block_on(invite::apply_cancel(&cfg, &paths, &inv3, calendar)));
                            }
                        });
                    }
                    None => note.set_text("Event not found in your calendars."),
                }
            }
            _ => {
                let from = if org.is_empty() { String::new() } else { format!(" from <b>{}</b>", glib::markup_escape_text(&org)) };
                let kind = if inv.method == "REQUEST" { "Invitation" } else { "Event" };
                head.set_markup(&format!("{kind}{from}: <b>{what}</b> — {}{place}{}", when(&inv), if inv.recurring { " (repeats)" } else { "" }));
                let me = invite::recipient(&self.cfg(), &account, raw, &inv).ok();
                // Only writable event calendars can receive an invitation.
                let cals: Vec<Calendar> = cal::visible_calendars(&self.store, &self.pim_config()).unwrap_or_default().into_iter().filter(|c| invite::eligible(&self.cfg(), c, &account)).collect();
                if cals.is_empty() {
                    note.set_text("Turn on calendars (Account Settings → Calendar) to add it.");
                } else {
                    let names: Vec<String> = cals.iter().map(|c| format!("{} ({})", c.name, self.account_label(&c.account))).collect();
                    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
                    let which = gtk::DropDown::from_strings(&refs);
                    // Prefer the event’s current calendar, then the recipient identity’s calendar, then the last selection.
                    let for_me = me.as_ref().and_then(|(a, m)| self.cfg().account(a).ok()?.identity(&m.email)?.calendar.clone()).and_then(|want| {
                        cals.iter().find(|c| format!("{}/{}", c.account, c.name) == want).or_else(|| cals.iter().find(|c| c.name == want)).map(|c| c.id)
                    });
                    let pick = existing.as_ref().map(|(_, c)| c.id).or(for_me).unwrap_or(LAST_CAL.with(Cell::get));
                    if let Some(i) = cals.iter().position(|c| c.id == pick) {
                        which.set_selected(i as u32);
                    }
                    which.set_tooltip_text(Some("Destination calendar"));
                    row.append(&which);
                    let add = gtk::Button::with_label("Add to Calendar");
                    add.set_tooltip_text(Some("Save to the selected calendar without sending a response"));
                    row.append(&add);
                    let (gui, invitation, received, identity) = (Rc::downgrade(self), inv.clone(), account.clone(), me.clone());
                    add.connect_clicked(move |_| {
                        let Some(g) = gui.upgrade() else { return };
                        let Some(target) = cals.get(which.selected() as usize).cloned() else { return };
                        LAST_CAL.with(|c| c.set(target.id));
                        let (mail, from) = identity.clone().unwrap_or_else(|| (received.clone(), thurn_core::compose::Addr { name: None, email: String::new() }));
                        let inv = invitation.clone();
                        g.invite_job("Adding to the calendar", move |cfg, paths| {
                            thurn_core::send::block_on(invite::accept_into(&cfg, &paths, &inv, &mail, &from, &target, None, ""))
                        });
                    });
                    let mut lines = vec![];
                    if let Some((_, c)) = &existing {
                        let mine = me.as_ref().and_then(|(_, m)| inv.attendees.iter().find(|a| a.email.eq_ignore_ascii_case(&m.email)));
                        let now = existing
                            .as_ref()
                            .and_then(|(o, _)| {
                                let (_, people) = invite::people(o.ical.children_named("VEVENT").next()?);
                                people.into_iter().find(|p| mine.is_some_and(|m| m.email.eq_ignore_ascii_case(&p.email)))
                            })
                            .map(|p| p.status().to_string());
                        lines.push(format!("Already in {}{}.", c.name, now.map(|s| format!(" (your answer: {s})")).unwrap_or_default()));
                    }
                    if let Some((a, m)) = &me
                        && inv.method == "REQUEST" && inv.attendees.iter().any(|p| p.email.eq_ignore_ascii_case(&m.email))
                    {
                        lines.push(format!("Adding sends no response. RSVP in the calendar to reply to {} from {} ({}).", org, m.email, self.account_label(a)));
                    }
                    if inv.attendees.len() > 1 {
                        lines.push(format!("Invited: {}", inv.attendees.iter().map(|x| format!("{} ({})", x.name.clone().unwrap_or(x.email.clone()), x.status())).collect::<Vec<_>>().join(", ")));
                    }
                    note.set_text(&lines.join("\n"));
                }
            }
        }
        b.append(&head);
        if row.first_child().is_some() {
            b.append(&row);
        }
        if !note.text().is_empty() {
            b.append(&note);
        }
    }

    /// Run network work off the GTK thread and refresh the preview on completion.
    pub(crate) fn invite_job(self: &Rc<Self>, what: &str, job: impl FnOnce(thurn_core::config::Config, thurn_core::Paths) -> anyhow::Result<String> + Send + 'static) {
        self.set_status(&format!("{what}…"), false);
        let (cfg, paths) = (self.pim_config(), self.paths.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(job(cfg, paths).map_err(|e| format!("{e:#}")));
        });
        let g = Rc::downgrade(self);
        glib::timeout_add_local(std::time::Duration::from_millis(150), move || match rx.try_recv() {
            Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
            r => {
                if let Some(g) = g.upgrade() {
                    match r {
                        Ok(Ok(msg)) => {
                            g.set_status(&msg, false);
                            g.record_activity(&format!("calendar: {msg}"), false);
                        }
                        Ok(Err(e)) => g.set_status(&e, true),
                        Err(_) => {}
                    }
                    g.show_selected_again();
                    let w = g.calwin.borrow().clone();
                    if let Some(w) = w {
                        w.refresh();
                    }
                    let a = g.calact_win.borrow().clone();
                    if let Some(a) = a {
                        a.refresh();
                    }
                }
                glib::ControlFlow::Break
            }
        });
    }
}

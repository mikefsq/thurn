//! Display invitations, responses, and cancellations in the message preview. User
//! actions send replies from the original recipient address.

use crate::Gui;
use crate::preview::{Action, Preview};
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
            let last = e.date().yesterday().unwrap_or(s.date());
            if last > s.date() { format!("{} – {}", s.strftime("%a %-d %b"), last.strftime("%a %-d %b %Y")) } else { s.strftime("%a %-d %b %Y, all day").to_string() }
        }
        (Some(s), Some(e)) => format!("{} {}–{}", s.strftime("%a %-d %b %Y"), s.strftime("%H:%M"), e.strftime("%H:%M")),
        _ => String::new(),
    }
}

/// Allocate only when this preview first displays an invitation.
pub(crate) struct Controls {
    head: gtk::Label,
    row: gtk::Box,
    which: gtk::DropDown,
    primary: Action,
    secondary: Action,
    comment: gtk::Entry,
    note: gtk::Label,
    choices: gtk::Box,
}

impl Controls {
    fn new(root: &gtk::Box) -> Self {
        let head = gtk::Label::builder().xalign(0.0).wrap(true).build();
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let which = gtk::DropDown::from_strings(&[]);
        let primary = Action::default();
        let secondary = Action::default();
        let comment = gtk::Entry::builder().placeholder_text("Comment (optional)").width_chars(22).build();
        let note = gtk::Label::builder().xalign(0.0).wrap(true).css_classes(["dim", "caption"]).build();
        let choices = gtk::Box::new(gtk::Orientation::Vertical, 4);
        row.append(&which);
        row.append(&primary.button);
        row.append(&secondary.button);
        row.append(&comment);
        root.append(&head);
        root.append(&row);
        root.append(&note);
        root.append(&choices);
        Self { head, row, which, primary, secondary, comment, note, choices }
    }

    fn clear(&self) {
        for action in [&self.primary, &self.secondary] {
            action.reset();
            action.button.set_tooltip_text(None);
            action.button.remove_css_class("suggested-action");
            action.button.remove_css_class("destructive-action");
        }
        self.which.set_visible(false);
        self.which.set_model(gtk::gio::ListModel::NONE);
        self.comment.set_text("");
        self.comment.set_visible(false);
        self.row.set_visible(false);
        self.note.set_text("");
        self.note.set_visible(false);
        while let Some(child) = self.choices.first_child() { self.choices.remove(&child); }
        self.choices.set_visible(false);
    }
}

impl Preview {
    pub(crate) fn clear_invite(&self) {
        if self.invite.get_visible() {
            self.invite.set_visible(false);
            if let Some(controls) = self.invite_controls.get() { controls.clear(); }
        }
    }
}

impl Gui {
    /// Hide the bar for messages without an actionable calendar part.
    pub(crate) fn set_invite(self: &Rc<Self>, p: &Preview, msg_account: Option<String>, prepared: Option<(invite::InvitationPreview, Vec<u8>)>) {
        let account = msg_account.unwrap_or_default();
        let Some((preview, headers)) = prepared else {
            p.clear_invite();
            return;
        };
        let controls = p.invite_controls.get_or_init(|| Rc::new(Controls::new(&p.invite)));
        self.show_invitation(controls, &account, &headers, preview, None);
        p.invite.set_visible(true);
    }

    fn show_invitation(self: &Rc<Self>, controls: &Rc<Controls>, account: &str, raw: &[u8], preview: invite::InvitationPreview, selected: Option<i64>) {
        controls.clear();
        let head = &controls.head;
        let note = &controls.note;
        let b = &controls.choices;
        let inv = match preview {
            invite::InvitationPreview::Complete(inv) => inv,
            invite::InvitationPreview::Incomplete(inv) => {
                let mut details = vec![inv.summary.clone(), when(&inv)];
                if inv.recurring { details.push("Repeating event".into()); }
                if let Some(org) = &inv.organizer { details.push(format!("Organizer: {}", org.addr())); }
                if !inv.location.is_empty() { details.push(inv.location); }
                details.retain(|line| !line.is_empty());
                head.set_text(&details.join(" · "));
                note.set_text("Calendar attachment is incomplete. Import and RSVP are unavailable.");
                note.set_visible(true);
                return;
            }
        };
        // External messages lack a receiving account. Wait for the user to choose one before
        // matching identities.
        if account.is_empty() {
            head.set_markup(&format!("<b>{}</b> — this message is not in one of your accounts. Choose the account that received it:", glib::markup_escape_text(&inv.summary)));
            b.set_visible(true);
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            let raw: Rc<[u8]> = raw.into();
            for a in &self.cfg().accounts {
                let button = gtk::Button::with_label(&self.account_label(&a.name));
                let (gui, bar, name, raw) = (Rc::downgrade(self), Rc::downgrade(controls), a.name.clone(), raw.clone());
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
            Err(e) => { head.set_text(&format!("Calendar lookup failed: {e}")); return; }
        };
        if matches.len() > 1 && selected.is_none() && !matches!(inv.method.as_str(), "REQUEST" | "PUBLISH" | "") {
            head.set_text("Choose the calendar for this invitation.");
            b.set_visible(true);
            let raw: Rc<[u8]> = raw.into();
            for (_, cal) in &matches {
                let button = gtk::Button::with_label(&format!("{} ({})", cal.name, cal.url));
                let (gui, bar, account, raw, id) = (Rc::downgrade(self), Rc::downgrade(controls), account.to_owned(), raw.clone(), cal.id);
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
            head.set_text(message);
            return;
        }
        let account = account.to_owned();
        let what = glib::markup_escape_text(&inv.summary);
        let place = if inv.location.is_empty() { String::new() } else { format!(" · {}", glib::markup_escape_text(&inv.location)) };
        let org = inv.organizer.as_ref().map(|o| o.name.clone().unwrap_or(o.email.clone())).unwrap_or_default();
        let comment = inv.ical.children_named("VEVENT").next().map(|e| e.text("COMMENT")).unwrap_or_default();
        let said = if comment.trim().is_empty() { String::new() } else { format!("\n“{}”", glib::markup_escape_text(comment.trim())) };
        match inv.method.as_str() {
            "COUNTER" => {
                let who = invite::proposer(&inv).map(|(p, _)| p.name.clone().unwrap_or(p.email)).unwrap_or_default();
                head.set_markup(&format!("<b>{}</b> proposes a new time for <b>{what}</b>: {}{said}", glib::markup_escape_text(&who), when(&inv)));
                match &existing {
                    Some((_, c)) => {
                        let calendar = c.id;
                        let ok = controls.primary.show("Accept Proposal");
                        ok.add_css_class("suggested-action");
                        ok.set_tooltip_text(Some("Reschedule the event and notify attendees"));
                        let no = controls.secondary.show("Decline Proposal");
                        no.set_tooltip_text(Some("Keep the original time and notify the attendee"));
                        let say = controls.comment.clone();
                        say.set_visible(true);
                        note.set_text(&format!("In {}. Each button sends mail from the event's address.", c.name));
                        let (g, inv2) = (Rc::downgrade(self), inv.clone());
                        controls.primary.bind(move |_| {
                            if let Some(g) = g.upgrade() {
                                let inv3 = inv2.clone();
                                g.invite_job("Moving the event", move |cfg, paths| thurn_core::send::block_on(invite::accept_counter(&cfg, &paths, &inv3, calendar)));
                            }
                        });
                        let (g, inv2) = (Rc::downgrade(self), inv.clone());
                        controls.secondary.bind(move |_| {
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
                        let up = controls.primary.show("Update Event");
                        up.set_tooltip_text(Some("Record the response in your calendar without sending mail"));
                        note.set_text(&format!("In {}.", c.name));
                        let (g, inv2) = (Rc::downgrade(self), inv.clone());
                        controls.primary.bind(move |_| {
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
                        let rm = controls.primary.show("Remove from Calendar");
                        rm.add_css_class("destructive-action");
                        note.set_text(&format!("It's in {}. Nothing is sent.", c.name));
                        let (g, inv2) = (Rc::downgrade(self), inv.clone());
                        controls.primary.bind(move |_| {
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
                    let which = controls.which.clone();
                    which.set_model(Some(&gtk::StringList::new(&refs)));
                    which.set_selected(0);
                    which.set_visible(true);
                    // Prefer the event’s current calendar, then the recipient identity’s calendar, then the last selection.
                    let for_me = me.as_ref().and_then(|(a, m)| self.cfg().account(a).ok()?.identity(&m.email)?.calendar.clone()).and_then(|want| {
                        cals.iter().find(|c| format!("{}/{}", c.account, c.name) == want).or_else(|| cals.iter().find(|c| c.name == want)).map(|c| c.id)
                    });
                    let pick = existing.as_ref().map(|(_, c)| c.id).or(for_me).unwrap_or(LAST_CAL.with(Cell::get));
                    if let Some(i) = cals.iter().position(|c| c.id == pick) {
                        which.set_selected(i as u32);
                    }
                    which.set_tooltip_text(Some("Destination calendar"));
                    let add = controls.primary.show("Add to Calendar");
                    add.set_tooltip_text(Some("Save to the selected calendar without sending a response"));
                    let (gui, invitation, received, identity) = (Rc::downgrade(self), inv.clone(), account.clone(), me.clone());
                    controls.primary.bind(move |_| {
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
        controls.row.set_visible(controls.primary.button.get_visible());
        note.set_visible(!note.text().is_empty());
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

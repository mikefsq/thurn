//! Display invitations, responses, and cancellations in the message preview. User
//! actions send replies from the original recipient address.

use crate::Gui;
use crate::preview::{Action, Preview};
use gtk::glib;
use gtk::prelude::*;
use thurn_core::calendar::{self as cal, Calendar};
use thurn_core::invite::{self, Invite};
use std::cell::{Cell, RefCell};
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
        (Some(s), _) if inv.all_day => s.strftime("%a %-d %b %Y, all day").to_string(),
        (Some(s), end) => {
            let start = s.in_zone(cal::Tz::LOCAL);
            let mut text = start.strftime("%a %-d %b %Y %H:%M").to_string();
            if let Some(end) = end {
                let end = end.in_zone(cal::Tz::LOCAL);
                let format = if end.date() == start.date() { "–%H:%M" } else { " – %a %-d %b %Y %H:%M" };
                if start.strftime("%Z").to_string() != end.strftime("%Z").to_string() {
                    text.push_str(&start.strftime(" %Z").to_string());
                }
                text.push_str(&end.strftime(format).to_string());
                text.push_str(&end.strftime(" %Z").to_string());
            } else {
                text.push_str(&start.strftime(" %Z").to_string());
            }
            text
        }
        _ => String::new(),
    }
}

struct Request {
    inv: Invite,
    account: String,
    me: Option<(String, thurn_core::compose::Addr)>,
    preferred: Cell<Option<i64>>,
}

type Destination = (Calendar, Option<cal::Object>);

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
    request: RefCell<Option<Rc<Request>>>,
    changed: RefCell<Option<glib::SignalHandlerId>>,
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
        Self { head, row, which, primary, secondary, comment, note, choices, request: RefCell::default(), changed: RefCell::default() }
    }

    fn lookup_failed(&self, error: &dyn std::fmt::Display, retry: impl Fn() + 'static) {
        self.note.set_text(&format!("Couldn’t check calendars. {error}"));
        self.note.set_visible(true);
        self.row.set_visible(true);
        self.primary.show("Check Again");
        self.primary.bind(move |_| retry());
    }

    fn clear(&self) {
        self.request.take();
        if let Some(id) = self.changed.take() { self.which.disconnect(id); }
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
        crate::dialogs::clear_box(&self.choices);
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

    fn invitation_details(&self, inv: &Invite, account: &str) -> String {
        let mut details = when(inv);
        if !account.is_empty() {
            if !details.is_empty() { details.push_str(" · "); }
            details.push_str(&self.account_label(account));
        }
        details
    }

    fn show_invitation(self: &Rc<Self>, controls: &Rc<Controls>, account: &str, raw: &[u8], preview: invite::InvitationPreview, selected: Option<i64>) {
        controls.clear();
        let head = &controls.head;
        let note = &controls.note;
        let b = &controls.choices;
        let inv = match preview {
            invite::InvitationPreview::Complete(inv) => inv,
            invite::InvitationPreview::Incomplete(inv) => {
                let mut details = vec![inv.summary.clone(), self.invitation_details(&inv, account)];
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
        let details = self.invitation_details(&inv, account);
        // External messages lack a receiving account. Wait for the user to choose one before
        // matching identities.
        if account.is_empty() {
            head.set_text(&format!("{}  {details}", inv.summary));
            note.set_visible(true);
            let cfg = self.cfg();
            if cfg.mail_accounts().next().is_none() {
                note.set_text("Add a mail account in Account Settings to handle this invitation.");
                return;
            }
            note.set_text("Choose the account that received this message.");
            b.set_visible(true);
            let row = gtk::FlowBox::builder().selection_mode(gtk::SelectionMode::None).min_children_per_line(1).build();
            let raw: Rc<[u8]> = raw.into();
            for a in cfg.mail_accounts() {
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
        if !matches!(inv.method.as_str(), "COUNTER" | "DECLINECOUNTER" | "REPLY" | "CANCEL") {
            let me = invite::recipient(&self.cfg(), account, raw, &inv).ok();
            let request = Rc::new(Request { inv, account: account.to_owned(), me, preferred: Cell::new(None) });
            self.show_request(controls, request);
            return;
        }
        let matches = match invite::existing(&self.cfg(), &self.store, account, &inv.uid) {
            Ok(list) => list,
            Err(e) => {
                head.set_text(&format!("{} · {details}", inv.summary));
                let (gui, bar) = (Rc::downgrade(self), Rc::downgrade(controls));
                let (account, raw) = (account.to_owned(), raw.to_vec());
                controls.lookup_failed(&e, move || {
                    if let (Some(gui), Some(bar)) = (gui.upgrade(), bar.upgrade()) {
                        gui.show_invitation(&bar, &account, &raw, invite::InvitationPreview::Complete(inv.clone()), None);
                    }
                });
                return;
            }
        };
        if matches.len() > 1 && selected.is_none() {
            head.set_text(&format!("{} · {details}\nChoose the calendar for this invitation.", inv.summary));
            b.set_visible(true);
            let raw: Rc<[u8]> = raw.into();
            for (_, cal) in &matches {
                let button = gtk::Button::with_label(&format!("{} ({})", cal.name, self.account_label(&cal.account)));
                button.set_tooltip_text(Some(&cal.url));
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
        let details = glib::markup_escape_text(&details);
        let what = glib::markup_escape_text(&inv.summary);
        let org = inv.organizer.as_ref().map(|o| o.name.clone().unwrap_or(o.email.clone())).unwrap_or_default();
        let comment = inv.ical.children_named("VEVENT").next().map(|e| e.text("COMMENT")).unwrap_or_default();
        let said = if comment.trim().is_empty() { String::new() } else { format!("\n“{}”", glib::markup_escape_text(comment.trim())) };
        match inv.method.as_str() {
            "COUNTER" => {
                let who = invite::proposer(&inv).map(|(p, _)| p.name.clone().unwrap_or(p.email)).unwrap_or_default();
                head.set_markup(&format!("<b>{}</b> proposes a new time for <b>{what}</b>: {}{said}", glib::markup_escape_text(&who), details));
                match &existing {
                    Some((o, c)) if inv.check_change(&self.cfg(), o).is_err() => {
                        let reason = inv.check_change(&self.cfg(), o).err().map(|e| e.to_string()).unwrap_or_default();
                        note.set_text(&format!("In {}. {reason}", c.name));
                    }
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
                head.set_markup(&format!("<b>{}</b> keeps the time of <b>{what}</b> ({}){said}", glib::markup_escape_text(&org), details));
                note.set_text("Your proposed time was declined. Nothing to do.");
            }
            "REPLY" | "CANCEL" => {
                let cancel = inv.method == "CANCEL";
                if cancel {
                    head.set_markup(&format!("Cancellation request for <b>{what}</b> ({})", details));
                } else {
                    head.set_markup(&format!("Response to <b>{what}</b> · {details}{said}"));
                }
                match existing {
                    None => note.set_text("Event not found in your calendars."),
                    Some((o, c)) => match inv.check_change(&self.cfg(), &o) {
                        Err(reason) => note.set_text(&format!("{} in {}. {reason}", o.ical.children_named("VEVENT").next().map(|e| e.text("SUMMARY")).unwrap_or_default(), c.name)),
                        Ok(()) => {
                            if cancel {
                                controls.primary.show("Remove from Calendar").add_css_class("destructive-action");
                            } else {
                                let who: Vec<_> = inv.attendees.iter().filter(|a| inv.sender.as_ref().is_some_and(|s| s.eq_ignore_ascii_case(&a.email)))
                                    .map(|a| format!("{} {}", a.name.as_ref().unwrap_or(&a.email), a.status())).collect();
                                head.set_markup(&format!("<b>{}</b> — your invitation <b>{what}</b> · {details}{said}", glib::markup_escape_text(&who.join(", "))));
                                controls.primary.show("Update Event");
                            }
                            note.set_text(&format!("In {}. Nothing is sent.", c.name));
                            let g = Rc::downgrade(self);
                            controls.primary.bind(move |_| {
                                if let Some(g) = g.upgrade() {
                                    let (inv, o) = (inv.clone(), o.clone());
                                    g.invite_job(if cancel { "Removing the event" } else { "Updating the event" },
                                        move |cfg, paths| thurn_core::send::block_on(invite::apply_change(&cfg, &paths, &inv, c.id, Some(&o))));
                                }
                            });
                        }
                    }
                }
            }
            _ => unreachable!(),
        }
        controls.row.set_visible(controls.primary.button.get_visible());
        note.set_visible(!note.text().is_empty());
    }

    /// Calendar sync can finish after the mail preview. Refresh just the invitation,
    /// leaving the body, scroll position and any reply/proposal edits alone.
    pub(crate) fn refresh_invitations(self: &Rc<Self>) {
        let refresh = |p: &Preview| {
            if let Some(bar) = p.invite_controls.get() {
                let request = bar.request.borrow().clone();
                if let Some(request) = request {
                    bar.clear();
                    self.show_request(bar, request);
                }
            }
        };
        refresh(&self.preview);
        for w in self.windows.messages.borrow().iter().filter_map(std::rc::Weak::upgrade) {
            refresh(w.pane().p);
        }
    }

    fn show_request(self: &Rc<Self>, bar: &Rc<Controls>, request: Rc<Request>) {
        bar.request.replace(Some(request.clone()));
        let inv = &request.inv;
        let org = inv.organizer.as_ref().map(|o| o.name.as_deref().unwrap_or(&o.email)).unwrap_or_default();
        let from = if org.is_empty() { String::new() } else { format!(" from <b>{}</b>", glib::markup_escape_text(org)) };
        let kind = if inv.method == "REQUEST" { "Invitation" } else { "Event" };
        let what = glib::markup_escape_text(&inv.summary);
        let place = if inv.location.is_empty() { String::new() } else { format!(" · {}", glib::markup_escape_text(&inv.location)) };
        bar.head.set_markup(&format!("{kind}{from}: <b>{what}</b> — {}{place}{}", glib::markup_escape_text(&self.invitation_details(inv, &request.account)), if inv.recurring { " (repeats)" } else { "" }));
        let targets = match invite::destinations(&self.cfg(), &self.store, &request.account, &inv.uid) {
            Ok(list) if list.is_empty() => {
                bar.note.set_text("Turn on calendars (Account Settings → Calendar) to add it.");
                bar.note.set_visible(true);
                return;
            }
            Ok(list) => list,
            Err(e) => {
                let (gui, weak) = (Rc::downgrade(self), Rc::downgrade(bar));
                bar.lookup_failed(&e, move || {
                    if let (Some(gui), Some(bar)) = (gui.upgrade(), weak.upgrade()) {
                        bar.clear();
                        gui.show_request(&bar, request.clone());
                    }
                });
                return;
            }
        };
        let names: Vec<String> = targets.iter().map(|(c, _)| format!("{} ({})", c.name, self.account_label(&c.account))).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let which = &bar.which;
        which.set_model(Some(&gtk::StringList::new(&refs)));
        let for_me = request.me.as_ref().and_then(|(a, m)| self.cfg().account(a).ok()?.identity(&m.email)?.calendar.clone());
        let pick = targets.iter().position(|(c, _)| Some(c.id) == request.preferred.get())
            .or_else(|| targets.iter().position(|(c, o)| o.is_some() && c.account == request.account))
            .or_else(|| targets.iter().position(|(_, o)| o.is_some()))
            .or_else(|| for_me.and_then(|want| targets.iter().position(|(c, _)| format!("{}/{}", c.account, c.name) == want)
                .or_else(|| targets.iter().position(|(c, _)| c.name == want))))
            .or_else(|| targets.iter().position(|(c, _)| c.id == LAST_CAL.with(Cell::get)))
            .unwrap_or(0);
        which.set_selected(pick as u32);
        which.set_visible(true);
        which.set_tooltip_text(Some("Calendar for this invitation"));
        bar.row.set_visible(true);
        self.request_action(bar, &request, &targets[pick]);
        let (gui, weak) = (Rc::downgrade(self), Rc::downgrade(bar));
        bar.changed.replace(Some(which.connect_selected_notify(move |which| {
            let Some(target) = targets.get(which.selected() as usize) else { return };
            if let (Some(g), Some(bar)) = (gui.upgrade(), weak.upgrade()) {
                request.preferred.set(Some(target.0.id));
                g.request_action(&bar, &request, target);
            }
        })));
    }

    fn request_action(self: &Rc<Self>, bar: &Controls, request: &Rc<Request>, (cal, saved): &Destination) {
        bar.primary.reset();
        bar.secondary.reset();
        let inv = &request.inv;
        let mut lines = Vec::new();
        let mut people = inv.attendees.clone();
        if let Some(obj) = saved {
            let (gui, req, calendar, id) = (Rc::downgrade(self), request.clone(), cal.id, obj.id);
            bar.primary.show("Show in Calendar").set_tooltip_text(Some("Open the saved event"));
            bar.primary.bind(move |_| {
                if let Some(g) = gui.upgrade() { g.show_calendar_invitation(calendar, id, &req.inv); }
            });
            if let Some(event) = obj.ical.children_named("VEVENT").find(|e| e.text("UID") == inv.uid) {
                let (_, saved_people) = invite::people(event);
                if !saved_people.is_empty() { people = saved_people; }
            }
            let answer = request.me.as_ref().and_then(|(_, m)| people.iter().find(|p| p.email.eq_ignore_ascii_case(&m.email)));
            lines.push(format!("Already in {}{}.", cal.name, answer.map(|p| format!(" (your answer: {})", p.status())).unwrap_or_default()));
        } else if let Some((a, m)) = &request.me
            && inv.method == "REQUEST" && inv.attendees.iter().any(|p| p.email.eq_ignore_ascii_case(&m.email))
        {
            lines.push(format!("Adding sends no response. RSVP in the calendar to reply from {} ({}).", m.email, self.account_label(a)));
        }
        let save = match saved {
            None => Some((&bar.primary, "Add to Calendar")),
            Some(o) if invite::can_update(&self.cfg(), inv, cal, o) => Some((&bar.secondary, "Update Event")),
            Some(o) => {
                if let Some(reason) = invite::update_refused(&self.cfg(), inv, cal, o) {
                    lines.push(format!("This message has a newer version of the event, which is not applied. {reason}."));
                }
                None
            }
        };
        if let Some((action, label)) = save {
            action.show(label).set_tooltip_text(Some("Save to the selected calendar without sending a response"));
            let (gui, req, target, id) = (Rc::downgrade(self), request.clone(), cal.clone(), saved.as_ref().map(|o| o.id));
            action.bind(move |button| {
                let Some(g) = gui.upgrade() else { return };
                button.set_sensitive(false);
                LAST_CAL.with(|c| c.set(target.id));
                let (mail, from) = req.me.clone().unwrap_or_else(|| (req.account.clone(), thurn_core::compose::Addr { name: None, email: String::new() }));
                let (inv, target) = (req.inv.clone(), target.clone());
                g.invite_job("Saving to the calendar", move |cfg, paths| {
                    thurn_core::send::block_on(invite::save_from_preview(&cfg, &paths, &inv, &mail, &from, &target, id))
                });
            });
        }
        if people.len() > 1 {
            lines.push(format!("Invited: {}", people.iter().map(|x| format!("{} ({})", x.name.as_deref().unwrap_or(&x.email), x.status())).collect::<Vec<_>>().join(", ")));
        }
        bar.note.set_text(&lines.join("\n"));
        bar.note.set_visible(!lines.is_empty());
    }

    /// Run network work off the GTK thread and refresh the preview on completion.
    pub(crate) fn invite_job(self: &Rc<Self>, what: &str, job: impl FnOnce(std::sync::Arc<thurn_core::config::Config>, thurn_core::Paths) -> anyhow::Result<String> + Send + 'static) {
        self.set_status(&format!("{what}…"), false);
        let (cfg, paths) = (self.cfg(), self.paths.clone());
        let g = Rc::downgrade(self);
        crate::jobs::run("invitation", move || job(cfg, paths).map_err(|e| format!("{e:#}")), move |r| {
            let Some(g) = g.upgrade() else { return };
            match r {
                Ok(msg) => {
                    g.set_status(&msg, false);
                    g.record_activity(&format!("calendar: {msg}"), false);
                }
                Err(e) => g.set_status(&e, true),
            }
            g.refresh_invitations();
            if g.preview.invite.get_visible() && g.preview.invite_controls.get().is_some_and(|bar| bar.request.borrow().is_none()) {
                g.show_selected_again();
            }
            let w = g.windows.calendar.borrow().clone();
            if let Some(w) = w {
                w.reload();
            }
            let a = g.windows.cal_activity.borrow().clone();
            if let Some(a) = a {
                a.refresh();
            }
        });
    }
}

//! Invitations, answers and cancellations. Only a click sends mail, from the invited address.
use super::{links::{escape, markdown}, pane::{Pane, model, on}};
use crate::{Gui, ui::mail::{Choice, Invitation}};
use slint::SharedString;
use std::{cell::{Cell, RefCell}, rc::Rc, sync::Arc};
use thurn_app::{config::Config, events::text::invitation_time, jobs, runtime};
use thurn_mail::{compose::Addr, send::block_on};
use thurn_pim::{calendar::{Calendar, Object}, invite::{self, InvitationPreview, Invite}};

thread_local! {
    /// Used when the invitation suggests no calendar.
    static LAST: Cell<i64> = const { Cell::new(0) };
}

pub struct Request {
    inv: Invite,
    account: String,
    me: Option<(String, Addr)>,
    preferred: Cell<Option<i64>>,
}

type Act = Rc<dyn Fn(&Rc<Pane>, &Rc<Gui>)>;

#[derive(Default)]
pub struct State {
    /// Kept for a new look after a calendar sync.
    request: RefCell<Option<Rc<Request>>>,
    targets: RefCell<Vec<(Calendar, Option<Object>)>>,
    primary: RefCell<Option<Act>>,
    secondary: RefCell<Option<Act>>,
    choices: RefCell<Vec<Act>>,
}

pub fn connect(pane: &Rc<Pane>) {
    fn run(p: &Rc<Pane>, act: Option<Act>) { if let (Some(act), Some(g)) = (act, p.gui.upgrade()) { act(p, &g); } }
    on!(pane, on_invite_primary, |p| { let act = p.invite.primary.borrow().clone(); run(&p, act) });
    on!(pane, on_invite_secondary, |p| { let act = p.invite.secondary.borrow().clone(); run(&p, act) });
    on!(pane, on_invite_choice, |p, i| { let act = p.invite.choices.borrow().get(i as usize).cloned(); run(&p, act) });
    on!(pane, on_calendar_picked, |p, i| p.pick_calendar(i as usize));
}

fn bold(text: &str) -> String {
    let text = text.trim();
    if text.is_empty() { String::new() } else { format!("**{}**", escape(text)) }
}

/// Text between two marks. Line starts stay ordinary text.
fn plain(text: &str) -> String { escape(&format!(".{text}"))[2..].to_owned() }

fn details(g: &Gui, inv: &Invite, account: &str) -> String {
    let mut text = invitation_time(inv);
    if !account.is_empty() {
        if !text.is_empty() { text.push_str(" · "); }
        text.push_str(&g.account_label(account));
    }
    text
}

fn act(run: impl Fn(&Rc<Pane>, &Rc<Gui>) + 'static) -> Option<Act> { Some(Rc::new(run)) }

impl Pane {
    pub fn clear_invite(&self) {
        let s = &self.invite;
        s.request.take();
        s.targets.take();
        s.primary.take();
        s.secondary.take();
        s.choices.take();
        self.ui.set_invited(false);
        self.ui.set_invite(Invitation::default());
        self.ui.set_comment("".into());
    }

    pub fn set_invite(self: &Rc<Self>, g: &Rc<Gui>, account: Option<String>, prepared: Option<(InvitationPreview, Vec<u8>)>) {
        self.clear_invite();
        if let Some((preview, headers)) = prepared { self.show_invitation(g, account.as_deref().unwrap_or_default(), &headers.into(), preview, None); }
    }

    fn put(&self, bar: Invitation, primary: Option<Act>, secondary: Option<Act>) {
        self.invite.primary.replace(primary);
        self.invite.secondary.replace(secondary);
        self.ui.set_invite(bar);
        self.ui.set_invited(true);
    }

    fn put_choices(&self, bar: Invitation, choices: Vec<(Choice, Act)>) {
        let (labels, acts): (Vec<_>, Vec<_>) = choices.into_iter().unzip();
        self.invite.choices.replace(acts);
        self.put(Invitation { choices: model(labels), ..bar }, None, None);
    }

    fn show_invitation(self: &Rc<Self>, g: &Rc<Gui>, account: &str, raw: &Rc<[u8]>, preview: InvitationPreview, selected: Option<i64>) {
        self.clear_invite();
        let bar = |head: String, note: String| Invitation { head: markdown(&head), note: note.into(), enabled: true, ..Default::default() };
        let inv = match preview {
            InvitationPreview::Complete(inv) => inv,
            InvitationPreview::Incomplete(inv) => {
                let mut lines = vec![inv.summary.clone(), details(g, &inv, account)];
                if inv.recurring { lines.push("Repeating event".into()); }
                if let Some(org) = &inv.organizer { lines.push(format!("Organizer: {}", org.addr())); }
                lines.push(inv.location);
                lines.retain(|l| !l.is_empty());
                return self.put(bar(escape(&lines.join(" · ")), "Calendar attachment is incomplete. Import and RSVP are unavailable.".into()), None, None);
            }
        };
        let when = details(g, &inv, account);
        // A file has no receiving account.
        if account.is_empty() {
            let head = escape(&format!("{}  {when}", inv.summary));
            let cfg = g.cfg();
            if cfg.mail_accounts().next().is_none() {
                return self.put(bar(head, "Add a mail account in Account Settings to handle this invitation.".into()), None, None);
            }
            let choices = cfg.mail_accounts().map(|a| {
                let (name, raw) = (a.name.clone(), raw.clone());
                let mut chosen = inv.clone();
                chosen.receiving_account = name.clone();
                let run: Act = Rc::new(move |p, g| p.show_invitation(g, &name, &raw, InvitationPreview::Complete(chosen.clone()), None));
                (Choice { label: g.account_label(&a.name).into(), tip: "".into() }, run)
            }).collect();
            return self.put_choices(bar(head, "Choose the account that received this message.".into()), choices);
        }
        if !matches!(inv.method.as_str(), "COUNTER" | "DECLINECOUNTER" | "REPLY" | "CANCEL") {
            let me = invite::recipient(&g.cfg(), account, raw, &inv).ok();
            return self.show_request(g, Rc::new(Request { inv, account: account.into(), me, preferred: Cell::new(None) }));
        }
        let matches = match invite::existing(&g.cfg(), &g.store, account, &inv.uid) {
            Ok(list) => list,
            Err(e) => {
                let head = escape(&format!("{} · {when}", inv.summary));
                let (account, raw) = (account.to_owned(), raw.clone());
                let retry = act(move |p, g| p.show_invitation(g, &account, &raw, InvitationPreview::Complete(inv.clone()), None));
                return self.lookup_failed(bar(head, String::new()), &e, retry);
            }
        };
        if matches.len() > 1 && selected.is_none() {
            let choices = matches.iter().map(|(_, cal)| {
                let (account, raw, inv, id) = (account.to_owned(), raw.clone(), inv.clone(), cal.id);
                let run: Act = Rc::new(move |p, g| p.show_invitation(g, &account, &raw, InvitationPreview::Complete(inv.clone()), Some(id)));
                (Choice { label: format!("{} ({})", cal.name, g.account_label(&cal.account)).into(), tip: cal.url.as_str().into() }, run)
            }).collect();
            return self.put_choices(bar(escape(&format!("{} · {when}\nChoose the calendar for this invitation.", inv.summary)), String::new()), choices);
        }
        let mut candidates = matches.into_iter().filter(|(_, c)| selected.is_none_or(|id| id == c.id));
        let existing = candidates.next();
        if selected.is_some() && (candidates.next().is_some() || existing.is_none()) {
            let head = if existing.is_none() { "This event is no longer on that calendar." } else { "Multiple copies of this event were found on that calendar." };
            return self.put(bar(escape(head), String::new()), None, None);
        }
        self.show_change(g, inv, existing, &when);
    }

    /// Counter proposal, its refusal, an answer, or a cancellation.
    fn show_change(&self, g: &Rc<Gui>, inv: Invite, existing: Option<(Object, Calendar)>, when: &str) {
        let what = bold(&inv.summary);
        let comment = inv.ical.children_named("VEVENT").next().map(|e| e.text("COMMENT")).unwrap_or_default();
        let said = if comment.trim().is_empty() { String::new() } else { plain(&format!("\n“{}”", comment.trim())) };
        let when = plain(when);
        let mut bar = Invitation { enabled: true, ..Default::default() };
        let (mut primary, mut secondary) = (None, None);
        const MISSING: &str = "Event not found in your calendars.";
        match inv.method.as_str() {
            "COUNTER" => {
                let who = invite::proposer(&inv).map(|(p, _)| p.name.clone().unwrap_or(p.email)).unwrap_or_default();
                bar.head = markdown(&format!("{} proposes a new time for {what}: {when}{said}", bold(&who)));
                match existing {
                    None => bar.note = MISSING.into(),
                    Some((o, c)) => match inv.check_change(&g.cfg(), &o) {
                        Err(reason) => bar.note = format!("In {}. {reason}", c.name).into(),
                        Ok(()) => {
                            bar.primary = "Accept Proposal".into();
                            bar.primary_tip = "Reschedule the event and notify attendees".into();
                            bar.suggested = true;
                            bar.secondary = "Decline Proposal".into();
                            bar.secondary_tip = "Keep the original time and notify the attendee".into();
                            bar.ask_comment = true;
                            bar.note = format!("In {}. Each button sends mail from the event's address.", c.name).into();
                            let (id, yes, no) = (c.id, inv.clone(), inv);
                            primary = act(move |_, g| {
                                let inv = yes.clone();
                                g.invite_job("Moving the event", move |cfg, paths| block_on(invite::accept_counter(&cfg, &paths, &inv, id)));
                            });
                            secondary = act(move |p, g| {
                                let (inv, text) = (no.clone(), p.ui.get_comment());
                                g.invite_job("Declining the proposal", move |cfg, paths| block_on(invite::decline_counter(&cfg, &paths, &inv, id, &text)));
                            });
                        }
                    },
                }
            }
            "DECLINECOUNTER" => {
                let org = inv.organizer.as_ref().map(|o| o.name.clone().unwrap_or(o.email.clone())).unwrap_or_default();
                bar.head = markdown(&format!("{} keeps the time of {what} \\({when}\\){said}", bold(&org)));
                bar.note = "Your proposed time was declined. Nothing to do.".into();
            }
            _ => {
                let cancel = inv.method == "CANCEL";
                bar.head = markdown(&if cancel { format!("Cancellation request for {what} \\({when}\\)") } else { format!("Response to {what} · {when}{said}") });
                match existing {
                    None => bar.note = MISSING.into(),
                    Some((o, c)) => match inv.check_change(&g.cfg(), &o) {
                        Err(reason) => bar.note = format!("{} in {}. {reason}",
                            o.ical.children_named("VEVENT").next().map(|e| e.text("SUMMARY")).unwrap_or_default(), c.name).into(),
                        Ok(()) => {
                            if !cancel {
                                let who: Vec<_> = inv.attendees.iter().filter(|a| inv.sender.as_ref().is_some_and(|s| s.eq_ignore_ascii_case(&a.email)))
                                    .map(|a| format!("{} {}", a.name.as_ref().unwrap_or(&a.email), a.status())).collect();
                                bar.head = markdown(&format!("{} — your invitation {what} · {when}{said}", bold(&who.join(", "))));
                            }
                            bar.primary = if cancel { "Remove from Calendar" } else { "Update Event" }.into();
                            bar.note = format!("In {}. Nothing is sent.", c.name).into();
                            primary = act(move |_, g| {
                                let (inv, o, id) = (inv.clone(), o.clone(), c.id);
                                g.invite_job(if cancel { "Removing the event" } else { "Updating the event" },
                                    move |cfg, paths| block_on(invite::apply_change(&cfg, &paths, &inv, id, Some(&o))));
                            });
                        }
                    },
                }
            }
        }
        self.put(bar, primary, secondary);
    }

    fn lookup_failed(&self, mut bar: Invitation, error: &dyn std::fmt::Display, retry: Option<Act>) {
        bar.note = format!("Couldn’t check calendars. {error}").into();
        bar.primary = "Check Again".into();
        self.put(bar, retry, None);
    }

    /// Calendars changed. Body, scroll position and a typed comment stay.
    pub fn refresh_invite(self: &Rc<Self>, g: &Rc<Gui>) {
        let request = self.invite.request.borrow().clone();
        if let Some(request) = request { self.show_request(g, request); }
    }

    fn show_request(self: &Rc<Self>, g: &Rc<Gui>, request: Rc<Request>) {
        self.invite.request.replace(Some(request.clone()));
        let (inv, cfg) = (&request.inv, g.cfg());
        let org = inv.organizer.as_ref().map(|o| o.name.as_deref().unwrap_or(&o.email)).unwrap_or_default();
        let from = if org.is_empty() { String::new() } else { format!(" from {}", bold(org)) };
        let kind = if inv.method == "REQUEST" { "Invitation" } else { "Event" };
        let place = if inv.location.is_empty() { String::new() } else { format!(" · {}", inv.location) };
        let rest = format!(" — {}{place}{}", details(g, inv, &request.account), if inv.recurring { " (repeats)" } else { "" });
        let mut bar = Invitation { head: markdown(&format!("{kind}{from}: {}{}", bold(&inv.summary), plain(&rest))), enabled: true, ..Default::default() };
        let targets = match invite::destinations(&cfg, &g.store, &request.account, &inv.uid) {
            Ok(list) if list.is_empty() => {
                bar.note = "Turn on calendars (Account Settings → Calendar) to add it.".into();
                return self.put(bar, None, None);
            }
            Ok(list) => list,
            Err(e) => return self.lookup_failed(bar, &e, act(move |p, g| p.show_request(g, request.clone()))),
        };
        let mine = request.me.as_ref().and_then(|(a, m)| cfg.account(a).ok()?.identity(&m.email)?.calendar.clone());
        let pick = targets.iter().position(|(c, _)| Some(c.id) == request.preferred.get())
            .or_else(|| targets.iter().position(|(c, o)| o.is_some() && c.account == request.account))
            .or_else(|| targets.iter().position(|(_, o)| o.is_some()))
            .or_else(|| mine.and_then(|want| targets.iter().position(|(c, _)| format!("{}/{}", c.account, c.name) == want)
                .or_else(|| targets.iter().position(|(c, _)| c.name == want))))
            .or_else(|| targets.iter().position(|(c, _)| c.id == LAST.get()))
            .unwrap_or(0);
        bar.calendars = model(targets.iter().map(|(c, _)| SharedString::from(format!("{} ({})", c.name, g.account_label(&c.account)))));
        bar.calendar = pick as i32;
        self.invite.targets.replace(targets);
        self.show_target(g, &request, bar, pick);
    }

    fn pick_calendar(self: &Rc<Self>, index: usize) {
        let (Some(g), Some(request)) = (self.gui.upgrade(), self.invite.request.borrow().clone()) else { return };
        let Some(id) = self.invite.targets.borrow().get(index).map(|(c, _)| c.id) else { return };
        request.preferred.set(Some(id));
        let old = self.ui.get_invite();
        let bar = Invitation { head: old.head, calendars: old.calendars, calendar: index as i32, enabled: true, ..Default::default() };
        self.show_target(&g, &request, bar, index);
    }

    /// Buttons and notes for one calendar.
    fn show_target(&self, g: &Rc<Gui>, request: &Rc<Request>, mut bar: Invitation, index: usize) {
        let Some((cal, saved)) = self.invite.targets.borrow().get(index).cloned() else { return };
        let (inv, cfg) = (&request.inv, g.cfg());
        let (mut lines, mut people) = (Vec::new(), inv.attendees.clone());
        let (mut primary, mut secondary) = (None, None);
        if let Some(obj) = &saved {
            bar.primary = "Show in Calendar".into();
            bar.primary_tip = "Open the saved event".into();
            let (shown, calendar, id) = (request.clone(), cal.id, obj.id);
            primary = act(move |_, g| { g.calendar_invitation(calendar, id, &shown.inv); });
            if let Some(event) = obj.ical.children_named("VEVENT").find(|e| e.text("UID") == inv.uid) {
                let (_, stored) = invite::people(event);
                if !stored.is_empty() { people = stored; }
            }
            let answer = request.me.as_ref().and_then(|(_, m)| people.iter().find(|p| p.email.eq_ignore_ascii_case(&m.email)));
            lines.push(format!("Already in {}{}.", cal.name, answer.map(|p| format!(" (your answer: {})", p.status())).unwrap_or_default()));
        } else if let Some((account, m)) = &request.me && inv.method == "REQUEST" && inv.attendees.iter().any(|p| p.email.eq_ignore_ascii_case(&m.email)) {
            lines.push(format!("Adding sends no response. RSVP in the calendar to reply from {} ({}).", m.email, g.account_label(account)));
        }
        const SAVE: &str = "Save to the selected calendar without sending a response";
        let (request, target, id) = (request.clone(), cal.clone(), saved.as_ref().map(|o| o.id));
        let save = act(move |p, g| {
            let mut bar = p.ui.get_invite();
            bar.enabled = false;
            p.ui.set_invite(bar);
            LAST.set(target.id);
            let (mail, from) = request.me.clone().unwrap_or_else(|| (request.account.clone(), Addr { name: None, email: String::new() }));
            let (inv, target) = (request.inv.clone(), target.clone());
            g.invite_job("Saving to the calendar", move |cfg, paths| block_on(invite::save_from_preview(&cfg, &paths, &inv, &mail, &from, &target, id)));
        });
        match &saved {
            None => (bar.primary, bar.primary_tip, primary) = ("Add to Calendar".into(), SAVE.into(), save),
            Some(o) if invite::can_update(&cfg, inv, &cal, o) => (bar.secondary, bar.secondary_tip, secondary) = ("Update Event".into(), SAVE.into(), save),
            Some(o) => if let Some(reason) = invite::update_refused(&cfg, inv, &cal, o) {
                lines.push(format!("This message has a newer version of the event, which is not applied. {reason}."));
            },
        }
        if people.len() > 1 {
            lines.push(format!("Invited: {}", people.iter().map(|x| format!("{} ({})", x.name.as_deref().unwrap_or(&x.email), x.status())).collect::<Vec<_>>().join(", ")));
        }
        bar.note = lines.join("\n").into();
        self.put(bar, primary, secondary);
    }

    /// Bar whose buttons depend on the stored event, not on a kept request.
    fn invite_stale(&self) -> bool { self.ui.get_invited() && self.invite.request.borrow().is_none() }
}

impl Gui {
    /// Calendar work off the main thread. Shown invitations follow the result.
    fn invite_job(self: &Rc<Self>, what: &str, job: impl FnOnce(Arc<Config>, thurn_base::Paths) -> anyhow::Result<String> + Send + 'static) {
        self.status(&format!("{what}…"), false);
        let (cfg, paths, weak) = (self.cfg(), self.paths.clone(), self.weak());
        runtime::spawn(async move {
            let result = jobs::work("invitation", move || job(cfg, paths)).await;
            let Some(g) = weak.upgrade() else { return };
            match result {
                Ok(Ok(text)) => {
                    g.status(&text, false);
                    g.record_activity(&format!("calendar: {text}"), false);
                }
                Ok(Err(e)) => g.status(&format!("{e:#}"), true),
                Err(e) => g.status(&e, true),
            }
            super::calendar_synced(&g);
            if super::main(&g).is_some_and(|p| p.invite_stale()) { super::refresh_message(&g); }
            g.calendar_reload();
        });
    }
}

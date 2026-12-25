//! Incoming invitations share a target policy and one worker across mail and calendar.
use crate::{
    App, Paths,
    calendar::{Calendar, Object},
    compose::Addr,
    config::Config,
    jobs, runtime,
    send::block_on,
};
use thurn_pim::invite::{self, Elsewhere, Invite};

/// Prefer an explicit choice, then an existing copy, then the recipient's calendar.
pub fn select(
    cfg: &Config,
    targets: &[(Calendar, Option<Object>)],
    account: &str,
    identity: Option<&(String, Addr)>,
    preferred: Option<i64>,
    last: i64,
) -> usize {
    let mine =
        identity.and_then(|(a, m)| cfg.account(a).ok()?.identity(&m.email)?.calendar.clone());
    targets
        .iter()
        .position(|(c, _)| Some(c.id) == preferred)
        .or_else(|| {
            targets
                .iter()
                .position(|(c, o)| o.is_some() && c.account == account)
        })
        .or_else(|| targets.iter().position(|(_, o)| o.is_some()))
        .or_else(|| {
            mine.and_then(|want| {
                targets
                    .iter()
                    .position(|(c, _)| format!("{}/{}", c.account, c.name) == want)
                    .or_else(|| targets.iter().position(|(c, _)| c.name == want))
            })
        })
        .or_else(|| targets.iter().position(|(c, _)| c.id == last))
        .unwrap_or(0)
}

pub enum Offer {
    Add,
    Update,
    Keep(Option<String>),
}
pub fn offer(cfg: &Config, inv: &Invite, cal: &Calendar, saved: Option<&Object>) -> Offer {
    match saved {
        None => Offer::Add,
        Some(o) if invite::can_update(cfg, inv, cal, o) => Offer::Update,
        Some(o) => Offer::Keep(invite::update_refused(cfg, inv, cal, o)),
    }
}

type Work = Box<dyn FnOnce(&Config, &Paths) -> anyhow::Result<String> + Send>;
pub struct Job(&'static str, Work);

impl Job {
    pub fn proposal(inv: Invite, calendar: i64, decline: Option<String>) -> Self {
        let label = if decline.is_some() {
            "Declining the proposal"
        } else {
            "Moving the event"
        };
        Self(
            label,
            Box::new(move |cfg, paths| match decline {
                Some(text) => block_on(invite::decline_counter(cfg, paths, &inv, calendar, &text)),
                None => block_on(invite::accept_counter(cfg, paths, &inv, calendar)),
            }),
        )
    }
    pub fn apply(inv: Invite, calendar: i64, object: Object) -> Self {
        let label = if inv.method == "CANCEL" {
            "Removing the event"
        } else {
            "Updating the event"
        };
        Self(
            label,
            Box::new(move |cfg, paths| {
                block_on(invite::apply_change(
                    cfg,
                    paths,
                    &inv,
                    calendar,
                    Some(&object),
                ))
            }),
        )
    }
    pub fn save(
        inv: Invite,
        account: &str,
        identity: Option<(String, Addr)>,
        target: Calendar,
        saved: Option<i64>,
    ) -> Self {
        let (mail, from) = identity.unwrap_or_else(|| {
            (
                account.to_owned(),
                Addr {
                    name: None,
                    email: String::new(),
                },
            )
        });
        Self(
            "Saving to the calendar",
            Box::new(move |cfg, paths| {
                block_on(invite::save_from_preview(
                    cfg, paths, &inv, &mail, &from, &target, saved,
                ))
            }),
        )
    }
    pub fn elsewhere(answer: Elsewhere) -> Self {
        Self(
            "Sending your answer",
            Box::new(move |cfg, paths| block_on(invite::send_elsewhere(cfg, paths, &answer))),
        )
    }
}

impl App {
    pub fn run_invitation(&self, job: Job, refresh: impl FnOnce() + 'static) {
        let Job(label, work) = job;
        self.set_status(&format!("{label}…"), false);
        let (cfg, paths, weak) = (self.cfg(), self.paths.clone(), self.weak.clone());
        runtime::spawn(async move {
            let result = jobs::work("invitation", move || {
                work(&cfg, &paths).map_err(|e| format!("{e:#}"))
            })
            .await
            .and_then(|r| r);
            let Some(app) = weak.upgrade() else { return };
            match result {
                Ok(text) => {
                    app.set_status(&text, false);
                    app.record_activity(&format!("calendar: {text}"), false);
                }
                Err(e) => app.set_status(&e, true),
            }
            refresh();
        });
    }
}

/// Proposed times are in the user's local zone and must survive clock changes.
pub struct Proposal {
    start: jiff::Timestamp,
    end: jiff::Timestamp,
}

impl Proposal {
    pub fn parse(start: &str, end: &str) -> Result<Self, &'static str> {
        let read = |text: &str| {
            jiff::civil::DateTime::strptime("%Y-%m-%d %H:%M", text.trim())
                .ok()
                .and_then(|t| crate::calendar::Tz::LOCAL.strict(t))
                .ok_or("Use times like 2026-12-10 15:00")
        };
        let (start, end) = (read(start)?, read(end)?);
        if end <= start {
            return Err("Choose an end after the start.");
        }
        Ok(Self { start, end })
    }
    pub fn send(
        &self,
        cfg: &Config,
        paths: &Paths,
        o: &Object,
        c: &Calendar,
        occ: &crate::calendar::Occurrence,
        text: &str,
    ) -> Result<String, String> {
        let instance = occ.instance.filter(|_| occ.recurring);
        block_on(invite::propose(
            cfg,
            paths,
            o,
            c,
            &occ.uid,
            instance,
            occ.end - occ.start,
            self.start,
            self.end,
            text,
        ))
        .map_err(|e| format!("{e:#}"))
    }
}

pub fn recipient(text: &str) -> Result<Addr, &'static str> {
    let mut list = crate::compose::parse_addrs(text);
    if list.len() != 1 {
        return Err("Enter one recipient address.");
    }
    Ok(list.remove(0))
}

pub fn delegate(
    cfg: &Config,
    paths: &Paths,
    o: &Object,
    c: &Calendar,
    to: &Addr,
    text: &str,
) -> Result<String, String> {
    block_on(invite::delegate(cfg, paths, o, c, to, text)).map_err(|e| format!("{e:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn proposals_and_delegates_are_validated_before_sending() {
        assert!(Proposal::parse("2026-12-10 11:30", "2026-12-10 12:30").is_ok());
        assert!(Proposal::parse("2026-12-10 11:30", "2026-12-10 11:30").is_err());
        assert!(Proposal::parse("noon", "2026-12-10 11:30").is_err());
        assert!(recipient("one@example.org").is_ok());
        assert!(recipient("one@example.org,two@example.org").is_err());
    }

    #[test]
    fn explicit_calendar_takes_priority_over_last_choice() -> anyhow::Result<()> {
        let s = crate::headless::Session::new(0)?;
        for name in ["Work", "Personal"] {
            crate::store::local_pim::create_calendar(&s.app.paths, name, "")?;
        }
        let lists: Vec<_> = crate::calendar::calendars(&s.db)?
            .into_iter()
            .map(|c| (c, None))
            .collect();
        let cfg = s.app.cfg();
        let last = lists[1].0.id;
        assert_eq!(select(&cfg, &lists, "first", None, None, last), 1);
        assert_eq!(
            select(&cfg, &lists, "first", None, Some(lists[0].0.id), last),
            0
        );
        Ok(())
    }
}

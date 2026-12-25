//! Event operations are prepared before confirmation and executed on a worker.
use super::{
    save::{Guests, Scope, Target},
    text::meeting_notice,
};
use crate::{
    Paths,
    calendar::{self as cal, Calendar, Edit, Object, Occurrence},
    config::Config,
    send::block_on,
};
use thurn_pim::{graph_calendar::is_graph, invite};

pub struct Change {
    pub existing: Option<(Object, Occurrence)>,
    pub edit: Edit,
    pub scope: Scope,
    pub guests: Option<Guests>,
    pub send: bool,
}

pub struct Save {
    change: Change,
    from: Target,
    to: Option<Target>,
}

impl Change {
    pub fn prepare(
        self,
        cfg: &Config,
        paths: &Paths,
        source: Calendar,
        destination: Calendar,
    ) -> Result<Save, &'static str> {
        let target = |calendar: Calendar| {
            let account = cfg
                .pim_account(&calendar.account)
                .map_err(|_| "Calendar account unavailable.")?;
            Ok::<_, &'static str>(Target {
                cfg: cfg.clone(),
                paths: paths.clone(),
                account,
                calendar,
            })
        };
        let to = (source.id != destination.id)
            .then(|| target(destination))
            .transpose()?;
        Ok(Save {
            change: self,
            from: target(source)?,
            to,
        })
    }
}

impl Save {
    pub fn action(&self) -> &'static str {
        if self.to.is_some() {
            "Moving"
        } else {
            "Saving"
        }
    }
    pub fn warning(&self) -> Option<&'static str> {
        let to = self.to.as_ref()?;
        let (_, occ) = self.change.existing.as_ref()?;
        if is_graph(&self.from.calendar) {
            Some(
                "Exchange may delete newer changes to the original. The copy will no longer receive updates from the organizer.",
            )
        } else if occ.meeting && is_graph(&to.calendar) {
            Some(
                "The meeting will be copied and the original deleted. The copy will no longer receive updates from the organizer.",
            )
        } else {
            None
        }
    }

    pub fn run(self) -> Result<String, String> {
        let Change {
            existing,
            mut edit,
            scope,
            guests,
            send,
        } = self.change;
        let Some((mut obj, occ)) = existing else {
            return self.from.create(&edit, &guests, send);
        };
        let Some(to) = self.to else {
            return self.from.update(&obj, &occ, edit, scope, &guests, send);
        };
        // Moving an occurrence always transfers the series.
        if occ.recurring {
            cal::anchor_series_edit(&obj, &occ, &mut edit);
        }
        obj.graph.overwrite = is_graph(&self.from.calendar);
        self.from.move_to(&to, &obj, &occ.uid, &edit, &guests, send)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Removal {
    One,
    Following,
    Entire,
    Notify,
}

impl Removal {
    pub fn choices(recurring: bool, invited_me: bool, guests: bool) -> &'static [Self] {
        if recurring {
            &[Self::One, Self::Following, Self::Entire]
        } else if !invited_me && guests {
            &[Self::Entire, Self::Notify]
        } else {
            &[Self::Entire]
        }
    }
}

pub struct Deletion {
    pub title: String,
    pub detail: String,
    pub buttons: Vec<&'static str>,
    choices: &'static [Removal],
    object: Object,
    occurrence: Occurrence,
    calendar: Calendar,
}

impl Deletion {
    pub fn new(
        object: Object,
        occurrence: Occurrence,
        calendar: Calendar,
        invited_me: bool,
        guests: bool,
    ) -> Self {
        let choices = Removal::choices(occurrence.recurring, invited_me, guests);
        let mut buttons = vec!["Cancel"];
        buttons.extend(choices.iter().map(|choice| match choice {
            Removal::One => "This Occurrence",
            Removal::Following => "This and Following",
            Removal::Notify => "Delete and Notify",
            Removal::Entire if occurrence.recurring => "Entire Series",
            Removal::Entire if choices.contains(&Removal::Notify) => "Delete Only",
            Removal::Entire => "Delete",
        }));
        let title = format!(
            "{} {}?",
            if invited_me {
                "Remove your copy of"
            } else {
                "Delete"
            },
            occurrence.summary
        );
        let mut detail = meeting_notice(&object, &occurrence, &calendar);
        detail.push_str(if calendar.is_local() {
            "\nRemoved on this computer."
        } else {
            "\nRemoved from this calendar on all synced devices."
        });
        if invited_me {
            detail.push_str("\nThis removes your copy. Use Decline to answer the organizer.");
        } else if choices.contains(&Removal::Notify) {
            detail.push_str("\nDelete and Notify sends a cancellation to the guests.");
        }
        if is_graph(&calendar) {
            detail.push_str("\nExchange may also delete newer changes.");
        }
        Self {
            title,
            detail,
            buttons,
            choices,
            object,
            occurrence,
            calendar,
        }
    }

    pub fn choice(&self, index: usize) -> Option<Removal> {
        self.choices.get(index.checked_sub(1)?).copied()
    }

    pub fn run(self, cfg: &Config, paths: &Paths, choice: Removal) -> Result<String, String> {
        if !self.choices.contains(&choice) {
            return Err("Invalid deletion choice".into());
        }
        let Self {
            mut object,
            occurrence,
            calendar,
            ..
        } = self;
        let account = cfg
            .pim_account(&calendar.account)
            .map_err(|e| e.to_string())?;
        let exchange = is_graph(&calendar);
        object.graph.overwrite = exchange;
        let name = &occurrence.summary;
        if choice == Removal::Following {
            return block_on(cal::end_series(
                &account,
                paths,
                &calendar,
                &object,
                &occurrence,
            ))
            .map(|_| format!("Deleted {name} from this time on"))
            .map_err(|e| format!("{e:#}"));
        }
        if choice == Removal::Notify {
            block_on(invite::send_invitations(
                cfg,
                paths,
                &calendar,
                &object,
                &object.ical,
                &occurrence.uid,
                "CANCEL",
            ))
            .map_err(|e| format!("Not deleted: {e:#}"))?;
            if exchange {
                return Ok(format!("Canceled {name}"));
            }
        }
        if choice == Removal::One {
            block_on(cal::delete_one(
                &account,
                paths,
                &calendar,
                &object,
                &occurrence,
            ))
        } else {
            block_on(cal::delete(&account, paths, &calendar, &object))
        }
        .map(|_| format!("Deleted {name}"))
        .map_err(|e| format!("{e:#}"))
    }
}

pub const ANSWERS: [(&str, &str); 3] = [
    ("Accept", "ACCEPTED"),
    ("Maybe", "TENTATIVE"),
    ("Decline", "DECLINED"),
];

pub struct Reply {
    pub object: Object,
    pub occurrence: Occurrence,
    pub calendar: Calendar,
    pub status: &'static str,
    pub comment: Option<String>,
}

impl Reply {
    pub fn can_answer_one(&self) -> bool {
        self.occurrence.recurring && self.occurrence.instance.is_some()
    }
    pub fn run(self, cfg: &Config, paths: &Paths, one: bool) -> Result<String, String> {
        let Self {
            object,
            occurrence,
            calendar,
            status,
            comment,
        } = self;
        if one {
            let instance = occurrence
                .instance
                .filter(|_| occurrence.recurring)
                .ok_or("Missing recurring occurrence")?;
            block_on(invite::respond_one(
                cfg,
                paths,
                &object,
                &calendar,
                &occurrence.uid,
                instance,
                occurrence.end - occurrence.start,
                status,
                comment.as_deref(),
            ))
        } else {
            block_on(invite::respond(
                cfg,
                paths,
                &object,
                &calendar,
                status,
                comment.as_deref(),
            ))
        }
        .map_err(|e| format!("{e:#}"))
    }
}

/// Copy just the displayed occurrence and preserve its wall time and privacy.
pub fn copy_at(
    cfg: &Config,
    paths: &Paths,
    calendar: Calendar,
    o: &Occurrence,
    at: cal::CalendarTime,
    display: cal::Tz,
    zone_name: Option<String>,
) -> impl FnOnce() -> Result<String, String> + Send + 'static {
    use super::layout::last_day;
    use cal::{Alert, Repeat};
    use jiff::civil::Time;
    let zone = o.tzid.as_deref().map_or(display, cal::zone);
    let (start, end) = if o.all_day {
        let day = at.date();
        (
            day.to_datetime(Time::MIN),
            (day + (last_day(o.end) - o.start.date())).to_datetime(Time::MIN),
        )
    } else {
        (
            at.in_zone(zone).datetime(),
            (at + (o.end - o.start)).in_zone(zone).datetime(),
        )
    };
    let edit = Edit {
        summary: o.summary.clone(),
        location: o.location.clone(),
        description: o.description.clone(),
        all_day: o.all_day,
        start,
        end,
        repeat: Repeat::Never,
        tz: o.tzid.clone().or(zone_name),
        alert: o.alert.map(Alert::Before).unwrap_or(Alert::None),
        url: Some(o.link.clone()),
        busy: Some(o.busy),
        private: Some(o.private),
        ..Default::default()
    };

    let (account, paths) = (cfg.pim_account(&calendar.account), paths.clone());
    move || {
        let account = account.map_err(|e| e.to_string())?;
        block_on(cal::create(&account, &paths, &calendar, &edit))
            .map(|_| format!("Added a copy of {}", edit.summary))
            .map_err(|e| format!("{e:#}"))
    }
}

#[cfg(test)]
mod tests {
    use super::Removal::*;
    #[test]
    fn cancellations_only_for_single_events_with_guests_owned_by_user() {
        assert_eq!(
            super::Removal::choices(false, false, true),
            &[Entire, Notify]
        );
        assert_eq!(super::Removal::choices(false, true, true), &[Entire]);
        assert_eq!(super::Removal::choices(false, false, false), &[Entire]);
        assert_eq!(
            super::Removal::choices(true, false, true),
            &[One, Following, Entire]
        );
    }
}

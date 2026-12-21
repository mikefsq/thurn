//! Read-only projection of provider-owned schedules. Expand only the selected
//! series and keep detached resources bound to their original list and UID.
use super::*;
use std::collections::BTreeSet;

#[derive(Debug, Clone)]
pub(super) struct Schedule {
    start: When,
    excluded: BTreeSet<Timestamp>,
    extra: BTreeSet<Timestamp>,
}

impl Schedule {
    pub(super) fn read(t: &Component) -> Option<Box<Self>> {
        if t.get("EXRULE").is_some() || t.all("RRULE").count() > 1 || t.get("RECURRENCE-ID").is_some() {
            return None;
        }
        let start = if let Some(repeat) = t.get("X-THURN-GRAPH-REPEAT") {
            let raw: serde_json::Value = serde_json::from_str(&repeat.text()).ok()?;
            When::date(raw["range"]["startDate"].as_str()?.parse().ok()?)?
        } else {
            if t.get("RRULE").is_none() && t.get("RDATE").is_none() {
                return None;
            }
            when(t.get("DTSTART").or_else(|| t.get("DUE"))?)?
        };
        let mut schedule = Self {
            start,
            excluded: BTreeSet::new(),
            extra: BTreeSet::new(),
        };
        for p in &t.props {
            let set = match p.name.as_str() {
                "RDATE" => &mut schedule.extra,
                "EXDATE" => &mut schedule.excluded,
                _ => continue,
            };
            let dates = time::date_values(p).ok()?;
            set.extend(dates.into_iter().map(When::instant));
            if set.len() > 512 {
                return None;
            }
        }
        schedule.extra.retain(|d| !schedule.excluded.contains(d));
        Some(Box::new(schedule))
    }
    pub(super) fn exception(&mut self, t: &Component) -> Option<()> {
        let id = t.get("RECURRENCE-ID")?;
        if id.param("RANGE").is_some() {
            return None;
        }
        self.excluded.insert(when(id)?.instant());
        if !state(t).1 {
            self.extra
                .insert(when(t.get("DTSTART").or_else(|| t.get("DUE"))?)?.instant());
        }
        Some(())
    }
}

impl Task {
    /// Calendar dates in the series zone. None means the provider owns a rule
    /// that cannot be previewed faithfully here.
    pub fn series_dates(&self, today: Date) -> Option<Vec<Date>> {
        let series = self.schedule.as_ref()?;
        let zone = series.start.zone();
        let lo = zone.strict(today.at(0, 0, 0, 0))?;
        let hi = lo
            .checked_add(SignedDuration::from_hours(24 * 366 * 20))
            .unwrap_or(Timestamp::MAX);
        let mut dates = BTreeSet::new();
        if let Some(rule) = &self.repeat_rule {
            dates.extend(
                recurrence::Rule::new(rule, series.start)?
                    .between(lo, hi, 3 + series.excluded.len())
                    .ok()?,
            );
        } else {
            dates.insert(series.start.instant());
        }
        dates.retain(|t| !series.excluded.contains(t));
        dates.extend(&series.extra);
        Some(dates.range(lo..hi).take(3).map(|&t| zone.display(t).date()).collect())
    }
}

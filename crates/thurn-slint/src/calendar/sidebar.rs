//! Calendar list and small month.
use super::{dialogs, feed, management, sharing, ui, views, window};
use crate::Gui;
use jiff::{ToSpan, civil::Date};
use slint::{ComponentHandle, ModelRc, VecModel};
use thurn_app::events::layout;
use thurn_pim::calendar::{self as cal, Calendar, CollectionKind};

/// Store key of a closed account section.
const COLLAPSED: &str = "calendar.sidebar.collapsed";

pub fn fill(g: &Gui) {
    let Some(w) = window::screen(g) else { return };
    let cals = g.calendar.cals.borrow().clone();
    let cfg = g.cfg();
    let mut groups: Vec<String> = cal::accounts(&cfg).into_iter().map(|a| a.name).collect();
    for c in &cals {
        if !c.is_subscription() && !groups.contains(&c.account) { groups.push(c.account.clone()); }
    }
    if cals.iter().any(Calendar::is_subscription) { groups.push(cal::SUBSCRIPTIONS.into()); }
    let accounts = groups.into_iter().map(|key| {
        let account = cfg.pim_account(&key).ok().filter(|_| !feed::is_local(&key));
        let shares = account.as_ref().is_some_and(|a| a.jmap_calendars());
        // Collections with tasks only are in the Tasks panel.
        let calendars = cals.iter().filter(|c| c.account == key && c.has_events()).map(|c| {
            let label = c.display_label();
            ui::SideCalendar {
                id: c.id as i32,
                note: if c.is_subscription() {
                    format!("Read only · {}", cal::subscription(&cfg, c).and_then(|s| s.refresh.as_deref()).unwrap_or("1h"))
                } else if c.readonly { "read only".into() } else { String::new() }.into(),
                note_tip: if c.is_subscription() { "Feed refresh interval" } else { "" }.into(),
                hint: if c.is_local() || c.is_subscription() { c.name.clone() } else { format!("{label}\n{}", c.details.access_label()) }.into(),
                name: label.into(),
                colour: feed::colour(g, c.id),
                shown: !g.calendar.hidden.borrow().contains(&c.id),
                sharing: shares,
                subscription: c.is_subscription(),
                can_delete: c.can_delete(),
            }
        });
        ui::SideAccount {
            title: if key == cal::SUBSCRIPTIONS { "Subscriptions".into() } else { g.account_label(&key).into() },
            open: g.store.state(&key, COLLAPSED).ok().flatten().is_none(),
            can_browse: account.is_some(),
            calendars: ModelRc::new(VecModel::from_iter(calendars)),
            key: key.into(),
        }
    });
    w.global::<ui::Side>().set_accounts(ModelRc::new(VecModel::from_iter(accounts)));
}

fn fold(g: &Gui, key: &str, open: bool) {
    if let Err(e) = g.store.set_state(key, COLLAPSED, (!open).then_some("1")) {
        g.set_status(&format!("Could not save calendar layout: {e}"), true);
    }
    fill(g);
}

fn mini_start(g: &Gui) -> Date { layout::week_start(&feed::prefs(g), g.calendar.mini.get()) }

/// Show the month of `day` in the small calendar.
pub fn show_mini(g: &Gui, day: Date) {
    let Some(w) = window::screen(g) else { return };
    let side = w.global::<ui::Side>();
    let month = day.first_of_month();
    g.calendar.mini.set(month);
    let (start, today, anchor) = (mini_start(g), feed::today(g), g.calendar.anchor.get());
    side.set_mini_chosen((0..42).find(|n| start + n.days() == anchor).unwrap_or(0));
    side.set_mini_month(month.strftime("%B").to_string().into());
    side.set_mini_year(month.year().to_string().into());
    side.set_mini_heads(views::strings(layout::weekday_names(&feed::prefs(g), true)));
    side.set_mini(ModelRc::new(VecModel::from_iter((0..42).map(|n| {
        let day = start + n.days();
        ui::MiniDay { day: day.day().into(), other: day.month() != month.month(), today: day == today, chosen: day == anchor }
    }))));
}

pub fn bind(g: &Gui, w: &ui::CalendarWindow) {
    let side = w.global::<ui::Side>();
    let weak = g.weak();
    side.on_toggle_account(move |key, open| if let Some(g) = weak.upgrade() { fold(&g, &key, open); });
    let weak = g.weak();
    side.on_browse(move |key| if let Some(g) = weak.upgrade() { sharing::browse(&g, &key); });
    let weak = g.weak();
    side.on_show(move |id, on| if let Some(g) = weak.upgrade() {
        window::show_calendar(&g, id.into(), on);
        super::tasks::fill(&g);
        views::redraw(&g);
    });
    let one = |run: fn(&Gui, &Calendar)| {
        let g = g.weak();
        move |id: i32| if let Some(g) = g.upgrade() && let Some(c) = feed::calendar(&g, id.into()) { run(&g, &c); }
    };
    side.on_info(one(management::info));
    side.on_delete(one(management::delete));
    side.on_sharing(one(sharing::sharing));
    let plain = |run: fn(&Gui)| {
        let g = g.weak();
        move || if let Some(g) = g.upgrade() { run(&g); }
    };
    side.on_new_calendar(plain(|g| dialogs::new_collection(g, false, CollectionKind::Events)));
    side.on_new_subscription(plain(dialogs::new_subscription));
    side.on_manage(plain(management::manage));
    let weak = g.weak();
    side.on_mini_step(move |months| if let Some(g) = weak.upgrade() { show_mini(&g, g.calendar.mini.get() + months.months()); });
    let weak = g.weak();
    side.on_mini_pick(move |slot| if let Some(g) = weak.upgrade() {
        let day = mini_start(&g) + slot.days();
        window::show_date(&g, day, false);
    });
}

use crate::{Gui, ui::tools::{ActivityRow, ActivityWindow}};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use thurn_app::activity::{Entry, failure};
use thurn_base::format_local;

fn row(gui: &Gui, e: &Entry, expanded: bool) -> ActivityRow {
    let mut summary = match &e.scope {
        Some((key, service)) if !key.is_empty() =>
            format!("{} · {service:?} · {}", gui.account_label(key), if e.error { failure(&e.text) } else { &e.text }),
        _ => e.text.clone(),
    };
    if e.count > 1 { summary += &format!(" · {} attempts", e.count); }
    let connection = e.scope.is_some() && !e.is_scan();
    let mut times = vec![];
    if connection && (e.error || e.retry.is_some()) {
        if let Some(t) = e.last_ok { times.push(format!("Last success {}", format_local(t, "%b %d %H:%M:%S"))); }
        if let Some(t) = e.retry { times.push(format!("Retry scheduled for {}", format_local(t, "%H:%M:%S"))); }
    }
    ActivityRow {
        time: e.at.strftime("%H:%M:%S").to_string().into(),
        summary: summary.into(),
        error: e.error,
        times: times.join(" · ").into(),
        detail: if connection && e.error { e.text.as_str().into() } else { Default::default() },
        progress: e.progress.filter(|(done, total)| total > done).map_or(-1., |(done, total)| done as f32 / total as f32),
        expanded,
    }
}

pub fn open(gui: &Gui) {
    if let Some(w) = gui.frames.find::<ActivityWindow>() {
        let _ = w.show();
        return crate::system::focus_window(w.window());
    }
    let Ok(w) = ActivityWindow::new() else { return };
    w.set_rows(ModelRc::new(VecModel::from_iter(gui.activity.borrow().iter().rev().map(|e| row(gui, e, false)))));
    w.set_can_cancel_scan(gui.scan_cancellable());
    let (g, weak) = (gui.weak(), w.as_weak());
    w.on_clear(move || {
        if let Some(g) = g.upgrade() { g.activity.borrow_mut().clear(); }
        if let Some(w) = weak.upgrade() { w.set_rows(ModelRc::new(VecModel::default())); }
    });
    let g = gui.weak();
    w.on_cancel_scan(move || if let Some(g) = g.upgrade() { g.cancel_scan(); });
    gui.open(&w, None);
}

/// `replaced` is the place of the older entry, counted from the newest.
pub fn changed(gui: &Gui, entry: &Entry, replaced: Option<usize>) {
    let Some(w) = gui.frames.find::<ActivityWindow>() else { return };
    let rows = w.get_rows();
    let Some(rows) = rows.as_any().downcast_ref::<VecModel<ActivityRow>>() else { return };
    let old = replaced.filter(|i| *i < rows.row_count()).map(|i| rows.remove(i));
    rows.insert(0, row(gui, entry, old.is_some_and(|r| r.expanded)));
    if rows.row_count() > 1000 { rows.remove(1000); }
    w.set_can_cancel_scan(gui.scan_cancellable());
}

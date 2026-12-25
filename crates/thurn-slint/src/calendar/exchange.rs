//! Attachments and imported copies of Exchange meetings, inside the event editor.
use super::{editor::Form, feed, ui, window};
use crate::{Gui, windows::Frame};
use slint::{Model, ModelRc, VecModel};
use std::rc::Rc;
use thurn_app::{config::ClamMode, jobs, runtime};
use thurn_mail::{filters::{Filters, UNSCANNED_WARNING}, send::block_on};
use thurn_pim::{calendar::Object, graph_calendar::{self, EventAttachment}};
use thurn_store::attachments::save_only;

/// Imported duplicates of a Microsoft 365 meeting, listed in the editor.
pub fn copies(g: &Gui, w: &ui::EventData<'_>, native: &Object) -> Vec<(Object, String, bool)> {
    let Some(calendar) = feed::calendar(g, native.calendar).filter(graph_calendar::is_graph) else { return vec![] };
    let found = match graph_calendar::imported_copies(&g.store, native) {
        Ok(found) => found,
        Err(e) => {
            w.set_status(format!("Could not check for duplicate invitations: {e}").into());
            return vec![];
        }
    };
    let list: Vec<_> = found.into_iter().filter_map(|copy| {
        let master = copy.ical.children_named("VEVENT").find(|v| v.get("RECURRENCE-ID").is_none())?;
        let (title, series) = (master.text("SUMMARY"), master.get("RRULE").is_some());
        Some((copy, title, series))
    }).collect();
    let removable = calendar.can_edit() && !calendar.delegated;
    w.set_copies(ModelRc::new(VecModel::from_iter(list.iter().map(|(_, title, _)| ui::EventCopy { title: title.into(), removable }))));
    list
}

pub fn remove_copy(form: &Rc<Form>, i: usize) {
    let (Some(g), Some((native, _)), Some((copy, title, series))) = (form.gui(), form.existing.clone(), form.copies.get(i).cloned()) else { return };
    let Some(calendar) = feed::calendar(&g, native.calendar) else { return };
    let Ok(account) = g.cfg().pim_account(&calendar.account) else { return };
    let what = if series { "This deletes the entire imported series" } else { "This deletes the imported appointment" };
    let detail = format!("{what} from Microsoft 365 on all devices. The original meeting and your response stay unchanged. Exchange may delete newer changes to the copy.");
    let (me, paths) = (form.clone(), g.paths.clone());
    g.confirm_in(Some(&form.frame), &format!("Remove the imported copy of “{title}”?"), &detail, "Remove Imported Copy", move || {
        me.run("Removing imported copy", None, move || {
            block_on(graph_calendar::remove_imported_copy(&account, &paths, &calendar, &native, &copy))
                .map(|_| "Removed imported copy".to_owned()).map_err(|e| format!("{e:#}"))
        });
    });
}

/// Names of the server's files. Their IDs may need a request first.
pub fn fill(g: &Gui, form: &Form) {
    let Some((_, o)) = &form.existing else { return };
    let w = form.data();
    w.set_exchange_files((&o.exchange_files).into());
    w.set_has_outlook(o.outlook_url.starts_with("https://"));
    if o.exchange_event_id.is_empty() || !feed::calendar(g, o.calendar).is_some_and(|c| graph_calendar::is_graph(&c)) { return; }
    match &o.exchange_attachments {
        Some(files) => show(form, files.clone()),
        None => w.set_exchange_loadable(true),
    }
}

fn show(form: &Form, files: Vec<EventAttachment>) {
    form.data().set_exchange_rows(ModelRc::new(VecModel::from_iter(files.iter().map(|f| {
        let name = f.filename();
        ui::EventFile {
            save_only: save_only(&name, f.content_type.as_deref().unwrap_or("")),
            tip: f.size.map(|size| format!("{size} bytes")).unwrap_or_default().into(),
            file: f.is_file(),
            name: name.into(),
            busy: false,
        }
    }))));
    form.exchange.replace(files);
    form.data().set_exchange_loaded(true);
}

/// Calendar account and event ID.
fn source(g: &Gui, form: &Form) -> Option<(String, String)> {
    let (_, o) = form.existing.as_ref()?;
    Some((feed::calendar(g, o.calendar)?.account, o.exchange_event_id.clone()))
}

pub fn load(form: &Rc<Form>) {
    let Some(g) = form.gui() else { return };
    let Some((account, event)) = source(&g, form) else { return };
    let (cfg, paths, form) = (g.cfg(), g.paths.clone(), Rc::downgrade(form));
    if let Some(form) = form.upgrade() { form.data().set_exchange_loading(true); }
    runtime::spawn(async move {
        let result = jobs::work("attachments", move || {
            let account = cfg.pim_account(&account)?;
            block_on(graph_calendar::event_attachments(&account, &paths, &event))
        }).await;
        let Some(form) = form.upgrade().filter(|form| form.is_open()) else { return };
        form.data().set_exchange_loading(false);
        match result {
            Ok(Ok(files)) => show(&form, files),
            Ok(Err(e)) => form.say(&format!("Loading attachments: {e:#}")),
            Err(_) => form.say("Attachment listing interrupted"),
        }
    });
}

pub fn access(form: &Rc<Form>, i: usize, save: bool) {
    let Some(g) = form.gui() else { return };
    let (Some(file), Some((account, event))) = (form.exchange.borrow().get(i).cloned(), source(&g, form)) else { return };
    let form = form.clone();
    let busy = move |form: &Form, on| {
        let rows = form.data().get_exchange_rows();
        if let Some(mut row) = rows.row_data(i) { row.busy = on; rows.set_row_data(i, row); }
    };
    busy(&form, true);
    runtime::spawn(async move {
        fetch(&g, &form, account, event, file, save).await;
        if form.is_open() { busy(&form, false); }
    });
}

/// True while the user may still answer here. The editor or the calendar can close at any time.
fn parent(g: &Gui, form: &Form) -> Option<Rc<Frame>> {
    if form.is_open() { Some(form.frame.clone()) } else { g.calendar.frame.borrow().clone() }
}

async fn fetch(g: &Rc<Gui>, form: &Form, account: String, event: String, file: EventAttachment, save: bool) {
    let name = file.filename();
    let say = |text: &str, error: bool| {
        if form.is_open() { form.say(text); }
        else if parent(g, form).is_some() { window::status(g, text); }
        else { g.set_status(text, error); }
    };
    let destination = if save {
        let Some(path) = g.save_download(Some(&form.frame), "Save Attachment", &name).await else { return };
        Some(path)
    } else { None };
    let (cfg, paths) = (g.cfg(), g.paths.clone());
    let (probe, home) = (cfg.clone(), paths.clone());
    let check = jobs::work("scanner", move || probe.filters.virus != ClamMode::Off && !Filters::detect(&probe, &home).has_scanner()).await;
    let Some(frame) = parent(g, form) else {
        return match check {
            Ok(true) => g.set_status("Attachment cancelled. ClamAV is unavailable.", true),
            Ok(false) => g.set_status("Attachment cancelled. Calendar closed.", false),
            Err(_) => g.set_status("Scanner check interrupted", true),
        };
    };
    let Ok(unscanned) = check else { return say("Scanner check interrupted", true) };
    if g.cfg().filters.virus != cfg.filters.virus { return; }
    if unscanned {
        let action = if save { "Save" } else { "Open" };
        if g.choose(Some(&frame), &format!("{action} {name}?"), UNSCANNED_WARNING, &["Cancel", &format!("{action} Anyway")], None).await != 1 { return; }
    }
    if parent(g, form).is_none() || g.cfg().filters.virus != cfg.filters.virus { return; }
    say(&format!("Downloading {name}…"), false);
    let result = jobs::work("attachment", move || {
        let account = cfg.pim_account(&account)?;
        block_on(graph_calendar::fetch_file(&account, &cfg, &paths, &event, &file, destination.as_deref(), unscanned))
    }).await;
    match result {
        Ok(Ok(Some(warning))) => say(warning, true),
        Ok(Ok(None)) => say(&format!("{} {name}", if save { "Saved" } else { "Opened" }), false),
        Ok(Err(e)) => {
            if let Some(frame) = parent(g, form) { g.alert_in(Some(&frame), "Could not access the attachment", &format!("{e:#}")); }
            say(&format!("{name}: {e:#}"), true);
        }
        Err(_) => say("Attachment download interrupted", true),
    }
}

//! Microsoft 365 event attachments and imported meeting copies.
use crate::{
    Paths,
    calendar::{Calendar, Object},
    config::{Account, ClamMode, Config},
    filters::Filters,
    send::block_on,
    store::Store,
};
use anyhow::Result;
use std::path::Path;
use thurn_pim::graph_calendar::{self as graph, EventAttachment};

pub fn copies(store: &Store, native: &Object) -> Result<Vec<(Object, String, bool)>> {
    Ok(graph::imported_copies(store, native)?
        .into_iter()
        .filter_map(|copy| {
            let master = copy
                .ical
                .children_named("VEVENT")
                .find(|v| v.get("RECURRENCE-ID").is_none())?;
            let (title, series) = (master.text("SUMMARY"), master.get("RRULE").is_some());
            Some((copy, title, series))
        })
        .collect())
}

pub fn removable(c: &Calendar) -> bool {
    graph::is_graph(c) && c.can_edit() && !c.delegated
}
pub fn remove(
    account: &Account,
    paths: &Paths,
    c: &Calendar,
    native: &Object,
    copy: &Object,
) -> Result<String, String> {
    if !removable(c) {
        return Err("The imported copy cannot be removed from this calendar.".into());
    }
    block_on(graph::remove_imported_copy(account, paths, c, native, copy))
        .map(|_| "Removed imported copy".to_owned())
        .map_err(|e| format!("{e:#}"))
}

pub fn files(
    cfg: &Config,
    paths: &Paths,
    account: &str,
    event: &str,
) -> Result<Vec<EventAttachment>> {
    block_on(graph::event_attachments(
        &cfg.pim_account(account)?,
        paths,
        event,
    ))
}

pub fn needs_confirmation(cfg: &Config, paths: &Paths) -> bool {
    cfg.filters.virus != ClamMode::Off && !Filters::detect(cfg, paths).has_scanner()
}

pub fn fetch(
    cfg: &Config,
    paths: &Paths,
    account: &str,
    event: &str,
    file: &EventAttachment,
    destination: Option<&Path>,
    confirmed_unscanned: bool,
) -> Result<Option<&'static str>> {
    block_on(graph::fetch_file(
        &cfg.pim_account(account)?,
        cfg,
        paths,
        event,
        file,
        destination,
        confirmed_unscanned,
    ))
}

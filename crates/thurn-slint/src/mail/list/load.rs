//! Load, refresh and cache the rows of a mailbox view or search.
use super::{area::Feedback, bridge, columns, rows::Rows, state, view};
use crate::{Gui, mail::{folders, shell}};
use std::{cell::{Cell, RefCell}, collections::{HashSet, VecDeque}, sync::{Arc, atomic::{AtomicBool, Ordering}}, time::{Duration, Instant}};
use thurn_app::{jobs, mailbox::{View, list::{Mailbox, PreparedRows}, loading::{Key, LoadMode, Loaded, Stamp, Warmup, date_order}}, runtime, search};
use thurn_store::store::{Store, browse::{self, Opening, OpeningCache, SortKey}};

const MAX_VIEWS: usize = 8;
const REFRESH: Duration = Duration::from_millis(700);
const CHECKS: Duration = Duration::from_secs(5);

#[derive(Default)]
pub struct State {
    dirty: Cell<bool>,
    /// Retries on a busy thread cache, and when the next one runs.
    retry: Cell<Option<(usize, Instant)>>,
    load: RefCell<Option<Loading>>,
    context: RefCell<Option<(View, String)>>,
    select_after: Cell<Option<i64>>,
    /// Last store change in the shown rows.
    seq: Cell<i64>,
    last: Cell<Option<Instant>>,
    /// Rows hidden before the server or Maildir confirms a move.
    pending: RefCell<Vec<i64>>,
    /// Newest headers are up while the full list still loads.
    opening: Cell<bool>,
    cache: RefCell<VecDeque<(Key, Rows, Stamp)>>,
    active: RefCell<Option<(Key, Stamp)>>,
    warm_queue: RefCell<Warmup>,
    warming: Cell<bool>,
    opening_cache: Arc<OpeningCache>,
}

/// Dropping it cancels the read.
struct Loading(Arc<AtomicBool>);

impl Drop for Loading {
    fn drop(&mut self) { self.0.store(true, Ordering::Relaxed); }
}

impl State {
    pub fn loading(&self) -> bool { self.load.borrow().is_some() }

    /// False for a load that a newer one replaced.
    fn finish(&self, token: &Arc<AtomicBool>) -> bool {
        if !self.load.borrow().as_ref().is_some_and(|l| Arc::ptr_eq(&l.0, token)) { return false; }
        self.load.take();
        if self.dirty.get() { runtime::wake(); }
        true
    }

    fn cached(&self, key: &Key) -> Option<(Rows, Stamp)> {
        let mut views = self.cache.borrow_mut();
        let i = views.iter().position(|(k, ..)| k == key)?;
        let (_, rows, stamp) = views.remove(i)?;
        if rows.available() { return Some((rows, stamp)); }
        rows.discard();
        None
    }

    fn forget(&self, which: impl Fn(&Key) -> bool) { self.cache.borrow_mut().retain(|(key, ..)| !which(key)); }

    fn due(&self) -> Instant {
        self.retry.get().map_or_else(|| self.last.get().map_or_else(Instant::now, |at| at + REFRESH), |(_, due)| due)
    }
}

fn own(gui: &Gui) -> &State { &state(gui).load }

pub fn mark_dirty(gui: &Gui) {
    own(gui).dirty.set(true);
    if !own(gui).loading() { gui.wake_at(own(gui).due()); }
}

fn key(gui: &Gui) -> Key {
    let mut folders = gui.view_folders();
    folders.sort_unstable();
    Key { folders, sort: columns::sort(gui), threaded: gui.threaded.get() }
}

fn feedback(gui: &Gui, title: &str, detail: &str, clear: bool, retry: bool) {
    bridge(gui, |m| m.set_feedback(Feedback { title: title.into(), detail: detail.into(), clear, retry }));
}

pub fn show_count(gui: &Gui, n: usize) {
    let query = own(gui).context.borrow().as_ref().map(|c| c.1.clone()).unwrap_or_default();
    let (scoped, filtered) = (search::explicit_scope(&query), folders::filtered(gui));
    let label = match gui.view.get() {
        _ if scoped => "Search results".to_owned(),
        View::Folder(id) => view::look(gui).borrow().names.get(&id).map(|m| m.name.clone()).unwrap_or_default(),
        _ => gui.view_label(),
    };
    let count = match n {
        0 if filtered => "No matches".to_owned(),
        0 => "Empty mailbox".to_owned(),
        1 => "1 message".to_owned(),
        _ => format!("{n} messages"),
    };
    shell::set_count(gui, &format!("{label} · {count}"));
    if n > 0 { return feedback(gui, "", "", false, false); }
    if !filtered { return feedback(gui, &format!("{label} is empty"), "", false, false); }
    let title = if scoped { "No matches in the selected search scope".to_owned() } else { format!("No matches in {label}") };
    feedback(gui, &title, if search::needs_body(&query) { "Only downloaded content can be searched." } else { "" }, true, false);
}

pub fn failed(gui: &Gui, error: &anyhow::Error) {
    let q = folders::query(gui);
    let title = if q.is_empty() { "Couldn’t load messages" } else { "Search failed" };
    shell::set_count(gui, if own(gui).opening.get() { "Full list unavailable" } else { title });
    if view::rows(gui).borrow().is_empty() {
        let syntax = search::parse(&q).err();
        feedback(gui, title, &syntax.as_ref().map(ToString::to_string).unwrap_or_default(), !q.is_empty(), syntax.is_none());
    }
    gui.set_status(&format!("Message list: {error:#}"), true);
}

/// Commands on every message wait for the full list.
pub fn whole(gui: &Gui) -> bool {
    if own(gui).opening.get() { gui.set_status("This command needs the full message list.", false); }
    !own(gui).opening.get()
}

pub fn opening(gui: &Gui) -> bool { own(gui).opening.get() }

pub fn reload(gui: &Gui) { load(gui, &[], None); }

/// Load the current view and query. Leaves out `hide` and ends at `target`.
pub fn load(gui: &Gui, hide: &[i64], target: Option<i64>) {
    let s = own(gui);
    s.retry.set(None);
    s.load.take();
    // Never cache a list with rows hidden on trust.
    if !s.pending.take().is_empty() { s.active.take(); }
    s.pending.borrow_mut().extend_from_slice(hide);
    let q = folders::query(gui);
    let context = (gui.view.get(), q.clone());
    let switched = s.context.borrow().as_ref() != Some(&context);
    if switched {
        s.opening.set(false);
        s.context.replace(Some(context));
    }
    if switched || target.is_some() { s.select_after.set(target); }
    columns::follow_view(gui);
    let spec = key(gui);
    let plain = q.is_empty() && hide.is_empty();
    s.dirty.set(false);
    if switched {
        let cached = if plain { s.cached(&spec) } else { None };
        let (next, top, stamp) = match cached {
            Some((mut rows, stamp)) => {
                if target.is_some() { rows.clear_selection(); }
                let top = if target.is_none() { rows.top } else { 0. };
                (rows, top, Some(stamp))
            }
            None => (Rows::default(), 0., None),
        };
        let old = view::swap(gui, next, top);
        if let Some((previous, mut stamp)) = s.active.take() {
            stamp.seq = s.seq.get();
            s.forget(|k| *k == previous);
            let mut cache = s.cache.borrow_mut();
            cache.push_front((previous, old, stamp));
            if cache.len() > MAX_VIEWS && let Some((_, rows, _)) = cache.pop_back() { rows.discard(); }
        } else { old.discard(); }
        if let Some(mut stamp) = stamp {
            s.seq.set(stamp.seq);
            let latest = gui.store.change_seq().ok();
            let revision = gui.store.folder_revision(&spec.folders).ok();
            let unchanged = revision == Some(stamp.revision);
            if unchanged && let Some(seq) = latest { s.seq.set(seq); }
            // Folder labels can change without a message log entry.
            let by_date = matches!(spec.sort, None | Some((SortKey::Date, _)));
            if unchanged || by_date && try_refresh(gui, false) {
                stamp.seq = s.seq.get();
                stamp.count = view::rows(gui).borrow().total();
                if s.retry.get().is_none() { stamp.revision = revision.unwrap_or(stamp.revision); }
                show_count(gui, stamp.count);
                shell::set_loading(gui, false);
                s.last.set(Some(Instant::now()));
                s.active.replace(Some((spec, stamp)));
                if let Some(id) = s.select_after.take() { super::reveal(gui, id); }
                super::show(gui, false);
                warm_next(gui);
                return;
            }
            view::swap(gui, Rows::default(), 0.).discard();
        }
        super::show(gui, false);
    }
    let loading = if q.is_empty() { "Loading messages…" } else { "Searching…" };
    shell::set_count(gui, loading);
    let now = bridge(gui, |m| m.get_feedback());
    if !view::rows(gui).borrow().is_empty() { feedback(gui, "", "", false, false); }
    else if switched || now.title.is_empty() || now.retry { feedback(gui, loading, "", false, false); }
    shell::set_loading(gui, true);
    start(gui, spec, plain, q, hide.to_vec(), switched);
}

/// Apply changes since the last refresh, or load again when they do not fit in place.
pub fn refresh(gui: &Gui) {
    let s = own(gui);
    if s.loading() { return s.dirty.set(true); }
    if s.retry.get().is_some_and(|(_, due)| Instant::now() < due) { return; }
    if !(folders::query(gui).is_empty() && try_refresh(gui, true)) { reload(gui); }
    else if s.retry.get().is_none() { super::show(gui, false); }
}

fn try_refresh(gui: &Gui, arrivals: bool) -> bool {
    let s = own(gui);
    let retries = s.retry.take().map_or(0, |(n, _)| n);
    let pending = s.pending.take();
    if !pending.is_empty() {
        // An offline or rejected move need not write a change-log entry.
        let folders = gui.view_folders();
        let back = pending.iter().any(|id| match gui.store.folder_of(*id) {
            Ok(Some(folder)) => folders.contains(&folder),
            Ok(None) => false,
            Err(_) => true,
        });
        if back && !view::edit(gui, false, |r| r.unhide(&pending)) { return false; }
    }
    let paged = view::rows(gui).borrow().is_paged();
    if paged {
        let result = view::edit(gui, arrivals, |r| r.refresh_paged(s.seq.get()));
        match result {
            Ok(Some(seq)) => {
                show_count(gui, view::rows(gui).borrow().total());
                s.seq.set(seq);
                s.dirty.set(false);
                s.last.set(Some(Instant::now()));
                return true;
            }
            Ok(None) => {}
            Err(error) => {
                if view::rows(gui).borrow().uses_shared_order() && let Some(delay) = browse::thread_patch_retry(&error, retries) {
                    // The failed transaction rolled back. Old rows and sequence stay until the next try.
                    let due = Instant::now() + delay;
                    s.retry.set(Some((retries + 1, due)));
                    s.dirty.set(true);
                    gui.wake_at(due);
                    return true;
                }
                log::warn!("Refreshing message pages: {error:#}");
            }
        }
        return false;
    }
    let Ok(Some((seq, ids))) = gui.store.changes_since(s.seq.get(), 500) else { return false };
    s.dirty.set(false);
    s.last.set(Some(Instant::now()));
    if ids.is_empty() {
        s.seq.set(seq);
        return true;
    }
    // A big burst is cheaper to load again than to find id by id.
    if ids.len().saturating_mul(view::rows(gui).borrow().len()) > 2_000_000 { return false; }
    let folders: HashSet<i64> = gui.view_folders().into_iter().collect();
    let (mut rows, mut gone) = (vec![], vec![]);
    for id in ids {
        match gui.store.row(id) {
            Ok(Some(r)) if folders.contains(&r.folder_id) => rows.push(r),
            Ok(_) => gone.push(id),
            Err(_) => return false,
        }
    }
    let (threaded, sort) = (gui.threaded.get(), columns::sort(gui));
    let ok = view::edit(gui, arrivals, |r| {
        let keep = r.selection_ids(false).unwrap_or_default();
        let ok = r.apply(rows, &gone, threaded, sort, &view::look(gui).borrow().names);
        if ok && r.selection_ids(false).unwrap_or_default() != keep {
            r.select_ids(&keep.into_iter().filter(|id| !gone.contains(id)).collect::<Vec<_>>());
        }
        ok
    });
    if ok {
        s.seq.set(seq);
        show_count(gui, view::rows(gui).borrow().total());
    }
    ok
}

fn start(gui: &Gui, spec: Key, plain: bool, query: String, hide: Vec<i64>, opening: bool) {
    let token = Arc::new(AtomicBool::new(false));
    own(gui).load.replace(Some(Loading(token.clone())));
    // A refresh of the open folder keeps the shown order until selection, threads and scroll position moved over.
    let mode = if query.is_empty() { LoadMode::Folder { publish: !view::rows(gui).borrow().uses_shared_order() } }
        else { LoadMode::Search { everywhere: search::explicit_scope(&query), query } };
    let (weak, paths, names) = (gui.weak(), gui.paths.clone(), view::look(gui).borrow().names.clone());
    let cache = own(gui).opening_cache.clone();
    runtime::spawn(async move {
        let mut seed = None;
        let key = plain.then(|| spec.clone());
        if opening && plain && let Some(ascending) = date_order(spec.sort) {
            let (folders, paths, flag) = (spec.folders.clone(), paths.clone(), token.clone());
            let result = jobs::work("opening", move || {
                let mut store = Store::open_reader(&paths)?;
                store.cancel_reads_when(flag)?;
                cache.read(&store, &folders, ascending)
            }).await;
            let Some(g) = weak.upgrade() else { return };
            if token.load(Ordering::Relaxed) { return; }
            if let Ok(Ok(Opening { rows, complete, seq, revision })) = result {
                let count = rows.len();
                if !complete { seed = Some((revision, rows.clone())); }
                let prepared = PreparedRows::build(rows, complete && spec.threaded, spec.sort, &names);
                if complete {
                    if !own(&g).finish(&token) { return; }
                    installed(&g, Loaded { rows: prepared, stamp: Stamp { count, seq, revision } }, key);
                    return warm_next(&g);
                }
                view::edit(&g, false, |r| r.install(prepared, &[])).discard();
                own(&g).opening.set(true);
                feedback(&g, "", "", false, false);
                shell::set_count(&g, &format!("Showing {count} messages · loading full list…"));
                warm_next(&g);
            }
        }
        let flag = token.clone();
        let result = jobs::work("list", move || spec.load(paths, mode, &hide, &names, flag, seed)).await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("Message loader stopped")));
        let Some(g) = weak.upgrade() else { return };
        if token.load(Ordering::Relaxed) || !own(&g).finish(&token) { return; }
        match result {
            Ok(data) => installed(&g, data, key),
            Err(e) => {
                own(&g).select_after.set(None);
                shell::set_loading(&g, false);
                failed(&g, &e);
            }
        }
        warm_next(&g);
    });
}

fn installed(gui: &Gui, data: Loaded, key: Option<Key>) {
    let s = own(gui);
    let Loaded { rows, stamp } = data;
    s.last.set(Some(Instant::now()));
    view::edit(gui, true, |r| {
        let keep = r.selection_ids(false).unwrap_or_default();
        r.install(rows, &keep)
    }).discard();
    if let Some(id) = s.select_after.take() { super::reveal(gui, id); }
    if key.as_ref().is_some_and(|k| gui.store.folder_revision(&k.folders).ok() != Some(stamp.revision)) { mark_dirty(gui); }
    s.active.replace(key.map(|k| (k, stamp)));
    let was_opening = s.opening.replace(false);
    s.seq.set(stamp.seq);
    super::show(gui, was_opening);
    if was_opening { crate::mail::message_window::list_ready(gui); }
    shell::set_loading(gui, false);
    show_count(gui, stamp.count);
}

pub fn sort_changed(gui: &Gui) {
    own(gui).active.take();
    plan_warmup(gui);
    if own(gui).loading() || view::rows(gui).borrow().is_paged() { reload(gui); }
    else { view::edit(gui, false, |r| r.reorder(columns::sort(gui), &view::look(gui).borrow().names)); }
    super::show(gui, false);
}

pub fn threading_changed(gui: &Gui) {
    plan_warmup(gui);
    reload(gui);
}

/// Take a changed folder list. Folders load their rows by themselves when the view differs.
pub fn folders_changed(gui: &Gui) {
    let names = folders::mailboxes(gui).into_iter().map(|(id, m)| (id, Mailbox { name: m.name, account: m.account, color: m.color })).collect();
    let changed = {
        let mut look = view::look(gui).borrow_mut();
        look.sent = gui.folder_state.list.borrow().iter().filter(|f| matches!(f.special.as_deref(), Some("sent" | "drafts"))).map(|f| f.id).collect();
        let changed = look.names != names;
        look.names = names;
        changed
    };
    if changed { view::repaint(gui); }
    plan_warmup(gui);
}

pub fn stale(gui: &Gui, folder: Option<i64>) {
    let stale = match folder {
        Some(id) => gui.view_folders().contains(&id) || view::look(gui).borrow().sent.contains(&id) || !folders::query(gui).is_empty(),
        None => gui.store.change_seq().is_ok_and(|seq| seq != own(gui).seq.get()),
    };
    if !stale { return; }
    mark_dirty(gui);
    if folder.is_none() { gui.checks.notify(); }
}

pub fn moves_finished(gui: &Gui) { if !own(gui).pending.borrow().is_empty() { refresh(gui); } }

/// Rows left for another folder. Take them out while the move runs.
pub fn hide(gui: &Gui, ids: &[i64]) {
    // Spam training can end after a switch to another folder or message.
    if !ids.iter().any(|&id| view::rows(gui).borrow().contains(id)) { return; }
    let gone: HashSet<_> = ids.iter().copied().collect();
    let (moving, next) = {
        let mut rows = view::rows(gui).borrow_mut();
        let moving = rows.single(true).is_some_and(|r| gone.contains(&r.id));
        let next: Vec<_> = if moving { rows.neighbor_after_removal(&gone).into_iter().collect() }
            else { rows.selection_ids(false).unwrap_or_default().into_iter().filter(|id| !gone.contains(id)).collect() };
        (moving, next)
    };
    if next.is_empty() && super::focused(gui) { folders::focus(gui); }
    let (threaded, sort) = (gui.threaded.get(), columns::sort(gui));
    let ok = view::edit(gui, false, |r| r.apply(vec![], ids, threaded, sort, &view::look(gui).borrow().names));
    if ok && !own(gui).loading() {
        own(gui).pending.borrow_mut().extend_from_slice(ids);
        show_count(gui, view::rows(gui).borrow().total());
    } else { load(gui, ids, None); }
    view::edit(gui, false, |r| if moving || r.selection_ids(false).ok().as_ref() != Some(&next) { r.select_ids(&next); });
    let line = view::rows(gui).borrow().selected.first();
    if moving && let Some(p) = line { view::show_row(gui, p); }
    super::show(gui, false);
    gui.set_status(&format!("working on {} message{}…", ids.len(), if ids.len() == 1 { "" } else { "s" }), false);
}

/// Cached lists of these folders are wrong now. None means every folder.
pub fn forget(gui: &Gui, folders: Option<&HashSet<i64>>) {
    own(gui).forget(|k| folders.is_none_or(|f| k.folders.iter().any(|id| f.contains(id))));
    own(gui).active.take();
}

pub fn tick(gui: &Gui) -> Option<Instant> {
    let s = own(gui);
    let checked = s.last.get().map_or_else(Instant::now, |at| at + CHECKS);
    if Instant::now() >= checked && gui.checks_dirty.swap(false, Ordering::AcqRel) { s.dirty.set(true); }
    if s.dirty.get() && !s.loading() && Instant::now() >= s.due() { refresh(gui); }
    let refresh = (s.dirty.get() && !s.loading()).then(|| s.due());
    let checks = gui.checks_dirty.load(Ordering::Acquire).then_some(checked);
    refresh.into_iter().chain(checks).min()
}

/// Read the first headers of all inboxes ahead of a click.
fn plan_warmup(gui: &Gui) {
    let (s, sort) = (own(gui), columns::sort(gui));
    s.forget(|k| k.sort != sort || k.threaded != gui.threaded.get());
    let Some(ascending) = date_order(sort) else { s.warm_queue.take(); return };
    let cfg = gui.cfg();
    let enabled: HashSet<_> = cfg.mailbox_names().collect();
    let inboxes = gui.folder_state.list.borrow().iter()
        .filter(|f| f.special.as_deref() == Some("inbox") && f.selectable && f.total > 0 && enabled.contains(f.account.as_str()))
        .map(|f| f.id).collect();
    s.warm_queue.borrow_mut().plan(ascending, inboxes);
    // The first load comes before any other read.
    if s.context.borrow().is_some() { warm_next(gui); }
}

pub fn prefetch(gui: &Gui, id: i64) {
    if date_order(columns::sort(gui)).is_none() || gui.view_folders().contains(&id) { return; }
    let cfg = gui.cfg();
    if gui.folder_state.list.borrow().iter().any(|f| f.id == id && f.selectable && f.total > 0 && cfg.mailbox_names().any(|name| name == f.account)) {
        own(gui).warm_queue.borrow_mut().hovered = Some(id);
        warm_next(gui);
    }
}

fn warm_next(gui: &Gui) {
    let s = own(gui);
    if s.warming.get() || s.loading() { return; }
    let Some(ascending) = date_order(columns::sort(gui)) else { return };
    // A shown list already read these folders into the same cache.
    let active = gui.view_folders();
    let folders = loop {
        let mut queued = s.warm_queue.borrow_mut().next_folders();
        if queued.is_empty() { return; }
        queued.retain(|id| !active.contains(id));
        if !queued.is_empty() { break queued; }
    };
    let (cache, paths, weak) = (s.opening_cache.clone(), gui.paths.clone(), gui.weak());
    s.warming.set(true);
    runtime::spawn(async move {
        let result = jobs::work("prefetch", move || -> anyhow::Result<()> {
            let store = Store::open_reader(&paths)?;
            for id in folders { cache.warm(&store, id, ascending)?; }
            Ok(())
        }).await;
        let Some(g) = weak.upgrade() else { return };
        own(&g).warming.set(false);
        if let Ok(Err(e)) = result { log::debug!("Folder header prefetch: {e:#}"); }
        warm_next(&g);
    });
}

#[test]
fn a_replaced_load_ends_nothing() {
    let s = State::default();
    let old = Arc::new(AtomicBool::new(false));
    s.load.replace(Some(Loading(old.clone())));
    s.load.replace(Some(Loading(Arc::default())));
    s.dirty.set(true);
    assert!(old.load(Ordering::Relaxed) && !s.finish(&old));
    assert!(s.dirty.get() && s.loading());
}

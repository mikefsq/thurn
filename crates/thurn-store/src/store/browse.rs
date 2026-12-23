//! Flat date views page directly from messages. Unchanged threaded views
//! read the published order. Searches and edits use private positions.
mod flat;
mod membership;
pub(super) use membership::THREAD_SCHEMA;
pub use membership::thread_patch_retry;
mod edits;
use super::{Row, SEEN, Store};
use anyhow::Result;
pub use edits::Splice;
use rusqlite::{OptionalExtension, functions::FunctionFlags, params};
use std::{
    collections::{HashSet, VecDeque},
    sync::{Arc, Mutex},
};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum SortKey {
    Flag,
    Priority,
    Attach,
    Subject,
    Status,
    From,
    To,
    Date,
    Size,
    Tags,
    Account,
    Mailbox,
}

/// Change sequence, updated headers and any change to the displayed positions.
pub type Refresh<S = Splice> = (i64, Vec<Row>, Option<S>);

pub struct Browse {
    store: Store,
    folders: Vec<i64>,
    sort: SortKey,
    ascending: bool,
    threaded: bool,
    search: bool,
    shared: bool,
    first: i64,
    flat: flat::Flat,
    seq: i64,
    revision: i64,
    pub roots: usize,
    pub messages: usize,
}

/// A flat view can seek positions on a separate worker connection. Share
/// only its cursor hint, and detach the hint on any layout change.
pub struct FlatSnapshot {
    folders: Vec<i64>,
    ascending: bool,
    roots: usize,
    seq: i64,
    revision: i64,
    flat: flat::Flat,
}

impl FlatSnapshot {
    pub fn read(self, store: Store, pos: usize, limit: usize) -> Result<(Store, Vec<Slot>)> {
        let view = Browse {
            store, folders: self.folders, ascending: self.ascending, sort: SortKey::Date,
            threaded: false, search: false, shared: false, first: 1, roots: self.roots, messages: self.roots,
            flat: self.flat, seq: self.seq, revision: self.revision,
        };
        let slots = view.flat_page(pos, limit)?;
        Ok((view.store, slots))
    }
}

#[derive(Clone, Copy)]
pub struct Slot {
    pub id: i64,
    pub depth: u16,
    pub count: usize,
    pub unread: bool,
}

fn ids(values: &[i64]) -> String {
    values.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
}

/// The first screen of a date-ordered folder, shared by its individual and
/// combined inbox views. A read transaction keeps revisions and headers paired.
pub const OPENING_SIZE: usize = 100;
// Bound first-screen headers separately from the live paged views.
pub const OPENING_FOLDERS: usize = 16;

type Headers = Arc<[Row]>;

struct Entry {
    folder: i64,
    ascending: bool,
    revision: i64,
    rows: Arc<Mutex<Option<Headers>>>,
}

#[derive(Default)]
pub struct OpeningCache {
    entries: Mutex<VecDeque<Entry>>,
}

pub struct Opening {
    pub rows: Vec<Row>,
    pub complete: bool,
    pub seq: i64,
    pub revision: i64,
}

impl OpeningCache {
    fn folder(&self, store: &Store, folder: i64, ascending: bool, revision: i64) -> Result<Headers> {
        let slot = {
            let mut entries = crate::store::lock(&self.entries);
            let previous = entries
                .iter()
                .position(|e| e.folder == folder && e.ascending == ascending)
                .and_then(|i| entries.remove(i));
            let entry = previous.filter(|e| e.revision == revision).unwrap_or_else(|| Entry {
                folder,
                ascending,
                revision,
                rows: Default::default(),
            });
            let slot = entry.rows.clone();
            entries.push_front(entry);
            entries.truncate(OPENING_FOLDERS);
            slot
        };
        // Coalesce concurrent reads of one mailbox without blocking another
        // mailbox's opening screen on unrelated draft files or disk I/O.
        let mut saved = crate::store::lock(&slot);
        if let Some(rows) = saved.as_ref() {
            return Ok(rows.clone());
        }
        let dir = if ascending { "ASC" } else { "DESC" };
        let sql = format!(
            "{} WHERE m.id IN (
                SELECT id FROM messages WHERE folder_id=?1 ORDER BY date {dir},id {dir} LIMIT ?2
            ) ORDER BY m.date {dir},m.id {dir}",
            Store::ROW_SELECT
        );
        let rows: Headers = store
            .db
            .prepare_cached(&sql)?
            .query_map(params![folder, OPENING_SIZE as i64 + 1], |r| store.read_row(r))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into();
        *saved = Some(rows.clone());
        Ok(rows)
    }

    pub fn warm(&self, store: &Store, folder: i64, ascending: bool) -> Result<()> {
        let tx = store.db.unchecked_transaction()?;
        self.folder(store, folder, ascending, store.folder_revision(&[folder])?)?;
        tx.commit()?;
        Ok(())
    }

    pub fn read(&self, store: &Store, folders: &[i64], ascending: bool) -> Result<Opening> {
        let tx = store.db.unchecked_transaction()?;
        let seq = store.change_seq()?;
        let mut result = Opening {
            rows: Vec::new(),
            complete: true,
            seq,
            revision: 0,
        };
        for &id in folders {
            let revision = store.folder_revision(&[id])?;
            result.revision += revision;
            let rows = self.folder(store, id, ascending, revision)?;
            result.complete &= result.rows.len() + rows.len() <= OPENING_SIZE;
            result.rows.extend(rows.iter().take(OPENING_SIZE).cloned());
            result.rows.sort_unstable_by(|a, b| {
                let order = (a.date, a.id).cmp(&(b.date, b.id));
                if ascending { order } else { order.reverse() }
            });
            result.rows.truncate(OPENING_SIZE);
        }
        tx.commit()?;
        Ok(result)
    }
}

impl Store {
    /// Fetch exactly one page of headers in a single read transaction.
    pub fn browse_rows(&self, slots: &[Slot]) -> Result<std::collections::HashMap<i64, Row>> {
        let marks = std::iter::repeat_n("?", slots.len()).collect::<Vec<_>>().join(",");
        let sql = format!("{} WHERE m.id IN ({marks})", Store::ROW_SELECT);
        let mut stmt = self.db.prepare_cached(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(slots.iter().map(|slot| slot.id)), |r| {
            let row = self.read_row(r)?;
            Ok((row.id, row))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Increased by changes affecting a folder, including moves out of it.
    /// An unrelated account syncing doesn't invalidate this view.
    pub fn folder_revision(&self, folders: &[i64]) -> Result<i64> {
        Ok(self.db.query_row(
            &format!(
                "SELECT coalesce(sum(revision),0) FROM folder_revisions WHERE folder IN ({})",
                ids(folders)
            ),
            [],
            |r| r.get(0),
        )?)
    }

    pub fn folder_count(&self, folders: &[i64]) -> Result<usize> {
        Ok(self.db.query_row(
            &format!("SELECT coalesce(sum(total),0) FROM folder_counts WHERE folder IN ({})", ids(folders)),
            [],
            |r| r.get::<_, i64>(0),
        )? as usize)
    }
}

impl Browse {
    pub fn new(
        store: Store,
        folders: &[i64],
        threaded: bool,
        sort: Option<(SortKey, bool)>,
        hide: &[i64],
    ) -> Result<Self> {
        Self::open(store, folders, threaded, sort, hide, None)
    }

    /// Keep only ordered result IDs in SQLite. Header pages use the same
    /// bounded reader cache as a mailbox, regardless of the number of hits.
    pub fn search(store: Store, folders: &[i64], query: &str, sort: Option<(SortKey, bool)>, hide: &[i64]) -> Result<Self> {
        Self::open(store, folders, false, sort, hide, Some(crate::search::parse(query)?))
    }

    fn open(store: Store, folders: &[i64], threaded: bool, sort: Option<(SortKey, bool)>, hide: &[i64], query: Option<crate::search::Query>) -> Result<Self> {
        let mut folders = folders.to_vec();
        folders.sort_unstable();
        folders.dedup();
        let (key, asc) = sort.unwrap_or((SortKey::Date, false));
        store.db.execute_batch("PRAGMA temp_store=FILE; BEGIN")?;
        let seq = store.change_seq()?;
        let revision = store.folder_revision(&folders)?;
        let mut view = Self {
            store,
            folders,
            sort: key,
            ascending: asc,
            threaded,
            search: query.is_some(),
            shared: false,
            first: 1,
            flat: Default::default(),
            seq,
            revision,
            roots: 0,
            messages: 0,
        };
        let mut scope = format!("m.folder_id IN ({})", ids(&view.folders));
        if !hide.is_empty() {
            scope += &format!(" AND m.id NOT IN ({})", ids(hide));
        }
        if view.direct() {
            view.flat.hidden.extend(hide);
            view.roots = if hide.is_empty() {
                view.store.folder_count(&view.folders)?
            } else {
                view.store.db.query_row(&format!("SELECT count(*) FROM messages m WHERE {scope}"), [], |r| {
                    r.get::<_, i64>(0)
                })? as usize
            };
            view.messages = view.roots;
            view.store.db.execute_batch("COMMIT")?;
        } else {
            view.build_order(scope, hide.is_empty(), query)?;
        }
        if view.shared {
            // The visible list retries on GTK's timer. Never wait for a writer here.
            view.store.db.busy_timeout(std::time::Duration::ZERO)?;
        }
        view.store
            .db
            .execute_batch("PRAGMA cache_size=-384; PRAGMA temp.cache_size=-128; PRAGMA shrink_memory")?;
        view.store.db.progress_handler(0, None::<fn() -> bool>)?;
        Ok(view)
    }

    fn direct(&self) -> bool {
        !self.search && !self.threaded && self.sort == SortKey::Date
    }

    pub fn flat_snapshot(&self) -> Option<FlatSnapshot> {
        self.direct().then(|| FlatSnapshot {
            folders: self.folders.clone(), ascending: self.ascending, roots: self.roots,
            seq: self.seq, revision: self.revision, flat: self.flat.clone(),
        })
    }

    pub fn snapshot(&self) -> (i64, i64) {
        (self.seq, self.revision)
    }

    fn create_positions(&self) -> Result<()> {
        let store = &self.store;
        store.db.execute_batch("
            CREATE TEMP TABLE roots(pos INTEGER PRIMARY KEY, id INTEGER UNIQUE NOT NULL);
            CREATE TEMP TABLE wanted(token TEXT PRIMARY KEY, referrer INTEGER NOT NULL) WITHOUT ROWID;
            CREATE INDEX temp.wanted_by_referrer ON wanted(referrer);
            CREATE TEMP TABLE groups(root INTEGER PRIMARY KEY, n INTEGER NOT NULL);
            CREATE TEMP TABLE members(id INTEGER PRIMARY KEY, root INTEGER NOT NULL, ord INTEGER NOT NULL, depth INTEGER NOT NULL, unread INTEGER NOT NULL, UNIQUE(root,ord));
            CREATE INDEX temp.unread_members ON members(root) WHERE unread=1;")?;
        if self.threaded {
            // Thread references arrive out of token order. Cache up to 8 MiB
            // to avoid repeatedly spilling the same temp.wanted pages.
            // Browse::new trims the cache to 128 KiB after construction.
            store.db.execute_batch("PRAGMA temp.cache_size=-8192")?;
        }
        Ok(())
    }

    fn build_order(&mut self, scope: String, cacheable: bool, query: Option<crate::search::Query>) -> Result<()> {
        let (folded, publish, restored) = if self.threaded && cacheable {
            self.load_membership(&scope)?
        } else {
            self.create_positions()?;
            (if self.threaded { build_groups(&self.store, &scope)? } else { 0 }, None, None)
        };
        let store = &self.store;
        let roots = if let Some(n) = restored {
            self.shared = true;
            self.first = store.db.query_row("SELECT coalesce(min(source_pos),1) FROM roots", [], |r| r.get(0))?;
            log::debug!("Reused {n} threaded root positions");
            n
        } else {
            self.sort_roots(scope, folded, query)?
        };
        store.db.execute_batch("COMMIT")?;
        self.roots = roots;
        self.messages = roots + folded;
        if let Some(cache) = publish
            && let Err(err) = cache.publish(self)
        {
            log::debug!("Thread cache write skipped: {err}");
        }
        Ok(())
    }

    fn sort_roots(&self, mut scope: String, folded: usize, query: Option<crate::search::Query>) -> Result<usize> {
        let store = &self.store;
        let (key, asc) = (self.sort, self.ascending);
        let mut join = "";
        let col = match key {
            SortKey::Date => "m.date",
            SortKey::Flag => "(m.flags & 4)",
            SortKey::Priority => {
                join = "JOIN folders f ON f.id=m.folder_id";
                effective_priority!()
            }
            SortKey::Attach => "EXISTS(SELECT 1 FROM attachments a WHERE a.message=m.id)",
            SortKey::Subject => "browse_subject(m.subject)",
            SortKey::From => "browse_lower(m.sender)",
            SortKey::To => "browse_lower(m.recipients)",
            SortKey::Status => "(m.flags & 1)",
            SortKey::Size => "m.size",
            SortKey::Tags => "m.keywords",
            SortKey::Account => {
                join = "JOIN folders f ON f.id=m.folder_id";
                "f.account"
            }
            SortKey::Mailbox => {
                join = "JOIN folders f ON f.id=m.folder_id";
                "CASE WHEN f.special='inbox' THEN f.account ELSE f.account||'/'||f.name END"
            }
        };
        let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
        if key == SortKey::Subject {
            store.db.create_scalar_function("browse_subject", 1, flags, |c| {
                Ok(crate::threads::base_subject(c.get_raw(0).as_str()?))
            })?;
        }
        if matches!(key, SortKey::From | SortKey::To) {
            store
                .db
                .create_scalar_function("browse_lower", 1, flags, |c| Ok(c.get_raw(0).as_str()?.to_lowercase()))?;
        }
        let direction = if asc { "ASC" } else { "DESC" };
        let order = if key == SortKey::Date {
            format!("{col} {direction},m.id {direction}")
        } else {
            format!(
                "{col} {direction},m.date {},m.id DESC",
                if asc { "DESC" } else { "ASC" }
            )
        };
        if folded > 0 {
            scope += " AND NOT EXISTS(SELECT 1 FROM members c WHERE c.id=m.id AND c.root!=m.id)";
        }
        let insert = "INSERT INTO roots(id) SELECT m.id";
        let (sql, params) = if let Some(q) = query {
            if q.is_empty() { return Ok(0); }
            let (sql, params) = q.matching_sql(insert, None, store.has_body_index(&q)?);
            (format!("{sql} AND {scope}"), params)
        } else {
            (format!("{insert} FROM messages m {join} WHERE {scope}"), vec![])
        };
        Ok(store.db.execute(&format!("{sql} ORDER BY {order}"), rusqlite::params_from_iter(params))?)
    }

    /// Read changed headers and patch the position index in one snapshot.
    /// Unloaded headers are read fresh when their page is requested.
    pub fn refresh_since(
        &mut self,
        seq: i64,
        cached: &HashSet<i64>,
    ) -> Result<Option<Refresh>> {
        // Any changed header or body can change search membership.
        if self.search { return Ok(None); }
        if self.direct() {
            return self.flat_refresh(cached);
        }
        let tx = self.store.db.unchecked_transaction()?;
        if !self.order_available() { return Ok(None); }
        let newest = self.store.change_seq()?;
        if newest == seq || (self.shared && self.store.folder_revision(&self.folders)? == self.revision) {
            return Ok(Some((newest, vec![], None)));
        }
        if newest < seq || newest - seq > 4096 || !crate::store::changes_cover(&tx, seq)? {
            return Ok(None);
        }
        let mut changed = HashSet::new();
        let mut layout = HashSet::new();
        let mut query = tx.prepare_cached("SELECT message,kind FROM changes WHERE seq > ?1")?;
        let mut changes = query.query([seq])?;
        let mut member = tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM temp.members WHERE id=?1)")?;
        let mut folder = tx.prepare_cached("SELECT folder_id FROM messages WHERE id=?1")?;
        while let Some(change) = changes.next()? {
            let id = change.get::<_, i64>(0)?;
            let kind = change.get_ref(1)?.as_str()?;
            let reorders = match kind {
                "row" => false,
                "attachment" => self.sort == SortKey::Attach,
                "priority" => self.sort == SortKey::Priority,
                "flags" => matches!(self.sort, SortKey::Flag | SortKey::Status | SortKey::Tags),
                _ => true,
            };
            // A move or deletion can affect the old view even when the current
            // header is gone or belongs to a different folder.
            if reorders {
                let current: Option<i64> = folder.query_row([id], |r| r.get(0)).optional()?;
                if current.is_some_and(|fid| self.folders.contains(&fid)) || self.locate(id)?.is_some() {
                    layout.insert(id);
                    if layout.len() > 64 {
                        return Ok(None);
                    }
                }
            }
            // Folded or evicted replies still contribute to thread unread counts.
            if cached.contains(&id) || (kind == "flags" && member.query_row([id], |r| r.get::<_, bool>(0))?) {
                changed.insert(id);
                // A bulk flag change can touch every thread. Rebuild that case
                // on a worker rather than materializing the whole folder here.
                if changed.len() > 512 {
                    return Ok(None);
                }
            }
        }
        drop(changes);
        drop((query, member, folder));
        let mut rows = Vec::with_capacity(changed.len());
        for id in changed.difference(&layout) {
            let Some(row) = self.store.row(*id)? else {
                return Ok(None);
            };
            rows.push(row);
        }
        if layout.is_empty() {
            return Ok(Some((newest, rows, None)));
        }
        let revision = self.store.folder_revision(&self.folders)?;
        let edit = if self.shared {
            self.patch_live_order(&layout, newest, revision)?
        } else {
            self.edit(&layout, false)?
        };
        let Some(edit) = edit else { return Ok(None) };
        tx.commit()?;
        self.seq = newest;
        self.revision = revision;
        Ok(Some((newest, rows, Some(self.publish(edit)))))
    }

    /// Hide messages immediately while a move or deletion is in flight.
    pub fn hide(&mut self, ids: &[i64]) -> Result<Option<Splice>> {
        if self.shared { return Ok(None); }
        if self.direct() {
            return self.flat_visibility(ids, true);
        }
        let tx = self.store.db.unchecked_transaction()?;
        let Some(edit) = self.edit(&ids.iter().copied().collect(), true)? else {
            return Ok(None);
        };
        tx.commit()?;
        Ok(Some(self.publish(edit)))
    }

    /// Undo an optimistic removal. A changed snapshot or non-flat order needs a refresh.
    pub fn unhide(&mut self, ids: &[i64]) -> Result<Option<Splice>> {
        if self.direct() { self.flat_visibility(ids, false) } else { Ok(None) }
    }

    fn publish(&mut self, edit: edits::Edit) -> Splice {
        self.first = edit.first;
        self.roots = edit.roots;
        self.messages = edit.messages;
        edit.splice
    }

    /// Opening headers are owned by the GUI once prepared. Don't retain a
    /// second copy of their SQLite pages in each inactive folder's connection.
    pub fn release_read_cache(&self) -> Result<()> {
        Ok(self.store.db.execute_batch("PRAGMA shrink_memory")?)
    }

    pub fn root_page(&self, pos: usize, limit: usize) -> Result<Vec<Slot>> {
        if self.direct() {
            return self.flat_page(pos, limit);
        }
        // A GROUP BY over the entire persisted membership would defeat
        // pagination. Seek the requested roots and probe only their children.
        let (sql, start) = if self.shared {
            let (range, start) = if self.reverse_cached() {
                ("source_pos<?1 ORDER BY source_pos DESC", self.first + self.roots as i64 - pos as i64)
            } else {
                ("source_pos>?1 ORDER BY source_pos", self.first - 1 + pos as i64)
            };
            (format!("SELECT r.id,max(1,(SELECT count(*) FROM members WHERE root=r.id)),
                EXISTS(SELECT 1 FROM members WHERE root=r.id AND unread=1)
                FROM roots r WHERE {range} LIMIT ?2"), start)
        } else {
            ("SELECT r.id,coalesce(g.n,1),EXISTS(SELECT 1 FROM members m WHERE m.root=g.root AND m.unread=1) FROM roots r
            LEFT JOIN groups g ON g.root=r.id WHERE r.pos>?1 ORDER BY r.pos LIMIT ?2".to_owned(), self.first + pos as i64 - 1)
        };
        let mut stmt = self.store.db.prepare_cached(&sql)?;
        Ok(stmt
            .query_map(params![start, limit as i64], |r| {
                Ok(Slot {
                    id: r.get(0)?,
                    depth: 0,
                    count: r.get::<_, i64>(1)? as usize,
                    unread: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Look up just the group and its size, without loading the other headers.
    pub fn thread_summary(&self, id: i64) -> Result<Option<(i64, usize)>> {
        if !self.threaded { return Ok(None); }
        let sql = if self.shared {
            "SELECT root,(SELECT count(*) FROM members b WHERE b.root=a.root) FROM members a WHERE id=?1"
        } else {
            "SELECT m.root,g.n FROM members m JOIN groups g ON g.root=m.root WHERE m.id=?1"
        };
        Ok(self.store.db.prepare_cached(sql)?
            .query_row([id], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as usize))).optional()?)
    }

    /// The summary message is repeated at this ordinal in an expanded conversation.
    pub fn summary_offset(&self, id: i64) -> Result<Option<usize>> {
        Ok(self.store.db.prepare_cached("SELECT ord FROM members WHERE id=?1 AND root=?1")?
            .query_row([id], |r| Ok(r.get::<_, i64>(0)? as usize)).optional()?)
    }

    pub fn replies(&self, root: i64, offset: usize, limit: usize) -> Result<Vec<Slot>> {
        if self.direct() {
            return Ok(vec![]);
        }
        let mut stmt = self
            .store
            .db
            .prepare_cached("SELECT id,depth,unread FROM members WHERE root=?1 AND ord>=?2 ORDER BY ord LIMIT ?3")?;
        Ok(stmt
            .query_map(params![root, offset as i64, limit as i64], |r| {
                Ok(Slot {
                    id: r.get(0)?,
                    depth: r.get(1)?,
                    count: 1,
                    unread: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Root position and, for a folded reply, its position within the thread.
    pub fn locate(&self, id: i64) -> Result<Option<(usize, i64, Option<usize>)>> {
        if self.direct() {
            return self.flat_locate(id);
        }
        self.locate_from(id, self.first)
    }

    fn locate_from(&self, id: i64, first: i64) -> Result<Option<(usize, i64, Option<usize>)>> {
        let mut stmt = self.store.db.prepare_cached(
            "SELECT r.pos,r.id,CASE WHEN r.id!=?1 THEN c.ord END
            FROM roots r LEFT JOIN members c ON c.id=?1 WHERE r.id=coalesce((SELECT root FROM members WHERE id=?1),?1)",
        )?;
        Ok(stmt
            .query_row([id], |r| {
                Ok((
                    (r.get::<_, i64>(0)? - first) as usize,
                    r.get(1)?,
                    r.get::<_, Option<i64>>(2)?.map(|i| i as usize),
                ))
            })
            .optional()?)
    }

    /// Keep the folded unread indicator current even when its page is evicted.
    pub fn set_member_unread(&self, id: i64, unread: bool) -> Result<Option<(i64, bool)>> {
        if self.direct() {
            return Ok(None);
        }
        let db = &self.store.db;
        let root: Option<i64> = if self.shared {
            let Some((root, stored)) = db.prepare_cached(
                "SELECT c.root,(m.flags & 1)=0 FROM members c JOIN messages m ON m.id=c.id WHERE c.id=?1"
            )?.query_row([id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?))).optional()? else {
                return Ok(None);
            };
            if stored == unread {
                db.prepare_cached("DELETE FROM read_edits WHERE id=?1")?.execute([id])?;
            } else {
                db.prepare_cached("INSERT OR REPLACE INTO read_edits VALUES(?1,?2)")?.execute(params![id, unread])?;
            }
            Some(root)
        } else {
            db.prepare_cached("UPDATE temp.members SET unread=?2 WHERE id=?1 AND unread!=?2 RETURNING root")?
                .query_row(params![id, unread], |r| r.get(0)).optional()?
        };
        let Some(root) = root else { return Ok(None) };
        let mut group = self
            .store
            .db
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM temp.members WHERE root=?1 AND unread=1)")?;
        let any = group.query_row([root], |r| r.get(0))?;
        Ok(Some((root, any)))
    }

    pub fn groups(&self) -> Result<Vec<(usize, i64, usize)>> {
        if self.direct() {
            return Ok(vec![]);
        }
        let mut stmt = self
            .store
            .db
            .prepare_cached("SELECT r.pos,g.root,g.n FROM groups g JOIN roots r ON r.id=g.root ORDER BY r.pos")?;
        Ok(stmt
            .query_map([], |r| {
                Ok((
                    (r.get::<_, i64>(0)? - self.first) as usize,
                    r.get(1)?,
                    r.get::<_, i64>(2)? as usize,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn row(&self, id: i64) -> Result<Option<Row>> {
        self.store.row(id)
    }

    pub fn rows(&self, slots: &[Slot]) -> Result<std::collections::HashMap<i64, Row>> {
        self.store.browse_rows(slots)
    }

    pub fn message_ids(&self) -> Result<Vec<i64>> {
        if self.direct() {
            return self.flat_ids();
        }
        let mut stmt = self.store.db.prepare_cached(
            "SELECT coalesce(c.id,r.id) FROM roots r LEFT JOIN members c ON c.root=r.id ORDER BY r.pos,c.ord",
        )?;
        Ok(stmt.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn neighbor(&self, id: Option<i64>, forward: bool, unread: bool, thread: bool) -> Result<Option<i64>> {
        if self.direct() {
            return self.flat_neighbor(id, forward, unread);
        }
        let loc = id.map(|id| self.locate(id)).transpose()?.flatten();
        let (pos, ord) = match loc {
            Some((p, root, child)) => {
                let ord = if thread {
                    if forward { i64::MAX } else { -1 }
                } else if let Some(i) = child {
                    i as i64
                } else {
                    self.store.db.query_row(
                        "SELECT coalesce((SELECT ord FROM members WHERE id=?1),0)",
                        [root],
                        |r| r.get(0),
                    )?
                };
                (self.first + p as i64, ord)
            }
            None => (
                if forward {
                    self.first - 1
                } else {
                    self.first + self.roots as i64
                },
                0,
            ),
        };
        let (cmp, dir) = if forward { (">", "ASC") } else { ("<", "DESC") };
        // Seek the canonical index backwards for ascending date views.
        // The replies within each conversation retain their original order.
        let (column, pos, root_cmp, root_dir) = if self.shared && self.reverse_cached() {
            let (op, order) = if forward { ("<", "DESC") } else { (">", "ASC") };
            ("source_pos", 2 * self.first + self.roots as i64 - 1 - pos, op, order)
        } else {
            ("pos", pos, cmp, dir)
        };
        let filter = if unread { "AND (m.flags & 1)=0" } else { "" };
        let sql=format!("SELECT m.id FROM roots r LEFT JOIN members c ON c.root=r.id JOIN messages m ON m.id=coalesce(c.id,r.id)
            WHERE r.{column} {root_cmp}= ?1 AND (r.{column} {root_cmp} ?1 OR coalesce(c.ord,0) {cmp} ?2) {filter}
            ORDER BY r.{column} {root_dir},c.ord {dir} LIMIT 1");
        let found: Option<i64> = self
            .store
            .db
            .prepare_cached(&sql)?
            .query_row(params![pos, ord], |r| r.get(0))
            .optional()?;
        if thread
            && !forward
            && let Some((_, root, _)) = found.map(|i| self.locate(i)).transpose()?.flatten()
        {
            return Ok(Some(self.replies(root, 0, 1)?.first().map_or(root, |r| r.id)));
        }
        Ok(found)
    }
}

type Key = (i64, i64, Option<String>, String, u8);

fn build_groups(store: &Store, scope: &str) -> Result<usize> {
    // Skip thread lookups for singletons unless another message references them.
    let cols = "m.id,m.date,m.message_id,m.refs,m.flags";
    let read = |r: &rusqlite::Row<'_>| -> rusqlite::Result<Key> {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
    };
    let mut keys: Vec<Key> = store
        .db
        .prepare(&format!("SELECT {cols} FROM messages m WHERE {scope} AND m.refs!=''"))?
        .query_map([], read)?
        .collect::<rusqlite::Result<_>>()?;
    if keys.is_empty() {
        return Ok(0);
    }
    {
        let mut insert = store.db.prepare("INSERT OR IGNORE INTO wanted VALUES(?1,?2)")?;
        for k in &keys {
            for token in k.3.split_whitespace() {
                insert.execute(params![token, k.0])?;
            }
        }
    }
    keys.extend(store.db.prepare(&format!("SELECT {cols} FROM wanted w CROSS JOIN messages m INDEXED BY messages_by_msgid ON m.message_id=w.token WHERE {scope} AND m.refs=''"))?
        .query_map([],read)?.collect::<rusqlite::Result<Vec<_>>>()?);
    write_groups(store, &mut keys)
}

fn write_groups(store: &Store, keys: &mut [Key]) -> Result<usize> {
    keys.sort_unstable_by_key(|k| std::cmp::Reverse((k.1, k.0)));
    let lines = crate::threads::group(
        keys.len(),
        |i| (keys[i].2.as_deref(), &keys[i].3),
        |i| (keys[i].1, keys[i].0),
    );
    let mut members = store.db.prepare("INSERT INTO members VALUES(?1,?2,?3,?4,?5)")?;
    let mut groups = store.db.prepare("INSERT INTO groups VALUES(?1,?2)")?;
    let mut folded = 0;
    for group in lines.chunk_by(|a, b| a.thread == b.thread).filter(|g| g.len() > 1) {
        let root = group.iter().map(|l| &keys[l.row]).max_by_key(|k| (k.1, k.0)).unwrap().0;
        groups.execute(params![root, group.len() as i64])?;
        for (ord, l) in group.iter().enumerate() {
            members.execute(params![
                keys[l.row].0,
                root,
                ord as i64,
                l.depth.saturating_add(1),
                keys[l.row].4 & SEEN == 0
            ])?;
        }
        folded += group.len() - 1;
    }
    Ok(folded)
}

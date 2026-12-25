//! Pending work must outlive a discarded snapshot or a revoked list.
use super::Store;
use crate::model::calendar::{Calendar, Object, SameFields, TaskBinding, TaskHistory, TaskOperation};
use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, params};

impl Store {
    pub fn has_task_children(&self, calendar: i64, uid: &str) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM task_index WHERE calendar=? AND parent_uid=?)",
            params![calendar, uid],
            |r| r.get(0),
        )?)
    }

    pub fn editable_task(&self, c: &Calendar, b: &TaskBinding, revision: &str) -> Result<Object> {
        let mut o = if let Some(id) = b.provider_id.strip_prefix("pending:") {
            let op = self
                .task_operation(Some(c), id)?
                .filter(|op| op.uid == b.uid && op.draft_revision().as_deref() == Some(revision))
                .context("Task changed or is syncing. Refresh the list.")?;
            let ical = op
                .draft
                .as_deref()
                .and_then(thurn_ical::ical::parse_for_edit)
                .context("Invalid draft")?;
            Object {
                calendar: c.id,
                url: op.address,
                etag: revision.into(),
                ical,
                task_key: None,
                id: -1,
                graph: Default::default(),
            }
        } else {
            self.task_source(c.id, &b.provider_id, revision, &b.uid)?
        };
        self.bind_tasks(c, std::slice::from_mut(&mut o))?;
        o.url.clone_from(&b.provider_id);
        Ok(o)
    }

    pub fn enqueue_task(
        &self,
        c: &Calendar,
        uid: &str,
        old: Option<&Object>,
        draft: Option<&str>,
        same_fields: SameFields,
    ) -> Result<String> {
        let id = crate::ids::new_uid();
        let parent = draft.and_then(thurn_ical::ical::parse_for_edit).and_then(|r| {
            r.children_named("VTODO")
                .find(|t| t.text("UID") == uid)
                .and_then(crate::model::calendar::task_parent)
        });
        self.transaction(|s| {
            if let Some(o) = old && let Some(id) = o.url.strip_prefix("pending:") {
                let op = s.task_operation(Some(c), id)?
                    .filter(|op| op.uid == uid && op.draft_revision().as_ref() == Some(&o.etag))
                    .context("Task changed or is syncing. Refresh the list.")?;
                if op.cancels(c, draft, same_fields) && !s.is_task_undo(id)? {
                    s.discard_task_operation(id)?;
                } else {
                    s.replace_pending(id, draft, parent.as_deref())?;
                }
                return Ok(id.into());
            }
            let (url, revision, original) = if let Some(o) = old {
                s.task_source(c.id, &o.url, &o.etag, uid)?;
                (o.url.as_str(), o.etag.as_str(), Some(o.ical.to_string()))
            } else {
                (uid, "", None)
            };
            s.db.execute(
                "INSERT INTO task_ops(op,account,list_id,task_uid,address,revision,original,draft,state)
                VALUES(?,?,?,?,?,?,?,?,'pending')",
                params![id, c.account, c.task_list_id().id.to_string(), uid, url, revision, original, draft],
            )?;
            s.db.execute("INSERT INTO task_delivery(op,prerequisite) VALUES(?1,(
                SELECT op FROM task_ops WHERE list_id=?2 AND task_uid=?3 AND original IS NULL AND state IN ('pending','sending') AND op<>?1))",
                params![id,c.task_list_id().id.to_string(),parent])?;
            s.events_changed();
            Ok(id)
        })
    }

    pub fn restore_pending(&self, op: &TaskOperation, cancelled: bool) -> Result<()> {
        if cancelled {
            self.db.execute(
                "INSERT INTO task_ops(op,account,list_id,task_uid,address,revision,original,draft,state)
                VALUES(?,?,?,?,?,?,?,?,'pending')",
                params![op.id, op.account, op.list, op.uid, op.address, op.revision, op.original, op.draft],
            )?;
            self.db.execute("INSERT INTO task_delivery(op) VALUES(?)", [&op.id])?;
        }
        let parent = op
            .draft
            .as_deref()
            .and_then(thurn_ical::ical::parse_for_edit)
            .and_then(|r| {
                r.children_named("VTODO")
                    .find(|t| t.text("UID") == op.uid)
                    .and_then(crate::model::calendar::task_parent)
            });
        self.replace_pending(&op.id, op.draft.as_deref(), parent.as_deref())
    }

    fn replace_pending(&self, id: &str, draft: Option<&str>, parent: Option<&str>) -> Result<()> {
        ensure!(
            self.db.execute(
                "UPDATE task_ops SET draft=? WHERE op=? AND state='pending'",
                params![draft, id]
            )? == 1,
            "Task is being synced. Try again."
        );
        self.db.execute(
            "UPDATE task_delivery SET prerequisite=(SELECT p.op FROM task_ops p
            JOIN task_ops t ON p.list_id=t.list_id WHERE t.op=?1 AND p.task_uid=?2 AND p.original IS NULL
            AND p.state IN ('pending','sending') AND p.op<>?1) WHERE op=?1",
            params![id, parent],
        )?;
        self.events_changed();
        Ok(())
    }

    pub fn has_task_operations(&self, account: &str) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM task_ops WHERE account=?1)", [account], |r| r.get(0),
        )?)
    }

    pub fn task_operations(&self, list: Option<&Calendar>) -> Result<Vec<TaskOperation>> {
        self.read_operations(list, None)
    }

    pub fn task_operation(&self, list: Option<&Calendar>, id: &str) -> Result<Option<TaskOperation>> {
        Ok(self.read_operations(list, Some(id))?.pop())
    }

    fn read_operations(&self, list: Option<&Calendar>, id: Option<&str>) -> Result<Vec<TaskOperation>> {
        let select = "SELECT t.op,account,list_id,task_uid,address,revision,original,draft,
            CASE WHEN state='sending' AND lease<=unixepoch() THEN 'uncertain' ELSE state END
             , d.destination,d.prerequisite,COALESCE(d.retry_at,0),d.receipt
            FROM task_ops t LEFT JOIN task_delivery d ON d.op=t.op WHERE (?1 IS NULL OR list_id=?1)";
        let suffix = if id.is_some() {
            " AND t.op=?2"
        } else {
            " AND ?2 IS NULL ORDER BY t.rowid"
        };
        let mut q = self.db.prepare_cached(&format!("{select}{suffix}"))?;
        Ok(
            q.query_map(params![list.map(|c| c.task_list_id().id.to_string()), id], |r| {
                Ok(TaskOperation {
                    id: r.get(0)?,
                    account: r.get(1)?,
                    list: r.get(2)?,
                    uid: r.get(3)?,
                    address: r.get(4)?,
                    revision: r.get(5)?,
                    original: r.get(6)?,
                    draft: r.get(7)?,
                    state: r.get(8)?,
                    destination: r.get(9)?,
                    prerequisite: r.get(10)?,
                    retry_at: r.get(11)?,
                    receipt: r.get(12)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?,
        )
    }

    pub fn task_ready(&self, id: &str) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM task_delivery WHERE op=? AND prerequisite IS NULL)",
            [id],
            |r| r.get(0),
        )?)
    }

    pub fn recover_claim(&self, id: &str, state: &str) -> Result<bool> {
        let changed = self.db.execute(
            "UPDATE task_ops SET state=? WHERE op=? AND state='sending' AND lease<=unixepoch()",
            params![state, id],
        )? == 1;
        if changed {
            self.events_changed();
        }
        Ok(changed)
    }

    pub fn claim_task(&self, id: &str) -> Result<bool> {
        Ok(self.db.execute(
            "UPDATE task_ops SET state='sending',lease=unixepoch()+300 WHERE op=? AND state='pending'
            AND NOT EXISTS(SELECT 1 FROM task_delivery d WHERE d.op=task_ops.op AND (d.prerequisite IS NOT NULL OR d.retry_at>unixepoch()))",
            [id],
        )? == 1)
    }

    pub fn finish_task(&self, id: &str, state: Option<&str>) -> Result<()> {
        self.transaction(|s| {
            let n = if let Some(state) = state {
                s.db.execute(
                    "UPDATE task_ops SET state=? WHERE op=? AND state='sending'",
                    [state, id],
                )?
            } else {
                s.db.execute("DELETE FROM task_ops WHERE op=? AND state='sending'", [id])?
            };
            ensure!(n == 1, "Task operation changed");
            s.events_changed();
            Ok(())
        })
    }

    pub fn discard_task_operation(&self, id: &str) -> Result<()> {
        self.transaction(|s| {
            ensure!(
                !s.db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM task_delivery WHERE prerequisite=?)",
                    [id],
                    |r| r.get::<_, bool>(0)
                )?,
                "Undo dependent task changes first"
            );
            ensure!(
                s.db.execute(
                    "DELETE FROM task_ops WHERE op=? AND (state!='sending' OR lease<=unixepoch())",
                    [id]
                )? == 1,
                "Unknown task operation or request still in progress"
            );
            s.events_changed();
            Ok(())
        })
    }
}

impl Store {
    pub fn move_task_row(&self, dest: i64, o: &Object, t: &TaskBinding) -> Result<()> {
        ensure!(
            self.db.execute(
                "UPDATE events SET calendar=?1,url=?2,etag=?3,data=?4
            WHERE id=?5 AND calendar=?6 AND etag=?7 AND NOT EXISTS
            (SELECT 1 FROM event_components WHERE calendar=?1 AND kind='VTODO' AND uid=?8)",
                params![
                    dest,
                    format!("local-task:{}", t.id),
                    crate::ids::new_uid(),
                    o.ical.to_string(),
                    o.id,
                    o.calendar,
                    o.etag,
                    t.uid
                ]
            )? == 1,
            "Task changed or already exists in the destination"
        );
        self.events_changed();
        Ok(())
    }
}

impl Store {
    pub fn graph_task_snapshots(&self, list: i64) -> Result<Vec<(String, String)>> {
        let mut q = self.db.prepare("SELECT url,jmap_json FROM events WHERE calendar=?")?;
        Ok(q.query_map([list], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn bind_tasks(&self, c: &Calendar, objects: &mut [Object]) -> Result<()> {
        let mut q = self
            .db
            .prepare_cached("SELECT address,uid,task_id FROM task_bindings WHERE list_id=?")?;
        let mut map = std::collections::HashMap::new();
        let mut rows = q.query([c.task_list_id().id.to_string()])?;
        while let Some(r) = rows.next()? {
            map.insert(
                r.get::<_, String>(0)?,
                (r.get::<_, String>(1)?, r.get::<_, String>(2)?.parse()?),
            );
        }
        if c.details.service == crate::model::calendar::Service::GraphTasks && c.details.task_extensions {
            for o in objects.iter_mut().filter(|o| o.calendar == c.id) {
                if let Some(t) = o.ical.children_named("VTODO").next()
                    && let Ok(id) = t.text("X-THURN-GRAPH-KEY").parse::<uuid::Uuid>()
                {
                    map.insert(o.url.clone(), (t.text("UID"), c.task_list_id().scoped_key(id)));
                }
            }
        }
        if !map.is_empty() {
            for o in objects.iter_mut().filter(|o| o.calendar == c.id) {
                o.task_key = map.get(&o.url).cloned();
            }
        }
        Ok(())
    }
}

impl Store {
    pub fn plan_task_move(&self, op: &str, to: &Calendar, previous: Option<&str>) -> Result<()> {
        self.db.execute(
            "UPDATE task_delivery SET destination=?, prerequisite=? WHERE op=?",
            params![to.task_list_id().id.to_string(), previous, op],
        )?;
        Ok(())
    }

    pub fn task_receipt(&self, op: &str, address: &str) -> Result<()> {
        ensure!(
            self.db.execute(
                "UPDATE task_delivery SET receipt=? WHERE op=? AND EXISTS
            (SELECT 1 FROM task_ops WHERE op=?2 AND state='sending')",
                params![address, op]
            )? == 1,
            "Task claim lost"
        );
        Ok(())
    }

    pub fn postpone_task(&self, id: &str, minimum: i64) -> Result<()> {
        self.transaction(|s| {
            s.db.execute(
                "UPDATE task_delivery SET attempts=attempts+1,
                retry_at=unixepoch()+max(?2,min(3600,15 << min(8,attempts)))+(random() & 7)
                WHERE op=?1",
                params![id, minimum],
            )?;
            s.finish_task(id, Some("pending"))
        })
    }

    pub fn rebase_task(&self, id: &str, old: &Object, draft: &str) -> Result<()> {
        ensure!(
            self.db.execute(
                "UPDATE task_ops SET original=?,revision=?,draft=? WHERE op=? AND state='sending'",
                params![old.ical.to_string(), old.etag, draft, id]
            )? == 1,
            "Task claim lost"
        );
        Ok(())
    }

    pub fn accept_task(
        &self,
        op: &TaskOperation,
        dest: &Calendar,
        address: &str,
        confirmed: Option<&Object>,
        uid: &str,
    ) -> Result<()> {
        let list = dest.task_list_id().id.to_string();
        self.transaction(|s|{
            let original:Option<String>=s.db.query_row("SELECT original FROM task_ops WHERE op=? AND (state IN ('review','sending'))",
                [&op.id],|r|r.get(0))?;
            if let Some(obj)=confirmed{
                ensure!(s.db.query_row("SELECT EXISTS(SELECT 1 FROM events WHERE calendar=? AND url=? AND etag=?)",
                    params![dest.id,address,obj.etag],|r|r.get::<_,bool>(0))?,"Task changed before acknowledgement");
            }
            if (original.is_none() || op.destination.is_some()) && confirmed.is_some(){
                let stable:Option<String>=s.db.query_row("SELECT task_id FROM task_bindings WHERE list_id=? AND address=? AND uid=?",
                    params![op.list,op.address,op.uid],|r|r.get(0)).optional()?;
                let stable=stable.unwrap_or(uuid::Uuid::new_v5(&op.list.parse()?,op.uid.as_bytes()).to_string());
                s.db.execute("INSERT OR REPLACE INTO task_bindings VALUES(?,?,?,?,?)",
                     params![list,address,uid,stable,op.account])?;
                if uid!=op.uid{
                    let mut q=s.db.prepare("SELECT t.op,t.draft FROM task_delivery d JOIN task_ops t USING(op)
                        WHERE d.prerequisite=? AND t.state='pending' AND d.destination IS NULL")?;
                    for row in q.query_map([&op.id], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))?{
                        let (id,data)=row?;
                        let mut root=thurn_ical::ical::parse_for_edit(&data).context("Invalid child draft")?;
                        for item in root.children.iter_mut().filter(|t|t.name=="VTODO"){
                            for p in &mut item.props{
                                if p.name=="RELATED-TO" && p.param("RELTYPE")==Some("PARENT") && p.text()==op.uid{
                                    p.value=thurn_ical::vcard::escape(uid);
                                }
                            }
                        }
                        s.db.execute("UPDATE task_ops SET draft=? WHERE op=?", params![root.to_string(),id])?;
                    }
                }
            }
            if confirmed.is_some(){
                let id:Option<String>=s.db.query_row("SELECT task_id FROM task_bindings WHERE list_id=? AND address=? AND uid=?",
                    params![list,address,uid],|r|r.get(0)).optional()?;
                let id=id.unwrap_or_else(||uuid::Uuid::new_v5(&dest.task_list_id().id,uid.as_bytes()).to_string());
                super::calendar_rows::record_task_activity(s,&op.account,[(id,"Provider confirmed")])?;
            }
            if op.destination.is_some() || confirmed.is_none(){
                s.db.execute("DELETE FROM task_bindings WHERE list_id=? AND address=? AND uid=?",params![op.list,op.address,op.uid])?;
            }
            // Undo requires the exact version the provider returned. Retain only
            // a bounded history, excluding operations still being compensated.
            s.db.execute("DELETE FROM task_history WHERE op=(SELECT undo_of FROM task_delivery WHERE op=?)",[&op.id])?;
            s.db.execute("INSERT INTO task_history(op,account,list_id,uid,address,revision,original,confirmed,source)
                VALUES(?,?,?,?,?,?,?,?,?)",params![op.id,op.account,list,uid,address,confirmed.map_or("",|o|o.etag.as_str()),
                    original,confirmed.map(|o|o.ical.to_string()),op.destination.as_ref().map(|_|&op.list)])?;
            s.db.execute("DELETE FROM task_history WHERE rowid IN (SELECT rowid FROM task_history ORDER BY rowid DESC LIMIT -1 OFFSET 50)
                AND op NOT IN (SELECT undo_of FROM task_delivery WHERE undo_of IS NOT NULL)",[])?;
            ensure!(s.db.execute("DELETE FROM task_ops WHERE op=? AND state IN ('review','sending')",[&op.id])?==1,
                "Task changed during reconciliation");
            s.events_changed();
            Ok(())
        })
    }

    pub fn task_history(&self) -> Result<Vec<TaskHistory>> {
        let mut q = self.db.prepare(
            "SELECT op,account,list_id,uid,address,revision,original,confirmed,source FROM task_history
            WHERE op NOT IN (SELECT undo_of FROM task_delivery WHERE undo_of IS NOT NULL) ORDER BY rowid DESC",
        )?;
        Ok(q.query_map([], |r| {
            Ok(TaskHistory {
                id: r.get(0)?,
                account: r.get(1)?,
                list: r.get(2)?,
                uid: r.get(3)?,
                address: r.get(4)?,
                revision: r.get(5)?,
                original: r.get(6)?,
                confirmed: r.get(7)?,
                source: r.get(8)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn is_task_undo(&self, id: &str) -> Result<bool> {
        Ok(self
            .db
            .query_row("SELECT undo_of IS NOT NULL FROM task_delivery WHERE op=?", [id], |r| {
                r.get(0)
            })?)
    }

    pub fn link_task_undo(&self, op: &str, original: &str) -> Result<()> {
        ensure!(
            self.db.execute(
                "UPDATE task_delivery SET undo_of=?1 WHERE op=?2 AND EXISTS
            (SELECT 1 FROM task_history WHERE op=?1)",
                params![original, op]
            )? == 1,
            "Undo expired"
        );
        Ok(())
    }
}

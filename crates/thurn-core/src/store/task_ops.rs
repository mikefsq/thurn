//! Pending work must outlive a discarded snapshot or a revoked list.
use super::Store;
use crate::calendar::{Calendar, Object, TaskOperation};
use anyhow::{Result, ensure};
use rusqlite::params;

impl Store {
    pub(crate) fn enqueue_task(
        &self,
        c: &Calendar,
        uid: &str,
        old: Option<&Object>,
        draft: Option<&str>,
    ) -> Result<String> {
        let id = crate::ids::new_uid();
        self.transaction(|s| {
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
            s.events_changed();
            Ok(id)
        })
    }

    pub fn task_operations(&self, list: Option<&Calendar>) -> Result<Vec<TaskOperation>> {
        let mut q = self.db.prepare_cached(
            "SELECT op,account,list_id,task_uid,address,revision,original,draft,
            CASE WHEN state='sending' AND lease<=unixepoch() THEN 'uncertain' ELSE state END
            FROM task_ops WHERE (?1 IS NULL OR list_id=?1) ORDER BY rowid",
        )?;
        Ok(q.query_map([list.map(|c| c.task_list_id().id.to_string())], |r| {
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
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub(crate) fn claim_task(&self, id: &str) -> Result<bool> {
        Ok(self.db.execute(
            "UPDATE task_ops SET state='sending',lease=unixepoch()+300 WHERE op=? AND state='pending'",
            [id],
        )? == 1)
    }

    pub(crate) fn finish_task(&self, id: &str, state: Option<&str>) -> Result<()> {
        self.transaction(|s| {
            let n = if let Some(state) = state {
                s.db.execute("UPDATE task_ops SET state=? WHERE op=? AND state='sending'", [state, id])?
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
                s.db.execute("DELETE FROM task_ops WHERE op=? AND (state!='sending' OR lease<=unixepoch())", [id])?
                    == 1,
                "Unknown task operation or request still in progress"
            );
            s.events_changed();
            Ok(())
        })
    }
}

impl Store {
    pub(crate) fn move_task_row(&self, dest: i64, o: &Object, t: &crate::calendar::TaskBinding) -> Result<()> {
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

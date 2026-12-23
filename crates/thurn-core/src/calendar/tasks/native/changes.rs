use super::*;
use crate::store::CalendarRow;

#[derive(Default)]
pub(super) struct Batch {
    pub(super) full: bool,
    pub(super) rows: HashMap<String, Value>,
    pub(super) removed: HashSet<String>,
}

impl Batch {
    fn collect(&mut self, items: Vec<Value>) -> Result<()> {
        for mut item in items {
            if let Some(map) = item.as_object_mut() {
                map.remove("_thurnTree");
            }
            let id = field(&item, "id")?.to_owned();
            segment(&id)?;
            if item["deleted"] == true || item.get("@removed").is_some() {
                self.rows.remove(&id);
                self.removed.insert(id);
            } else {
                self.removed.remove(&id);
                self.rows.insert(id, item);
            }
        }
        Ok(())
    }
}

pub(super) async fn google(g: &google::Api, path: &str, since: Option<&str>) -> Result<Vec<Value>> {
    let mut rows = Vec::new();
    let mut tokens = HashSet::new();
    let mut next: Option<String> = None;
    for _ in 0..5000 {
        let mut url = reqwest::Url::parse(GOOGLE)?;
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("maxResults", "100");
            if let Some(s) = since {
                for k in ["showCompleted", "showDeleted", "showHidden", "showAssigned"] {
                    q.append_pair(k, "true");
                }
                if !s.is_empty() {
                    q.append_pair("updatedMin", s);
                }
            }
            if let Some(t) = &next {
                q.append_pair("pageToken", t);
            }
        }
        let mut page = g
            .request("GET", &format!("{path}?{}", url.query().unwrap()), None, None)
            .await?;
        if page.get("items").is_some() {
            rows.extend(crate::jmap::collections::take_array(&mut page, "items")?);
        } else {
            ensure!(
                page["kind"]
                    == if since.is_some() {
                        "tasks#tasks"
                    } else {
                        "tasks#taskLists"
                    },
                "Incomplete Google task listing"
            );
        }
        let Some(token) = page.get("nextPageToken") else {
            return Ok(rows);
        };
        let token = token.as_str().context("Invalid Google task cursor")?;
        ensure!(
            !token.is_empty() && tokens.insert(token.to_owned()),
            "Repeated Google task cursor"
        );
        next = Some(token.to_owned());
    }
    bail!("Google task listing too large")
}

pub(super) async fn google_tasks(g: &google::Api, id: &str, since: &str) -> Result<(Batch, String)> {
    let path = format!("lists/{}/tasks", segment(id)?);
    let now = Timestamp::now();
    let start = since
        .parse::<Timestamp>()
        .ok()
        .filter(|t| *t <= now)
        .map(|_| since)
        .unwrap_or("");
    let mut batch = Batch {
        full: start.is_empty(),
        ..Default::default()
    };
    let fetched = google(g, &path, Some(start)).await;
    let rows = match fetched {
        Err(e) if !batch.full && e.downcast_ref::<reqwest::StatusCode>() == Some(&reqwest::StatusCode::GONE) => {
            batch.full = true;
            google(g, &path, Some("")).await?
        }
        other => other?,
    };
    batch.collect(rows)?;
    Ok((batch, (now - SignedDuration::from_secs(120)).to_string()))
}

pub(super) async fn graph(g: &Graph, id: &str, cursor: &str) -> Result<(Batch, String)> {
    let first = String::from(endpoint(&["todo", "lists", id, "tasks", "delta"])?);
    let mut batch = Batch {
        full: cursor.is_empty(),
        ..Default::default()
    };
    let mut url = if batch.full { first.clone() } else { cursor.into() };
    let mut seen = HashSet::new();
    for _ in 0..5000 {
        ensure!(seen.insert(url.clone()), "Repeated Graph task page");
        let mut page = match g.mail_delta_page(&url).await {
            Err(e) if !batch.full && e.downcast_ref::<reqwest::StatusCode>() == Some(&reqwest::StatusCode::GONE) => {
                batch = Batch {
                    full: true,
                    ..Default::default()
                };
                url = first.clone();
                seen.clear();
                continue;
            }
            other => other?,
        };
        batch.collect(crate::jmap::collections::take_array(&mut page, "value")?)?;
        if let Some(next) = page["@odata.nextLink"].as_str() {
            url = next.into();
        } else {
            let next = field(&page, "@odata.deltaLink")?;
            ensure!(!next.is_empty(), "Missing Graph task cursor");
            return Ok((batch, next.into()));
        }
    }
    bail!("Graph task listing too large")
}

pub(super) async fn jmap(j: &CollectionApi, start: &str) -> Result<(Batch, String)> {
    let mut batch = Batch::default();
    let mut state = start.to_owned();
    let mut ids = HashSet::new();
    for _ in 0..5000 {
        if state.is_empty() {
            break;
        }
        let page = match j.call("Task/changes", json!({"sinceState":state})).await {
            Err(e) if format!("{e:#}").contains("cannotCalculateChanges") => break,
            other => other?,
        };
        ensure!(page["oldState"] == state, "Unexpected JMAP task state");
        for key in ["created", "updated", "destroyed"] {
            for id in array(&page, key)? {
                let id = id.as_str().context("Invalid changed task")?.to_owned();
                if key == "destroyed" {
                    ids.remove(&id);
                    batch.removed.insert(id);
                } else {
                    batch.removed.remove(&id);
                    ids.insert(id);
                }
            }
        }
        let next = field(&page, "newState")?;
        if page["hasMoreChanges"] == false {
            if ids.is_empty() {
                return Ok((batch, next.into()));
            }
            for chunk in ids.into_iter().collect::<Vec<_>>().chunks(j.page().await?) {
                let mut got = j.call("Task/get", json!({"ids":chunk})).await?;
                let items = array(&got, "list")?;
                ensure!(
                    got["state"] == next
                        && items.len() == chunk.len()
                        && chunk.iter().all(|id| items.iter().any(|v| v["id"] == *id)),
                    "Tasks changed during sync"
                );
                batch.collect(crate::jmap::collections::take_array(&mut got, "list")?)?;
            }
            return Ok((batch, next.into()));
        }
        ensure!(
            page["hasMoreChanges"] == true && state != next,
            "Invalid JMAP task pagination"
        );
        state = next.into();
    }
    let now = j.call("Task/get", json!({"ids":[]})).await?;
    let token = field(&now, "state")?;
    let mut batch = Batch {
        full: true,
        ..Default::default()
    };
    batch.collect(j.snapshot("Task", token).await?)?;
    Ok((batch, token.into()))
}

pub(super) fn apply(store: &Store, r: &CalendarRow, key: &str, batch: &Batch, next: &str) -> Result<usize> {
    store.transaction(|s| {
        ensure!(
            s.calendars()?.iter().any(|row| row.id == r.id
                && row.url == r.url
                && row.account == r.account
                && row.token == r.token
                && row.sync_enabled),
            "Task list changed during sync"
        );
        let mut changed = 0;
        let mut removed = batch.removed.clone();
        if batch.full {
            removed.extend(
                s.events(Some(r.id))?
                    .into_iter()
                    .map(|o| o.url)
                    .filter(|id| !batch.rows.contains_key(id)),
            );
        }
        for (id, item) in &batch.rows {
            if r.details.service == JmapTasks {
                let memberships = item["taskListIds"].as_object();
                let Some(lists) = memberships.filter(|m| !m.is_empty() && m.values().all(|v| v == true)) else {
                    // An unassignable task must never erase an earlier copy
                    // or poison a different list in the shared JMAP snapshot.
                    ensure!(
                        !memberships.is_some_and(|m| m.contains_key(key))
                            && s.calendar_matches(r.id, &Lookup::Url(id))?.is_empty(),
                        "Invalid task memberships"
                    );
                    continue;
                };
                if !lists.contains_key(key) {
                    removed.insert(id.clone());
                    continue;
                }
            }
            let (tag, root) = fields::project(r.details.service, item)?;
            changed += s.put_jmap_event(r.id, id, &tag, &root.to_string(), &item.to_string())?;
        }
        for id in removed {
            changed += usize::from(s.delete_event(r.id, &id)?);
        }
        s.set_calendar_state(r.id, "", next)?;
        Ok(changed)
    })
}

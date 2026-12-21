use super::*;

fn graph_time(v: &Value) -> Result<Option<TaskDate>> {
    if v.is_null() {
        return Ok(None);
    }
    let zone = field(v, "timeZone")?;
    let zone = windows_zones::WINDOWS_ZONES
        .iter()
        .find(|(k, _)| *k == zone)
        .map_or(zone, |(_, z)| *z);
    Ok(Some(TaskDate::Time {
        local: field(v, "dateTime")?.trim_end_matches('Z').parse()?,
        zone: Some(zone.into()),
    }))
}

fn related(v: &Value) -> impl Iterator<Item = &str> {
    v["relatedTo"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, r)| r["relation"]["parent"] == true)
        .map(|(k, _)| k.as_str())
}

pub(super) fn project(s: Service, v: &Value) -> Result<(String, Component)> {
    let mut t = Component::new("VTODO");
    let id = field(v, "id")?;
    let (tag, done, locked) = match s {
        GoogleTasks => {
            if let Some(p) = v["parent"].as_str() {
                t.set_text("RELATED-TO", p);
            }
            if let Some(pos) = v["position"].as_str() {
                t.set_text("X-THURN-POSITION", pos);
            }
            if let Some(planned) = v["due"].as_str() {
                let day = planned.get(..10).context("Invalid planned date")?.parse()?;
                outline::date(&mut t, "X-THURN-PLANNED-V1", &Some(TaskDate::Day(day)))?;
            }
            if !v["deadline"].is_null() && v["deadline"] != json!({}) {
                let d = &v["deadline"]["date"];
                let day = format!(
                    "{}-{:02}-{:02}",
                    d["year"],
                    d["month"].as_u64().context("Missing deadline month")?,
                    d["day"].as_u64().context("Missing deadline day")?
                )
                .parse()?;
                outline::date(&mut t, "DUE", &Some(TaskDate::Day(day)))?;
            }
            t.set_text("DESCRIPTION", v["notes"].as_str().unwrap_or_default());
            (
                v["etag"].as_str().unwrap_or_default().into(),
                v["status"] == "completed",
                v["hidden"] == true || !v["assignmentInfo"].is_null() || !v["recurrence"].is_null(),
            )
        }
        GraphTasks => {
            graph_tree::project(v, &mut t)?;
            if !v["recurrence"].is_null() {
                t.set_text("X-THURN-GRAPH-REPEAT", &v["recurrence"].to_string());
            }
            t.set_text("DESCRIPTION", v["body"]["content"].as_str().unwrap_or_default());
            for (name, key) in [("DUE", "dueDateTime"), ("DTSTART", "startDateTime")] {
                // To Do encodes a calendar deadline as midnight in a
                // dateTimeTimeZone. Never shift that day into the viewer's zone.
                let value = match graph_time(&v[key])? {
                    Some(TaskDate::Time { local, .. })
                        if name == "DUE" && local.time() == jiff::civil::Time::midnight() =>
                    {
                        Some(TaskDate::Day(local.date()))
                    }
                    other => other,
                };
                outline::date(&mut t, name, &value)?;
            }
            for category in v["categories"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                t.props
                    .push(Prop::new("CATEGORIES", &thurn_dav::vcard::escape(category)));
            }
            if v["isReminderOn"] == true
                && let Some(TaskDate::Time { local, zone: name }) = graph_time(&v["reminderDateTime"])?
            {
                let mut alarm = Component::new("VALARM");
                if let Some(at) = zone(name.as_deref().unwrap_or("UTC")).resolve(local) {
                    alarm.set_raw(
                        "TRIGGER",
                        &[("VALUE", "DATE-TIME")],
                        &at.strftime("%Y%m%dT%H%M%SZ").to_string(),
                    );
                    alarm.set_text("ACTION", "DISPLAY");
                    t.children.push(alarm);
                }
            }
            (
                v["@odata.etag"].as_str().unwrap_or_default().into(),
                v["status"] == "completed",
                !v["recurrence"].is_null() || v["body"]["contentType"] == "html",
            )
        }
        JmapTasks => {
            ensure!(
                v["@type"].is_null() || v["@type"] == "Task",
                "Unsupported JMAP task type"
            );
            t.set_text("DESCRIPTION", v["description"].as_str().unwrap_or_default());
            for p in related(v) {
                t.props.push(Prop::new("RELATED-TO", &thurn_dav::vcard::escape(p)));
            }
            if let Some(n) = v["priority"].as_u64() {
                t.set_text("PRIORITY", &n.to_string());
            }
            for (key, name) in [("start", "DTSTART"), ("due", "DUE")] {
                if let Some(value) = v[key].as_str() {
                    let local: DateTime = value.parse()?;
                    let d = if v["showWithoutTime"] == true {
                        TaskDate::Day(local.date())
                    } else {
                        TaskDate::Time {
                            local,
                            zone: v["timeZone"].as_str().map(String::from),
                        }
                    };
                    outline::date(&mut t, name, &Some(d))?;
                }
            }
            (
                revision(v),
                v["progress"] == "completed",
                v["taskListIds"].as_object().is_none_or(|m| m.len() != 1)
                    || ["recurrenceRules", "recurrenceOverrides", "participants"]
                        .iter()
                        .any(|k| !v[k].is_null()),
            )
        }
        _ => bail!("Unknown task format"),
    };
    t.set_text("UID", if s == JmapTasks { field(v, "uid")? } else { id });
    t.set_text("SUMMARY", field(v, "title")?);
    if (s == GoogleTasks && !v["recurrence"].is_null())
        || (s == GraphTasks
            && !v["recurrence"].is_null()
            && crate::graph_calendar::rrule_of(&v["recurrence"]).is_none())
        || (s == JmapTasks && (!v["recurrenceRules"].is_null() || !v["recurrenceOverrides"].is_null()))
    {
        t.set_text(
            "X-THURN-REPEAT-INFO",
            "Recurring task · inspect the full schedule in the provider’s task editor.",
        );
        if let Some(overrides) = v["recurrenceOverrides"].as_object() {
            for date in overrides.keys().take(8) {
                t.props.push(Prop::new(
                    "X-THURN-REPEAT-INFO",
                    &thurn_dav::vcard::escape(&format!("Exception · {date}")),
                ));
            }
        }
    }
    let modified = if s == GraphTasks {
        "lastModifiedDateTime"
    } else {
        "updated"
    };
    if let Some(at) = v[modified].as_str().and_then(|s| s.parse::<Timestamp>().ok()) {
        t.set_raw("LAST-MODIFIED", &[], &at.strftime("%Y%m%dT%H%M%SZ").to_string());
    }
    t.set_text(
        "STATUS",
        if done {
            "COMPLETED"
        } else if v["progress"] == "cancelled" {
            "CANCELLED"
        } else {
            "NEEDS-ACTION"
        },
    );
    if locked {
        t.set_text("X-THURN-READONLY", "TRUE");
    }
    let mut root = Component::calendar();
    root.children.push(t);
    Ok((tag, root))
}

pub(super) fn relations(patch: &mut Value, raw: &Value) -> Result<()> {
    let Some(parent) = patch.as_object_mut().unwrap().remove("parent") else {
        return Ok(());
    };
    let mut rel = raw["relatedTo"].as_object().cloned().unwrap_or_default();
    for uid in related(raw) {
        let kinds = rel.get_mut(uid).unwrap()["relation"]
            .as_object_mut()
            .context("Invalid task relation")?;
        kinds.remove("parent");
        if kinds.is_empty() {
            rel.remove(uid);
        }
    }
    if let Some(uid) = parent.as_str() {
        rel.entry(uid).or_insert_with(|| json!({"@type":"Relation"}))["relation"]["parent"] = json!(true);
    }
    patch["relatedTo"] = if rel.is_empty() { Value::Null } else { json!(rel) };
    Ok(())
}

pub(super) fn patch(s: Service, old: Option<&Component>, new: &Component) -> Result<Value> {
    let t = new.children_named("VTODO").next().context("Missing task")?;
    let old = old.and_then(|r| r.children_named("VTODO").next());
    let changed = |name: &str| old.and_then(|o| o.get(name)) != t.get(name);
    let mut data = json!({});
    if old.is_none() && s == JmapTasks {
        data = json!({"@type":"Task","uid":t.text("UID")});
    }
    if changed("SUMMARY") {
        data["title"] = json!(t.text("SUMMARY"));
    }
    if changed("DESCRIPTION") {
        let text = t.text("DESCRIPTION");
        match s {
            GraphTasks => data["body"] = json!({"contentType":"text","content":text}),
            GoogleTasks => data["notes"] = json!(text),
            _ => data["description"] = json!(text),
        }
    }
    if s == GraphTasks {
        if changed("X-THURN-GRAPH-REPEAT") {
            data["recurrence"] = t
                .get("X-THURN-GRAPH-REPEAT")
                .map(|p| serde_json::from_str(&p.text()))
                .transpose()?
                .unwrap_or(Value::Null);
        }
        let categories = |t: &Component| t.all("CATEGORIES").map(Prop::text).collect::<Vec<_>>();
        let values = categories(t);
        if values != old.map(categories).unwrap_or_default() {
            data["categories"] = json!(values);
        }
        let reminder = |t: &Component| t.children_named("VALARM").next().map(|a| a.text("TRIGGER"));
        let now = reminder(t);
        if now != old.and_then(reminder) {
            data["isReminderOn"] = json!(now.is_some());
            if let Some(trigger) = now {
                let date = DateTime::strptime("%Y%m%dT%H%M%SZ", trigger)?;
                data["reminderDateTime"] =
                    json!({"dateTime":date.strftime("%Y-%m-%dT%H:%M:%S").to_string(),"timeZone":"UTC"});
            }
        }
    }
    if s == GoogleTasks
        && let Some(p) = t.get("X-THURN-PREVIOUS-V1")
    {
        data["previous"] = json!(p.text().strip_prefix("id:").context("Invalid sibling")?);
        data["parent"] = json!(outline::parent(t));
    }
    let parent_changed = old
        .into_iter()
        .flat_map(|o| o.all("RELATED-TO"))
        .ne(t.all("RELATED-TO"));
    if s == GraphTasks && (parent_changed || changed("X-THURN-GRAPH-PARENT") || changed("X-APPLE-SORT-ORDER")) {
        ensure!(
            outline::invalid_parent(t, true).is_none(),
            "Resolve the missing parent before reordering"
        );
        data["tree"] = json!({"parent":outline::parent(t),"order":t.get("X-APPLE-SORT-ORDER").map(Prop::text),
            "key":t.text("X-THURN-GRAPH-KEY"),"uid":t.text("UID")});
    } else if parent_changed {
        data["parent"] = json!(outline::parent(t));
    }
    if changed("PRIORITY") {
        data["priority"] = json!(t.text("PRIORITY").parse::<u8>()?);
    }
    if changed("STATUS") && (old.is_some() || state(t).0) {
        let done = state(t).0;
        if s == JmapTasks {
            data["progress"] = json!(if done { "completed" } else { "needs-action" });
        } else {
            data["status"] = json!(if done {
                "completed"
            } else if s == GoogleTasks {
                "needsAction"
            } else {
                "notStarted"
            });
        }
    }
    if changed("X-THURN-PLANNED-V1") {
        data["due"] = match t.get("X-THURN-PLANNED-V1").and_then(TaskDate::read) {
            Some(TaskDate::Day(d)) => json!(format!("{d}T00:00:00Z")),
            _ => Value::Null,
        };
    }
    for (name, k) in [("DUE", "due"), ("DTSTART", "start")] {
        if !changed(name) {
            continue;
        }
        let date = t
            .get(name)
            .map(|p| TaskDate::read(p).context("Invalid task date"))
            .transpose()?;
        if s == GoogleTasks {
            data["deadline"] = match date {
                Some(TaskDate::Day(d)) => {
                    json!({"date":{"year":d.year(),"month":d.month(),"day":d.day()}})
                }
                None => json!({}),
                _ => bail!("Google Tasks accepts dates only"),
            };
            continue;
        }
        let key = if s == GraphTasks {
            format!("{k}DateTime")
        } else {
            k.into()
        };
        let Some(date) = date else {
            data[key] = Value::Null;
            continue;
        };
        let (local, tz, day) = match date {
            TaskDate::Day(d) => (
                d.at(0, 0, 0, 0),
                (s == GraphTasks && name == "DUE").then(|| "UTC".into()),
                true,
            ),
            TaskDate::Time { local, zone } => (local, zone, false),
        };
        let value = local.strftime("%Y-%m-%dT%H:%M:%S").to_string();
        if s == GraphTasks {
            let tz = tz
                .or_else(|| jiff::tz::TimeZone::system().iana_name().map(String::from))
                .context("Select a named time zone for Microsoft To Do")?;
            data[key] = json!({"dateTime":value,"timeZone":tz});
        } else {
            for other in ["DUE", "DTSTART"]
                .iter()
                .filter_map(|name| t.get(name).and_then(TaskDate::read))
            {
                ensure!(
                    match other {
                        TaskDate::Day(_) => day,
                        TaskDate::Time { zone, .. } => !day && zone == tz,
                    },
                    "JMAP start and deadline must share date type and zone"
                );
            }
            data[key] = json!(value);
            data["showWithoutTime"] = json!(day);
            data["timeZone"] = json!(tz);
        }
    }
    Ok(data)
}

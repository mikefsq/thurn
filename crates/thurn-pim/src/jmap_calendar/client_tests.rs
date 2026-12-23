//! Two independent profiles, both talking to the same disposable calendar.
use crate::jmap::test_support::{account, mock_server};
use crate::{
    calendar,
    config::{Account, Dav},
    jmap_calendar::{self as api, Access, CALENDARS},
    sync::testing::fixture,
};
use anyhow::Result;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct CalendarServer {
    grants: Value,
    revision: usize,
    event: Option<Value>,
    writes: usize,
}

async fn login(server: &Arc<Mutex<CalendarServer>>, owner: bool) -> Account {
    let server = server.clone();
    let port = mock_server(
        move |method, args| {
            let mut s = server.lock().unwrap();
            let mut full = json!({"mayReadFreeBusy":true,"mayReadItems":true,"mayWriteAll":true,
            "mayWriteOwn":true,"mayRSVP":true,"mayUpdatePrivate":true,"mayShare":true,"mayDelete":true});
            if !owner {
                full = s.grants["guest"].clone();
            }
            let mut reply = json!({"accountId":"a","state":s.revision.to_string()});
            match method {
                "Calendar/get" => {
                    reply["list"] = if full.is_null() {
                        json!([])
                    } else {
                        json!([{"id":"work","name":"Shared",
                    "isSubscribed":true,"isDefault":true,"myRights":full,"shareWith":s.grants,
                    "calDavUrl":"http://127.0.0.1:31232/test/calendar"}])
                    };
                }
                "Principal/query" => {
                    assert_eq!(args["filter"]["email"], "guest@example.org");
                    reply["ids"] = json!(["guest"]);
                }
                "Principal/get" => {
                    reply["list"] = if args["ids"] == json!([]) {
                        json!([])
                    } else {
                        json!([{"id":"guest","type":"individual","email":"guest@example.org","name":"Guest"}])
                    }
                }
                "Calendar/set" => {
                    assert!(owner);
                    assert_eq!(args["ifInState"], reply["state"]);
                    let delta = &args["update"]["work"];
                    if let Some(v) = delta.get("shareWith") {
                        s.grants = v.clone();
                    } else {
                        let grant = delta.get("shareWith/guest").unwrap();
                        if grant.is_null() {
                            s.grants = json!({});
                        } else {
                            s.grants["guest"] = grant.clone();
                        }
                    }
                    s.revision += 1;
                    reply["updated"] = json!({"work":null});
                }
                "CalendarEvent/get" => {
                    assert!(args["ids"] == json!([]) || full["mayReadItems"] == true);
                    reply["state"] = json!(s.writes.to_string());
                    reply["list"] = if args["ids"] == json!(["meeting"]) {
                        json!([s.event])
                    } else {
                        json!([])
                    };
                }
                "CalendarEvent/query" => {
                    reply["queryState"] = json!(s.writes.to_string());
                    reply["position"] = args["position"].clone();
                    reply["ids"] = if s.event.is_some() && args["position"] == 0 {
                        json!(["meeting"])
                    } else {
                        json!([])
                    };
                }
                "CalendarEvent/changes" => return Err("cannotCalculateChanges"),
                "CalendarEvent/set" => {
                    assert_eq!(full["mayWriteAll"], true);
                    assert_eq!(args["sendSchedulingMessages"], false);
                    if let Some(create) = args.get("create") {
                        let mut event = create["event"].clone();
                        event["id"] = json!("meeting");
                        s.event = Some(event);
                        reply["created"] = json!({"event":{"id":"meeting"}});
                    } else {
                        assert_eq!(args["ifInState"], s.writes.to_string());
                        if let Some(update) = args.get("update") {
                            s.event.as_mut().unwrap()["title"] = update["meeting"]["title"].clone();
                            reply["updated"] = json!({"meeting":null});
                        } else {
                            assert_eq!(args["destroy"], json!(["meeting"]));
                            s.event = None;
                            reply["destroyed"] = json!(["meeting"]);
                        }
                    }
                    s.writes += 1;
                }
                _ => panic!("unexpected {method}"),
            }
            Ok(reply)
        },
        move |_, v| {
            let dir = "urn:ietf:params:jmap:principals";
            for cap in [CALENDARS, dir] {
                v["primaryAccounts"][cap] = json!("a");
                v["capabilities"][cap] = json!({});
                v["accounts"]["a"]["accountCapabilities"][cap] = json!({});
            }
            let caps = &mut v["accounts"]["a"]["accountCapabilities"];
            caps[dir]["currentUserPrincipalId"] = json!(if owner { "owner" } else { "guest" });
            caps["urn:ietf:params:jmap:principals:owner"] = json!({"principalId":"owner","accountIdForPrincipal":"a"});
        },
    )
    .await;
    let mut a = account(port);
    a.cal = Some(Dav {
        jmap: true,
        ..Default::default()
    });
    a
}

#[tokio::test]
async fn sharing_round_trip_between_profiles_rechecks_stale_rights() -> Result<()> {
    let server = Arc::new(Mutex::new(CalendarServer::default()));
    let (owner, guest) = (login(&server, true).await, login(&server, false).await);
    let (_dir, oc, os, ..) = fixture();
    let (_other, gc, gs, ..) = fixture();
    let (op, gp) = (&oc.paths, &gc.paths);
    api::sync(&owner, op).await?;
    api::sync(&guest, gp).await?;
    assert!(gs.calendars()?.is_empty());
    let cal = calendar::calendars(&os)?.remove(0);
    let acl = api::sharing(&owner, op, &cal).await?;
    let email = "guest@example.org";
    api::change_share(&owner, op, &acl, None, email, Some(Access::View)).await?;
    assert!(
        api::change_share(&owner, op, &acl, None, email, Some(Access::Edit))
            .await
            .is_err()
    );
    api::sync(&guest, gp).await?;
    let shared = calendar::calendars(&gs)?.remove(0);
    assert!(shared.delegated && !shared.can_edit() && !shared.can_add());
    let root=thurn_ical::ical::parse_for_edit("BEGIN:VCALENDAR\nVERSION:2.0\nBEGIN:VEVENT\nUID:sample\nSUMMARY:Original\nDTSTART:20270101T120000Z\nDTEND:20270101T130000Z\nEND:VEVENT\nEND:VCALENDAR").unwrap();
    assert!(api::put(&guest, gp, &shared, &root, None, None).await.is_err());
    let acl = api::sharing(&owner, op, &cal).await?;
    api::change_share(&owner, op, &acl, Some(&acl.people[0]), email, Some(Access::Edit)).await?;
    api::sync(&guest, gp).await?;
    let shared = calendar::calendars(&gs)?.remove(0);
    assert!(shared.can_edit() && shared.can_add());
    api::put(&guest, gp, &shared, &root, None, None).await?;
    api::sync(&owner, op).await?;
    let o = os.calendar_matches(cal.id, &calendar::Lookup::Uid("sample"))?.remove(0);
    let mut next = o.ical.clone();
    next.children
        .iter_mut()
        .find(|t| t.name == "VEVENT")
        .unwrap()
        .set_text("SUMMARY", "Changed");
    api::put(&owner, op, &cal, &next, Some(&o), None).await?;
    api::sync(&guest, gp).await?;
    let current = gs
        .calendar_matches(shared.id, &calendar::Lookup::Uid("sample"))?
        .remove(0);
    assert!(current.ical.to_string().contains("SUMMARY:Changed"));
    let acl = api::sharing(&owner, op, &cal).await?;
    api::change_share(&owner, op, &acl, Some(&acl.people[0]), email, Some(Access::View)).await?;
    // The guest hasn't synced the downgrade yet.
    assert!(api::delete(&guest, gp, &shared, &current).await.is_err());
    assert_eq!(server.lock().unwrap().writes, 2);
    let acl = api::sharing(&owner, op, &cal).await?;
    api::change_share(&owner, op, &acl, Some(&acl.people[0]), email, None).await?;
    api::sync(&guest, gp).await?;
    assert!(gs.calendars()?.is_empty());
    assert!(
        gs.calendar_matches(shared.id, &calendar::Lookup::Uid("sample"))?
            .is_empty()
    );
    let current = os.calendar_matches(cal.id, &calendar::Lookup::Uid("sample"))?.remove(0);
    api::delete(&owner, op, &cal, &current).await?;
    assert!(server.lock().unwrap().event.is_none());
    Ok(())
}

#[tokio::test]
#[ignore = "requires scripts/testserver.sh Radicale fixture"]
async fn hybrid_calendar_sync_with_radicale() -> Result<()> {
    use calendar::{Lookup, Service};
    use thurn_net::dav::{Auth, Client, Kind::Calendars};
    let (_dir, ctx, store, ..) = fixture();
    let paths = &ctx.paths;
    let server = Arc::new(Mutex::new(CalendarServer {
        event: Some(json!({"id":"meeting","uid":"only-jmap","title":"Single meeting",
            "calendarIds":{"work":true},"start":"2027-01-01T10:00:00","duration":"PT1H"})),
        ..Default::default()
    }));
    let jmap = login(&server, true).await;
    let base = "http://127.0.0.1:31232/";
    let mixed = format!("{base}test/calendar/");
    let client = Client::new(base, Auth::Basic("test".into(), "pass".into()))?;
    let mut dav = jmap.clone();
    dav.tasks_enabled = Some(true);
    dav.cal = Some(Dav {
        enabled: Some(false),
        url: Some(base.into()),
        user: Some("test".into()),
        password: Some("pass".into()),
        ..Default::default()
    });
    let task = crate::ids::new_uid();
    let mut files = vec![];
    for (kind, uid) in [("VTODO", task.as_str()), ("VEVENT", "only-jmap")] {
        let url = client.new_url(Calendars, &mixed, &crate::ids::new_uid())?;
        let data = format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Fixture//EN\r\nBEGIN:{kind}\r\nUID:{uid}\r\nSUMMARY:DAV copy\r\nDTSTART:20270101T100000Z\r\nEND:{kind}\r\nEND:VCALENDAR\r\n"
        );
        let tag = client.put(Calendars, &url, &data, None).await?.unwrap();
        files.push((url, tag));
    }
    // Both transports share one profile and run against independent servers.
    tokio::try_join!(api::sync(&jmap, paths), calendar::sync(&dav, paths))?;
    let mut cfg: crate::config::Config = toml::from_str("")?;
    let mut fastmail = jmap.clone();
    // Only the local view selection uses the named provider. Neither HTTP
    // client ever sees this URL.
    fastmail.jmap.as_mut().unwrap().url = "https://api.fastmail.com".into();
    fastmail.tasks_enabled = Some(true);
    cfg.accounts.push(fastmail);
    let rows = calendar::visible_calendars(&store, &cfg)?;
    let list = rows.iter().find(|c| c.url == mixed).unwrap();
    assert_eq!(list.name, "Shared");
    assert!(list.has_tasks() && !list.has_events());
    for query in [Lookup::Uid("only-jmap"), Lookup::Key("only-jmap")] {
        let hit = calendar::lookup(&store, &rows, query)?;
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].ical.children_named("VEVENT").next().unwrap().text("SUMMARY"), "Single meeting");
    }
    let objects = calendar::calendar_objects(&store, &rows)?;
    assert_eq!(
        objects
            .iter()
            .flat_map(|o| o.ical.children_named("VEVENT"))
            .filter(|e| e.text("UID") == "only-jmap")
            .count(),
        1
    );
    assert_eq!(
        calendar::tasks(&rows, &objects)
            .iter()
            .filter(|t| t.binding.uid == task)
            .count(),
        1
    );
    let cursor = store.state("a", "jmap.calendar.snapshot:a")?.unwrap();
    for (url, etag) in files {
        client.delete(&url, Some(&etag)).await?;
    }
    calendar::sync(&dav, paths).await?;
    assert_eq!(store.state("a", "jmap.calendar.snapshot:a")?, Some(cursor));
    assert!(calendar::lookup(&store, &rows, Lookup::TaskUid(&task))?.is_empty());
    let events = rows.iter().find(|r| r.details.service == Service::Jmap).unwrap();
    assert_eq!(store.calendar_matches(events.id, &Lookup::Uid("only-jmap"))?.len(), 1);
    let token = store.dav_state(Calendars, list.id)?.token;
    assert!(!token.is_empty());
    api::sync(&jmap, paths).await?;
    assert_eq!(store.dav_state(Calendars, list.id)?.token, token);
    Ok(())
}

#[tokio::test]
async fn calendar_share_rechecks_directory_state_and_server_result() -> Result<()> {
    use crate::jmap::test_support::{account, mock_server};
    use crate::calendar::{self, Access};
    const CAL: &str = "urn:ietf:params:jmap:calendars";
    const DIR: &str = "urn:ietf:params:jmap:principals";
    let mut version = 1;
    let mut grant = json!({"mayReadItems":true,"mayUpdatePrivate":false});
    let (tx, mut writes) = tokio::sync::mpsc::unbounded_channel();
    let port = mock_server(move |method, args| {
        assert_eq!(args["accountId"], "a");
        match method {
            "Calendar/get" => Ok(json!({"accountId":"a", "state":version.to_string(), "list":[{
                "id":"work", "name":"Work", "myRights":{"mayReadItems":true,"mayShare":true,"mayWriteAll":true,
                    "mayWriteOwn":true,"mayRSVP":true}, "shareWith":{"alex":grant,"admin":{"mayShare":true}}
            }]})),
            "Principal/get" => Ok(json!({"accountId":"a","list":args["ids"].as_array().unwrap().iter()
                .map(|id| json!({"id":id,"type":"individual","name":id,"email":format!("{}@example.org",id.as_str().unwrap())}))
                .collect::<Vec<_>>()})),
            "Calendar/set" => {
                assert_eq!(args["ifInState"],version.to_string());
                let patch = &args["update"]["work"];
                assert_eq!(patch.as_object().unwrap().len(),1);
                tx.send(patch.clone()).unwrap();
                // A second request is acknowledged but deliberately ignored.
                if version == 1 { grant = patch["shareWith/alex"].clone(); }
                version += 1;
                Ok(json!({"accountId":"a","updated":{"work":null}}))
            }
            _ => panic!("unexpected {method}"),
        }
    }, |path, reply| {
        if path != "/jmap/session" { return; }
        for cap in [CAL,DIR] {
            reply["capabilities"][cap] = json!({});
            reply["primaryAccounts"][cap] = json!("a");
        }
        let caps = &mut reply["accounts"]["a"]["accountCapabilities"];
        caps[CAL] = json!({});
        caps[DIR] = json!({"currentUserPrincipalId":"me"});
        caps["urn:ietf:params:jmap:principals:owner"] = json!({"principalId":"me","accountIdForPrincipal":"a"});
    }).await;
    let mut a = account(port);
    a.cal = Some(crate::config::Dav { jmap:true, ..Default::default() });
    let (_dir, ctx, db, ..) = crate::sync::testing::fixture();
    let paths = &ctx.paths;
    let row = calendar::browse(&a, paths).await?.pop().unwrap();
    db.discover_calendar("a", &row, "")?;
    let c = calendar::calendars(&db)?.pop().unwrap();
    let list = calendar::sharing(&a, paths, &c).await?;
    let admin = list.people.iter().find(|p| p.name == "admin").unwrap();
    assert!(calendar::change_share(&a, paths, &list, Some(admin), "", None).await.is_err());
    let alex = list.people.iter().find(|p| p.name == "alex").unwrap();
    calendar::change_share(&a, paths, &list, Some(alex), "", Some(Access::Edit)).await?;
    let patch = writes.try_recv()?["shareWith/alex"].clone();
    assert_eq!(patch["mayWriteAll"], true);
    assert_eq!(patch["mayUpdatePrivate"], false);
    assert!(calendar::change_share(&a, paths, &list, Some(alex), "", None).await.is_err());
    assert!(writes.try_recv().is_err());
    let fresh = calendar::sharing(&a, paths, &c).await?;
    let err = calendar::change_share(&a, paths, &fresh, Some(alex), "", None).await.unwrap_err();
    assert!(err.to_string().contains("did not confirm"), "{err:#}");
    assert_eq!(writes.try_recv()?,json!({"shareWith/alex":null}));
    Ok(())
}

use super::*;
use crate::sync::maildir_tests::{Server, fixture};
use serde_json::{Value, json};

struct Reader {
    incomplete: bool,
    expired: bool,
}

impl EmailReader for Reader {
    async fn changes(&self, state: &str) -> jmap_client::Result<EmailChanges> {
        assert_eq!(state, "old-token");
        let kind = if self.expired {
            "cannotCalculateChanges"
        } else {
            "serverFail"
        };
        Err(jmap_client::Error::Method(
            serde_json::from_value(json!({"type": kind})).unwrap(),
        ))
    }

    async fn mailbox_ids(&self, mailbox: &str, since: Option<i64>) -> Result<Vec<String>> {
        assert!(since.is_some());
        Ok(if mailbox == "inbox" { vec!["recent".into()] } else { vec![] })
    }

    async fn get_page(&self, ids: &[String], props: &[Property]) -> Result<EmailGetResponse> {
        let mut list = Vec::new();
        let mut gone = Vec::new();
        for id in ids {
            if id == "gone" {
                gone.push(id);
                continue;
            }
            if id == "outside" && self.incomplete {
                continue;
            }
            let memberships = match id.as_str() {
                "recent" => json!({"inbox":true, "archive":true}),
                "moved" => json!({"archive":true}),
                "outside" => json!({"inbox":true}),
                _ => panic!("unexpected ID {id}"),
            };
            if id == "outside" {
                assert!(!props.contains(&Property::Subject));
            }
            let mut email = json!({"id":id,"mailboxIds":memberships,"keywords":{"$seen":true,"recovered":true}});
            if props.contains(&Property::Subject) {
                email["subject"] = json!(id);
            }
            list.push(email);
        }
        Ok(serde_json::from_value(
            json!({"accountId":"a","state":"new-token","list":list,"notFound":gone}),
        )?)
    }
}

fn index(store: &mut Store, folder: i64, rid: &str) -> i64 {
    let uid = store.uid_for(folder, rid).unwrap();
    let bytes = format!("Subject: {rid}\r\n\r\nbody");
    store
        .insert_headers(
            folder,
            &[store::parse_header(uid, bytes.as_bytes(), Some(1), bytes.len() as u32, 0)],
        )
        .unwrap();
    store.store_body(folder, uid, bytes.as_bytes()).unwrap();
    store.ids_for_uids(folder, &[uid]).unwrap()[0]
}

#[tokio::test]
async fn expired_state_reconciles_memberships_flags_and_cached_mail_outside_the_window() {
    let (_dir, mut ctx, mut store, inbox, arch, _) = fixture();
    ctx.acct.sync.headers = Window::Days(1);
    let folders = vec![
        (inbox, "INBOX".into(), "inbox".into()),
        (arch, "Archive".into(), "archive".into()),
    ];
    let old = index(&mut store, inbox, "outside");
    let recent = index(&mut store, inbox, "recent");
    let gone = index(&mut store, inbox, "gone");
    index(&mut store, inbox, "moved");
    store.set_state("a", STATE_KEY, Some("old-token")).unwrap();
    store.set_state("a", VERIFIED_KEY, Some("1")).unwrap();
    let mut server = Server::default();

    for reader in [
        Reader {
            expired: false,
            incomplete: false,
        },
        Reader {
            expired: true,
            incomplete: true,
        },
    ] {
        assert!(sync_emails(&ctx, &reader, &mut server, &mut store, &folders).await.is_err());
        assert_eq!(store.state("a", STATE_KEY).unwrap().as_deref(), Some("old-token"));
        assert!(store.row(old).unwrap().is_some());
        assert!(store.row(gone).unwrap().is_some());
    }
    sync_emails(
        &ctx,
        &Reader {
            expired: true,
            incomplete: false,
        },
        &mut server,
        &mut store,
        &folders,
    )
    .await
    .unwrap();
    assert_eq!(store.state("a", STATE_KEY).unwrap().as_deref(), Some("new-token"));
    assert_eq!(store.load_body(old).unwrap().unwrap(), b"Subject: outside\r\n\r\nbody");
    for id in [recent, old] {
        let row = store.row(id).unwrap().unwrap();
        assert_eq!(row.flags, store::SEEN);
        assert_eq!(row.keywords, "recovered");
    }
    assert!(store.row(gone).unwrap().is_none());
    assert_eq!(
        store
            .rows_for_rid("a", "moved")
            .unwrap()
            .iter()
            .map(|(f, _)| *f)
            .collect::<Vec<_>>(),
        [arch]
    );
    assert_eq!(store.rows_for_rid("a", "recent").unwrap().len(), 2);
    assert_eq!(
        store
            .list(&[arch])
            .unwrap()
            .iter()
            .find(|r| r.subject == "moved")
            .unwrap()
            .keywords,
        "recovered"
    );
}

fn mailboxes(boxes: Value) -> Vec<jmap_client::mailbox::Mailbox<Get>> {
    serde_json::from_value(boxes).unwrap()
}

#[test]
fn rename_keeps_nested_mail_and_pending_uploads_through_a_name_exchange() {
    let (_dir, ctx, mut store, _, _, _) = fixture();
    let listing = |a, b| {
        mailboxes(json!([
            {"id":"a","name":a,"isSubscribed":true},
            {"id":"b","name":b,"isSubscribed":true},
            {"id":"c","name":"Child","parentId":"a","isSubscribed":true}
        ]))
    };
    mirror_mailboxes(&ctx, &store, listing("Alpha", "Beta")).unwrap();
    let folders = store.remote_folders("a").unwrap();
    let mut original = HashMap::new();
    for (fid, _, rid) in &folders {
        let id = index(&mut store, *fid, rid);
        mark_listed(&store, *fid).unwrap();
        original.insert(rid.clone(), (*fid, id));
    }
    let child = original["c"].0;
    std::fs::write(store.dir(child).unwrap().join("new/external"), b"pending upload").unwrap();
    store.scan("a").unwrap();
    let pending = store.uploads("a").unwrap().pop().unwrap().id;

    let renamed = listing("Beta", "Alpha");
    mirror_mailboxes(&ctx, &store, renamed).unwrap();
    for (fid, name, rid) in store.remote_folders("a").unwrap() {
        assert_eq!(
            name,
            match rid.as_str() {
                "a" => "Beta",
                "b" => "Alpha",
                "c" => "Beta/Child",
                _ => unreachable!(),
            }
        );
        let (old_fid, id) = original[&rid];
        assert_eq!(fid, old_fid);
        assert!(store.dir(fid).unwrap().ends_with(&name));
        assert!(store.load_body(id).unwrap().is_some());
        assert_ne!(store.folder_state(fid).unwrap().uidvalidity, 0);
    }
    assert!(store.scan("a").unwrap().deleted.is_empty());
    let uploads = store.uploads("a").unwrap();
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0].id, pending);
    assert_eq!(uploads[0].folder, "Beta/Child");
    assert_eq!(std::fs::read(&uploads[0].path).unwrap(), b"pending upload");
}

#[tokio::test]
async fn previously_synced_account_repairs_an_empty_listed_folder() {
    let (_dir, mut ctx, mut store, inbox, arch, _) = fixture();
    ctx.acct.sync.headers = Window::Days(1);
    let folders = vec![
        (inbox, "INBOX".into(), "inbox".into()),
        (arch, "Archive".into(), "archive".into()),
    ];
    store.set_state("a", STATE_KEY, Some("old-token")).unwrap();
    // Simulate an older index that recorded an empty Archive before its first sync.
    assert_ne!(store.folder_state(arch).unwrap().uidvalidity, 0);
    sync_emails(
        &ctx,
        &Reader {
            expired: false,
            incomplete: false,
        },
        &mut Server::default(),
        &mut store,
        &folders,
    )
    .await
    .unwrap();
    assert_eq!(store.list(&[arch]).unwrap()[0].subject, "recent");
    assert_eq!(store.state("a", VERIFIED_KEY).unwrap().as_deref(), Some("1"));
    assert_eq!(store.state("a", STATE_KEY).unwrap().as_deref(), Some("new-token"));
}

#[test]
fn replacement_mailbox_with_the_same_name_requires_a_fresh_listing() {
    let (_dir, ctx, mut store, _, _, _) = fixture();
    let boxes = |id: &str| mailboxes(json!([{"id":id,"name":"Projects","isSubscribed":true}]));
    let old = mirror_mailboxes(&ctx, &store, boxes("old")).unwrap()[0].0;
    let stale = index(&mut store, old, "removed-with-old-mailbox");
    mark_listed(&store, old).unwrap();
    let new = mirror_mailboxes(&ctx, &store, boxes("new")).unwrap()[0].0;
    assert_eq!(store.folder_state(new).unwrap().uidvalidity, 0);
    assert!(store.row(stale).unwrap().is_none());
    assert!(store.remote_email_ids("a").unwrap().is_empty());
}

fn query_page(state: &str, ids: &[&str]) -> QueryResponse {
    serde_json::from_value(json!({"accountId":"a","queryState":state,"position":0,"ids":ids,"limit":2})).unwrap()
}

#[tokio::test]
async fn listing_restarts_from_page_one_when_the_query_state_changes() {
    // Page two of the first pass sees a new state; the second pass is stable.
    let mut calls = vec![];
    let ids = consistent_listing(|pos| {
        calls.push(pos);
        let resp = match (calls.len(), pos) {
            (1, 0) => query_page("s1", &["a", "b"]),
            (2, 2) => query_page("s2", &["c", "d"]),
            (_, 0) => query_page("s2", &["new", "a"]),
            (_, 2) => query_page("s2", &["b"]),
            _ => panic!("unexpected position {pos}"),
        };
        async { Ok(resp) }
    }).await.unwrap();
    assert_eq!(ids, ["new", "a", "b"]);
    assert_eq!(calls, [0, 2, 0, 2]);
}

#[tokio::test]
async fn listing_that_never_holds_still_fails_after_bounded_retries() {
    let mut calls = 0;
    let err = consistent_listing(|_| {
        calls += 1;
        let resp = query_page(&format!("s{calls}"), &["a", "b"]);
        async { Ok(resp) }
    }).await.unwrap_err();
    assert!(err.to_string().contains("kept changing"), "{err}");
    assert_eq!(calls, 2 * LISTING_ATTEMPTS);
}

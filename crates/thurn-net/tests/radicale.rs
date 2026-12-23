//! Radicale integration tests. Start the local server with scripts/testserver.sh up and run
//! cargo test -p thurn-dav --test radicale -- --ignored.

use thurn_net::dav::{Auth, Client, Kind};
use thurn_ical::vcard;

async fn changes(c: &Client, url: &str, token: Option<&str>) -> anyhow::Result<thurn_net::dav::Delta> {
    let mut delta = c.sync_step(url, token).await?;
    for _ in 0..200 {
        if !delta.truncated {
            delta.complete |= token.is_none();
            return Ok(delta);
        }
        let next = c.sync_step(url, delta.token.as_deref()).await?;
        if next.complete { return Ok(next); }
        delta.changed.extend(next.changed);
        delta.gone.extend(next.gone);
        delta.token = next.token;
        delta.truncated = next.truncated;
    }
    anyhow::bail!("Too many DAV pages")
}

#[tokio::test]
#[ignore = "requires the local Radicale test server"]
async fn contacts_round_trip() {
    let base = "http://127.0.0.1:31232/";
    let c = Client::new(base, Auth::Basic("test".into(), "pass".into())).unwrap();
    let books = c.collections(Kind::Contacts).await.unwrap();
    let book = books.iter().find(|b| b.url.ends_with("/test/contacts/")).expect("contacts book (made by testserver.sh)");
    let d0 = changes(&c, &book.url, None).await.unwrap();
    assert!(d0.complete);
    let uid = format!("t{}", std::process::id());
    let card = vcard::Card::new(&uid, "Test Person");
    let url = c.new_url(Kind::Contacts, &book.url, &uid).unwrap();
    c.put(Kind::Contacts, &url, &card.to_string(), None).await.unwrap();
    // If-None-Match must prevent a second creation at the same URL.
    assert!(c.put(Kind::Contacts, &url, &card.to_string(), None).await.is_err());
    let d1 = changes(&c, &book.url, d0.token.as_deref()).await.unwrap();
    let (u, etag) = d1.changed.iter().find(|(u, _)| *u == url).cloned().expect("new card in delta");
    let items = c.fetch(Kind::Contacts, &book.url, std::slice::from_ref(&u)).await.unwrap();
    let got = vcard::parse(&items[0].data).unwrap();
    assert_eq!(got.name(), "Test Person");
    let mut edited = got.clone();
    edited.set_list("EMAIL", &[(vec!["work".into()], "tp@example.org".into())]);
    let e2 = c.put(Kind::Contacts, &url, &edited.to_string(), Some(&etag)).await.unwrap();
    // A stale ETag must reject the write.
    assert!(c.put(Kind::Contacts, &url, &edited.to_string(), Some(&etag)).await.is_err());
    let d2 = changes(&c, &book.url, d1.token.as_deref()).await.unwrap();
    assert!(d2.changed.iter().any(|(x, _)| *x == url));
    c.delete(&url, e2.as_deref()).await.unwrap();
    let d3 = changes(&c, &book.url, d2.token.as_deref()).await.unwrap();
    assert!(d3.gone.contains(&url), "{d3:?}");
    let cals = c.collections(Kind::Calendars).await.unwrap();
    assert!(cals.iter().any(|c| c.components.iter().any(|x| x == "VEVENT")), "{cals:?}");
}

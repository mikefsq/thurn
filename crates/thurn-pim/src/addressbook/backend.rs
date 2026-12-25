//! Network edge for contact writes and Graph folder sync. Index logic stays in parent module.
use crate::graph::client::Graph;
use crate::graph_contacts::Stored;
use anyhow::{Result, bail};
use std::future::Future;
use thurn_ical::vcard::Card;
use thurn_net::dav::{Client, Item, Kind};

/// Card as server accepted it. No ETag means server copy must be fetched.
pub(crate) struct Written {
    pub url: String,
    pub etag: Option<String>,
    pub data: String,
}

impl From<Stored> for Written {
    fn from(s: Stored) -> Self { Self { url: s.url, etag: Some(s.etag), data: s.data } }
}

/// Contact writes at one provider. `book`: address book URL.
pub(crate) trait ContactBackend: Sync {
    fn create(&self, book: &str, card: &Card) -> impl Future<Output = Result<Written>> + Send;
    fn update(&self, url: &str, etag: &str, card: &Card) -> impl Future<Output = Result<Written>> + Send;
    fn delete(&self, url: &str, etag: &str) -> impl Future<Output = Result<()>> + Send;
    /// Called only after write without ETag.
    fn fetch(&self, book: &str, url: &str) -> impl Future<Output = Result<Vec<Item>>> + Send;
}

/// Complete folder and contact listings. CardDAV syncs through `dav_sync` instead.
pub(crate) trait ContactFolders: Sync {
    async fn delta(&self, _folder: &str, _token: &str) -> Result<Option<crate::graph_contacts::ContactChanges>> { Ok(None) }
    fn folders(&self) -> impl Future<Output = Result<Vec<(String, Option<String>)>>> + Send;
    fn list(&self, folder: &str) -> impl Future<Output = Result<Vec<Stored>>> + Send;
}

// Inherent methods win over trait methods of same name, so calls below reach provider code.
impl ContactBackend for Client {
    async fn create(&self, book: &str, card: &Card) -> Result<Written> {
        let data = card.to_string();
        let url = self.new_url(Kind::Contacts, book, &card.uid())?;
        let etag = self.put(Kind::Contacts, &url, &data, None).await?;
        Ok(Written { url, etag, data })
    }
    async fn update(&self, url: &str, etag: &str, card: &Card) -> Result<Written> {
        let data = card.to_string();
        let etag = self.put(Kind::Contacts, url, &data, Some(etag)).await?;
        Ok(Written { url: url.into(), etag, data })
    }
    async fn delete(&self, url: &str, etag: &str) -> Result<()> { Client::delete(self, url, Some(etag)).await }
    async fn fetch(&self, book: &str, url: &str) -> Result<Vec<Item>> {
        Client::fetch(self, Kind::Contacts, book, &[url.to_string()]).await
    }
}

impl ContactBackend for Graph {
    async fn create(&self, book: &str, card: &Card) -> Result<Written> { Graph::create(self, book, card).await.map(Into::into) }
    async fn update(&self, url: &str, etag: &str, card: &Card) -> Result<Written> { Graph::update(self, url, etag, card).await.map(Into::into) }
    async fn delete(&self, url: &str, etag: &str) -> Result<()> { Graph::delete(self, url, etag).await }
    // Graph write reply always holds stored contact.
    async fn fetch(&self, _book: &str, _url: &str) -> Result<Vec<Item>> { bail!("Graph contacts are never fetched after a write") }
}

impl ContactFolders for Graph {
    async fn delta(&self, folder: &str, token: &str) -> Result<Option<crate::graph_contacts::ContactChanges>> {
        self.contact_delta(folder,token).await
    }
    async fn folders(&self) -> Result<Vec<(String, Option<String>)>> { Graph::folders(self).await }
    async fn list(&self, folder: &str) -> Result<Vec<Stored>> { Graph::list(self, folder).await }
}

#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use std::sync::Mutex;

    /// In-memory provider. Records each call as `verb url`, plus sent ETag if any.
    #[derive(Default)]
    pub(crate) struct Fake {
        pub calls: Mutex<Vec<String>>,
        /// Fail calls that start with this text.
        pub fail: Option<&'static str>,
        /// ETag in write replies.
        pub etag: Option<&'static str>,
        /// Server copy that `fetch` returns.
        pub copy: Vec<Item>,
        /// Folder URL and name.
        pub folders: Vec<(&'static str, &'static str)>,
        /// Folder URL, card URL and ETag.
        pub cards: Vec<(&'static str, &'static str, &'static str)>,
    }

    impl Fake {
        fn call(&self, call: String) -> Result<()> {
            let failed = self.fail.is_some_and(|f| call.starts_with(f));
            self.calls.lock().unwrap().push(call);
            anyhow::ensure!(!failed, "server failed");
            Ok(())
        }
        fn written(&self, url: String, card: &Card) -> Written {
            Written { url, etag: self.etag.map(Into::into), data: card.to_string() }
        }
    }

    impl ContactBackend for Fake {
        async fn create(&self, book: &str, card: &Card) -> Result<Written> {
            self.call(format!("create {book}"))?;
            Ok(self.written(format!("{book}{}", card.uid()), card))
        }
        async fn update(&self, url: &str, etag: &str, card: &Card) -> Result<Written> {
            self.call(format!("update {url} {etag}"))?;
            Ok(self.written(url.into(), card))
        }
        async fn delete(&self, url: &str, etag: &str) -> Result<()> { self.call(format!("delete {url} {etag}")) }
        async fn fetch(&self, book: &str, url: &str) -> Result<Vec<Item>> {
            self.call(format!("fetch {book} {url}"))?;
            Ok(self.copy.clone())
        }
    }

    impl ContactFolders for Fake {
        async fn folders(&self) -> Result<Vec<(String, Option<String>)>> {
            self.call("folders".into())?;
            Ok(self.folders.iter().map(|(url, name)| (url.to_string(), Some(name.to_string()))).collect())
        }
        async fn list(&self, folder: &str) -> Result<Vec<Stored>> {
            self.call(format!("list {folder}"))?;
            Ok(self.cards.iter().filter(|c| c.0 == folder).map(|(_, url, etag)| Stored { url: url.to_string(), etag: etag.to_string(), data: Card::new(url, &format!("Server {etag}")).to_string() }).collect())
        }
    }
}

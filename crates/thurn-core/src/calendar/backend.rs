//! Calendar dispatch. Local and delegated calendars are identified by the
//! collection when available, even when the account has several services.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Backend { Local, Jmap, Graph, CalDav }

impl Backend {
    pub(super) fn of(acct: &Account, cal: Option<&Calendar>) -> Self {
        if cal.map_or(acct.name == LOCAL_PIM, Calendar::is_local) { Self::Local }
        else if cal.map_or_else(|| crate::graph_calendar::uses_graph(acct), crate::graph_calendar::is_graph) { Self::Graph }
        else if acct.jmap_calendars() { Self::Jmap }
        else { Self::CalDav }
    }

    pub(super) async fn create_collection(self, acct: &Account, paths: &Paths, name: &str, color: &str) -> Result<()> {
        match self {
            Backend::Local => return local_pim::create_calendar(paths, name, color),
            Backend::Jmap => return crate::jmap_calendar::change_calendar(acct, paths, None, name, color, false).await,
            Backend::Graph => return crate::graph_calendar::create_calendar(acct, paths, name).await,
            Backend::CalDav => {}
        }
        let c = client(acct, paths).await?;
        c.make_calendar(name, color).await?;
        sync(acct, paths).await.map(|_| ())
    }

    pub(super) async fn rename_collection(self, acct: &Account, paths: &Paths, cal: &Calendar, name: &str, color: &str) -> Result<()> {
        match self {
            Backend::Local => return local_pim::set_calendar(paths, cal, name, color),
            Backend::Jmap => return crate::jmap_calendar::change_calendar(acct, paths, Some(cal), name, color, false).await,
            Backend::Graph => return crate::graph_calendar::rename_calendar(acct, paths, cal, name, color).await,
            Backend::CalDav => {}
        }
        let c = client(acct, paths).await?;
        c.set_props(&cal.url, name, color).await?;
        let store = Store::open(paths)?;
        store.upsert_calendar(&cal.account, &cal.url, if name.is_empty() { &cal.name } else { name }, if color.is_empty() { &cal.color } else { color }, cal.readonly, cal.delegated)?;
        Ok(())
    }

    pub(super) async fn delete_collection(self, acct: &Account, paths: &Paths, cal: &Calendar) -> Result<()> {
        match self {
            Backend::Local => return local_pim::delete_calendar(paths, cal),
            Backend::Jmap => return crate::jmap_calendar::change_calendar(acct, paths, Some(cal), "", "", true).await,
            Backend::Graph => return crate::graph_calendar::delete_calendar(acct, paths, cal).await,
            Backend::CalDav => {}
        }
        let c = client(acct, paths).await?;
        c.delete_collection(&cal.url).await?;
        let store = Store::open(paths)?;
        let keep: Vec<i64> = store.calendars()?.into_iter().filter(|k| k.account == cal.account && k.id != cal.id).map(|k| k.id).collect();
        store.drop_calendars(&cal.account, &keep)
    }

    pub(super) async fn remove(self, acct: &Account, paths: &Paths, cal: &Calendar, o: &Object) -> Result<()> {
        match self {
            Backend::Local => return local_pim::delete_event(paths, cal, o),
            Backend::Graph => return crate::graph_calendar::delete(acct, paths, o).await,
            Backend::Jmap => return crate::jmap_calendar::delete(acct, paths, cal, o).await,
            Backend::CalDav => {}
        }
        let c = client(acct, paths).await?;
        c.delete(&o.url, Some(&o.etag)).await?;
        Store::open(paths)?.delete_event(o.calendar, &o.url)?;
        Ok(())
    }

    async fn replace(self, acct: &Account, paths: &Paths, cal: &Calendar, o: &Object, mut root: Component) -> Result<()> {
        match self {
            Backend::Local => return local_pim::save_event(paths, cal, Some(o), &root).map(drop),
            Backend::Graph => return crate::graph_calendar::put_ical(acct, paths, cal, &root, Some(o)).await.map(drop),
            Backend::Jmap => {
                no_scheduling(&mut root);
                return crate::jmap_calendar::put(acct, paths, cal, &root, Some(o), None).await.map(drop);
            }
            Backend::CalDav => no_scheduling(&mut root),
        }
        let c = client(acct, paths).await?;
        let data = root.to_string();
        let etag = c.put(Kind::Calendars, &o.url, &data, Some(&o.etag)).await?;
        store_after_put(&c, paths, cal, &o.url, etag, &data).await
    }

    fn supports_tasks(self) -> bool { matches!(self, Self::Local | Self::CalDav) }

    pub(super) fn require_tasks(self) -> Result<()> {
        if self == Self::Graph { bail!("Microsoft 365 keeps tasks in Microsoft To Do, which thurn doesn't reach yet"); }
        anyhow::ensure!(self.supports_tasks(), "Tasks are not supported on JMAP calendars");
        Ok(())
    }

    // A duplicate Graph invitation opens the existing appointment. For a move
    // the same outcome must be an error so the source is never deleted.
    async fn insert(self, acct: &Account, paths: &Paths, cal: &Calendar, root: &mut Component, uid: &str) -> Result<Option<String>> {
        match self {
            Self::Local => local_pim::save_event(paths, cal, None, root).map(Some),
            Self::Graph => crate::graph_calendar::write_ical(acct, paths, cal, root, None).await,
            Self::Jmap => {
                no_scheduling(root);
                crate::jmap_calendar::put(acct, paths, cal, root, None, None).await.map(Some)
            }
            Self::CalDav => insert_dav(acct, paths, cal, root, uid, false).await.map(Some),
        }
    }
}

pub(crate) async fn insert_invitation(acct: &Account, paths: &Paths, cal: &Calendar, root: &mut Component, uid: &str) -> Result<Option<String>> {
    Backend::of(acct, Some(cal)).insert(acct, paths, cal, root, uid).await
}

pub(super) async fn insert(acct: &Account, paths: &Paths, cal: &Calendar, mut root: Component, uid: &str) -> Result<String> {
    insert_invitation(acct, paths, cal, &mut root, uid).await?
        .context("This event already exists in Microsoft 365. The calendar has been refreshed.")
}

pub(super) async fn insert_dav(acct: &Account, paths: &Paths, cal: &Calendar, root: &mut Component, uid: &str, confirm: bool) -> Result<String> {
    no_scheduling(root);
    let c = client(acct, paths).await?;
    let url = c.new_url(Kind::Calendars, &cal.url, uid)?;
    let data = root.to_string();
    match c.put(Kind::Calendars, &url, &data, None).await {
        Ok(etag) => store_after_put(&c, paths, cal, &url, etag, &data).await?,
        Err(error) if confirm => {
            // A lost response may hide a successful split. Verify its exact content.
            let saved = c.fetch(Kind::Calendars, &cal.url, std::slice::from_ref(&url)).await.unwrap_or_default();
            let Some(item) = saved.iter().find(|item| item.url == url && parse_ical(&item.data).is_some_and(|r| split_content(r) == split_content(root.clone()))) else {
                return Err(error.context("could not confirm creation of the successor series"));
            };
            Store::open(paths)?.put_event(cal.id, &url, &item.etag, &item.data)?;
        }
        Err(error) => return Err(error),
    }
    Ok(url)
}

pub(crate) async fn client(acct: &Account, paths: &Paths) -> Result<Client> {
    anyhow::ensure!(!acct.jmap_calendars(), "This operation requires CalDAV");
    let Some(dav) = &acct.cal else { bail!("account {} has no calendars turned on", acct.name) };
    crate::dav_client::client_for(acct, paths, dav, Kind::Calendars).await
}

pub(crate) async fn store_after_put(c: &Client, paths: &Paths, cal: &Calendar, url: &str, etag: Option<String>, data: &str) -> Result<()> {
    let store = Store::open(paths)?;
    match etag {
        Some(t) => store.put_event(cal.id, url, &t, data),
        None => {
            for item in c.fetch(Kind::Calendars, &cal.url, &[url.to_string()]).await? {
                store.put_event(cal.id, &item.url, &item.etag, &item.data)?;
            }
            Ok(())
        }
    }
}

/// Require the cached server version before replacing the event.
pub(crate) async fn put_back(acct: &Account, paths: &Paths, cal: &Calendar, o: &Object, root: Component) -> Result<()> {
    if cal.readonly {
        bail!("{} is read only", cal.name);
    }
    Backend::of(acct, Some(cal)).replace(acct, paths, cal, o, root).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs() -> (Account, Calendar) {
        let (_, ctx, ..) = crate::sync::maildir_tests::fixture();
        let cal = Calendar { id:1, account:"a".into(), url:"https://dav.example/cal".into(), name:"Calendar".into(),
            color:String::new(), readonly:false, delegated:false, components:vec![] };
        (ctx.acct, cal)
    }

    #[test]
    fn dispatch_selects_one_backend() {
        let (mut acct, mut cal) = inputs();
        assert!(Backend::of(&acct, Some(&cal)) == Backend::CalDav);
        acct.cal = Some(toml::from_str("jmap=true").unwrap());
        assert!(Backend::of(&acct, Some(&cal)) == Backend::Jmap);
        cal.url = crate::graph::client::base();
        assert!(Backend::of(&acct, Some(&cal)) == Backend::Graph);
        cal.account = LOCAL_PIM.into();
        assert!(Backend::of(&acct, Some(&cal)) == Backend::Local);
    }

    #[tokio::test]
    async fn create_task_on_jmap_reports_unsupported() {
        let (mut acct, cal) = inputs();
        acct.cal = Some(toml::from_str("jmap=true").unwrap());
        let paths = Paths { data_dir: Default::default(), config_file: Default::default() };
        let err = create_task(&acct, &paths, &cal, "test", None).await.unwrap_err();
        assert!(err.to_string().contains("Tasks are not supported on JMAP"));
    }
}

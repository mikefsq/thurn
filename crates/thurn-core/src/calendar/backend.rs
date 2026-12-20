//! Calendar dispatch. Local and delegated calendars are identified by the
//! collection when available, even when the account has several services.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Backend { Local, Jmap, Graph, CalDav }

impl Backend {
    pub(super) fn of(acct: &Account, cal: Option<&Calendar>) -> Self {
        if cal.map_or(acct.name == LOCAL_PIM, Calendar::is_local) { Self::Local }
        else if cal.map_or_else(|| crate::graph_calendar::uses_graph(acct), crate::graph_calendar::is_graph) { Self::Graph }
        else if acct.jmap_calendars() && !cal.is_some_and(|c| c.details.service==Service::CalDav) { Self::Jmap }
        else { Self::CalDav }
    }

    pub(super) async fn rename_collection(self, acct: &Account, paths: &Paths, cal: &Calendar, name: &str, color: &str) -> Result<()> {
        match self {
            Backend::Local => return local_pim::set_calendar(paths, cal, name, color),
            Backend::Jmap => return crate::jmap_calendar::change_calendar(acct, paths, cal, name, color, None).await,
            Backend::Graph => return crate::graph_calendar::rename_calendar(acct, paths, cal, name, color).await,
            Backend::CalDav => {}
        }
        let c = client(acct, paths).await?;
        anyhow::ensure!(cal.can_rename(), "Calendar properties are read only");
        c.set_props(&cal.url, name, color).await?;
        let store = Store::open(paths)?;
        store.upsert_calendar(&cal.account, &cal.url, if name.is_empty() { &cal.name } else { name }, if color.is_empty() { &cal.color } else { color }, cal.readonly, cal.delegated)?;
        Ok(())
    }

    pub(super) async fn delete_collection(self, acct: &Account, paths: &Paths, cal: &Calendar, remove_contents: bool) -> Result<()> {
        match self {
            Backend::Local => return local_pim::delete_calendar(paths, cal),
            Backend::Jmap => return crate::jmap_calendar::change_calendar(acct, paths, cal, "", "", Some(remove_contents)).await,
            Backend::Graph => return crate::graph_calendar::delete_calendar(acct, paths, cal).await,
            Backend::CalDav => {}
        }
        let c = client(acct, paths).await?;
        let current = discovery::current(&c, acct, cal).await?;
        anyhow::ensure!(current.owned == Some(true) && current.rights.delete == Some(true)
            && current.home == cal.details.home && current.owner == cal.details.owner,
            "Cannot confirm ownership and permission to delete this calendar");
        c.check_default(&cal.url).await?;
        c.delete_collection(&cal.url).await?;
        let store = Store::open(paths)?;
        let keep: Vec<i64> = store.calendars()?.into_iter().filter(|k| k.account == cal.account && k.id != cal.id).map(|k| k.id).collect();
        store.drop_calendars(&cal.account, &keep)
    }

    pub(super) async fn remove(self, acct: &Account, paths: &Paths, cal: &Calendar, o: &Object) -> Result<()> {
        match self {
            Backend::Local => return local_pim::delete_event(paths, cal, o),
            Backend::Graph => return crate::graph_calendar::delete(acct, paths, cal, o).await,
            Backend::Jmap => return crate::jmap_calendar::delete(acct, paths, cal, o).await,
            Backend::CalDav => {}
        }
        let c = client(acct, paths).await?;
        check_remove(&c, acct, cal).await?;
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

pub(super) async fn check_remove(c: &Client, acct: &Account, cal: &Calendar) -> Result<()> {
    let current = discovery::current(c, acct, cal).await?;
    anyhow::ensure!(current.rights.remove != Some(false) && current.privilege_status.is_none_or(|s| s == 404)
        && (cal.details.rights.remove.is_none() || current.rights.remove == Some(true))
        && current.owned == cal.details.owned
        && current.home == cal.details.home && current.owner == cal.details.owner, "Calendar access changed");
    Ok(())
}

pub(crate) async fn insert_invitation(acct: &Account, paths: &Paths, cal: &Calendar, root: &mut Component, uid: &str) -> Result<Option<String>> {
    anyhow::ensure!(acct.name == cal.account, "Calendar account changed");
    cal.require_add(root.children_named("VTODO").next().is_some())?;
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

pub(super) fn task_dav(acct:&Account) -> Result<Account> {
    anyhow::ensure!(task_service(acct)==Some(Service::CalDav),"This operation requires CalDAV");
    let mut a=acct.clone();
    let fastmail = acct.fastmail_server();
    let d=a.cal.get_or_insert_with(Default::default);
    if fastmail && (d.jmap || d.url.is_none()) {
        d.url=thurn_dav::preset("fastmail.com",Kind::Calendars);
        d.jmap=false;
    }
    anyhow::ensure!(!d.jmap && d.url.is_some(),"Configure a CalDAV server for tasks");
    d.enabled=Some(true);
    Ok(a)
}

pub(crate) async fn client(acct: &Account, paths: &Paths) -> Result<Client> {
    let dav_account;
    let acct = if acct.jmap_calendars() || !acct.calendars_enabled() {
        dav_account=task_dav(acct)?;
        &dav_account
    } else {acct};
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
    anyhow::ensure!(acct.name == cal.account && o.calendar == cal.id, "Calendar changed");
    anyhow::ensure!(cal.can_update(), "{} is read only", cal.name);
    Backend::of(acct, Some(cal)).replace(acct, paths, cal, o, root).await
}

/// Return the URL assigned to the created event.
pub async fn create(acct: &Account, paths: &Paths, cal: &Calendar, e: &Edit) -> Result<String> {
    cal.require_add(false)?;
    anyhow::ensure!(acct.name == cal.account, "Calendar account changed");
    if Backend::of(acct, Some(cal)) == Backend::Graph {
        return crate::graph_calendar::create(acct, paths, cal, e).await;
    }
    let uid = crate::ids::new_uid();
    let mut ev = Component::new("VEVENT");
    ev.set_text("UID", &uid);
    ev.set_raw("CREATED", &[], &stamp_now());
    apply(&mut ev, e, true, None)?;
    let mut root = Component::calendar();
    root.children.push(ev);
    backend::insert(acct, paths, cal, root, &uid).await
}

/// Editing the master affects the whole series.
pub async fn update(acct: &Account, paths: &Paths, cal: &Calendar, o: &Object, uid: &str, e: &Edit) -> Result<()> {
    anyhow::ensure!(acct.name == cal.account && o.calendar == cal.id, "Calendar changed");
    if crate::graph_calendar::is_graph(cal) {
        if !cal.can_edit() {
            bail!("{} is read only", cal.name);
        }
        return crate::graph_calendar::update(acct, paths, o, e).await;
    }
    let mut root = o.ical.clone();
    apply_series(&mut root, uid, e, Some((acct, paths)))?;
    put_back(acct, paths, cal, o, root).await
}

/// Apply pending edits and store the whole series at the destination before deleting the source.
#[allow(clippy::too_many_arguments)]
pub async fn move_to(from_acct: &Account, to_acct: &Account, paths: &Paths, from: &Calendar, to: &Calendar, o: &Object, uid: &str, edit: Option<&Edit>) -> Result<String> {
    anyhow::ensure!(from_acct.name == from.account && to_acct.name == to.account && o.calendar == from.id, "Calendar changed");
    anyhow::ensure!(from.can_remove() && (edit.is_none() || from.can_edit()), "{} is read only", from.name);
    to.require_add(false)?;
    if crate::graph_calendar::is_graph(to) && o.ical.children_named("VEVENT").any(|ev| {
        ev.get("RECURRENCE-ID").is_some() || ev.get("EXDATE").is_some() || ev.get("RDATE").is_some()
    }) {
        bail!("Microsoft 365 cannot preserve this series’ exceptions during a move");
    }
    if crate::graph_calendar::is_graph(from) { crate::graph_calendar::allow_delete(o)?; }
    let mut root = o.ical.clone();
    if let Some(e) = edit {
        apply_series(&mut root, uid, e, Some((from_acct, paths)))?;
    }
    // A move within one backend can preserve the original remote identity.
    let dest = Backend::of(to_acct, Some(to));
    if dest == Backend::Local && from.is_local() { return local_pim::move_event(paths, from, to, o, &root); }
    if dest == Backend::Jmap && from_acct.jmap_calendars() && from.account == to.account && crate::jmap_calendar::same_source(from, to)? {
        no_scheduling(&mut root);
        return crate::jmap_calendar::put(to_acct, paths, to, &root, Some(o), Some(from)).await;
    }
    // Avoid making a copy when the source cannot be removed. The actual
    // deletion repeats the check after the destination write.
    if Backend::of(from_acct, Some(from)) == Backend::Jmap {
        crate::jmap_calendar::check_remove(from_acct, paths, from, o).await?;
    }
    let url = backend::insert(to_acct, paths, to, root, uid).await.with_context(|| format!("adding it to {}", to.name))?;
    delete(from_acct, paths, from, o).await.with_context(|| format!("it is now in {} too, but removing it from {} failed", to.name, from.name))?;
    Ok(url)
}

/// Store an exception for the selected occurrence.
pub async fn update_one(acct: &Account, paths: &Paths, cal: &Calendar, o: &Object, occ: &Occurrence, e: &Edit) -> Result<()> {
    anyhow::ensure!(acct.name == cal.account && o.calendar == cal.id, "Calendar changed");
    if crate::graph_calendar::is_graph(cal) {
        if !cal.can_edit() {
            bail!("{} is read only", cal.name);
        }
        return crate::graph_calendar::update_one(acct, paths, o, occ, e).await;
    }
    let instance = occ.instance.context("not part of a series")?;
    let mut root = o.ical.clone();
    let existing = root.children.iter().position(|c| {
        c.name == "VEVENT" && c.text("UID") == occ.uid && c.get("RECURRENCE-ID").and_then(when).is_some_and(|w| key(w) == instance)
    });
    match existing {
        Some(i) => apply(&mut root.children[i], e, false, Some((acct, paths)))?,
        None => {
            let master = master_mut(&mut root, &occ.uid).context("no event in this object")?.clone();
            let mut ex = master.clone();
            for p in ["RRULE", "RDATE", "EXDATE", "RECURRENCE-ID"] {
                ex.remove(p);
            }
            ex.props.push(instance_prop("RECURRENCE-ID", &master, instance)?);
            apply(&mut ex, e, false, Some((acct, paths)))?;
            root.children.push(ex);
        }
    }
    put_back(acct, paths, cal, o, root).await
}

/// Delete the entire series, including exceptions.
pub async fn delete(acct: &Account, paths: &Paths, cal: &Calendar, o: &Object) -> Result<()> {
    anyhow::ensure!(acct.name == cal.account && o.calendar == cal.id, "Calendar changed");
    anyhow::ensure!(cal.can_remove(), "{} is read only", cal.name);
    Backend::of(acct, Some(cal)).remove(acct, paths, cal, o).await
}

/// Add an EXDATE for the selected slot.
pub async fn delete_one(acct: &Account, paths: &Paths, cal: &Calendar, o: &Object, occ: &Occurrence) -> Result<()> {
    anyhow::ensure!(acct.name == cal.account && o.calendar == cal.id, "Calendar changed");
    if crate::graph_calendar::is_graph(cal) {
        if !cal.can_edit() {
            bail!("{} is read only", cal.name);
        }
        return crate::graph_calendar::delete_one(acct, paths, cal, o, occ).await;
    }
    let instance = occ.instance.context("not part of a series")?;
    let mut root = o.ical.clone();
    let m = master_mut(&mut root, &occ.uid).context("no event in this object")?;
    let ex = instance_prop("EXDATE", m, instance)?;
    m.props.push(ex);
    advance_if_organizer(m, acct, paths)?;
    // Remove any detached exception so the excluded occurrence cannot still appear.
    root.children.retain(|c| !(c.name == "VEVENT" && c.text("UID") == occ.uid && c.get("RECURRENCE-ID").and_then(when).is_some_and(|w| key(w) == instance)));
    put_back(acct, paths, cal, o, root).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs() -> (Account, Calendar) {
        let (_, ctx, ..) = crate::sync::maildir_tests::fixture();
        let cal = Calendar { id:1, account:"a".into(), url:"https://dav.example/cal".into(), name:"Calendar".into(),
            color:String::new(), readonly:false, delegated:false, details: Default::default(), visible: true, sync_enabled: true, components:vec![] };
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

//! Collection creation, identity and local preferences shared by all front ends.
use super::*;
use anyhow::ensure;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CollectionKind { Events, Tasks, Mixed }

impl CollectionKind {
    fn components(self) -> &'static str {
        match self { Self::Events => "VEVENT", Self::Tasks => "VTODO", Self::Mixed => "VEVENT,VTODO" }
    }

    pub fn writable(self, c: &Calendar) -> bool {
        c.can_add() && self.supported_by(c)
    }

    fn supported_by(self, c: &Calendar) -> bool {
        match self {
            Self::Events => c.has_events(),
            Self::Tasks => c.has_tasks(),
            Self::Mixed => c.has_events() && c.has_tasks(),
        }
    }

    pub fn destination<'a>(self, cfg: &Config, calendars: &'a [Calendar]) -> Result<&'a Calendar> {
        let (value, label) = match self {
            Self::Events => (&cfg.calendar.default_calendar, "calendar"),
            Self::Tasks => (&cfg.calendar.default_task_list, "task list"),
            Self::Mixed => bail!("Choose an event calendar or a task list"),
        };
        let Some(key) = value else {
            return calendars.iter().find(|c| self.writable(c))
                .with_context(|| format!("Create a writable {label} or sync first."));
        };
        // Never reinterpret an unavailable stable key as a display name.
        let mut found = calendars.iter().filter(|c| if key.starts_with("id:") {
            c.preference_key() == *key
        } else {
            c.name.eq_ignore_ascii_case(key) || format!("{}/{}", c.account, c.name).eq_ignore_ascii_case(key)
        });
        let c = found.next().filter(|c| self.writable(c) && found.next().is_none())
            .with_context(|| format!("Default {label} unavailable or ambiguous. Choose another {label}."))?;
        Ok(c)
    }

    pub fn set_default(self, paths: &Paths, cal: &Calendar) -> Result<()> {
        ensure!(self.writable(cal), "Choose a writable destination of the correct type");
        let field = match self {
            Self::Events => "default_calendar", Self::Tasks => "default_task_list",
            Self::Mixed => bail!("Choose the default for events or tasks separately"),
        };
        crate::accounts::update(&paths.config_file, "", &[(vec!["calendar", field],
            crate::accounts::Value::Str(cal.preference_key()))])?;
        Ok(())
    }
}

impl Calendar {
    pub fn preference_key(&self) -> String {
        format!("id:{}", self.task_list_id().id)
    }

    pub fn contents(&self) -> &'static str {
        match (self.has_events(), self.has_tasks()) {
            (true, true) => "Events and tasks", (true, false) => "Events",
            (false, true) => "Tasks", _ => "Unknown contents",
        }
    }

    fn visibility_key(&self) -> String { format!("tasks.hidden.{}", self.task_list_id().id) }

    pub fn tasks_visible(&self, store: &Store) -> Result<bool> {
        Ok(store.state(&self.account, &self.visibility_key())?.is_none())
    }

    pub fn show_tasks(&self, store: &Store, show: bool) -> Result<()> {
        store.set_state(&self.account, &self.visibility_key(), (!show).then_some("1"))
    }
}

pub fn google_dav(acct: &Account) -> bool {
    if Backend::of(acct, None) != Backend::CalDav { return false; }
    acct.cal.as_ref().and_then(|c| c.url.as_deref()).and_then(|s| reqwest::Url::parse(s).ok())
        .and_then(|u| u.host_str().map(str::to_owned))
        .map_or_else(|| acct.google_server() || acct.oauth_provider() == Some(crate::config::Provider::Google),
            |host| matches!(host.as_str(), "apidata.googleusercontent.com" | "www.google.com" | "calendar.google.com" | "caldav.googleapis.com" | "www.googleapis.com"))
}

pub fn supports_creation(acct: &Account, kind: CollectionKind) -> bool {
    if kind == CollectionKind::Tasks { return task_service(acct).is_some(); }
    if acct.name != LOCAL_PIM && !acct.calendars_enabled() { return false; }
    match Backend::of(acct, None) {
        Backend::Local => true,
        Backend::CalDav => kind == CollectionKind::Events || (!google_dav(acct) && kind == CollectionKind::Tasks),
        Backend::Graph | Backend::Jmap => kind == CollectionKind::Events,
    }
}

/// A DAV home or a JMAP account. Local and Graph creation have no sub-target.
pub async fn creation_targets(acct: &Account, paths: &Paths) -> Result<Vec<(String, String)>> {
    match Backend::of(acct, None) {
        Backend::Jmap => crate::jmap_calendar::creation_targets(acct, paths).await,
        Backend::CalDav if google_dav(acct) => Ok(vec![]),
        Backend::CalDav => Ok(client(acct, paths).await?.calendar_homes().await?.into_iter().map(|url| (url.clone(),url)).collect()),
        _ => Ok(vec![]),
    }
}

pub async fn create_collection(acct: &Account, paths: &Paths, kind: CollectionKind, target: Option<&str>,
    name: &str, color: &str) -> Result<Calendar> {
    let name = name.trim();
    ensure!(!name.is_empty() && !name.chars().any(char::is_control), "Enter a name");
    ensure!(supports_creation(acct, kind), "This provider cannot create this type of collection here.");
    let tasks = (kind==CollectionKind::Tasks).then(||task_service(acct)).flatten();
    let backend = if tasks==Some(Service::CalDav) {Backend::CalDav} else {Backend::of(acct, None)};
    let store = Store::open(paths)?;
    let components = kind.components();
    let request = serde_json::to_vec(&(target, components, name, tasks))?;
    let pending = format!("calendar.created.{}", crate::store::digest(&request));
    // A successful create followed by a failed refresh is recoverable even
    // across a restart. Only retry discovery, never repeat the mutation.
    let url = if let Some(url) = store.state(&acct.name, &pending)? {
        url
    } else {
        let url = match backend {
            _ if tasks.is_some_and(Service::native_tasks) => {
                ensure!(target.is_none(),"Choose the primary task account");
                tasks::native::create_list(acct,paths,name).await?
            }
            Backend::Local => {
                ensure!(target.is_none(), "Local storage has no remote home");
                local_pim::create_collection(paths, name, color, components)?
            }
            Backend::Graph => {
                ensure!(target.is_none(), "Graph has no selectable home");
                crate::graph_calendar::create_calendar(acct, paths, name).await?
            }
            Backend::Jmap => crate::jmap_calendar::create_calendar(acct, paths, target, name, color).await?,
            Backend::CalDav if google_dav(acct) => {
                ensure!(target.is_none(), "Google creates calendars in the signed-in account");
                google::Api::new(acct, paths).await?.create(name).await?
            }
            Backend::CalDav => client(acct, paths).await?.make_calendar(target, name, color, components).await?,
        };
        if backend != Backend::Local {
            store.set_state(&acct.name, &pending, Some(&url)).context("Created on server. Sync before trying again.")?;
        }
        url
    };
    if backend != Backend::Local {
        let refresh = if tasks == Some(Service::CalDav) {
            discovery::discover_created_list(acct, paths, &store, &url).await
        } else {
            sync(acct, paths).await.map(drop)
        };
        refresh.context("Created on server. Refresh failed. Retry to refresh this collection.")?;
    }
    let c = calendars(&store)?.into_iter().find(|c| c.account == acct.name && (c.url.trim_end_matches('/') == url.trim_end_matches('/')
        || (google_dav(acct) && google::id(&url).is_ok_and(|key| google::id(&c.url).ok() == Some(key)))))
        .context("Created but not returned by discovery. Refresh the account before trying again.")?;
    if backend != Backend::Local { store.set_state(&acct.name, &pending, None)?; }
    ensure!(kind.supported_by(&c), "The provider created {} with different contents ({}). Check Manage Calendars and Lists.", c.name, c.contents());
    Ok(c)
}

/// Apply an explicit provider membership change to a cached calendar.
/// A local pause is left intact. Subscribing never edits a grant.
pub async fn change_membership(acct: &Account, paths: &Paths, c: &Calendar, join: bool) -> Result<()> {
    ensure!(acct.name == c.account && !c.is_subscription() && !c.is_local(), "Choose a server calendar");
    if let Some(id) = google::google_calendar_id(acct, c) {
        return google_membership(acct, paths, &id, join).await;
    }
    let entry = AvailableCalendar {
        owner: c.details.account_label.clone().context("Refresh the list of shared calendars")?,
        name:c.name.clone(), url:c.url.clone(), details:c.details.clone(), components:c.components.clone(),
        subscribed:c.details.subscribed == Some(true), readonly:c.readonly, may_share:c.details.rights.share == Some(true),
        delegated:c.delegated,
    };
    membership(acct, paths, &entry, join).await
}

pub async fn creation_targets_for(acct:&Account,paths:&Paths,kind:CollectionKind)->Result<Vec<(String,String)>> {
    if kind == CollectionKind::Tasks && task_service(acct)==Some(Service::CalDav) {
        return creation_targets(&backend::task_dav(acct)?,paths).await;
    }
    creation_targets(acct,paths).await
}

//! Calendar access is relative to a particular home and authenticated principal.
use super::*;

#[derive(Debug, Clone, Default)]
pub struct Discovery {
    pub home: String,
    pub owner: Option<String>,
    pub owned: Option<bool>,
    pub owner_status: Option<u16>,
    pub component_status: Option<u16>,
    pub privileges: Privileges,
    pub parent: Privileges,
    pub proxy_readonly: bool,
    pub direct_child: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Privileges {
    pub names: Option<Vec<String>>,
    pub status: Option<u16>,
}

impl Privileges {
    pub(super) fn from_response(r: &xml::Response) -> Self {
        let key = "current-user-privilege-set";
        Self {
            names: r.props.contains_key(key).then(|| r.privileges.clone()),
            status: r.failed_props.get(key).copied(),
        }
    }

    pub fn allows(&self, name: &str) -> Option<bool> {
        if self.status.is_some() {
            return None;
        }
        let write = matches!(name, "bind" | "unbind" | "write-content" | "write-properties");
        Some(self.names.as_ref()?.iter().any(|p| p == name || p == "all" || (write && p == "write")))
    }
}

fn owner(at: &Url, r: &xml::Response) -> Option<Url> {
    if r.failed_props.contains_key("owner") {
        return None;
    }
    let [href] = r.hrefs.get("owner")?.as_slice() else { return None };
    at.join(href).ok().filter(|u| u.username().is_empty() && u.password().is_none() && u.fragment().is_none())
}

fn child_of(home: &Url, url: &Url) -> bool {
    home.origin() == url.origin()
        && url
            .path()
            .trim_end_matches('/')
            .strip_prefix(home.path().trim_end_matches('/'))
            .and_then(|p| p.strip_prefix('/'))
            .is_some_and(|p| !p.is_empty() && !p.contains('/'))
}

impl Client {
    fn apple_alias(&self, me: &Url, home: &Url, owner: &Url, parent: &xml::Response) -> bool {
        const SERVICE: &str = "caldav.icloud.com";
        me.host_str() == Some(SERVICE)
            && thurn_base::origins::numbered_host(owner.host_str().unwrap_or(""), SERVICE)
            && [me, owner, home].iter().all(|u| {
                u.scheme() == "https" && u.port().is_none() && u.fragment().is_none() && self.authorize(u).is_ok()
            })
            && owner.origin() == home.origin()
            && owner.path().trim_end_matches('/') == me.path().trim_end_matches('/')
            && me.query() == owner.query()
            && self::owner(home, parent).is_some_and(|u| same_resource(&u, owner))
    }

    pub(super) fn discovery(
        &self,
        me: Option<&Url>,
        home: &Url,
        parent: &xml::Response,
        r: &xml::Response,
        url: &Url,
    ) -> Discovery {
        let owner = owner(home, r);
        let direct_child = child_of(home, url);
        let owned = match me {
            None => Some(false), // Proxy discovery never conveys ownership.
            Some(me) => {
                owner.as_ref().map(|o| same_resource(me, o) || (direct_child && self.apple_alias(me, home, o, parent)))
            }
        };
        Discovery {
            home: home.to_string(),
            owner: owner.map(Into::into),
            owned,
            direct_child,
            owner_status: r.failed_props.get("owner").copied(),
            component_status: r.failed_props.get("supported-calendar-component-set").copied(),
            privileges: Privileges::from_response(r),
            parent: Privileges::from_response(parent),
            proxy_readonly: false,
        }
    }

    /// RFC 6638 places the default on the scheduling inbox, not the home.
    pub async fn check_default(&self, calendar: &str) -> Result<()> {
        let principal = self.principal(Kind::Calendars).await?;
        let (rs, at) = self.propfind(principal, "0", "<cal:schedule-inbox-URL/>").await?;
        let Some(inbox) = rs.iter().find_map(|r| r.hrefs.get("schedule-inbox-URL")?.first()) else {
            return Ok(());
        };
        let (rs, at) = self.propfind(at.join(inbox)?, "0", "<cal:schedule-default-calendar-URL/>").await?;
        let url = self.url(calendar)?;
        for href in rs.iter().filter_map(|r| r.hrefs.get("schedule-default-calendar-URL")).flatten() {
            anyhow::ensure!(!same_resource(&url, &at.join(href)?), "Cannot delete the default scheduling calendar");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icloud_alias_is_confined_to_the_returned_home() {
        let me = Url::parse("https://caldav.icloud.com/123/principal/").unwrap();
        let c = Client::new(me.as_str(), Auth::Bearer(String::new())).unwrap();
        let home = Url::parse("https://p04-caldav.icloud.com/123/calendars/").unwrap();
        let owner = "https://p04-caldav.icloud.com/123/principal";
        let response = |o: &str| {
            let mut r = xml::Response::default();
            if !o.is_empty() {
                r.hrefs.insert("owner".into(), vec![o.into()]);
            }
            r
        };
        let check = |who, parent, o, path| {
            c.discovery(who, &home, &response(parent), &response(o), &home.join(path).unwrap()).owned
        };
        assert_eq!(check(Some(&me), owner, owner, "work/"), Some(true));
        assert!(!same_resource(&me, &Url::parse(owner).unwrap()));
        assert_eq!(check(None, owner, owner, "work/"), Some(false));
        assert_eq!(check(Some(&me), owner, "", "work/"), None);
        assert_eq!(check(Some(&me), "", owner, "work/"), Some(false));
        assert_eq!(check(Some(&me), owner, owner, "/456/calendars/work/"), Some(false));
        for other in [
            "/456/principal",
            "/123/principal?other",
            "https://example.com/123/principal",
            "https://p04-caldav.icloud.com.example.com/123/principal",
            "https://p05-caldav.icloud.com/123/principal",
            "https://p04-caldav.icloud.com:8080/123/principal",
        ] {
            assert_eq!(check(Some(&me), other, other, "work/"), Some(false), "{other}");
        }
    }
}

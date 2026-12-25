use super::*;

/// Test the account's configured connections and return one result per check.
pub async fn test(acct: &Account, paths: &Paths) -> Vec<(String, Result<()>)> {
    if !acct.enabled || !acct.mail_enabled { return vec![]; }
    let mut out = Vec::new();
    let receive = async {
        if acct.receives_graph() {
            crate::graph_inbox::test(acct, paths).await
        } else if acct.is_jmap() {
            crate::jmap::connect(acct, paths).await.map(|_| ())
        } else {
            let mut c = crate::imap::connect(acct, paths).await?;
            let _ = c.session.logout().await;
            Ok(())
        }
    }
    .await;
    let label = match (&acct.imap, &acct.jmap) {
        (Some(i), _) => format!("IMAP {}:{}", i.host, i.port()),
        (_, Some(j)) => format!("JMAP {}", j.url),
        _ => acct.server(),
    };
    out.push((label, receive));
    if acct.sends_through_graph() {
        let result = crate::oauth::graph_send_token(acct, paths).await.map(|_| ());
        out.push(("sending via Microsoft Graph".into(), result));
    } else if acct.is_jmap() && acct.smtp.is_none() {
        let result = crate::jmap::connect(acct, paths).await.and_then(|c| crate::jmap::require_capability(&c, "urn:ietf:params:jmap:submission"));
        out.push(("sending via JMAP submission".into(), result));
    } else if let Some(smtp) = &acct.smtp {
        let r = async {
            crate::send::test_smtp(acct, paths).await?;
            Ok(())
        }
        .await;
        out.push((format!("SMTP {}:{}", smtp.host, smtp.port()), r));
    } else {
        out.push(("SMTP".into(), Err(anyhow::anyhow!("not configured (receiving only)"))));
    }
    out
}

/// One connection check with its account, duration and diagnostic result.
pub struct Check {
    pub account: String,
    pub what: String,
    pub millis: u128,
    pub result: std::result::Result<String, String>,
}

/// One check the Connection Doctor will make (listed before it runs).
pub struct Step {
    pub account: String,
    pub what: String,
    pub(super) kind: StepKind,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum GraphCheck {
    Contacts,
    Calendars,
    Send,
}

pub(super) enum StepKind {
    Storage(Box<crate::sharing::Settings>),
    JmapContacts(Box<Account>),
    JmapCalendars(Box<Account>),
    Receive(Box<Account>),
    Send(Box<Account>),
    Dav(Box<Account>, crate::config::Dav, thurn_net::dav::Kind),
    /// Microsoft 365 through Graph: contacts, calendars, or permission to send
    Graph(Box<Account>, GraphCheck),
    /// Report this result without opening a connection.
    Known(std::result::Result<String, String>),
}

/// Test mail accounts first, then standalone DAV services.
pub fn doctor_plan(cfg: &Config) -> Vec<Step> {
    let mut out = vec![];
    let mut mail: Vec<&Account> = cfg.accounts.iter().filter(|a| a.enabled).collect();
    mail.sort_by_key(|a| a.name.to_lowercase());
    for acct in mail {
        if acct.mail_enabled {
            let receive = match (&acct.imap, &acct.jmap) {
                (Some(i), _) => format!("IMAP {}:{}", i.host, i.port()),
                (_, Some(j)) => format!("JMAP {}", j.url),
                _ => acct.server(),
            };
            out.push(Step { account: acct.name.clone(), what: receive, kind: StepKind::Receive(Box::new(acct.clone())) });
            let send = match &acct.smtp {
                _ if acct.sends_through_graph() => Step { account: acct.name.clone(), what: "Sending (Microsoft Graph) https://graph.microsoft.com".into(), kind: StepKind::Graph(Box::new(acct.clone()), GraphCheck::Send) },
                Some(smtp) => Step { account: acct.name.clone(), what: format!("SMTP {}:{}", smtp.host, smtp.port()), kind: StepKind::Send(Box::new(acct.clone())) },
                None if acct.is_jmap() => Step { account: acct.name.clone(), what: "sending via JMAP submission".into(), kind: StepKind::Send(Box::new(acct.clone())) },
                None => Step { account: acct.name.clone(), what: "SMTP".into(), kind: StepKind::Known(Ok("not set up (this account only receives)".into())) },
            };
            out.push(send);
        }
        dav_steps(acct, &mut out);
    }
    for d in cfg.dav.iter().filter(|d| d.enabled != Some(false)) {
        let kind = if d.kind == crate::config::DavKind::Caldav { thurn_net::dav::Kind::Calendars } else { thurn_net::dav::Kind::Contacts };
        out.push(match cfg.pim_account(&d.name) {
            Ok(acct) => match acct.dav.clone().or(acct.cal.clone()) {
                Some(c) => Step { account: d.name.clone(), what: dav_label(&c, kind), kind: StepKind::Dav(Box::new(acct), c, kind) },
                None => Step { account: d.name.clone(), what: "server".into(), kind: StepKind::Known(Err("no server set".into())) },
            },
            Err(e) => Step { account: d.name.clone(), what: "settings".into(), kind: StepKind::Known(Err(format!("{e:#}"))) },
        });
    }
    out
}

/// Include a read-only probe of each configured storage destination.
pub fn full_doctor_plan(cfg: &Config, paths: &Paths) -> Vec<Step> {
    let mut steps = doctor_plan(cfg);
    match crate::sharing::Accounts::load(paths) {
        Ok(accounts) => steps.extend(accounts.storage.into_iter().map(|s| Step {
            account: s.id.clone(),
            what: format!("File Storage · {} · bucket listing", s.bucket),
            kind: StepKind::Storage(Box::new(s)),
        })),
        Err(e) => steps.push(Step {
            account: String::new(),
            what: "File Storage".into(),
            kind: StepKind::Known(Err(format!("Cannot load storage settings: {e:#}"))),
        }),
    }
    steps
}

fn dav_steps(acct: &Account, out: &mut Vec<Step>) {
    for (dav, kind) in [(&acct.dav, thurn_net::dav::Kind::Contacts), (&acct.cal, thurn_net::dav::Kind::Calendars)] {
        if let Some(d) = dav.as_ref().filter(|d| d.enabled != Some(false)) {
            if kind == thurn_net::dav::Kind::Calendars && acct.jmap_calendars() {
                out.push(Step { account: acct.name.clone(), what: "Calendars (JMAP)".into(), kind: StepKind::JmapCalendars(Box::new(acct.clone())) });
                continue;
            }
            if kind == thurn_net::dav::Kind::Contacts && acct.jmap_contacts() {
                out.push(Step { account: acct.name.clone(), what: "Contacts (JMAP)".into(), kind: StepKind::JmapContacts(Box::new(acct.clone())) });
                continue;
            }
            if acct.is_microsoft() && d.url.is_none() {
                let (what, check) = if kind == thurn_net::dav::Kind::Calendars { ("Calendars", GraphCheck::Calendars) } else { ("Contacts", GraphCheck::Contacts) };
                out.push(Step { account: acct.name.clone(), what: format!("{what} (Microsoft Graph) https://graph.microsoft.com"), kind: StepKind::Graph(Box::new(acct.clone()), check) });
                continue;
            }
            out.push(Step { account: acct.name.clone(), what: dav_label(d, kind), kind: StepKind::Dav(Box::new(acct.clone()), d.clone(), kind) });
        }
    }
}

fn dav_label(d: &crate::config::Dav, kind: thurn_net::dav::Kind) -> String {
    format!("{} {}", if kind == thurn_net::dav::Kind::Calendars { "Calendars (CalDAV)" } else { "Contacts (CardDAV)" }, d.url.as_deref().unwrap_or("(found from the account)"))
}

impl Step {
    /// Fixed names for support reports. The UI label may include a host, bucket or URL.
    pub fn service(&self) -> &'static str {
        use StepKind::*;
        match &self.kind {
            Storage(_) => "File storage",
            Receive(a) if a.receives_graph() => "Graph mail",
            Receive(a) if a.is_jmap() => "JMAP mail",
            Receive(_) => "IMAP",
            Send(a) if a.is_jmap() && a.smtp.is_none() => "JMAP submission",
            Send(_) | Known(Ok(_)) => "SMTP",
            Known(Err(_)) => "Configuration",
            Dav(_, _, thurn_net::dav::Kind::Contacts) => "CardDAV",
            Dav(..) => "CalDAV",
            JmapContacts(_) => "JMAP contacts",
            JmapCalendars(_) => "JMAP calendars",
            Graph(_, GraphCheck::Contacts) => "Graph contacts",
            Graph(_, GraphCheck::Calendars) => "Graph calendars",
            Graph(_, GraphCheck::Send) => "Graph send",
        }
    }

    pub fn sign_in_account(&self) -> Option<&str> {
        use StepKind::*;
        let account = match &self.kind {
            Dav(_, d, _) if d.oauth_account.is_some() => return d.oauth_account.as_deref(),
            Dav(_, d, _) if d.password.is_some() || d.password_cmd.is_some() => return None,
            Send(a) | Receive(a) if a.mail_oauth().is_none() => return None,
            Dav(a, ..) | Graph(a, _) | Send(a) | Receive(a) | JmapContacts(a) | JmapCalendars(a) => a,
            Known(_) | Storage(_) => return None,
        };
        account.oauth_provider().map(|_| account.name.as_str())
    }

    pub fn storage(&self) -> Option<&crate::sharing::Settings> {
        if let StepKind::Storage(s) = &self.kind { Some(s) } else { None }
    }

    pub fn sync_summary(&self) -> Option<String> {
        let service = match &self.kind {
            StepKind::Receive(a) if a.receives_graph() => "Graph",
            StepKind::Receive(a) if a.is_jmap() => "JMAP",
            StepKind::Receive(_) => "IMAP",
            StepKind::Dav(acct, dav, kind) => {
                use crate::config::endpoints::{dav_base, google_host};
                if !google_host(&dav_base(acct, dav, *kind).ok()?) { return None; }
                let owner = dav.oauth_account.as_deref().unwrap_or(&acct.name);
                return thurn_net::sync_stats::summary(owner, "Google");
            }
            _ => return None,
        };
        thurn_net::sync_stats::summary(&self.account, service)
    }

    pub fn skipped(&self) -> bool {
        matches!(self.kind, StepKind::Known(Ok(_)))
    }

    /// Verify authentication without modifying server data.
    pub async fn run(&self, paths: &Paths) -> Check {
        let t = std::time::Instant::now();
        let result: std::result::Result<String, String> = match &self.kind {
            StepKind::Known(r) => r.clone(),
            StepKind::Storage(s) => async { s.open(paths)?.test().await }.await
                .map(|_| "Bucket listing succeeded. Upload and delete permissions were not tested.".into())
                .map_err(|e| format!("{e:#}")),
            StepKind::JmapCalendars(acct) => crate::jmap_calendar::test(acct, paths).await
                .map(|n| format!("{n} calendars")).map_err(|e| format!("{e:#}")),
            StepKind::JmapContacts(acct) => crate::jmap_contacts::test(acct, paths).await
                .map(|n| format!("{n} address books")).map_err(|e| format!("{e:#}")),
            StepKind::Receive(acct) => async {
                if acct.receives_graph() {
                    crate::graph_inbox::test(acct, paths).await
                } else if acct.is_jmap() {
                    crate::jmap::connect(acct, paths).await.map(|_| ())
                } else {
                    let mut c = crate::imap::connect(acct, paths).await?;
                    let _ = c.session.logout().await;
                    Ok(())
                }
            }
            .await
            .map(|_| "connected".to_string())
            .map_err(|e| format!("{e:#}")),
            StepKind::Send(acct) if acct.is_jmap() && acct.smtp.is_none() => crate::jmap::connect(acct, paths).await
                .and_then(|c| crate::jmap::require_capability(&c, "urn:ietf:params:jmap:submission"))
                .map(|_| "JMAP submission available".to_owned()).map_err(|e| format!("{e:#}")),
            StepKind::Send(acct) => async {
                crate::send::test_smtp(acct, paths).await?;
                Ok(())
            }
            .await
            .map(|_| "connected".to_string())
            .map_err(|e: anyhow::Error| format!("{e:#}")),
            StepKind::Graph(acct, check) => async {
                if *check == GraphCheck::Send {
                    // Checking permission avoids sending a test message.
                    crate::oauth::graph_send_token(acct, paths).await?;
                    return Ok("allowed (nothing sent)".to_string());
                }
                let g = crate::graph::client::Graph::for_account(acct, crate::oauth::graph_token(acct, paths).await?)?;
                let path = if *check == GraphCheck::Calendars { "me/calendars?$select=name" } else { "me/contactFolders?$select=displayName" };
                let (_, v) = g.call(crate::graph::client::Operation::Get, &format!("{}/{path}", crate::graph::client::base()), None, None).await?;
                let names: Vec<String> = v["value"].as_array().into_iter().flatten().filter_map(|x| x["name"].as_str().or(x["displayName"].as_str()).map(String::from)).collect();
                Ok::<_, anyhow::Error>(match check {
                    GraphCheck::Calendars => format!("{} found: {}", names.len(), names.join(", ")),
                    // Graph lists the default Contacts folder separately.
                    _ => format!("connected; {} more folders besides Contacts", names.len()),
                })
            }
            .await
            .map_err(|e| format!("{e:#}")),
            StepKind::Dav(acct, d, kind) => async {
                let c = crate::dav_client::client_for(acct, paths, d, *kind).await?;
                let cols = c.collections(*kind).await?;
                Ok::<_, anyhow::Error>(format!("{} found: {}", cols.len(), cols.iter().map(|c| c.name.clone()).collect::<Vec<_>>().join(", ")))
            }
            .await
            .map_err(|e| format!("{e:#}")),
        };
        let result = result.map(|mut detail| {
            if let Some(stats) = self.sync_summary() {
                detail.push_str(" · ");
                detail.push_str(&stats);
            }
            detail
        });
        Check { account: self.account.clone(), what: self.what.clone(), millis: t.elapsed().as_millis(), result }
    }
}

#[test]
fn sign_in_targets_the_account_that_owns_the_grant() {
    let cfg: Config = toml::from_str(r#"
        [[account]]
        name = "work"
        identity = [{address = "me@example.org"}]
        imap = {host = "imap.gmail.com", user = "me@example.org"}
        auth = {method = "oauth2", provider = "google"}
        dav = {url = "https://example.org/contacts/", password_cmd = "unused"}
        [[dav]]
        name = "calendar"
        kind = "caldav"
        user = "me@example.org"
        url = "https://apidata.googleusercontent.com/caldav/v2/"
        oauth_account = "work"
    "#).unwrap();
    let steps = doctor_plan(&cfg);
    thurn_net::sync_stats::record("work", "Google", 7, 0, 0, false);
    assert!(steps[3].sync_summary().unwrap().contains("7 Google requests"));
    assert!(steps[2].sync_summary().is_none());
    assert_eq!(steps.iter().map(|s| (s.service(), s.sign_in_account())).collect::<Vec<_>>(), [
        ("IMAP", Some("work")), ("SMTP", None), ("CardDAV", None), ("CalDAV", Some("work")),
    ]);
    let mut cfg = cfg;
    if let crate::config::Auth::Oauth2 { mail_password, .. } = &mut cfg.accounts[0].auth { *mail_password = true; }
    assert_eq!(doctor_plan(&cfg).iter().map(|s| (s.service(), s.sign_in_account())).collect::<Vec<_>>(), [
        ("IMAP", None), ("SMTP", None), ("CardDAV", None), ("CalDAV", Some("work")),
    ]);
}

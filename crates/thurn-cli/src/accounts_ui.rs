//! Terminal account commands for listing, adding, testing, removing, importing, and
//! exporting accounts. The TUI suspends its screen for interactive prompts.

use anyhow::{Context, Result, bail};
use crate::terminal::{eprintln, print, println};
use thurn_base::Paths;
use thurn_app::accounts::{self, Preset, Spec};
use thurn_app::config::{Config, Security};
use std::collections::HashMap;
use std::io::{BufRead, IsTerminal, Write};

/// Separate positional arguments from switches and valued options.
pub struct Args {
    pub flags: HashMap<String, String>,
    pub switches: Vec<String>,
    pub positional: Vec<String>,
}

pub fn parse_args(rest: &[String], values: &[&str], switches: &[&str], max_positional: usize) -> Result<Args> {
    parse(rest, values, switches, max_positional).map_err(|e| crate::UsageError(e.to_string()).into())
}

fn parse(rest: &[String], values: &[&str], switches: &[&str], max_positional: usize) -> Result<Args> {
    let mut args = Args { flags: HashMap::new(), switches: Vec::new(), positional: Vec::new() };
    let mut tokens = rest.iter();
    while let Some(token) = tokens.next() {
        if token == "--" {
            args.positional.extend(tokens.cloned());
            break;
        }
        let Some(option) = token.strip_prefix("--") else {
            args.positional.push(token.clone());
            continue;
        };
        let (name, inline) = option.split_once('=').map_or((option, None), |(k, v)| (k, Some(v)));
        if switches.contains(&name) {
            anyhow::ensure!(inline.is_none(), "--{name} takes no value");
            anyhow::ensure!(!args.has(name), "duplicate option --{name}");
            args.switches.push(name.to_owned());
        } else {
            anyhow::ensure!(values.contains(&name), "unknown option --{name}");
            let value = inline.or_else(|| tokens.next().map(String::as_str).filter(|s| !s.starts_with("--")))
                .with_context(|| format!("--{name} requires a value"))?;
            anyhow::ensure!(args.flags.insert(name.to_owned(), value.to_owned()).is_none(), "duplicate option --{name}");
        }
    }
    anyhow::ensure!(args.positional.len() <= max_positional, "too many positional arguments");
    Ok(args)
}

impl Args {
    pub fn arg(&self, i: usize, what: &str) -> Result<&str> {
        self.positional.get(i).map(String::as_str).ok_or_else(|| crate::UsageError(format!("missing {what}")).into())
    }

    pub fn get(&self, k: &str) -> Option<String> {
        self.flags.get(k).cloned()
    }
    pub fn has(&self, k: &str) -> bool {
        self.switches.iter().any(|s| s == k)
    }
}

fn interactive() -> bool {
    std::io::stdin().is_terminal()
}

fn ask(prompt: &str, default: &str) -> String {
    if default.is_empty() {
        print!("{prompt}: ");
    } else {
        print!("{prompt} [{default}]: ");
    }
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    let line = line.trim();
    if line.is_empty() { default.to_string() } else { line.to_string() }
}

fn yes(prompt: &str, default_yes: bool) -> bool {
    let a = ask(&format!("{prompt} {}", if default_yes { "[Y/n]" } else { "[y/N]" }), "");
    if a.is_empty() { default_yes } else { a.to_ascii_lowercase().starts_with('y') }
}

pub fn review_sync(review: &thurn_app::private_sync::JoinReview) -> Result<Option<Vec<usize>>> {
    let mut choices = review.choices();
    if !review.joining() { return Ok(Some(choices)); }
    println!("Join Existing Sync");
    println!("Available areas · {}", review.areas.join(", "));
    if review.legacy {
        println!("Older data has no account list. Sync the original device with the latest Thurn first or use the original login spelling and server.");
    }
    for a in review.account_plan() {
        let state = if a.paused { " · Paused" } else { "" };
        println!("{} · {} · {}{state}\n  {}", a.action, a.title, a.login, a.services);
    }
    if review.needs_data_review() || (!review.rows.is_empty() && yes("Review data links?", false)) {
        review_data_links(review, &mut choices)?;
    }
    println!("Stored values take precedence on first sync. New local records will be shared.");
    Ok(yes("Join existing sync?", false).then_some(choices))
}

fn review_data_links(review: &thurn_app::private_sync::JoinReview, choices: &mut [usize]) -> Result<()> {
    for (r, choice) in review.rows.iter().zip(choices.iter_mut()) {
        println!("{} ({}) · {}", r.account, r.login, r.status);
        for (i, text) in r.choices.iter().enumerate() {
            println!("  {i}  {text}");
        }
        *choice = ask("Sync account number", &choice.to_string()).parse()?;
    }
    let unmatched = review.unmatched(choices)?;
    if !unmatched.is_empty() { println!("Unmatched in storage · {}", unmatched.join(", ")); }
    for (r, &i) in review.rows.iter().zip(choices.iter()) {
        println!("{} → {}", r.account, r.choices[i]);
    }
    Ok(())
}

fn security(s: &str) -> Result<Security> {
    Ok(match s {
        "tls" => Security::Tls,
        "starttls" => Security::Starttls,
        "plain" => Security::Plain,
        _ => bail!("security must be tls, starttls or plain"),
    })
}

pub fn passphrase(confirm: bool) -> Result<String> {
    let (p, prompt_again) = match std::env::var("THURN_PASSPHRASE") {
        Ok(p) => (p, false),
        Err(std::env::VarError::NotPresent) => (rpassword::prompt_password("Passphrase: ")?, confirm),
        Err(_) => bail!("THURN_PASSPHRASE must be valid Unicode"),
    };
    anyhow::ensure!(p.chars().count() >= 8, "use a passphrase of at least 8 characters");
    if prompt_again && rpassword::prompt_password("Again: ")? != p {
        bail!("passphrases differ");
    }
    Ok(p)
}

/// Configure a standalone DAV service with credentials or a linked OAuth account.
fn add_dav(paths: &Paths, args: &Args) -> Result<()> {
    let p = &args.positional;
    let (Some(name), Some(kind), Some(url), Some(user)) = (p.first(), p.get(1), p.get(2), p.get(3)) else {
        return Err(crate::usage("account"))
    };
    if kind != "carddav" && kind != "caldav" {
        bail!("{kind}: carddav (contacts) or caldav (calendars)");
    }
    let spec = accounts::DavSpec {
        mail_accounts: None,
        name: name.clone(),
        kind: kind.clone(),
        url: url.clone(),
        user: user.clone(),
        password: args.get("password"),
        password_cmd: args.get("password-cmd"),
        oauth_account: args.get("oauth-account").map(|n| {
            Config::load_for_setup(&paths.config_file)?.account_key(&n).map(str::to_owned)
        }).transpose()?,
    };
    accounts::add_dav(&paths.config_file, &spec)?;
    println!("Added {} account {name:?}.", if kind == "carddav" { "contacts" } else { "calendars" });
    Ok(())
}

pub fn list(cfg: Option<&Config>, paths: &Paths) -> Result<()> {
    if let Some(c) = cfg {
        for d in &c.dav {
            println!("{}  {} — {} ({})", c.account_label(&d.name), d.kind.label(), d.url, d.user);
            println!("    ID        {}", thurn_app::config::account_id(&d.name));
        }
    }
    let Some(cfg) = cfg.filter(|c| !c.accounts.is_empty() || !c.dav.is_empty() || !c.local.is_empty()) else {
        println!("No accounts configured. Run thurn-cli account add you@example.com to add one.");
        return Ok(());
    };
    let mut counts: HashMap<String, (i64, i64)> = HashMap::new();
    for folder in thurn_store::store::Store::open(paths)?.folders()? {
        let entry = counts.entry(folder.account).or_default();
        entry.0 += folder.total;
        entry.1 += folder.unread;
    }
    for archive in &cfg.local {
        let (total, unread) = counts.get(&archive.name).copied().unwrap_or_default();
        println!("{}  Local Maildir — {} ({total} messages, {unread} unread)", cfg.account_label(&archive.name), archive.path.display());
        println!("    ID        {}", thurn_app::config::account_id(&archive.name));
    }
    for a in &cfg.accounts {
        let auth = match &a.auth {
            thurn_app::config::Auth::Password { password_cmd: Some(_), .. } => "password (command)".to_string(),
            thurn_app::config::Auth::Password { password: Some(_), .. } => "password (in config)".to_string(),
            thurn_app::config::Auth::Password { .. } => {
                if thurn_auth::secrets::contains("password", &a.name) { "password (secure storage)".to_string() } else { "no password set".to_string() }
            }
            thurn_app::config::Auth::Token { token_cmd: Some(_), .. } => "API token (command)".to_string(),
            thurn_app::config::Auth::Token { token: Some(_), .. } => "API token (in config)".to_string(),
            thurn_app::config::Auth::Token { .. } => {
                if thurn_auth::secrets::contains("password", &a.name) { "API token (secure storage)".into() } else { "no API token set".into() }
            }
            thurn_app::config::Auth::Oauth2 { provider, mail_password, .. } => {
                let mail = if *mail_password { ", app password for mail" } else { "" };
                if thurn_app::oauth::signed_in(a, paths) {
                    format!("oauth2 {provider:?}, signed in{mail}")
                } else {
                    format!("oauth2 {provider:?}, NOT signed in (run: thurn-cli auth {}){mail}", a.label())
                }
            }
        };
        let (total, unread) = counts.get(&a.name).copied().unwrap_or_default();
        println!("{}", a.label());
        println!("    ID        {}", thurn_app::config::account_id(&a.name));
        if !a.enabled { println!("    account   disabled"); }
        if !a.mail_enabled {
            println!("    mail      disabled");
            let provider = if a.icloud_server() { "iCloud " } else { "" };
            for (label, d) in [("Contacts", &a.dav), ("Calendars", &a.cal)] {
                if d.as_ref().is_some_and(|d| d.enabled != Some(false)) {
                    println!("    service   {provider}{label}");
                }
            }
            println!("    auth      {auth}");
            continue;
        }
        for id in &a.identities {
            println!("    identity  {}{}", id.address, id.name.as_deref().map(|n| format!("  ({n})")).unwrap_or_default());
        }
        println!("    server    {}", a.server());
        match &a.smtp {
            _ if a.sends_through_graph() => println!("    sending   Microsoft Graph"),
            Some(s) => println!("    smtp      {}:{}", s.host, s.port()),
            None if a.is_jmap() => println!("    sending   JMAP submission"),
            None => println!("    smtp      (none: receive only)"),
        }
        println!("    auth      {auth}");
        println!("    local     {total} messages, {unread} unread");
    }
    Ok(())
}

/// Interactive terminals prompt for missing account details. Flags also support unattended setup.
pub fn add(paths: &Paths, args: &Args) -> Result<Config> {
    let ask_or = |flag: &str, prompt: &str, default: &str| -> Result<String> {
        match args.get(flag) {
            Some(v) => Ok(v),
            None if interactive() => Ok(ask(prompt, default)),
            None if !default.is_empty() => Ok(default.to_string()),
            None => bail!("missing --{flag}"),
        }
    };
    let email = match args.positional.first() {
        Some(e) => e.clone(),
        None => ask_or("email", if args.has("no-mail") { "Apple Account email address" } else { "Email address" }, "")?,
    };
    let domain = email.rsplit_once('@').map(|(_, d)| d.to_string()).context("not an email address")?;
    let default_name = domain.split('.').next().unwrap_or("mail").to_string();
    let mut spec = Spec {
        tasks_enabled: args.has("tasks").then_some(true),
        enable_clamd: false,
        name: ask_or("name", "Account display name", &default_name)?.trim().to_owned(),
        email: email.clone(),
        display_name: args.get("display-name").or_else(|| (interactive() && !args.has("no-mail")).then(|| ask("Your name (optional)", "")).filter(|s| !s.is_empty())),
        user: args.get("user"),
        smtp_user: None,
        dav_user: args.get("dav-user"),
        password_cmd: args.get("password-cmd"),
        password: args.get("password"),
        imap_host: args.get("imap-host").unwrap_or_default(),
        smtp_host: args.get("smtp-host").unwrap_or_default(),
        graph_send: false,
        graph_receive: false,
        microsoft_tenant: None,
        preset_services: None,
        imap_port: args.get("imap-port").map(|p| p.parse()).transpose()?,
        smtp_port: args.get("smtp-port").map(|p| p.parse()).transpose()?,
        imap_security: args.get("imap-security").map(|s| security(&s)).transpose()?,
        smtp_security: args.get("smtp-security").map(|s| security(&s)).transpose()?,
        jmap_url: args.get("jmap-url"),
        api_token: false,
        jmap_contacts: false,
        jmap_calendars: args.has("jmap-calendars"),
        mail_disabled: args.has("no-mail"),
        contacts_disabled: false,
        calendars_disabled: false,
        carddav_url: args.get("carddav-url"),
        caldav_url: args.get("caldav-url"),
        calendar_mail_accounts: Vec::new(),
        oauth: None,
        client_secret: args.get("client-secret"),
    };
    let preset = match args.get("provider") {
        Some(p) if p == "other" => None,
        Some(p) => Some(Preset::parse(&p)?),
        None => None,
    };
    let protocol = args.get("incoming");
    let method = args.get("auth");
    if preset == Some(Preset::ICloud) {
        anyhow::ensure!(method.as_deref().is_none_or(|m| m == "password")
            && protocol.as_deref().is_none_or(|p| p == "imap") && spec.jmap_url.is_none()
            && !spec.jmap_calendars && args.get("client-id").is_none() && spec.client_secret.is_none(),
            "Use IMAP and an Apple app-specific password for iCloud.");
        spec.preset_services = Some(accounts::PresetServices {
            contacts: args.has("contacts") || spec.carddav_url.is_some(),
            calendars: args.has("calendars") || spec.caldav_url.is_some(),
        });
        if spec.password.is_none() && spec.password_cmd.is_none() && interactive() {
            println!("Create an app-specific password under Sign-In and Security at {}", accounts::APPLE_ACCOUNT);
            spec.password = Some(rpassword::prompt_password("Apple app-specific password: ")?);
        }
        anyhow::ensure!(spec.password.is_some() || spec.password_cmd.is_some(), "Supply the Apple app-specific password via --password-cmd or the interactive prompt.");
    } else if matches!(preset,Some(Preset::Google|Preset::Microsoft)) {
        anyhow::ensure!(spec.dav_user.is_none(),"--dav-user requires iCloud");
        if args.has("contacts") || args.has("calendars") || spec.mail_disabled {
            spec.preset_services=Some(accounts::PresetServices{contacts:args.has("contacts"),calendars:args.has("calendars")});
        }
    } else {
        anyhow::ensure!((!spec.mail_disabled || args.has("tasks")) && !args.has("contacts") && !args.has("calendars") && spec.dav_user.is_none(),
            "Select supported services for this provider. --dav-user requires iCloud.");
    }
    let fastmail = preset == Some(Preset::Fastmail);
    spec.graph_receive = preset == Some(Preset::Microsoft) && protocol.as_deref().is_none_or(|p| p == "graph");
    spec.graph_send = preset == Some(Preset::Microsoft);
    let jmap = match protocol.as_deref() {
        Some("imap") => false,
        Some("graph") if spec.graph_receive => false,
        Some("jmap") => true,
        None => spec.jmap_url.is_some() || (fastmail && spec.imap_host.is_empty() && (method.as_deref() == Some("token") || (method.as_deref() != Some("password") && spec.password.is_none() && spec.password_cmd.is_none()))),
        _ => bail!("--incoming must be imap, jmap, or graph (Microsoft 365)"),
    };
    if jmap && spec.jmap_url.is_none() {
        spec.jmap_url = Some(ask_or("jmap-url", "JMAP server base URL", if fastmail { "https://api.fastmail.com" } else { "" })?);
    }
    anyhow::ensure!(jmap || spec.jmap_url.is_none(), "--jmap-url requires JMAP");
    spec.api_token = method.as_deref() == Some("token");
    match method.as_deref() {
        Some("token" | "password") => {
            if spec.password.is_none() && spec.password_cmd.is_none() && interactive() {
                spec.password = Some(rpassword::prompt_password("Password or API token: ")?);
            }
            anyhow::ensure!(spec.password.is_some() || spec.password_cmd.is_some(), "supply --password-cmd or --password");
            anyhow::ensure!(!(fastmail && jmap && !spec.api_token), "Fastmail JMAP requires OAuth or an API token");
        }
        Some("oauth") => anyhow::ensure!(preset.is_some() && spec.password.is_none() && spec.password_cmd.is_none(), "OAuth requires a known provider and no password"),
        None => {},
        _ => bail!("--auth must be password, token, or oauth"),
    }
    if let Some(p) = preset {
        if p == Preset::ICloud { println!("Using iCloud server settings."); }
        else { println!("Using {p:?} server settings."); }
        let mut id = args.get("client-id").filter(|s| !s.is_empty());
        // Google app passwords cover mail only. OAuth also grants access to enabled DAV services.
        if method.is_none() && p == Preset::Google && id.is_none() && spec.password_cmd.is_none() && spec.password.is_none() && interactive()
            && !yes("Sign in on Google's page (mail, calendars and contacts)? No: an app password, for mail only", true)
        {
            println!("Create an app password at {} (2-Step Verification must be on).", accounts::GOOGLE_APP_PASSWORDS);
            spec.password = Some(rpassword::prompt_password("App password: ")?);
        }
        if p == Preset::Google && spec.password_cmd.is_none() && spec.password.is_none() && interactive()
            && (id.is_some() || thurn_app::oauth::default_client_id(thurn_app::config::Provider::Google).is_none())
        {
            if id.is_none() {
                id = Some(ask("Google OAuth desktop client ID", ""));
            }
            if spec.client_secret.is_none() {
                spec.client_secret = Some(rpassword::prompt_password("Google OAuth client secret: ")?);
            }
        }
        if p == Preset::Microsoft && id.is_none() && spec.password_cmd.is_none() && spec.password.is_none()
            && thurn_app::oauth::default_client_id(thurn_app::config::Provider::Microsoft).is_none() && interactive()
        {
            id = Some(ask("Microsoft application ID", ""));
        }
        spec.apply_preset(p, id)?;
        anyhow::ensure!(p!=Preset::Google || !args.has("tasks") || spec.oauth.is_some(),"Google Tasks requires Google sign-in.");
    }
    if !jmap && !spec.graph_receive && spec.imap_host.is_empty() {
        spec.imap_host = ask_or("imap-host", "IMAP server", "")?;
    }
    if !jmap && spec.smtp_host.is_empty() {
        spec.smtp_host = ask_or("smtp-host", "SMTP server (or none)", "none")?;
    }
    if spec.smtp_host == "none" {
        spec.smtp_host.clear();
    }
    if spec.oauth.is_none() && spec.password_cmd.is_none() && spec.password.is_none() {
        if !interactive() {
            bail!("missing --password-cmd or --password");
        }
        let cmd = ask("Password command (for example, pass show mail/x). Leave blank to type the password", "");
        if cmd.is_empty() {
            anyhow::ensure!(thurn_auth::secrets::available(), "Unlock the system keyring, run thurn-cli account vault, or configure a password command.");
            spec.password = Some(rpassword::prompt_password("Password: ")?);
        } else {
            spec.password_cmd = Some(cmd);
        }
    }
    let checked = spec.jmap_calendars && !args.has("no-test") && (spec.oauth.is_none() || interactive());
    let grant = if checked { accounts::check_new_account(paths, &spec, Default::default())? } else { None };
    let cfg = accounts::add(&paths.config_file, &spec)?;
    println!("Added account {:?} to {}", spec.name, paths.config_file.display());
    let acct = cfg.account(cfg.account_key(&spec.name)?)?;
    if let Some(grant) = grant {
        if let Some(warning) = grant.store(acct, paths)? { eprintln!("{warning}"); }
    } else if spec.oauth.is_some() {
        if interactive() && yes("Sign in now?", true) {
            thurn_app::oauth::authorize(acct, paths, false)?;
        } else {
            println!("Sign in later with: thurn-cli auth {}", spec.name);
            return Ok(cfg);
        }
    }
    let cfg = Config::load(&paths.config_file)?;
    if !args.has("no-test") {
        test(&cfg, paths, Some(&spec.name))?;
    }
    Ok(cfg)
}

pub fn remove(paths: &Paths, args: &Args) -> Result<Config> {
    let name = args.arg(0, "account name")?;
    let cfg = Config::load_for_setup(&paths.config_file)?;
    let key = cfg.account_key(name)?;
    let local = cfg.local.iter().find(|l| l.name == key);
    if let Some(provider) = cfg.account(key).ok().and_then(|a| a.oauth_provider()) {
        eprintln!("{}", thurn_app::oauth::sign_out_notice(provider));
    }
    let prompt = interactive() && !args.has("force");
    let purge = cfg.account(key).is_ok_and(|a| !a.mail_archived) && (args.has("purge")
        || (prompt && yes("Also delete its managed Maildir? Server data stays intact.", false)));
    let question = if local.is_some() {
        format!("Detach {name:?} and clear its index? Maildir files stay on disk.")
    } else {
        format!("Remove {name:?} and delete its saved sign-ins, database records and scheduled sends?")
    };
    if prompt && !yes(&question, false) {
        bail!("canceled");
    }
    let (cfg, dir, warning) = accounts::remove_account(paths, key, purge)?;
    if let Some(warning) = warning {
        eprintln!("Warning: {warning}");
    }
    if let Some(local) = local {
        println!("Detached {name:?}. Mail is retained in {}.", local.path.display());
    } else if purge {
        println!("Removed {name:?} and its local data.");
    } else if let Some(dir) = dir {
        println!("Removed {name:?}. Index cleared. Maildir kept at {}", dir.display());
    } else {
        println!("Removed {name:?} and cleared its cached data.");
    }
    Ok(cfg)
}

/// Check every selected account and return an error if any probe fails.
pub fn test(cfg: &Config, paths: &Paths, name: Option<&str>) -> Result<()> {
    let name = name.map(|n| cfg.account_key(n)).transpose()?;
    let (mut failed, mut checked) = (0, 0);
    let mut report = |account: &str, what: &str, ms: u128, result: Result<String, String>| {
        checked += 1;
        let (mark, text) = match result {
            Ok(text) => ("ok  ", text),
            Err(error) => { failed += 1; ("FAIL", error) }
        };
        println!("{mark} {account:<14} {what} ({ms} ms): {text}");
    };
    for archive in cfg.local.iter().filter(|l| name.is_none_or(|n| n == l.name)) {
        let start = std::time::Instant::now();
        let result = thurn_store::store::local::validate_root(paths, &archive.path)
            .map(|_| archive.path.display().to_string()).map_err(|e| e.to_string());
        report(cfg.account_label(&archive.name), "Maildir", start.elapsed().as_millis(), result);
    }
    let plan = if name.is_none() { accounts::full_doctor_plan(cfg, paths) } else { accounts::doctor_plan(cfg) };
    for step in plan.into_iter().filter(|s| name.is_none_or(|n| n == s.account)) {
        let c = thurn_mail::send::block_on(step.run(paths));
        let label = step.storage().map_or_else(|| cfg.account_label(&c.account), |s| &s.name);
        if step.skipped() {
            println!("SKIP {label:<14} {}: {}", c.what, c.result.unwrap_or_default());
        } else {
            report(label, &c.what, c.millis, c.result);
        }
    }
    anyhow::ensure!(checked > 0, "no enabled account services to test");
    anyhow::ensure!(failed == 0, "{failed} check(s) failed");
    Ok(())
}

pub fn cli(profile: crate::Profile, rest: &[String]) -> Result<()> {
    let sub = rest.first().map(String::as_str).unwrap_or("list");
    let tail = rest.get(1..).unwrap_or_default();
    let args = match sub {
        "add" => parse_args(tail, &["email", "name", "display-name", "user", "dav-user", "provider", "client-id", "client-secret",
            "incoming", "jmap-url", "carddav-url", "caldav-url", "auth", "password", "password-cmd", "imap-host", "smtp-host", "imap-port", "smtp-port", "imap-security", "smtp-security"], &["no-test", "jmap-calendars", "contacts", "calendars", "tasks", "no-mail"], 1)?,
        "add-local" => parse_args(tail, &[], &["create"], 2)?,
        "add-dav" => parse_args(tail, &["password", "password-cmd", "oauth-account"], &[], 4)?,
        "remove" | "rm" => parse_args(tail, &[], &["purge", "force"], 1)?,
        "sign-out" => parse_args(tail, &[], &["force"], 1)?,
        "test" => parse_args(tail, &[], &[], 1)?,
        "list" => parse_args(tail, &[], &[], 0)?,
        _ => return Err(crate::usage("account")),
    };
    match sub {
        "add-local" if args.positional.len() != 2 => return Err(crate::usage("account")),
        "add-dav" if args.positional.len() != 4 => return Err(crate::usage("account")),
        "remove" | "rm" | "sign-out" => { args.arg(0, "account name")?; }
        "add" if args.positional.is_empty() && !args.flags.contains_key("email") && !interactive() =>
            return Err(crate::UsageError("missing --email".into()).into()),
        _ => {}
    }
    if args.flags.contains_key("password") || args.flags.contains_key("client-secret") {
        eprintln!("warning: --password and --client-secret can expose credentials in process lists and shell history. Prefer the prompt or --password-cmd for passwords.");
    }
    if sub == "list" {
        let paths = Paths::discover()?;
        if !paths.config_file.try_exists()? { return list(None, &paths); }
    }
    let (ref cfg, ref paths) = profile.settings(matches!(sub, "add" | "add-local" | "add-dav"))?;
    match sub {
        "list" => list(Some(cfg), paths),
        "add" => add(paths, &args).map(|_| ()),
        "add-local" => {
            let [name, dir] = args.positional.as_slice() else { return Err(crate::usage("account")) };
            let path = std::path::absolute(dir)?;
            if args.has("create") {
                accounts::create_local(paths, name, &path)?;
            } else {
                accounts::add_local(paths, name, &path)?;
            }
            println!("Attached {name:?} at {}.", path.display());
            Ok(())
        }
        "add-dav" => add_dav(paths, &args),
        "sign-out" => {
            let name = args.arg(0, "account name")?;
            let key = cfg.account_key(name)?;
            let provider = cfg.account(key)?.oauth_provider().context("This account does not use OAuth.")?;
            eprintln!("{}", thurn_app::oauth::sign_out_notice(provider));
            if interactive() && !args.has("force") && !yes("Sign out and keep settings and local mail?", false) {
                bail!("canceled");
            }
            if let Some(warning) = accounts::credentials::sign_out(paths, key)? { eprintln!("{warning}"); }
            println!("Signed out of {name:?}.");
            Ok(())
        }
        "remove" | "rm" => remove(paths, &args).map(|_| ()),
        "test" => test(cfg, paths, args.positional.first().map(String::as_str)),
        _ => Err(crate::usage("account")),
    }
}


#[cfg(test)]
mod argument_tests {
    use super::parse_args;

    #[test]
    fn options_may_precede_the_title_or_include_the_value() {
        for tokens in [vec!["--on", "2026-12-03", "meeting"], vec!["meeting", "--on=2026-12-03"]] {
            let input = tokens.into_iter().map(String::from).collect::<Vec<_>>();
            let parsed = parse_args(&input, &["on"], &[], 1).unwrap();
            assert_eq!(parsed.positional, ["meeting"]);
            assert_eq!(parsed.get("on").as_deref(), Some("2026-12-03"));
        }
        for tokens in [vec!["meeting", "--on"], vec!["meeting", "--one=DATE"], vec!["meeting", "--on", "--unknown"], vec!["meeting", "extra"]] {
            let input = tokens.into_iter().map(String::from).collect::<Vec<_>>();
            assert!(parse_args(&input, &["on"], &[], 1).is_err());
        }
    }
}

mod accounts_ui;
mod compose_tui;
mod compose_ui;
mod calendar_cli;
mod calendar_tui;
mod contacts_tui;
mod contacts_cli;
mod db_cli;
mod invite_cli;
mod terminal;
mod tui;
mod jobs;
mod mail_cli;
mod contact_text;
mod text;
mod select;

use crate::terminal::{eprintln, println};
use anyhow::{Context, Result, bail};
use std::sync::mpsc;
use thurn_app::config::Config;
use thurn_store::store::Store;
use thurn_mail::sync::{Engine, Event};
use thurn_app::oauth;
use thurn_base::Paths;

const OVERVIEW: &str = include_str!("help-overview.txt");
pub(crate) const USAGE: &str = include_str!("help.txt");

#[derive(Debug)]
struct UsageError(String);

impl std::fmt::Display for UsageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.0) }
}
impl std::error::Error for UsageError {}

fn usage(cmd: &str) -> anyhow::Error {
    let mut output = Vec::new();
    let mut section = Vec::new();
    let mut heading = "";
    let mut include = false;
    for line in USAGE.lines() {
        if !line.is_empty() && !line.starts_with(' ') {
            if !section.is_empty() {
                output.push(format!("{heading}\n{}", section.join("\n")));
                section.clear();
            }
            if !line.starts_with('-') { heading = line; }
            include = false;
        } else if let Some(command) = line.strip_prefix("  thurn-cli ") {
            include = command.split_whitespace().next() == Some(cmd);
            if include { section.push(line); }
        } else if include && (line.starts_with("    ") || line.is_empty()) {
            section.push(line);
        }
    }
    if !section.is_empty() { output.push(format!("{heading}\n{}", section.join("\n"))); }
    UsageError(if output.is_empty() { format!("See thurn-cli help for {cmd}") } else { output.join("\n").trim_end().to_owned() }).into()
}

const VERSION: &[&str] = &["version", "--version", "-V"];
const HELP: &[&str] = &["help", "--help", "-h"];

fn no_profile(cmd: Option<&str>) -> bool {
    cmd.is_some_and(|s| VERSION.contains(&s) || HELP.contains(&s) || s == "paths")
}

fn main() -> std::process::ExitCode {
    thurn_base::configure_allocator();
    thurn_auth::secrets::use_desktop_store();
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            std::eprintln!("Error: {}", thurn_base::terminal_text(&format!("{error:#}"), true));
            if let Some(reason) = error.downcast_ref::<UsageError>() {
                if let Some(command) = std::env::args().nth(1) {
                    let help = usage(&command).to_string();
                    if reason.0 != help && help.contains("  thurn-cli ") { std::eprintln!("{help}"); }
                }
                return std::process::ExitCode::from(2);
            }
            log::error!(detail:? = error; "Command failed");
            std::process::ExitCode::FAILURE
        }
    }
}

/// Open the profile only once the command has validated its arguments.
struct Profile<'a>(&'a [String]);

impl Profile<'_> {
    fn configured(self) -> Result<(Config, Paths)> {
        let paths = self.existing()?;
        Ok((Config::load(&paths.config_file)?, paths))
    }

    fn settings(self, setup: bool) -> Result<(Config, Paths)> {
        let paths = if setup { self.open()? } else { self.existing()? };
        let read = if setup { Config::load_for_setup } else { Config::existing };
        Ok((read(&paths.config_file)?, paths))
    }

    fn existing(self) -> Result<Paths> {
        let paths = Paths::discover()?;
        anyhow::ensure!(paths.config_file.try_exists()?, "Missing configuration {}", paths.config_file.display());
        self.start(paths)
    }

    fn open(self) -> Result<Paths> { self.start(Paths::discover()?) }

    fn start(self, paths: Paths) -> Result<Paths> {
        let args = self.0;
        let cmd = args.first().map(String::as_str);
        if let Err(e) = thurn_app::logging::init(&paths) {
            eprintln!("thurn: no log file ({e})");
        }
        log::info!("thurn-cli {} started: {}", thurn_version::describe(), cmd.unwrap_or("tui"));
        {
            #[cfg(unix)]
            if cmd != Some("db") {
                thurn_store::store::privacy::prepare(&paths)?;
            }
            use thurn_auth::secrets;
            let create = args == ["account", "vault"];
            let exists = secrets::has_vault(&paths)?;
            if create || exists {
                anyhow::ensure!(!(create && exists), "This profile already has a credential vault");
                if create {
                    eprintln!("Thurn will use a master password at launch. Existing system keyring entries stay there. You may need to sign in again.");
                }
                let prompt = |label| rpassword::prompt_password(label).map(secrets::MasterPassword::new);
                let password = prompt(if create { "New master password (at least 12 characters): " } else { "Master password: " })?;
                if create {
                    anyhow::ensure!(password == prompt("Repeat master password: ")?, "Master passwords differ");
                }
                secrets::open_vault(&paths, password, create)?;
                if create {
                    println!("Created encrypted credential vault. Run thurn-cli account keyring to move any credentials in config.toml.");
                    return Ok(paths);
                }
            }
        }
        // Recover before anything can read the previous account or start syncing.
        // Diagnostics and database maintenance must never publish filesystem changes.
        if cmd != Some("db")
            && let Some(message) = thurn_store::store::verify::recover(&paths)?
        {
            eprintln!("{message}");
        }
        // Leave diagnostics, account inventory and export strictly read-only.
        if matches!(cmd, None | Some("sync" | "auth" | "send" | "calendar" | "contacts"))
            && paths.config_file.is_file() {
            match thurn_app::oauth::migrate(&paths) {
                Ok(warnings) => for warning in warnings { eprintln!("{warning}"); },
                Err(e) => eprintln!("Could not check saved sign-ins ({e})"),
            }
        }
        // Warn about plaintext passwords unless warnings are disabled in the account configuration.
        if let Ok(text) = std::fs::read_to_string(&paths.config_file)
            && let Ok(cfg) = toml::from_str::<Config>(&text)
            && cfg.security.warn_plain_passwords()
            && thurn_auth::secrets::enabled()
        {
            let plain = cfg.plain_passwords();
            if !plain.is_empty() {
                eprintln!(
                    "thurn-cli: warning: not encrypted in {}: {} (`thurn-cli account keyring` moves them; [security] warn_plain_passwords = false stops this)",
                    paths.config_file.display(),
                    plain.join(", ")
                );
            }
        }
        Ok(paths)
    }
}

fn run() -> Result<()> {
    // `thurn-cli show X | head`: exit quietly when the reader goes away, like other Unix tools
    // SAFETY: This runs before any threads start.
    #[cfg(unix)]
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(String::as_str);
    let version = cmd.is_some_and(|s| VERSION.contains(&s));
    if cmd.is_some_and(|name| HELP.contains(&name)) {
        let opts = accounts_ui::parse_args(&args[1..], &[], &[], 1)?;
        match opts.positional.first() {
            Some(command) if command == "all" => std::println!("{USAGE}"),
            Some(command) => println!("{}", usage(command)),
            None => std::println!("{OVERVIEW}"),
        }
        return Ok(());
    }
    if no_profile(cmd) || matches!(cmd, Some("invites" | "doctor")) {
        accounts_ui::parse_args(&args[1..], &[], &[], 0)?;
    }
    if version {
        for line in thurn_version::version("thurn-cli").lines() { println!("{line}"); }
        return Ok(());
    }
    let profile = Profile(&args);
    match cmd {
        None => {
            let paths = profile.open()?;
            tui::run(Config::load_for_setup(&paths.config_file)?, paths)
        }
        Some("db") => db_cli::run(profile, &args[1..]),
        Some("config") => {
            let [_, action] = args.as_slice() else { return Err(usage("config")) };
            match action.as_str() {
                "check" => {
                    let paths = profile.existing()?;
                    Config::validate(&Config::existing(&paths.config_file)?)?;
                    println!("Valid configuration: {}", paths.config_file.display());
                }
                "edit" => { thurn_app::accounts::edit_config(&profile.open()?.config_file, compose_ui::run_editor)?; }
                _ => return Err(usage("config")),
            }
            Ok(())
        }
        Some("sync") => {
            let opts = accounts_ui::parse_args(&args[1..], &[], &["once"], 0)?;
            let (cfg, paths) = profile.configured()?;
            sync(cfg, paths, opts.has("once"))
        }
        Some("search") => {
            let opts = accounts_ui::parse_args(&args[1..], &[], &["server", "ids"], usize::MAX)?;
            let paths = profile.existing()?;
            search(&paths, &opts.positional.join(" "), opts.has("server"), opts.has("ids"))
        }
        Some("invite") => invite_cli::run(&args[1..], || profile.configured()),
        Some("calendar") => calendar_cli::dispatch(profile, &args[1..]),
        Some("contacts") => contacts_cli::run(profile, &args[1..]),
        Some("dav") => {
            let opts = accounts_ui::parse_args(&args[1..], &[], &[], 2)?;
            if opts.arg(0, "DAV command")? != "calendars" { return Err(usage("dav")); }
            let (cfg, paths) = profile.configured()?;
            contacts_cli::calendars(&cfg, &paths, opts.positional.get(1).map(String::as_str))
        }
        Some("tag") => mail_cli::tag(profile, &args[1..]),
        Some("redirect") => {
            let opts = accounts_ui::parse_args(&args[1..], &[], &[], usize::MAX)?;
            if opts.positional.len() < 2 { return Err(usage("redirect")); }
            let msgid = &opts.positional[0];
            let (cfg, paths) = profile.configured()?;
            let store = Store::open(&paths)?;
            let (id, account) = store.find_message_id(msgid)?.ok_or_else(|| anyhow::anyhow!("no message with Message-ID {msgid}"))?;
            let raw = store.load_body(id)?.ok_or_else(|| anyhow::anyhow!("that message isn't downloaded yet; run thurn-cli sync"))?;
            let to = thurn_mail::compose::parse_addrs(&opts.positional[1..].join(", "));
            let (acct, built) = thurn_mail::compose::redirect(&cfg, &account, &raw, to)?;
            thurn_mail::send::block_on(thurn_mail::send::transmit(cfg.account(&acct)?, &paths, &built))?;
            println!("redirected to {}", built.recipients.join(", "));
            Ok(())
        }
        Some(cmd @ ("compose" | "reply" | "forward" | "edit")) => {
            let switches: &[&str] = match cmd {
                "reply" => &["all"],
                "forward" => &["attached"],
                _ => &[],
            };
            let opts = accounts_ui::parse_args(&args[1..], &[], switches, 1)?;
            if cmd != "compose" && opts.positional.is_empty() { return Err(usage(cmd)); }
            let paths = profile.open()?;
            let cfg = Config::read(&paths.config_file)?.context("Add a mail account to compose a message.")?;
            compose_cli(&cfg, &paths, cmd, &opts)
        }
        Some(cmd @ ("delete" | "archive" | "move")) => {
            use thurn_mail::actions::{self, Target};
            let opts = if cmd == "archive" {
                accounts_ui::parse_args(&args[1..], &["to-local", "folder"], &["local-id", "copy"], 1)?
            } else {
                accounts_ui::parse_args(&args[1..], &[], &["local-id"], if cmd == "move" { 2 } else { 1 })?
            };
            if (opts.has("copy") || opts.flags.contains_key("folder")) && !opts.flags.contains_key("to-local") {
                return Err(UsageError("--copy and --folder require --to-local".into()).into());
            }
            let msgid = opts.positional.first().ok_or_else(|| usage(cmd))?;
            let target = match cmd {
                "delete" => Target::Trash,
                "archive" => Target::Archive,
                _ => Target::Folder(opts.positional.get(1).ok_or_else(|| usage(cmd))?.clone()),
            };
            let (cfg, paths) = profile.configured()?;
            let store = Store::open(&paths)?;
            let (id, account) = if opts.has("local-id") {
                local_record(&store, msgid)?
            } else {
                store.message_for_action(msgid)?
            };
            if let Some(name) = opts.get("to-local") {
                let key = cfg.account_key(&name)?;
                let local = cfg.local.iter().find(|l| l.name == key)
                    .with_context(|| format!("No local Maildir account named {name}"))?;
                let folder = opts.get("folder").unwrap_or_else(|| "INBOX".into());
                let moving = !opts.has("copy");
                thurn_mail::send::block_on(actions::to_local_archive(&paths, &store, local, &folder, id, moving))?;
                println!("{} to {name}/{folder}", if moving { "moved" } else { "copied" });
                return Ok(());
            }
            drop(store);
            let msg = thurn_mail::send::block_on(actions::run(&cfg, &paths, &account, id, &target))?;
            println!("{msg}");
            Ok(())
        }
        Some("folder") => mail_cli::folder(profile, &args[1..]),
        Some("check") => mail_cli::check(profile, &args[1..]),
        Some("key") => mail_cli::key(profile, &args[1..]),
        Some("show") => {
            let opts = accounts_ui::parse_args(&args[1..], &[], &["text", "html", "page", "record", "local-id"], 1)?;
            if ["text", "html", "page", "record"].iter().filter(|k| opts.has(k)).count() > 1 { return Err(usage("show")); }
            let key = opts.arg(0, "message identifier")?;
            let paths = profile.existing()?;
            show(&paths, key, &opts)
        }
        Some("complete") => {
            let opts = accounts_ui::parse_args(&args[1..], &[], &[], 1)?;
            let (cfg, paths) = profile.configured()?;
            let msgid = match opts.positional.first() {
                Some(m) => m.clone(),
                None => {
                    // e.g. from mutt: <pipe-message>thurn-cli complete<enter>
                    let mut raw = Vec::new();
                    std::io::Read::read_to_end(&mut std::io::stdin(), &mut raw)?;
                    mail_parser::MessageParser::default()
                        .parse_headers(&raw[..])
                        .and_then(|m| m.message_id().map(str::to_string))
                        .ok_or_else(|| anyhow::anyhow!("no Message-ID on stdin"))?
                }
            };
            let store = Store::open(&paths)?;
            let (id, account) = store.find_message_id(&msgid)?.ok_or_else(|| anyhow::anyhow!("no message with Message-ID {msgid}"))?;
            let done = complete_message(&cfg, &paths, &store, &account, id)?;
            println!("{}", if done { "complete: attachments downloaded" } else { "already complete" });
            Ok(())
        }
        Some("attachments") => mail_cli::attachments(profile, &args[1..]),
        Some("account") if args.get(1).map(String::as_str) == Some("keyring") => {
            accounts_ui::parse_args(&args[2..], &[], &[], 0)?;
            let paths = profile.open()?;
            anyhow::ensure!(thurn_auth::secrets::available(), "Unlock the system keyring or create a vault with thurn-cli account vault");
            let moved = thurn_app::accounts::move_passwords_to_keyring(&paths.config_file)?;
            if moved.is_empty() {
                println!("No plaintext credentials in {}.", paths.config_file.display());
            }
            for m in moved {
                println!("Stored securely: {m}");
            }
            Ok(())
        }
        Some("account") if args == ["account", "vault"] => profile.open().map(|_| ()),
        Some("account") => accounts_ui::cli(profile, &args[1..]),
        Some("private-sync") => {
            use thurn_app::{private_sync, pim::Services};
            match args.get(1).map(String::as_str) {
                Some("enable") => {
                    let opts = accounts_ui::parse_args(&args[2..], &["profile"], &["tasks", "mail", "profiles", "annotations", "preferences", "calendar", "visibility", "subscriptions", "links", "local-tasks", "contacts"], 1)?;
                    let name = opts.arg(0, "storage")?;
                    let paths = profile.open()?;
                    let prompt = |label| rpassword::prompt_password(label).map(thurn_auth::secrets::MasterPassword::new);
                    let password = prompt("Sync passphrase (at least 12 characters): ")?;
                    anyhow::ensure!(password == prompt("Repeat passphrase: ")?, "Passphrases differ");
                    let extra=private_sync::Options {
                        task_details: opts.has("tasks").then_some(true),
                        profiles: true,
                        annotations: opts.has("annotations"),
                        preferences: opts.has("preferences"),
                        calendar: opts.has("calendar"),
                        visibility: opts.has("visibility"),
                        subscriptions: opts.has("subscriptions"),
                        links: opts.has("links"),
                        local_tasks: opts.has("local-tasks"),
                        contacts: opts.has("contacts"),
                    };
                    let profile_name = match opts.get("profile") {
                        Some(profile) => profile,
                        None => private_sync::storage_profile(&paths, name)?,
                    };
                    let review = private_sync::review_named(&paths, name, &profile_name, opts.has("mail"), extra, &password, &|_| {})?;
                    let Some(choices) = accounts_ui::review_sync(&review)? else { return Ok(()); };
                    review.confirm(&paths, &choices)?;
                    println!("{}", private_sync::status(&paths)?);
                }
                Some("profile") if (3..=4).contains(&args.len()) => {
                    let paths = profile.open()?;
                    if let Some(name) = args.get(3) {
                        private_sync::set_profile_name(&paths, &args[2], name)?;
                    }
                    println!("{}", private_sync::storage_profile(&paths, &args[2])?);
                }
                Some("profiles") if args.len() == 3 => {
                    for name in private_sync::list_profiles(&profile.open()?, &args[2])? { println!("{name}"); }
                }
                Some("disable") if args.len() == 2 => {
                    private_sync::disable(&profile.open()?)?;
                    println!("Sync disabled on this device. Stored objects are unchanged.");
                }
                Some("status") if args.len() == 2 => println!("{}", private_sync::status(&profile.open()?)?),
                Some("now") if args.len() == 2 => {
                    private_sync::now(&profile.open()?)?;
                    println!("Sync complete.");
                }
                Some("usage") if args.len()==2 => println!("{}", private_sync::usage(&profile.open()?, Services::ALL, None)?),
                Some("compact") if args.len()==2 => {
                    private_sync::compact(&profile.open()?, Services::ALL, None)?;
                    println!("History checked and compacted where possible.");
                }
                Some("backup") if args.len()==2 => {
                    private_sync::backup(&profile.open()?, Services::ALL, None)?;
                    println!("Saved and verified one backup of account settings and sync data.");
                }
                Some("snapshots") if args.len()==2 => {
                    for name in private_sync::snapshots(&profile.open()?, Services::ALL, None)? { println!("{name}"); }
                }
                Some("restore") if args.len()==3 || (args.len()==4 && args[3]=="--confirm") => {
                    let paths=profile.open()?;
                    let review=private_sync::preview(&paths, Services::ALL, None, &args[2])?;
                    println!("{}",review.detail);
                    if args.len()==4 {
                        private_sync::restore(&paths, Services::ALL, None,review)?;
                        println!("Restored. Changes will be sent at the next sync.");
                    } else {
                        println!("Preview only. Add --confirm to apply.");
                    }
                }
                Some("delete-snapshot") if args.len()==4 && args[3]=="--confirm" => {
                    private_sync::delete_snapshot(&profile.open()?,Services::ALL,None,&args[2])?;
                    println!("Recovery snapshot deleted.");
                }
                _ => return Err(usage("private-sync")),
            }
            Ok(())
        }
        Some("export") => {
            let opts = accounts_ui::parse_args(&args[1..], &[], &["include-storage-keys"], 1)?;
            let file = opts.arg(0, "file")?;
            let paths = profile.open()?;
            let n = thurn_app::accounts::export_with_storage(&paths, std::path::Path::new(file), &accounts_ui::passphrase(true)?, opts.has("include-storage-keys"))?;
            println!("Exported encrypted settings and {n} storage key(s) to {file}. Account sign-ins stay on this device.");
            Ok(())
        }
        Some("import") => {
            let opts = accounts_ui::parse_args(&args[1..], &[], &["force", "recover-device"], 1)?;
            let file = opts.arg(0, "file")?;
            let force = opts.has("force");
            let paths = profile.open()?;
            let mode = thurn_app::accounts::RestoreMode::from_recovery(opts.has("recover-device"));
            let backup = thurn_app::accounts::review_backup(&paths, std::path::Path::new(file), &accounts_ui::passphrase(false)?, mode, false)?;
            eprintln!("{}", backup.summary());
            let count = backup.account_count();
            let (_, warnings) = backup.install(&paths, force)?;
            for w in warnings {
                eprintln!("warning: {w}");
            }
            println!("Imported {count} account{} into {}.", if count == 1 { "" } else { "s" }, paths.config_file.display());
            Ok(())
        }
        Some("auth") => {
            let options = accounts_ui::parse_args(&args[1..], &[], &["paste"], 1)?;
            let name = options.arg(0, "account")?;
            let paste = options.has("paste");
            let (cfg, paths) = profile.configured()?;
            oauth::authorize(cfg.account(cfg.account_key(name)?)?, &paths, paste)
        }
        Some("doctor") => {
            let paths = profile.existing()?;
            accounts_ui::test(&Config::existing(&paths.config_file)?, &paths, None)
        }
        Some("rules") => mail_cli::rules(profile, &args[1..]),
        Some("invites") => {
            let paths = profile.open()?;
            match std::fs::read_dir(paths.invites()) {
                Ok(dir) => for e in dir { println!("{}", e?.path().display()); },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
            Ok(())
        }
        Some("paths") => {
            let paths = Paths::discover()?;
            println!("config: {}", paths.config_file.display());
            println!("data:   {}", paths.data_dir.display());
            println!("log:    {}", paths.log().display());
            let mut roots: Vec<_> = paths.mail_roots().into_iter().collect();
            roots.sort();
            for (account, root) in roots {
                println!("mail:   {} ({account})", root.display());
            }
            Ok(())
        }
        Some(cmd) => Err(UsageError(format!("unknown command {cmd:?}. See thurn-cli help")).into()),
    }
}

fn sync(cfg: Config, paths: Paths, once: bool) -> Result<()> {
    let (tx, rx) = mpsc::channel();
    let _engine = Engine::start(&cfg, &paths, tx, once)?;
    #[cfg(unix)]
    thurn_store::store::privacy::upgrade_in_background(&paths);
    let mut remaining: std::collections::BTreeSet<_> = cfg.mailbox_names().collect();
    let mut failed = false;
    for ev in rx {
        match ev {
            Event::Status(s) => println!("{s}"),
            Event::Error(s) => {
                failed = true;
                eprintln!("error: {s}");
            }
            Event::Done(account) if once => {
                remaining.remove(account.as_str());
                if remaining.is_empty() {
                    break;
                }
            }
            _ => {}
        }
    }
    if once && !remaining.is_empty() {
        bail!("sync stopped before finishing {}", remaining.into_iter().collect::<Vec<_>>().join(", "));
    }
    anyhow::ensure!(!once || !failed, "mail sync failed");
    Ok(())
}

fn search(paths: &Paths, query: &str, server: bool, ids: bool) -> Result<()> {
    let cfg = Config::existing(&paths.config_file)?;
    let store = Store::open(paths)?;
    let resolved = cfg.resolve_search(query);
    let query = resolved.as_str();
    let folders = store.configured_folders(&cfg)?;
    let scope: Vec<_> = folders.iter().map(|f| f.id).collect();
    let mut rows = store.search(query, Some(&scope), 200)?;
    if server {
        let parsed = thurn_app::search::parse(query)?;
        let mut ids = vec![];
        for acct in parsed.server_accounts(&cfg) {
            match thurn_mail::send::block_on(thurn_mail::sync::search::search(acct, paths, &parsed.text)) {
                Ok(found) => ids.extend(found),
                Err(e) => eprintln!("{}: server search failed: {e:#}", acct.label()),
            }
        }
        let known: std::collections::HashSet<i64> = rows.iter().map(|r| r.id).collect();
        let extra: Vec<i64> = ids.into_iter().filter(|i| !known.contains(i)).collect();
        if !extra.is_empty() {
            rows.extend(store.search_in(query, Some(&scope), Some(&extra), 200)?);
            rows.sort_by_key(|a| std::cmp::Reverse(a.date));
        }
    }
    let names: std::collections::HashMap<i64, String> =
        folders.into_iter().map(|f| (f.id, format!("{}/{}", cfg.account_label(&f.account), f.name))).collect();
    for r in rows {
        println!(
            "{}{}  {}  {}  {}",
            if ids { format!("{}  ", r.id) } else { String::new() },
            tui::fmt_date(r.date),
            text::fit(&r.sender, 24),
            text::fit(&r.display_subject(), 60),
            names.get(&r.folder_id).map(String::as_str).unwrap_or("")
        );
    }
    Ok(())
}

fn compose_cli(cfg: &Config, paths: &Paths, cmd: &str, opts: &accounts_ui::Args) -> Result<()> {
    use thurn_mail::compose::{Draft, ReplyKind};
    use thurn_mail::send;
    let account = cfg.mail_accounts().next().context("Add a mail account to compose a message.")?;
    let mut store = Store::open(paths)?;
    let all = opts.has("all");
    let arg = opts.positional.first().map(String::as_str);
    let draft = match cmd {
        "compose" => Draft::new(cfg, arg.map(|n| cfg.account_key(n)).transpose()?.unwrap_or(&account.name))?,
        _ => {
            let Some(msgid) = arg else { return Err(usage(cmd)) };
            let (id, account) = store.find_message_id(msgid)?.ok_or_else(|| anyhow::anyhow!("no message with Message-ID {msgid}"))?;
            let raw = store
                .load_body(id)?
                .ok_or_else(|| anyhow::anyhow!("that message isn't downloaded yet; open it in thurn or run thurn-cli sync"))?;
            let role = match store.folder_of(id)? {
                Some(folder) => store.folder_special(folder)?,
                None => None,
            };
            if cmd == "forward" && opts.has("attached") {
                Draft::forward_attached(cfg, &account, &raw)?
            } else if cmd == "forward" && role.as_deref() == Some("sent") {
                let (mut d, links) = Draft::forward_sent(cfg, &account, &raw, paths)?;
                if !links.is_empty() {
                    match send::block_on(thurn_mail::sharing::prepare_forward(paths, &d.account, links)) {
                        Ok((files, summary)) => {
                            println!("{}", thurn_base::terminal_text(&summary, true));
                            match compose_ui::ask("Active links keep their expiry. Expired or revoked files get new links. [i]nclude, [r]enew all (invalidates old links), [w]ithout files or [c]ancel? ").to_lowercase().as_str() {
                                "i" => d.shared = files,
                                "r" => {
                                    d.shared = files;
                                    for p in &mut d.shared { p.set_renew(true); }
                                }
                                "w" => {}
                                _ => return Ok(()),
                            }
                        }
                        Err(e) => {
                            println!("{}", thurn_base::terminal_text(&format!("{e:#}"), false));
                            if !compose_ui::ask("Forward without shared files? [y/N] ").eq_ignore_ascii_case("y") { return Ok(()); }
                        }
                    }
                }
                d
            } else if cmd == "forward" {
                Draft::forward(cfg, &account, &raw)?
            } else if cmd == "edit" {
                let is_draft = role.as_deref() == Some("drafts");
                if is_draft {
                    let uncertain = store.row(id)?.and_then(|r| r.draft_schedule) == Some(thurn_mail::compose::DraftSchedule::Uncertain);
                    if uncertain && !compose_ui::ask("Delivery is uncertain. After checking Sent and the outgoing server, release this draft for editing? [y/N] ").eq_ignore_ascii_case("y") {
                        return Ok(());
                    }
                    let draft = thurn_mail::send::outbox::open_draft(&store, cfg, paths, &account, id, &raw, uncertain)?;
                    if thurn_mail::compose::draft_schedule(&raw).is_some() {
                        eprintln!("Automatic delivery is on hold. Set Send-At to schedule this draft.");
                    }
                    draft
                } else {
                    Draft::edit_as_new(cfg, &account, &raw, false)?
                }
            } else {
                let mut d = Draft::reply(cfg, &account, role.as_deref(), &raw, if all { ReplyKind::All } else { ReplyKind::Sender })?;
                d.answers = Some(id);
                d
            }
        }
    };
    let (decision, editor_file) = compose_ui::edit_loop(cfg, paths, draft)?;
    let operation = match decision {
        compose_ui::Decision::Send(d) if d.send_at.is_some() => Some((d, send::ComposeAction::Schedule)),
        compose_ui::Decision::Send(d) => Some((d, send::ComposeAction::Send)),
        compose_ui::Decision::Postpone(d) => Some((d, send::ComposeAction::Save)),
        compose_ui::Decision::Abort => None,
    };
    if let Some((d, action)) = operation {
        if !matches!(action, send::ComposeAction::Save) {
            let previous = match send::unconfirmed_id(paths, &d) {
                Ok(id) => id,
                Err(e) => return Err(e).with_context(|| format!("Draft text retained in {}", editor_file.keep().display())),
            };
            if previous.is_some() && !compose_ui::ask(
                "Delivery was unconfirmed. After checking Sent, send or schedule another copy? [y/N] ",
            ).eq_ignore_ascii_case("y") {
                eprintln!("Not sent. Draft text retained in {}", editor_file.keep().display());
                return Ok(());
            }
        }
        let message = cfg.account(&d.account)
            .and_then(|account| send::block_on(send::finish(account, paths, &mut store, d, action)))
            .with_context(|| format!("Draft text retained in {}", editor_file.keep().display()))?;
        println!("  {message}");
    } else {
        println!("  Discarded.");
    }
    Ok(())
}

fn complete_message(cfg: &Config, paths: &Paths, store: &Store, account: &str, id: i64) -> Result<bool> {
    if cfg.local.iter().any(|local| local.name == account) {
        anyhow::ensure!(store.load_complete_body(id)?.is_some(), "The full message is unavailable in the local Maildir");
        return Ok(false);
    }
    thurn_mail::send::block_on(thurn_mail::actions::complete(cfg.account(account)?, paths, id))
}

fn local_record(store: &Store, value: &str) -> Result<(i64, String)> {
    let id = value.parse::<i64>().context("expected a numeric local record ID")?;
    Ok((id, store.account_of(id)?.with_context(|| format!("no local message {id}"))?))
}

fn show(paths: &Paths, msgid: &str, opts: &accounts_ui::Args) -> Result<()> {
    use thurn_mail::crypto::{self, Tone};
    let cfg = Config::existing(&paths.config_file)?;
    let store = Store::open(paths)?;
    let (id, account) = if opts.has("local-id") {
        local_record(&store, msgid)?
    } else {
        store.find_message_id(msgid)?.with_context(|| format!("no message with Message-ID {msgid}"))?
    };
    if opts.has("record") {
        use thurn_store::store::{ANSWERED, DELETED, DRAFT, FLAGGED, SEEN};
        let r = store.row(id)?.context("message is no longer in the index")?;
        let folder = store.folders()?.into_iter().find(|f| f.id == r.folder_id).context("message folder is no longer in the index")?;
        println!("Local ID: {id}");
        println!("Folder: {}/{}", cfg.account_label(&account), folder.name);
        println!("Message-ID: {}", r.message_id.as_deref().unwrap_or(""));
        println!("From: {}", r.sender);
        println!("Recipients: {}", r.recipients);
        println!("Date: {}", tui::fmt_date(r.date));
        println!("Subject: {}", r.subject);
        let flags = [(SEEN, "read"), (ANSWERED, "answered"), (FLAGGED, "flagged"), (DELETED, "deleted"), (DRAFT, "draft")];
        let mut labels: Vec<_> = flags.iter().filter(|(bit, _)| r.flags & bit != 0).map(|(_, label)| *label).collect();
        if r.flags & SEEN == 0 { labels.push("unread"); }
        println!("Flags: {}", labels.join(", "));
        println!("Tags: {}", r.keywords);
        println!("Size: {} bytes", r.size);
        println!("Body cached: {}", r.has_body);
        return Ok(());
    }
    let choice = if opts.has("html") { thurn_render::Choice::Html } else if opts.has("text") { thurn_render::Choice::Text } else { thurn_render::Choice::Auto };
    let mut raw = store.load_body(id)?;
    // Fetch the original bytes before checking a signature.
    let needs_full = raw.as_ref().is_none_or(|r| crypto::open(r).report.partial);
    if needs_full {
        complete_message(&cfg, paths, &store, &account, id)?;
        raw = store.load_body(id)?;
    }
    let raw = raw.ok_or_else(|| anyhow::anyhow!("message not available"))?;
    let opened = crypto::open(&raw);
    // GPGME ignores SIGPIPE; it is done now, so `thurn-cli show X | head` can exit quietly again
    // SAFETY: gpgme has finished; nothing else depends on SIGPIPE being ignored here.
    #[cfg(unix)]
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    if opts.has("page") {
        // Export only the sanitized browser copy and keep decrypted content private.
        if opened.report.encrypted.is_some() {
            bail!("decrypted messages are not written out");
        }
        let html = thurn_render::bodies(&raw).html.ok_or_else(|| anyhow::anyhow!("this message has no HTML version"))?;
        terminal::export(&thurn_render::browser::sanitize(&html, &thurn_store::store::parse_header(0, &raw, None, 0, 0).subject, &thurn_render::inline_parts(&raw)));
        return Ok(());
    }
    if let Some(note) = store.row(id)?.and_then(|r| r.draft_schedule).and_then(|s| s.notice()) {
        println!("[!]   {note}");
    }
    for (tone, line) in opened.report.lines() {
        let mark = match tone {
            Tone::Good => "[ok]  ",
            Tone::Warn => "[!]   ",
            Tone::Bad => "[BAD] ",
        };
        println!("{mark}{line}");
    }
    // Evaluate the outer headers as received.
    {
        let history = thurn_mail::checks::history(&store, &cfg)?;
        for f in thurn_mail::checks::get(&store, &cfg, &history, id, &raw)?.findings {
            let mark = match f.level {
                0 => "[ok]  ",
                1 | 2 => "[!]   ",
                _ => "[BAD] ",
            };
            println!("{mark}{}", f.text);
        }
    }
    let shown = opened.display.as_deref().unwrap_or(&raw);
    let mime = thurn_store::attachments::PreviewMime::for_index(shown);
    let msg = mail_parser::MessageParser::default().parse(mime.raw()).ok_or_else(|| anyhow::anyhow!("cannot parse message"))?;
    let list = |a: Option<mail_parser::AddressList>| a.map(|a| a.mailboxes().filter_map(|x| x.address()).collect::<Vec<_>>().join(", ")).unwrap_or_default();
    println!("From:    {}", list(msg.from()));
    println!("To:      {}", list(msg.to()));
    for (label, value) in [("Cc", list(msg.cc())), ("Bcc", list(msg.bcc())), ("Reply-To", list(msg.reply_to()))] {
        if !value.is_empty() { println!("{label}: {value}"); }
    }
    if let Some(date) = msg.date() { println!("Date: {}", date.to_rfc822()); }
    if let Some(mid) = msg.message_id() { println!("Message-ID: {mid}"); }
    println!("Subject: {}", msg.subject().unwrap_or(""));
    println!();
    let s = thurn_render::render_bodies(&thurn_render::parsed_bodies(&msg).for_display(), 100, choice);
    if let Some(why) = s.auto_reason {
        println!("[{why}: showing the HTML version; --text for the text]");
        println!();
    }
    let body = s.rendered;
    std::println!("{}", thurn_base::terminal_text(&body.plain_text(), true));
    if !body.links.is_empty() {
        println!();
        println!("Links (never opened by thurn):");
        for l in &body.links {
            let via = if l.wrappers.is_empty() { String::new() } else { format!("   (unwrapped from {})", l.wrappers.join(", ")) };
            println!("[{}] {}{via}", l.n, l.target);
            for w in &l.warnings {
                println!("    ⚠ {w}");
            }
        }
    }
    // An undecrypted MIME wrapper exposes ciphertext rather than the original attachments.
    let parts = if opened.report.decrypt_error.is_some() { vec![] } else { mime.attachments(&msg) };
    for a in parts {
        println!("[attachment] {} ({}, {} KB)", a.name, a.content_type, a.size.div_ceil(1024));
    }
    Ok(())
}

#[test]
fn usage_is_command_specific_and_no_profile_commands_are_explicit() {
    let help = usage("folder");
    assert!(help.is::<UsageError>());
    assert!(help.to_string().contains("thurn-cli folder new"));
    assert!(!help.to_string().contains("thurn-cli calendar"));
    assert!(usage("search").to_string().contains("from-address:"));
    let account = usage("account").to_string();
    assert!(account.contains("Accounts\n") && account.contains("Sign-in, credentials and backup\n"));
    assert!(account.contains("--client-id") && account.contains("thurn-cli account vault"));
    assert!(!account.contains("thurn-cli export"));
    assert!(usage("calendar").to_string().contains("Tasks\n"));
    assert!(OVERVIEW.contains("help all") && !OVERVIEW.contains("--client-secret"));
    for c in ["version", "--version", "-V", "paths", "help", "--help", "-h"] {
        assert!(no_profile(Some(c)));
    }
    for c in [None, Some("db"), Some("sync")] { assert!(!no_profile(c)); }
}

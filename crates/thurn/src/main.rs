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

use crate::terminal::{eprintln, println};
use anyhow::{Context, Result, bail};
use std::sync::mpsc;
use thurn_core::config::Config;
use thurn_core::store::Store;
use thurn_core::sync::{Engine, Event};
use thurn_core::{Paths, oauth};

pub(crate) const USAGE: &str = r##"Usage: thurn-cli [COMMAND]

General
  thurn-cli                        Open the terminal mail reader
  thurn-cli version                Show version, Git revision, tag, branch, and build date
  thurn-cli paths                  Show configuration, data, and log paths
  thurn-cli config check|edit      Validate the settings or edit a private copy in $VISUAL or $EDITOR
  thurn-cli doctor                 Test mail, contact, and calendar connections
  thurn-cli sync [--once]          Sync continuously or stop when up to date with --once
  thurn-cli check [--message MESSAGE-ID]   Run checks and scan a batch, selected message first
  thurn-cli check --rescan MESSAGE-ID      Rescan this message first with current ClamAV signatures

Database
  thurn-cli db check               Check SQLite and list orphaned accounts and saved sign-ins
  thurn-cli db clean               Review and remove orphaned records and saved sign-ins
  thurn-cli db permissions         Repair private storage permissions on Linux and macOS
  thurn-cli db vacuum              Compact SQLite to reclaim disk space
    Close Thurn and stop syncing before clean or vacuum. Neither command removes Maildir files.

Messages
  thurn-cli search [--server] [--ids] QUERY        Search local mail. Include server results with --server.
    Combine words, quoted phrases, and filters such as from:, to:, subject:, filename:,
    body:, is:unread, has:attachment, in:, account:, after:, before:, newer:30d,
    older:1y, larger:5M, and smaller:100K.
    Use from-address:alice@example.org to match the full sender address.
  thurn-cli compose [ACCOUNT]              Write a message in $EDITOR
  thurn-cli reply [--all] MESSAGE-ID       Reply to the sender or to all recipients
  thurn-cli forward [--attached] MESSAGE-ID
    Forward with attachments. Use --attached to attach the original message.
  thurn-cli redirect MESSAGE-ID ADDRESS... Redirect using Resent- headers
  thurn-cli edit MESSAGE-ID                Resume a draft or edit a message as new
  thurn-cli delete MESSAGE-ID              Move to Trash. Deleting from Trash is permanent.
  thurn-cli archive MESSAGE-ID             Move to Archive
  thurn-cli archive MESSAGE-ID --to-local ACCOUNT [--folder FOLDER] [--copy]
    Move the complete message to a local Maildir (default folder INBOX). Use --copy to keep the source.
  thurn-cli move MESSAGE-ID FOLDER         Move within the same account
    For delete, archive, and move, use --local-id NUMBER in place of MESSAGE-ID to select an exact copy.
  thurn-cli tag [--local-id] ID +NAME|-NAME...  Add or remove tags. Local Maildir tags stay in the index.
  thurn-cli attachments MESSAGE-ID [--save N [DIR]] [--open N]
  thurn-cli show [--text|--html] MESSAGE-ID
    Print message text, signature and encryption status, and link destinations.
  thurn-cli show --local-id NUMBER         Read an exact search result from search --ids
  thurn-cli show --record [--local-id] ID  Read indexed headers, flags and tags without fetching a body
  thurn-cli show --page MESSAGE-ID         Print sanitized HTML for a browser
  thurn-cli complete [MESSAGE-ID]          Fetch omitted attachments. Without an ID, read from stdin.

Folders and rules
  thurn-cli folder list [ACCOUNT]           List cached folders with unread and total counts
  thurn-cli folder new ACCOUNT NAME [--in FOLDER]
  thurn-cli folder rename ACCOUNT FOLDER NEWNAME
  thurn-cli folder delete ACCOUNT FOLDER          Delete a folder with no subfolders. Local folders must also be empty.
  thurn-cli folder empty ACCOUNT FOLDER           Permanently empty Trash or Spam
  thurn-cli folder read ACCOUNT FOLDER            Mark all messages as read
  thurn-cli folder subscriptions ACCOUNT          List server folders ([x] means subscribed)
  thurn-cli folder subscribe|unsubscribe ACCOUNT FOLDER
  thurn-cli folder subscribed-only ACCOUNT on|off  Limit display and sync to subscribed folders
  thurn-cli rules                                 List inbox rules in execution order
  thurn-cli rules try QUERY [--account A]         Count matching inbox messages
  thurn-cli rules run [NAME] [--account A]        Apply one or all rules to existing inbox mail

Accounts and keys
  thurn-cli account [list]                 Show account names, IDs, servers, and sign-in status
    Select an account by its display name or ID. Adding it again creates a new ID and cache.
  thurn-cli account add [EMAIL] [OPTIONS]  Prompt for missing account details in a terminal
    --name ACCOUNT_LABEL  --display-name SENDER_NAME  --user USER  --provider microsoft|google|fastmail|other
    --incoming imap|jmap|graph  --jmap-url HTTPS_BASE_URL  --auth password|token|oauth
    --carddav-url URL  --caldav-url URL | --jmap-calendars (experimental)
    --imap-host HOST  --imap-port PORT  --imap-security tls|starttls|plain
    --smtp-host HOST|none  --smtp-port PORT  --smtp-security tls|starttls|plain
    Plain IMAP/SMTP and HTTP are allowed only on loopback addresses.
    --client-id ID  --client-secret SECRET  --password-cmd COMMAND | --password PASSWORD  --no-test
    Google and Microsoft use the build’s OAuth registration when available.
    Override Microsoft with --client-id. For Google, supply both --client-id and --client-secret.
    Avoid --password and --client-secret. Command lines can appear in process lists and shell history.
    A Google app password supports mail only.
    Fastmail OAuth uses Thurn’s registration. Override it with --client-id ID.
  thurn-cli account add-local NAME PATH [--create]  Attach a Maildir or create one in a new or empty directory
  thurn-cli account add-dav NAME carddav|caldav URL USER
    [--password-cmd C | --password P | --oauth-account MAILACCOUNT]
  thurn-cli account sign-out NAME [--force]  Clear OAuth tokens and keep settings and local mail.
    Sign-out and removal revoke Google and Fastmail access. This can sign out other devices using the same Google grant.
    Microsoft sign-out clears local tokens only.
  thurn-cli account remove NAME [--purge]  Remove an account, its saved sign-ins, database records and scheduled sends.
    --purge also deletes its managed Maildir. Server data stays intact.
    Removing a local Maildir detaches it and clears its index. Its files stay on disk, including with --purge.
  thurn-cli account vault                  Create an encrypted credential vault for this profile
  thurn-cli account keyring                Move credentials from config.toml to secure storage
  thurn-cli account test [NAME]            Test the configured mail, contact, and calendar services
  thurn-cli export FILE                    Encrypt configuration and sign-in tokens with a passphrase
  thurn-cli import FILE [--force]          Restore an encrypted export
    Export and import prompt or use THURN_PASSPHRASE (at least 8 characters).
  thurn-cli auth ACCOUNT [--paste]         Sign in to an OAuth mail account (--paste is Microsoft only)
  thurn-cli key fetch ADDRESS|FINGERPRINT...  Find OpenPGP keys via WKD, then the keyserver
  thurn-cli key list | import FILE... | export FPR | delete FPR [--smime]

Contacts
  thurn-cli contacts collected [TEXT]      List previously used recipient addresses
  thurn-cli contacts forget ADDRESS...     Remove collected addresses until used again
  thurn-cli contacts new-local NAME       Create an address book on this computer
  thurn-cli contacts [sync]                Sync address books
  thurn-cli contacts books | list [TEXT] [--book BOOK] | show WHO [--raw] [--book BOOK]
  thurn-cli contacts export [--book BOOK]
  thurn-cli contacts add NAME EMAIL... [--book BOOK]
  thurn-cli contacts group NAME WHO... [--book BOOK]
  thurn-cli contacts edit WHO [--book BOOK] | delete WHO [--book BOOK]
  thurn-cli contacts import FILE.vcf [--book BOOK]
    WHO identifies a contact by name or address. Editing opens the vCard in $EDITOR.

Calendars and tasks
  thurn-cli dav calendars [ACCOUNT]        List calendars on the DAV server
  thurn-cli calendar [sync [ACCOUNT]] | list
  thurn-cli calendar browse ACCOUNT         List available server calendars
  thurn-cli calendar sharing ACCOUNT NAME   List calendar sharing permissions
  thurn-cli calendar show TITLE|UID|URL [--calendar NAME]   Print the cached event or task as iCalendar
  thurn-cli calendar agenda [DATE] [DAYS] [--tz ZONE]  Default: seven days starting today
  thurn-cli calendar subscribe NAME URL [--color #rrggbb] [--refresh 1d]
    Subscribe to a read-only webcal:// or https:// feed.
  thurn-cli calendar unsubscribe NAME
  thurn-cli calendar new-local NAME [--color C]   Create a calendar on this computer
  thurn-cli calendar new-calendar ACCOUNT NAME [--color C] | delete-calendar NAME
  thurn-cli calendar import FILE.ics [--calendar NAME] | export NAME [FILE.ics]
  thurn-cli calendar tasks [--all] | task-add TITLE [--due DATE] [--calendar LIST] | task-done TITLE [--undo]
  thurn-cli calendar add TITLE START [END] [--all-day] [--alert MIN] [--repeat daily|weekly|monthly|yearly|RULE]
    [--calendar NAME] [--location L] [--tz America/New_York]
    Quote dates with spaces, such as "2026-12-03 14:00". Times default to the local time zone.
  thurn-cli calendar edit TITLE [--title NEW] [--location L] [--alert MIN|none] [--on DATE | --following DATE] [--overwrite]
    Edit the series, one occurrence (--on), or this and future occurrences (--following).
  thurn-cli calendar move TITLE --to CALENDAR [--overwrite]  Move the event and all its occurrences
  thurn-cli calendar delete TITLE [--on DATE | --following DATE] [--overwrite]
    Delete the series, one occurrence (--on), or this and future occurrences (--following).
    Exchange may delete newer changes. Use --overwrite to confirm deletion or moving
    out of Exchange, or to bypass version checks on an edit.

Invitations
  thurn-cli invites                         List invitations received by email
  Invitation commands accept --account NAME to select the receiving mailbox.
  thurn-cli invite show MESSAGE-ID          Show the event, participants, and recipient address
  thurn-cli invite accept|maybe|decline|add MESSAGE-ID [--calendar NAME]
    Add saves the invitation silently. Once saved, accept, maybe, and decline reply to the organizer
    from the invited address. Use --calendar ACCOUNT/NAME to choose an associated calendar.
  thurn-cli invite apply MESSAGE-ID [--calendar NAME]
                                            Apply a response or cancellation to your calendar
  thurn-cli invite take-time|keep-time MESSAGE-ID [--calendar NAME] [--comment TEXT]
    Accept a proposed time and send an update, or retain the original time.
  thurn-cli calendar invite TITLE --from ADDRESS --to "A, B" [--send]
  thurn-cli calendar cancel TITLE           Notify attendees and delete the event
  thurn-cli calendar answer TITLE accept|maybe|decline [--on DATE] [--comment TEXT | --no-response]
    Reply to the organizer. Use --on for a single occurrence.
  thurn-cli calendar propose TITLE START END [--on DATE] [--comment TEXT]
    Propose a new time in local time, for example 2026-12-10T15:00.
  thurn-cli calendar delegate TITLE ADDRESS [--comment TEXT]
  thurn-cli calendar busy --calendar NAME --as ADDRESS --who "A, B" --day DATE
    Check availability through CalDAV or Microsoft 365.
  thurn-cli calendar activity [dismiss N]    Review pending calendar mail and activity history
  thurn-cli calendar elsewhere [send|keep N]  Review responses recorded on another device
  thurn-cli calendar auto-apply              Apply incoming responses, updates, and cancellations locally
    Requires auto_apply = true under [calendar]. Applies only mail whose sender your
    mail server confirmed (see trusted_auth); the rest waits in calendar activity.

Run thurn-cli paths to find the log file. Set THURN_LOG=debug for details."##;

fn main() -> std::process::ExitCode {
    thurn_core::configure_allocator();
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            std::eprintln!("Error: {}", thurn_core::terminal_text(&format!("{error:?}"), true));
            std::process::ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    // `thurn-cli show X | head`: exit quietly when the reader goes away, like other Unix tools
    // SAFETY: This runs before any threads start.
    #[cfg(unix)]
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    let args: Vec<String> = std::env::args().skip(1).collect();
    if matches!(args.first().map(String::as_str), Some("version" | "--version" | "-V")) {
        for line in thurn_core::build::version("thurn-cli").lines() { println!("{line}"); }
        return Ok(());
    }
    let paths = Paths::discover()?;
    if let Err(e) = thurn_core::logging::init(&paths) {
        eprintln!("thurn: no log file ({e})");
    }
    log::info!("thurn-cli {} started: {}", thurn_core::build::describe(), args.first().map(String::as_str).unwrap_or("tui"));
    if !matches!(args.first().map(String::as_str), Some("paths" | "help" | "--help" | "-h")) {
        #[cfg(unix)]
        if args.first().is_none_or(|cmd| cmd != "db") {
            thurn_core::store::privacy::prepare(&paths)?;
        }
        use thurn_core::secrets;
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
                return Ok(());
            }
        }
    }
    // Recover before anything can read the previous account or start syncing.
    // Diagnostics and database maintenance must never publish filesystem changes.
    if !matches!(args.first().map(String::as_str), Some("db" | "paths" | "help" | "--help" | "-h"))
        && let Some(message) = thurn_core::store::verify::recover(&paths)?
    {
        eprintln!("{message}");
    }
    // Leave diagnostics, account inventory and export strictly read-only.
    if matches!(args.first().map(String::as_str), None | Some("sync" | "auth" | "send" | "calendar" | "contacts"))
        && paths.config_file.is_file() {
        match thurn_core::oauth::migrate(&paths) {
            Ok(warnings) => for warning in warnings { eprintln!("{warning}"); },
            Err(e) => eprintln!("Could not check saved sign-ins ({e})"),
        }
    }
    // Warn about plaintext passwords unless warnings are disabled in the account configuration.
    if !matches!(args.first().map(String::as_str), Some("paths" | "help" | "--help" | "-h"))
        && let Ok(text) = std::fs::read_to_string(&paths.config_file)
        && let Ok(cfg) = toml::from_str::<Config>(&text)
        && cfg.security.warn_plain_passwords()
        && thurn_core::secrets::enabled()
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
    match args.first().map(String::as_str) {
        None => tui::run(Config::load_for_setup(&paths.config_file)?, paths),
        Some("db") => db_cli::run(&paths, &args[1..]),
        Some("config") => match args.get(1..).unwrap_or_default() {
            [cmd] if cmd == "check" => {
                Config::validate(&Config::load_for_setup(&paths.config_file)?)?;
                println!("Valid configuration: {}", paths.config_file.display());
                Ok(())
            }
            [cmd] if cmd == "edit" => {
                thurn_core::accounts::edit_config(&paths.config_file, compose_ui::run_editor)?;
                Ok(())
            }
            _ => bail!("usage: thurn-cli config check|edit"),
        },
        Some("sync") => sync(Config::load(&paths.config_file)?, paths, args.iter().any(|a| a == "--once")),
        Some("search") => {
            let opts = accounts_ui::parse_args(&args[1..], &[], &["server", "ids"], usize::MAX)?;
            search(&paths, &opts.positional.join(" "), opts.has("server"), opts.has("ids"))
        }
        Some("invite") => invite_cli::run(&Config::load(&paths.config_file)?, &paths, &args[1..]),
        Some("calendar") if args.get(1).map(String::as_str) == Some("invite") => invite_cli::organize(&Config::load(&paths.config_file)?, &paths, &args[1..]),
        Some("calendar") if args.get(1).map(String::as_str) == Some("answer") => invite_cli::answer(&Config::load(&paths.config_file)?, &paths, &args[1..]),
        Some("calendar") if args.get(1).map(String::as_str) == Some("propose") => invite_cli::propose(&Config::load(&paths.config_file)?, &paths, &args[1..]),
        Some("calendar") if args.get(1).map(String::as_str) == Some("delegate") => invite_cli::delegate(&Config::load(&paths.config_file)?, &paths, &args[1..]),
        Some("calendar") if args.get(1).map(String::as_str) == Some("busy") => invite_cli::busy(&Config::load(&paths.config_file)?, &paths, &args[1..]),
        Some("calendar") if args.get(1).map(String::as_str) == Some("activity") => invite_cli::activity(&Config::load(&paths.config_file)?, &paths, &args[1..]),
        Some("calendar") if args.get(1).map(String::as_str) == Some("elsewhere") => invite_cli::elsewhere(&Config::load(&paths.config_file)?, &paths, &args[1..]),
        Some("calendar") if args.get(1).map(String::as_str) == Some("auto-apply") => {
            accounts_ui::parse_args(&args[2..], &[], &[], 0)?;
            invite_cli::auto_apply(&Config::load(&paths.config_file)?, &paths)
        }
        Some("calendar") if args.get(1).map(String::as_str) == Some("cancel") => invite_cli::cancel(&Config::load(&paths.config_file)?, &paths, &args[1..]),
        Some("calendar") => calendar_cli::run(&Config::load_for_setup(&paths.config_file)?, &paths, &args[1..]),
        Some("contacts") => contacts_cli::run(&Config::load_for_setup(&paths.config_file)?, &paths, &args[1..]),
        Some("dav") => match args.get(1).map(String::as_str) {
            Some("calendars") => contacts_cli::calendars(&Config::load(&paths.config_file)?, &paths, args.get(2).map(String::as_str)),
            _ => bail!("{USAGE}"),
        },
        Some("tag") => {
            let cfg = Config::load(&paths.config_file)?;
            let opts = accounts_ui::parse_args(&args[1..], &[], &["local-id"], usize::MAX)?;
            let [msgid, changes @ ..] = opts.positional.as_slice() else { bail!("{USAGE}") };
            anyhow::ensure!(!changes.is_empty(), "Provide at least one +NAME or -NAME");
            let store = Store::open(&paths)?;
            let (id, account) = if opts.has("local-id") { local_record(&store, msgid)? } else { store.message_for_action(msgid)? };
            let local = cfg.local.iter().any(|l| l.name == account);
            let acct = if local { None } else { Some(cfg.account(&account)?) };
            let tags = cfg.tags();
            let mut edits = Vec::new();
            for a in changes {
                let (on, name) = if let Some(n) = a.strip_prefix('+') {
                    (true, n)
                } else if let Some(n) = a.strip_prefix('-') {
                    (false, n)
                } else {
                    bail!("{a}: +NAME to tag, -NAME to untag")
                };
                let tag = tags
                    .iter()
                    .find(|t| t.name.eq_ignore_ascii_case(name) || t.keyword() == name)
                    .ok_or_else(|| anyhow::anyhow!("no tag {name:?} (tags: {})", tags.iter().map(|t| t.name.as_str()).collect::<Vec<_>>().join(", ")))?;
                let keyword = tag.keyword();
                if on && let Some(acct) = acct {
                    acct.validate_keyword(&keyword)?;  // Allow removal of legacy keywords even when adding them would be rejected.
                }
                edits.push((keyword, on));
            }
            for (keyword, on) in edits {
                store.set_keyword(id, &keyword, on)?;
            }
            println!("tags: {}", store.row(id)?.map(|r| r.keywords).unwrap_or_default());
            Ok(())
        }
        Some("redirect") => {
            let cfg = Config::load(&paths.config_file)?;
            let (Some(msgid), true) = (args.get(1), args.len() > 2) else { bail!("{USAGE}") };
            let store = Store::open(&paths)?;
            let (id, account) = store.find_message_id(msgid)?.ok_or_else(|| anyhow::anyhow!("no message with Message-ID {msgid}"))?;
            let raw = store.load_body(id)?.ok_or_else(|| anyhow::anyhow!("that message isn't downloaded yet; run thurn-cli sync"))?;
            let to = thurn_core::compose::parse_addrs(&args[2..].join(", "));
            let (acct, built) = thurn_core::compose::redirect(&cfg, &account, &raw, to)?;
            thurn_core::send::block_on(thurn_core::send::transmit(cfg.account(&acct)?, &paths, &built))?;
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
            anyhow::ensure!(cmd == "compose" || !opts.positional.is_empty(), "missing Message-ID");
            compose_cli(&Config::load(&paths.config_file)?, &paths, cmd, &opts)
        }
        Some(cmd @ ("delete" | "archive" | "move")) => {
            use thurn_core::actions::{self, Target};
            let cfg = Config::load(&paths.config_file)?;
            let opts = if cmd == "archive" {
                accounts_ui::parse_args(&args[1..], &["to-local", "folder"], &["local-id", "copy"], 1)?
            } else {
                accounts_ui::parse_args(&args[1..], &[], &["local-id"], if cmd == "move" { 2 } else { 1 })?
            };
            let msgid = opts.positional.first().context(USAGE)?;
            let target = match cmd {
                "delete" => Target::Trash,
                "archive" => Target::Archive,
                _ => Target::Folder(opts.positional.get(1).context(USAGE)?.clone()),
            };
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
                thurn_core::send::block_on(actions::to_local_archive(&paths, &store, local, &folder, id, moving))?;
                println!("{} to {name}/{folder}", if moving { "moved" } else { "copied" });
                return Ok(());
            }
            anyhow::ensure!(!opts.has("copy") && opts.get("folder").is_none(), "--copy and --folder require --to-local");
            drop(store);
            let msg = thurn_core::send::block_on(actions::run(&cfg, &paths, &account, id, &target))?;
            println!("{msg}");
            Ok(())
        }
        Some("folder") if args.get(1).is_some_and(|cmd| cmd == "list") => {
            let opts = accounts_ui::parse_args(&args[2..], &[], &[], 1)?;
            let cfg = Config::load_for_setup(&paths.config_file)?;
            let account = opts.positional.first().map(|n| cfg.account_key(n)).transpose()?;
            for f in Store::open(&paths)?.configured_folders(&cfg)?.into_iter().filter(|f| account.is_none_or(|a| a == f.account)) {
                println!("{}/{}  {} unread / {} total", cfg.account_label(&f.account), f.name, f.unread, f.total);
            }
            Ok(())
        }
        Some("folder") => {
            use thurn_core::actions::{self, FolderOp};
            let cmd = args.get(1).context("missing folder command")?.as_str();
            let opts = accounts_ui::parse_args(&args[2..], if cmd == "new" { &["in"] } else { &[] }, &[], 3)?;
            let (name, rest) = opts.positional.split_first().context("missing account")?;
            let cfg = Config::load(&paths.config_file)?;
            let account = cfg.account_key(name)?.to_owned();
            let local = cfg.local.iter().any(|l| l.name == account);
            let op = match (cmd, rest) {
                ("new", [name]) => FolderOp::Create { name: name.clone(), parent: opts.get("in") },
                ("rename", [folder, name]) => FolderOp::Rename { folder: folder.clone(), name: name.clone() },
                ("delete", [folder]) => FolderOp::Delete { folder: folder.clone() },
                ("empty", [folder]) => {
                    let store = Store::open(&paths)?;
                    let special = store.folders()?.into_iter().find(|f| f.account == account && &f.name == folder).and_then(|f| f.special);
                    if !matches!(special.as_deref(), Some("trash" | "junk")) {
                        bail!("only Trash and Spam folders can be emptied");
                    }
                    FolderOp::Empty { folder: folder.clone() }
                }
                ("subscriptions", []) | ("subscribe" | "unsubscribe", [_]) => {
                    anyhow::ensure!(!local, "Local Maildirs do not use server folder subscriptions");
                    let acct = cfg.account(&account)?;
                    let all = thurn_core::send::block_on(actions::server_folders(acct, &paths))?;
                    let Some(name) = rest.first() else {
                        for f in &all {
                            println!("[{}] {}{}", if f.subscribed { "x" } else { " " }, f.name, if f.selectable { "" } else { "  (holds folders only)" });
                        }
                        return Ok(());
                    };
                    let f = all.into_iter().find(|f| &f.name == name).ok_or_else(|| anyhow::anyhow!("no folder {name} on the server"))?;
                    thurn_core::send::block_on(actions::set_subscriptions(acct, &paths, &[(f, cmd == "subscribe")]))?;
                    println!("{cmd}d {name} (the folder list follows at the next sync)");
                    return Ok(());
                }
                ("subscribed-only", [mode]) => {
                    anyhow::ensure!(!local, "Local Maildirs do not use server folder subscriptions");
                    let acct = cfg.account(&account)?;
                    anyhow::ensure!(matches!(mode.as_str(), "on" | "off"), "expected on or off");
                    let on = mode == "on";
                    actions::set_subscribed_only(&Store::open(&paths)?, &acct.name, on)?;
                    println!("{}: {}", acct.label(), if on { "only subscribed folders" } else { "all folders" });
                    return Ok(());
                }
                ("read", [folder]) => {
                    let store = Store::open(&paths)?;
                    if !local { cfg.account(&account)?; }
                    let n = actions::mark_folder_read(&store, &paths, &cfg, &account, folder)?;
                    let sync = if local { "" } else { " (sent to the server at the next sync)" };
                    println!("{n} marked read{sync}");
                    return Ok(());
                }
                _ => bail!("{USAGE}"),
            };
            println!("{}", thurn_core::send::block_on(actions::run_folder(&cfg, &paths, &account, &op))?);
            Ok(())
        }
        Some("check") => {
            // Run filters before computing checks that depend on their verdicts.
            let cfg = Config::load(&paths.config_file)?;
            let store = Store::open(&paths)?;
            let filters = thurn_core::filters::Filters::detect(&cfg, &paths);
            if let Some(notice) = filters.startup_notice(&cfg) { eprintln!("{notice}"); }
            use thurn_core::filters::ScanScope;
            let rescan = args.get(1).is_some_and(|a| a == "--rescan");
            let count = cfg.filters.batch_size();
            let scope = if rescan || args.get(1).is_some_and(|a| a == "--message") {
                anyhow::ensure!(args.len() == 3, "Usage: thurn-cli check [--message | --rescan] MESSAGE-ID");
                anyhow::ensure!(cfg.filters.virus != thurn_core::config::ClamMode::Off, "ClamAV scanning is disabled");
                let (id, _) = store.find_message_id(&args[2])?.context("message not found")?;
                ScanScope::Message { id, file: None, count }
            } else {
                anyhow::ensure!(args.len() == 1, "Usage: thurn-cli check [--message | --rescan] MESSAGE-ID");
                ScanScope::Pending(count)
            };
            let mut filtered = if filters.has_scanner() || args.len() > 1 {
                let mut selected = None;
                let stats = filters.scan(&store, scope, rescan, &Default::default(), |s| {
                    if rescan && selected.is_none() {
                        selected = Some(s.blocked);
                    }
                })?;
                anyhow::ensure!(stats.failed == 0, "ClamAV could not finish scanning {} message(s)", stats.failed);
                if rescan {
                    anyhow::ensure!(selected == Some(0), "ClamAV detected a threat in the selected message");
                    println!("Attachments rescanned. ClamAV found no threats in the selected message.");
                    return Ok(());
                }
                stats.scanned
            } else { 0 };
            loop {
                let n = thurn_core::filters::pass(&store, &filters, 200)?;
                filtered += n;
                if n < 200 {
                    break;
                }
            }
            let history = thurn_core::checks::History::from_contacts(&thurn_core::contacts::load(&store, &cfg)?);
            let mut checked = 0;
            loop {
                let n = thurn_core::checks::backfill(&store, &cfg, &history, 500)?;
                checked += n;
                if n < 500 {
                    break;
                }
            }
            println!("filtered {filtered}, checked {checked} messages{}", if filters.any() { "" } else { " (no active filters)" });
            Ok(())
        }
        Some("key") if matches!(args.get(1).map(String::as_str), Some("list" | "import" | "export" | "delete")) => {
            use thurn_core::crypto::{self, Protocol};
            let p = if args.iter().any(|a| a == "--smime") { Protocol::Smime } else { Protocol::Pgp };
            let rest: Vec<&String> = args.iter().skip(2).filter(|a| *a != "--smime").collect();
            match args[1].as_str() {
                "list" => {
                    for k in crypto::list_keys(p)? {
                        let state = if k.revoked { " revoked" } else if k.expired { " expired" } else if k.disabled { " disabled" } else { "" };
                        println!("{} {}  {}{state}  ({})", if k.secret { "sec" } else { "pub" }, k.fingerprint, k.uids.first().cloned().unwrap_or_default(), k.validity);
                    }
                }
                "import" => {
                    for f in rest {
                        let (new, same) = crypto::import_keys(p, &std::fs::read(f)?)?;
                        println!("{f}: {new} new, {same} unchanged");
                    }
                }
                "export" => {
                    let Some(fpr) = rest.first() else { bail!("{USAGE}") };
                    std::io::Write::write_all(&mut std::io::stdout(), &crypto::export_key(p, fpr)?)?;
                }
                _ => {
                    let Some(fpr) = rest.first() else { bail!("{USAGE}") };
                    crypto::delete_key(p, fpr)?;
                    println!("deleted {fpr}");
                }
            }
            Ok(())
        }
        Some("key") => {
            let cfg = Config::load(&paths.config_file)?;
            let items: Vec<String> = args.iter().skip(2).cloned().collect();
            if args.get(1).map(String::as_str) != Some("fetch") || items.is_empty() {
                bail!("{USAGE}");
            }
            eprintln!("asking WKD (each address's mail domain) and {}", cfg.keyserver());
            let mut failed = false;
            for (who, res) in thurn_core::crypto::fetch_keys(&items, cfg.keyserver()) {
                match res {
                    Ok(fprs) => println!("{who}: imported {}", fprs.join(", ")),
                    Err(e) => {
                        failed = true;
                        println!("{who}: {e:#}");
                    }
                }
            }
            if failed {
                std::process::exit(1);
            }
            Ok(())
        }
        Some("show") => {
            let opts = accounts_ui::parse_args(&args[1..], &[], &["text", "html", "page", "record", "local-id"], 1)?;
            anyhow::ensure!(["text", "html", "page", "record"].iter().filter(|k| opts.has(k)).count() <= 1, "choose one output format");
            let key = opts.positional.first().context("show needs a message identifier")?;
            show(&paths, key, &opts)
        }
        Some("complete") => {
            let cfg = Config::load(&paths.config_file)?;
            let msgid = match args.get(1) {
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
        Some("attachments") => {
            use thurn_core::attachments;
            let Some(msgid) = args.get(1) else { bail!("{USAGE}") };
            let store = Store::open(&paths)?;
            let (id, account) = store.find_message_id(msgid)?.ok_or_else(|| anyhow::anyhow!("no message with Message-ID {msgid}"))?;
            let pos = |flag: &str| args.iter().position(|a| a == flag);
            // Download deferred parts before saving or opening attachments.
            if (pos("--save").is_some() || pos("--open").is_some()) && (store.is_partial(id)? || store.load_body(id)?.is_none()) {
                let cfg = Config::load(&paths.config_file)?;
                complete_message(&cfg, &paths, &store, &account, id)?;
            }
            let raw = store.load_body(id)?.ok_or_else(|| anyhow::anyhow!("message not downloaded yet"))?;
            if let Some(i) = pos("--save").or_else(|| pos("--open")) {
                use std::io::{IsTerminal, Write};
                use thurn_core::filters::{AttachmentAccess, UNSCANNED_WARNING, attachment_access};
                let saving = args[i] == "--save";
                let n: usize = args.get(i + 1).context("Choose an attachment number")?.parse()?;
                let a = n.checked_sub(1).and_then(|pos| attachments::list(&raw).into_iter().nth(pos)).context("No such attachment")?;
                anyhow::ensure!(saving || !attachments::save_only(&a.name, &a.content_type), "{}", attachments::SAVE_ONLY);
                let cfg = Config::load(&paths.config_file)?;
                if attachment_access(&cfg, &paths, &store, &raw)? == AttachmentAccess::ConfirmUnscanned {
                    anyhow::ensure!(std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
                        "{UNSCANNED_WARNING} Confirmation requires an interactive terminal.");
                    let action = if saving { "Save" } else { "Open" };
                    eprintln!("{UNSCANNED_WARNING} {action} {} anyway? Type yes to continue.", a.name);
                    std::io::stderr().flush()?;
                    let mut answer = String::new();
                    std::io::stdin().read_line(&mut answer)?;
                    anyhow::ensure!(answer.trim().eq_ignore_ascii_case("yes"), "Cancelled");
                    // Recheck for a verdict that arrived while the question was open.
                    let _access = attachment_access(&Config::load(&paths.config_file)?, &paths, &store, &raw)?;
                }
                if saving {
                    let dir = args.get(i + 2).filter(|d| !d.starts_with("--")).map(std::path::PathBuf::from).unwrap_or_else(attachments::download_dir);
                    println!("saved {}", attachments::save(&raw, a.index, &dir)?.display());
                } else {
                    println!("opened {}", attachments::open(&raw, a.index, &paths.tmp())?.display());
                }
            } else {
                for (n, a) in attachments::list(&raw).iter().enumerate() {
                    let note = if a.on_server { "  (on the server)" } else { "" };
                    let restriction = if attachments::save_only(&a.name, &a.content_type) { "  (save only)" } else { "" };
                    println!("{:>3}  {:<40} {:<30} {} KB{note}{restriction}", n + 1, a.name, a.content_type, a.size.div_ceil(1024));
                }
            }
            Ok(())
        }
        Some("account") if args.get(1).map(String::as_str) == Some("keyring") => {
            anyhow::ensure!(thurn_core::secrets::available(), "Unlock the system keyring or create a vault with thurn-cli account vault");
            let moved = thurn_core::accounts::move_passwords_to_keyring(&paths.config_file)?;
            if moved.is_empty() {
                println!("No plaintext credentials in {}.", paths.config_file.display());
            }
            for m in moved {
                println!("Stored securely: {m}");
            }
            Ok(())
        }
        Some("account") => {
            let cfg = Config::load_for_setup(&paths.config_file)?;
            accounts_ui::cli(Some(&cfg), &paths, &args[1..])
        }
        Some("export") => {
            let Some(file) = args.get(1) else { bail!("{USAGE}") };
            let n = thurn_core::accounts::export(&paths, std::path::Path::new(file), &accounts_ui::passphrase(true)?)?;
            println!("Exported the settings and {n} password(s) and sign-in(s) to {file} (encrypted).");
            Ok(())
        }
        Some("import") => {
            let Some(file) = args.get(1) else { bail!("{USAGE}") };
            let force = args.iter().any(|a| a == "--force");
            let (cfg, warnings) = thurn_core::accounts::import(&paths, std::path::Path::new(file), &accounts_ui::passphrase(false)?, force)?;
            for w in warnings {
                eprintln!("warning: {w}");
            }
            println!("Imported {} account(s) into {}.", cfg.accounts.len(), paths.config_file.display());
            Ok(())
        }
        Some("auth") => {
            let options = accounts_ui::parse_args(&args[1..], &[], &["paste"], 1)?;
            let name = options.positional.first().context("thurn-cli auth ACCOUNT [--paste]")?;
            let paste = options.has("paste");
            let cfg = Config::load(&paths.config_file)?;
            oauth::authorize(cfg.account(cfg.account_key(name)?)?, &paths, paste)
        }
        Some("doctor") => {
            let cfg = Config::load(&paths.config_file)?;
            let mut bad = 0;
            for step in thurn_core::accounts::doctor_plan(&cfg) {
                let c = thurn_core::send::block_on(step.run(&paths));
                let (mark, text) = match &c.result {
                    Ok(t) => ("ok  ", t.clone()),
                    Err(e) => {
                        bad += 1;
                        ("FAIL", e.clone())
                    }
                };
                println!("{mark} {:<14} {} ({} ms): {text}", cfg.account_label(&c.account), c.what, c.millis);
            }
            if bad > 0 {
                std::process::exit(1);
            }
            Ok(())
        }
        Some("rules") => {
            let cfg = Config::load(&paths.config_file)?;
            let options = accounts_ui::parse_args(args.get(2..).unwrap_or_default(), &["account"], &[], 1)?;
            let account = options.get("account").map(|n| cfg.account_key(&n)).transpose()?;
            let accts: Vec<_> = cfg.accounts.iter().filter(|a| account.is_none_or(|n| a.name == n)).collect();
            match args.get(1).map(String::as_str) {
                None => {
                    for r in &cfg.rules {
                        println!("{}{}: {} → {}{}", r.name, if r.enabled() { "" } else { " (off)" }, r.when, r.actions(), r.account.as_ref().map(|a| format!(" [{}]", cfg.account_label(a))).unwrap_or_default());
                    }
                    Ok(())
                }
                Some("try") => {
                    let q = options.positional.first().ok_or_else(|| anyhow::anyhow!("{USAGE}"))?;
                    let store = thurn_core::store::Store::open(&paths)?;
                    for a in accts {
                        println!("{}: {} in the inbox", a.label(), thurn_core::rules::try_rule(&store, &a.name, q)?);
                    }
                    Ok(())
                }
                Some("run") => {
                    let only = options.positional.first().map(String::as_str);
                    for a in accts {
                        for line in thurn_core::send::block_on(thurn_core::rules::run_now(&cfg, a, &paths, only))? {
                            println!("{}: {line}", a.label());
                        }
                    }
                    Ok(())
                }
                _ => bail!("{USAGE}"),
            }
        }
        Some("invites") => {
            if let Ok(dir) = std::fs::read_dir(paths.invites()) {
                for e in dir.flatten() {
                    println!("{}", e.path().display());
                }
            }
            Ok(())
        }
        Some("paths") => {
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
        Some("help" | "--help" | "-h") => {
            std::println!("{USAGE}");
            Ok(())
        }
        Some(cmd) => bail!("unknown command {cmd:?}\n{USAGE}"),
    }
}

fn sync(cfg: Config, paths: Paths, once: bool) -> Result<()> {
    let (tx, rx) = mpsc::channel();
    let _engine = Engine::start(&cfg, &paths, tx, once)?;
    #[cfg(unix)]
    thurn_core::store::privacy::upgrade_in_background(&paths);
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
    let store = Store::open(paths)?;
    let cfg = Config::load_for_setup(&paths.config_file)?;
    let resolved = cfg.resolve_search(query);
    let query = resolved.as_str();
    let folders = store.configured_folders(&cfg)?;
    let scope: Vec<_> = folders.iter().map(|f| f.id).collect();
    let mut rows = store.search(query, Some(&scope), 200)?;
    if server {
        let words = thurn_core::search::parse(query)?.text;
        let mut ids = vec![];
        for acct in cfg.mail_accounts() {
            match thurn_core::send::block_on(thurn_core::search::server(acct, paths, &words)) {
                Ok(found) => ids.extend(found),
                Err(e) => eprintln!("{}: server search failed: {e:#}", acct.label()),
            }
        }
        let known: std::collections::HashSet<i64> = rows.iter().map(|r| r.id).collect();
        let extra: Vec<i64> = ids.into_iter().filter(|i| !known.contains(i)).collect();
        if !extra.is_empty() {
            rows.extend(store.search_in(query, Some(&scope), Some(&extra), 200)?);
            rows.sort_by(|a, b| b.date.cmp(&a.date));
        }
    }
    let names: std::collections::HashMap<i64, String> =
        folders.into_iter().map(|f| (f.id, format!("{}/{}", cfg.account_label(&f.account), f.name))).collect();
    for r in rows {
        println!(
            "{}{}  {:<24.24}  {:<60.60}  {}",
            if ids { format!("{}  ", r.id) } else { String::new() },
            tui::fmt_date(r.date),
            r.sender,
            r.display_subject(),
            names.get(&r.folder_id).map(String::as_str).unwrap_or("")
        );
    }
    Ok(())
}

fn compose_cli(cfg: &Config, paths: &Paths, cmd: &str, opts: &accounts_ui::Args) -> Result<()> {
    use thurn_core::compose::{Draft, ReplyKind};
    use thurn_core::send;
    let mut store = Store::open(paths)?;
    let Some(account) = cfg.mail_accounts().next() else {
        println!("Add a mail account to compose a message.");
        return Ok(());
    };
    let all = opts.has("all");
    let arg = opts.positional.first().map(String::as_str);
    let draft = match cmd {
        "compose" => Draft::new(cfg, arg.map(|n| cfg.account_key(n)).transpose()?.unwrap_or(&account.name))?,
        _ => {
            let Some(msgid) = arg else { bail!("{USAGE}") };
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
            } else if cmd == "forward" {
                Draft::forward(cfg, &account, &raw)?
            } else if cmd == "edit" {
                let is_draft = role.as_deref() == Some("drafts");
                if is_draft {
                    let uncertain = store.row(id)?.and_then(|r| r.draft_schedule) == Some(thurn_core::compose::DraftSchedule::Uncertain);
                    if uncertain && !compose_ui::ask("Delivery is uncertain. After checking Sent and the outgoing server, release this draft for editing? [y/N] ").eq_ignore_ascii_case("y") {
                        return Ok(());
                    }
                    let draft = store.open_draft(cfg, paths, &account, id, &raw, uncertain)?;
                    if thurn_core::compose::draft_schedule(&raw).is_some() {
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
    thurn_core::send::block_on(thurn_core::actions::complete(cfg.account(account)?, paths, id))
}

fn local_record(store: &Store, value: &str) -> Result<(i64, String)> {
    let id = value.parse::<i64>().context("expected a numeric local record ID")?;
    Ok((id, store.account_of(id)?.with_context(|| format!("no local message {id}"))?))
}

fn show(paths: &Paths, msgid: &str, opts: &accounts_ui::Args) -> Result<()> {
    use thurn_core::crypto::{self, Tone};
    let store = Store::open(paths)?;
    let (id, account) = if opts.has("local-id") {
        local_record(&store, msgid)?
    } else {
        store.find_message_id(msgid)?.with_context(|| format!("no message with Message-ID {msgid}"))?
    };
    if opts.has("record") {
        use thurn_core::store::{ANSWERED, DELETED, DRAFT, FLAGGED, SEEN};
        let r = store.row(id)?.context("message is no longer in the index")?;
        let folder = store.folders()?.into_iter().find(|f| f.id == r.folder_id).context("message folder is no longer in the index")?;
        println!("Local ID: {id}");
        let cfg = Config::load_for_setup(&paths.config_file)?;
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
        let cfg = Config::load(&paths.config_file)?;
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
        terminal::export(&thurn_render::browser::sanitize(&html, &thurn_core::store::parse_header(0, &raw, None, 0, 0).subject, &thurn_render::inline_parts(&raw)));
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
        let cfg = Config::load_for_setup(&paths.config_file)?;
        let history = thurn_core::checks::History::from_contacts(&thurn_core::contacts::load(&store, &cfg)?);
        for f in thurn_core::checks::get(&store, &cfg, &history, id, &raw)?.findings {
            let mark = match f.level {
                0 => "[ok]  ",
                1 | 2 => "[!]   ",
                _ => "[BAD] ",
            };
            println!("{mark}{}", f.text);
        }
    }
    let shown = opened.display.as_deref().unwrap_or(&raw);
    let mime = thurn_core::attachments::PreviewMime::for_index(shown);
    let msg = mail_parser::MessageParser::default().parse(mime.raw()).ok_or_else(|| anyhow::anyhow!("cannot parse message"))?;
    let list = |a: Option<&mail_parser::Address>| a.map(|a| a.iter().filter_map(|x| x.address()).collect::<Vec<_>>().join(", ")).unwrap_or_default();
    println!("From:    {}", list(msg.from()));
    println!("To:      {}", list(msg.to()));
    for (label, value) in [("Cc", list(msg.cc())), ("Bcc", list(msg.bcc())), ("Reply-To", list(msg.reply_to()))] {
        if !value.is_empty() { println!("{label}: {value}"); }
    }
    if let Some(date) = msg.date() { println!("Date: {}", date.to_rfc822()); }
    if let Some(mid) = msg.message_id() { println!("Message-ID: {mid}"); }
    println!("Subject: {}", msg.subject().unwrap_or(""));
    println!();
    let s = thurn_render::render_bodies(&thurn_render::parsed_bodies(&msg), 100, choice);
    if let Some(why) = s.auto_reason {
        println!("[{why}: showing the HTML version; --text for the text]");
        println!();
    }
    let body = s.rendered;
    std::println!("{}", thurn_core::terminal_text(&body.plain_text(), true));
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

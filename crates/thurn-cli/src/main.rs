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

pub(crate) const USAGE: &str = r##"Usage: thurn-cli [COMMAND]
Use --option=--value when a value begins with --.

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
  thurn-cli attachments MESSAGE-ID [--save N [DIR] | --open N]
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
    --name ACCOUNT_LABEL  --display-name SENDER_NAME  --user USER  --provider microsoft|google|fastmail|icloud|other
    iCloud uses an Apple app-specific password. Add --contacts and/or --calendars to sync them.
    --no-mail skips mail. Use --contacts, --calendars or --tasks to choose services.
    --dav-user APPLE_ACCOUNT overrides the iCloud Mail address for those services.
    --incoming imap|jmap|graph  --jmap-url HTTPS_BASE_URL  --auth password|token|oauth
    --carddav-url BASE_URL  --caldav-url BASE_URL | --jmap-calendars (experimental)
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
  thurn-cli export FILE [--include-storage-keys]  Encrypt settings and sign-ins, optionally including storage secret keys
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
  thurn-cli calendar browse ACCOUNT [--email EMAIL]   List available calendars or find a JMAP share
  thurn-cli calendar pause NAME | resume NAME         Change sync on this device only
  thurn-cli calendar join ACCOUNT NAME_OR_ID [--email EMAIL]
  thurn-cli calendar leave ACCOUNT NAME --confirm    Unsubscribe on all devices, keep access
  thurn-cli calendar sharing ACCOUNT NAME   List calendar sharing permissions
  thurn-cli calendar show TITLE|UID|URL [--calendar NAME]   Print the cached event or task as iCalendar
  thurn-cli calendar agenda [DATE] [DAYS] [--tz ZONE]  Default: seven days starting today
  thurn-cli calendar subscribe NAME URL [--color #rrggbb] [--refresh 1d]
    Subscribe to a read-only webcal:// or https:// feed.
  thurn-cli calendar unsubscribe NAME
  thurn-cli calendar new-local NAME [--color C] [--mixed]   Create a calendar on this computer
  thurn-cli calendar homes ACCOUNT | new-calendar ACCOUNT NAME [--color C] [--home ID]
  thurn-cli calendar new-task-list [ACCOUNT] NAME [--color C] [--home ID]
  thurn-cli calendar rename-calendar NAME NEW_NAME | delete-calendar NAME [--remove-contents]
  thurn-cli calendar default-calendar NAME | default-task-list NAME | provider-default NAME
  thurn-cli calendar import FILE.ics [--calendar NAME] | export NAME [FILE.ics]
  thurn-cli calendar task-edit TITLE [--title NEW] | task-delete TITLE [--calendar LIST]
  thurn-cli calendar task-hierarchy LIST --enable|--disable  (Microsoft To Do)
  thurn-cli calendar task-move TITLE --to LIST [--calendar LIST] [--offline]
  thurn-cli calendar task-queue [--show ID | --discard ID | --history | --undo ID]
    Add --offline to queue a remote task change for the next sync.
    Microsoft To Do supports --repeat daily|weekly|monthly|yearly|none for the entire series.
    task-add and task-edit accept --notes TEXT --priority 0..9 --parent TITLE --order N
    --categories A,B --reminder RFC3339 --start DATE --due DATE --planned DATE. Use - to clear a date or parent.
  thurn-cli calendar tasks [--all] [--ids] [--calendar LIST] | task-add TITLE [--due DATE] [--calendar LIST] | task-done TITLE [--calendar LIST] [--undo]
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

#[derive(Debug)]
struct UsageError(String);

impl std::fmt::Display for UsageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.0) }
}
impl std::error::Error for UsageError {}

fn usage(cmd: &str) -> anyhow::Error {
    let mut include = false;
    let lines: Vec<_> = USAGE.lines().filter(|line| {
        if !line.starts_with("    ") {
            include = line.strip_prefix("  thurn-cli ").and_then(|s| s.split_whitespace().next()) == Some(cmd);
        }
        include
    }).collect();
    UsageError(if lines.is_empty() { format!("See thurn-cli help for {cmd}") } else { lines.join("\n") }).into()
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
                    if reason.0 != help && help.starts_with("  thurn-cli ") { std::eprintln!("{help}"); }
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
        log::info!("thurn-cli {} started: {}", thurn_app::build::describe(), cmd.unwrap_or("tui"));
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
            Some(command) => println!("{}", usage(command)),
            None => std::println!("{USAGE}"),
        }
        return Ok(());
    }
    if no_profile(cmd) || matches!(cmd, Some("invites" | "doctor")) {
        accounts_ui::parse_args(&args[1..], &[], &[], 0)?;
    }
    if version {
        for line in thurn_app::build::version("thurn-cli").lines() { println!("{line}"); }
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
        Some("export") => {
            let opts = accounts_ui::parse_args(&args[1..], &[], &["include-storage-keys"], 1)?;
            let file = opts.arg(0, "file")?;
            let paths = profile.open()?;
            let n = thurn_app::accounts::export_with_storage(&paths, std::path::Path::new(file), &accounts_ui::passphrase(true)?, opts.has("include-storage-keys"))?;
            println!("Exported the settings and {n} credential(s) to {file} (encrypted).");
            Ok(())
        }
        Some("import") => {
            let opts = accounts_ui::parse_args(&args[1..], &[], &["force"], 1)?;
            let file = opts.arg(0, "file")?;
            let force = opts.has("force");
            let paths = profile.open()?;
            let backup = thurn_app::accounts::prepare_import(std::path::Path::new(file), &accounts_ui::passphrase(false)?)?;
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
    for c in ["version", "--version", "-V", "paths", "help", "--help", "-h"] {
        assert!(no_profile(Some(c)));
    }
    for c in [None, Some("db"), Some("sync")] { assert!(!no_profile(c)); }
}

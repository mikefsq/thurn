//! Mail operations that can also run outside the terminal UI.
use super::{complete_message, local_record, usage};
use crate::{accounts_ui, terminal::{eprintln, println}};
use anyhow::{Context, Result, bail};
use thurn_core::{config::Config, store::Store};

pub(super) fn tag(profile: crate::Profile, args: &[String]) -> Result<()> {
    let opts = accounts_ui::parse_args(args, &[], &["local-id"], usize::MAX)?;
    let [msgid, changes @ ..] = opts.positional.as_slice() else { return Err(usage("tag")) };
    if changes.is_empty() { return Err(usage("tag")); }
    let (cfg, ref paths) = profile.configured()?;
    let store = Store::open(paths)?;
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

pub(super) fn folder(profile: crate::Profile, args: &[String]) -> Result<()> {
    if args.first().is_some_and(|cmd| cmd == "list") {
        let opts = accounts_ui::parse_args(&args[1..], &[], &[], 1)?;
        let paths = &profile.existing()?;
        let cfg = Config::existing(&paths.config_file)?;
        let account = opts.positional.first().map(|n| cfg.account_key(n)).transpose()?;
        for f in Store::open(paths)?.configured_folders(&cfg)?.into_iter().filter(|f| account.is_none_or(|a| a == f.account)) {
            println!("{}/{}  {} unread / {} total", cfg.account_label(&f.account), f.name, f.unread, f.total);
        }
        Ok(())
    } else {
        use thurn_core::actions::{self, FolderOp};
        let cmd = args.first().ok_or_else(|| usage("folder"))?.as_str();
        let n = match cmd {
            "subscriptions" => 1,
            "rename" => 3,
            "new" | "delete" | "read" | "empty" | "subscribe" | "unsubscribe" | "subscribed-only" => 2,
            _ => return Err(usage("folder")),
        };
        let opts = accounts_ui::parse_args(&args[1..], if cmd == "new" { &["in"] } else { &[] }, &[], n)?;
        if opts.positional.len() != n { return Err(usage("folder")); }
        let (name, rest) = opts.positional.split_first().unwrap();
        let (cfg, ref paths) = profile.configured()?;
        let account = cfg.account_key(name)?.to_owned();
        let local = cfg.local.iter().any(|l| l.name == account);
        let op = match (cmd, rest) {
            ("new", [name]) => FolderOp::Create { name: name.clone(), parent: opts.get("in") },
            ("rename", [folder, name]) => FolderOp::Rename { folder: folder.clone(), name: name.clone() },
            ("delete", [folder]) => FolderOp::Delete { folder: folder.clone() },
            ("empty", [folder]) => {
                let store = Store::open(paths)?;
                let special = store.folders()?.into_iter().find(|f| f.account == account && &f.name == folder).and_then(|f| f.special);
                if !matches!(special.as_deref(), Some("trash" | "junk")) {
                    bail!("only Trash and Spam folders can be emptied");
                }
                FolderOp::Empty { folder: folder.clone() }
            }
            ("subscriptions", []) | ("subscribe" | "unsubscribe", [_]) => {
                anyhow::ensure!(!local, "Local Maildirs do not use server folder subscriptions");
                let acct = cfg.account(&account)?;
                let all = thurn_core::send::block_on(actions::server_folders(acct, paths))?;
                let Some(name) = rest.first() else {
                    for f in &all {
                        println!("[{}] {}{}", if f.subscribed { "x" } else { " " }, f.name, if f.selectable { "" } else { "  (holds folders only)" });
                    }
                    return Ok(());
                };
                let f = all.into_iter().find(|f| &f.name == name).ok_or_else(|| anyhow::anyhow!("no folder {name} on the server"))?;
                thurn_core::send::block_on(actions::set_subscriptions(acct, paths, &[(f, cmd == "subscribe")]))?;
                println!("{cmd}d {name} (the folder list follows at the next sync)");
                return Ok(());
            }
            ("subscribed-only", [mode]) => {
                anyhow::ensure!(!local, "Local Maildirs do not use server folder subscriptions");
                let acct = cfg.account(&account)?;
                anyhow::ensure!(matches!(mode.as_str(), "on" | "off"), "expected on or off");
                let on = mode == "on";
                actions::set_subscribed_only(&Store::open(paths)?, &acct.name, on)?;
                println!("{}: {}", acct.label(), if on { "only subscribed folders" } else { "all folders" });
                return Ok(());
            }
            ("read", [folder]) => {
                let store = Store::open(paths)?;
                if !local { cfg.account(&account)?; }
                let n = actions::mark_folder_read(&store, paths, &cfg, &account, folder)?;
                let sync = if local { "" } else { " (sent to the server at the next sync)" };
                println!("{n} marked read{sync}");
                return Ok(());
            }
            _ => return Err(usage("folder")),
        };
        println!("{}", thurn_core::send::block_on(actions::run_folder(&cfg, paths, &account, &op))?);
        Ok(())
    }
}

pub(super) fn check(profile: crate::Profile, args: &[String]) -> Result<()> {
    let opts = accounts_ui::parse_args(args, &["message", "rescan"], &[], 0)?;
    if opts.flags.len() > 1 { return Err(usage("check")); }
    // Run filters before computing checks that depend on their verdicts.
    let (cfg, ref paths) = profile.configured()?;
    let store = Store::open(paths)?;
    let filters = thurn_core::filters::Filters::detect(&cfg, paths);
    if let Some(notice) = filters.startup_notice(&cfg) { eprintln!("{notice}"); }
    use thurn_core::filters::ScanScope;
    let rescan = opts.flags.contains_key("rescan");
    let count = cfg.filters.batch_size();
    let scope = if let Some(id) = opts.flags.values().next() {
        anyhow::ensure!(cfg.filters.virus != thurn_core::config::ClamMode::Off, "ClamAV scanning is disabled");
        let (id, _) = store.find_message_id(id)?.context("message not found")?;
        ScanScope::Message { id, file: None, count }
    } else {
        ScanScope::Pending(count)
    };
    let mut filtered = if filters.has_scanner() || !opts.flags.is_empty() {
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

pub(super) fn key(profile: crate::Profile, args: &[String]) -> Result<()> {
    use thurn_core::crypto::{self, Protocol};
    let (verb, tail) = args.split_first().ok_or_else(|| usage("key"))?;
    let opts = accounts_ui::parse_args(tail, &[], &["smime"], usize::MAX)?;
    let p = if opts.has("smime") { Protocol::Smime } else { Protocol::Pgp };
    match (verb.as_str(), opts.positional.as_slice()) {
        ("list", []) => {
            for k in crypto::list_keys(p)? {
                let state = if k.revoked { " revoked" } else if k.expired { " expired" } else if k.disabled { " disabled" } else { "" };
                println!("{} {}  {}{state}  ({})", if k.secret { "sec" } else { "pub" }, k.fingerprint, k.uids.first().cloned().unwrap_or_default(), k.validity);
            }
        }
        ("import", rest) if !rest.is_empty() => {
            for f in rest {
                let (new, same) = crypto::import_keys(p, &std::fs::read(f)?)?;
                println!("{f}: {new} new, {same} unchanged");
            }
        }
        ("export", [fpr]) => std::io::Write::write_all(&mut std::io::stdout(), &crypto::export_key(p, fpr)?)?,
        ("delete", [fpr]) => {
            crypto::delete_key(p, fpr)?;
            println!("deleted {fpr}");
        }
        ("fetch", items) if !items.is_empty() && !opts.has("smime") => {
            let (cfg, _) = profile.configured()?;
            eprintln!("asking WKD (each address's mail domain) and {}", cfg.keyserver());
            let mut failed = false;
            for (who, res) in thurn_core::crypto::fetch_keys(items, cfg.keyserver()) {
                match res {
                    Ok(fprs) => println!("{who}: imported {}", fprs.join(", ")),
                    Err(e) => {
                        failed = true;
                        println!("{who}: {e:#}");
                    }
                }
            }
            anyhow::ensure!(!failed, "some keys could not be fetched");
        }
        _ => return Err(usage("key")),
    }
    Ok(())
}

pub(super) fn attachments(profile: crate::Profile, args: &[String]) -> Result<()> {
    use thurn_core::attachments;
    let opts = accounts_ui::parse_args(args, &["save", "open"], &[], 2)?;
    let msgid = opts.arg(0, "message ID")?;
    let saving = opts.flags.contains_key("save");
    if opts.flags.len() > 1 || (!saving && opts.positional.len() > 1) { return Err(usage("attachments")); }
    let number = opts.flags.values().next().map(|s| s.parse::<usize>()).transpose().map_err(|_| usage("attachments"))?;
    let paths = &profile.existing()?;
    let store = Store::open(paths)?;
    let (id, account) = store.find_message_id(msgid)?.ok_or_else(|| anyhow::anyhow!("no message with Message-ID {msgid}"))?;
    if number.is_some() && (store.is_partial(id)? || store.load_body(id)?.is_none()) {
        let cfg = Config::load(&paths.config_file)?;
        complete_message(&cfg, paths, &store, &account, id)?;
    }
    let raw = store.load_body(id)?.ok_or_else(|| anyhow::anyhow!("message not downloaded yet"))?;
    if let Some(n) = number {
        use std::io::{IsTerminal, Write};
        use thurn_core::filters::{AttachmentAccess, UNSCANNED_WARNING, attachment_access};
        let a = n.checked_sub(1).and_then(|pos| attachments::list(&raw).into_iter().nth(pos)).context("No such attachment")?;
        anyhow::ensure!(saving || !attachments::save_only(&a.name, &a.content_type), "{}", attachments::SAVE_ONLY);
        let cfg = Config::load(&paths.config_file)?;
        if attachment_access(&cfg, paths, &store, &raw)? == AttachmentAccess::ConfirmUnscanned {
            anyhow::ensure!(std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
                "{UNSCANNED_WARNING} Confirmation requires an interactive terminal.");
            let action = if saving { "Save" } else { "Open" };
            eprintln!("{UNSCANNED_WARNING} {action} {} anyway? Type yes to continue.", a.name);
            std::io::stderr().flush()?;
            let mut answer = String::new();
            std::io::stdin().read_line(&mut answer)?;
            anyhow::ensure!(answer.trim().eq_ignore_ascii_case("yes"), "Cancelled");
            // Recheck for a verdict that arrived while the question was open.
            let _access = attachment_access(&Config::load(&paths.config_file)?, paths, &store, &raw)?;
        }
        if saving {
            let dir = opts.positional.get(1).map(std::path::PathBuf::from).unwrap_or_else(attachments::download_dir);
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

pub(super) fn rules(profile: crate::Profile, args: &[String]) -> Result<()> {
    let options = accounts_ui::parse_args(args, &["account"], &[], 2)?;
    let cmd = options.positional.first().map(String::as_str);
    if !matches!((cmd, options.positional.len()), (None, 0) | (Some("try"), 2) | (Some("run"), _)) {
        return Err(usage("rules"));
    }
    let (cfg, ref paths) = profile.configured()?;
    let account = options.get("account").map(|n| cfg.account_key(&n)).transpose()?;
    let accts: Vec<_> = cfg.accounts.iter().filter(|a| account.is_none_or(|n| a.name == n)).collect();
    match cmd {
        None if account.is_none() => {
            for r in &cfg.rules {
                println!("{}{}: {} → {}{}", r.name, if r.enabled() { "" } else { " (off)" }, r.when, r.actions(), r.account.as_ref().map(|a| format!(" [{}]", cfg.account_label(a))).unwrap_or_default());
            }
            Ok(())
        }
        Some("try") => {
            let q = options.arg(1, "query")?;
            let store = thurn_core::store::Store::open(paths)?;
            for a in accts {
                println!("{}: {} in the inbox", a.label(), thurn_core::rules::try_rule(&store, &a.name, q)?);
            }
            Ok(())
        }
        Some("run") => {
            let only = options.positional.get(1).map(String::as_str);
            for a in accts {
                for line in thurn_core::send::block_on(thurn_core::rules::run_now(&cfg, a, paths, only))? {
                    println!("{}: {line}", a.label());
                }
            }
            Ok(())
        }
        _ => Err(usage("rules")),
    }
}

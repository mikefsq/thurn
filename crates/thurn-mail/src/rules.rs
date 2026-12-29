//! Apply configured inbox rules in order after each sync. Rules mark messages as read,
//! set flags or tags, move messages, or send them to Trash. Existing mail is processed
//! only by `run_now`. Content and attachment searches fetch the complete message first.
//! Rules never send mail.

use crate::Paths;
use crate::actions::Target;
use crate::config::{Account, Config, Rule, Window};
use crate::store::{FLAGGED, SEEN, Store};
use crate::sync::Remote;
use anyhow::{Context, Result};

/// Highest inbox row considered. Deferred messages run again on next sync. `Store::reset_folder`
/// clears both.
const MARK: &str = "rules_mark";
const DEFERRED: &str = "rules_deferred";
/// Oldest arrival time a bounded header window could show. Wider window later adds mail from
/// before it. That mail is existing mail, not new.
const SINCE: &str = "rules_since";

/// Apply rules to newly arrived inbox messages after sync. Log failures so one rule error cannot
/// abort sync.
pub(crate) async fn apply_new<R: Remote>(remote: &mut R, store: &mut Store, paths: &Paths, account: &str) {
    if let Err(e) = process_inbox(remote, store, paths, account).await {
        log::warn!(account; "rules: {e:#}");
    }
}

async fn process_inbox<R: Remote>(remote: &mut R, store: &mut Store, paths: &Paths, account: &str) -> Result<()> {
    let mark = store.state(account, MARK)?.map(|m| m.parse::<i64>()).transpose()?;
    let new = store.inbox_ids_after(account, mark.unwrap_or(0))?;
    let last = new.last().copied().or(mark).unwrap_or(0);
    if mark.is_none() {
        // Only a new account or a reset inbox should skip its existing mail.
        let since = window_start(&Config::load(&paths.config_file)?, account, None);
        return store.transaction(|s| {
            s.set_state(account, SINCE, since.map(|t| t.to_string()).as_deref())?;
            s.set_state(account, MARK, Some(&last.to_string()))
        });
    }
    let pending = store.state(account, DEFERRED)?;
    if pending.is_none() && new.is_empty() { return Ok(()); }
    let mut ids = match pending {
        Some(json) => store.pending_inbox_ids(account, &serde_json::from_str::<Vec<i64>>(&json)?)?,
        None => Vec::new(),
    };
    let since = store.state(account, SINCE)?.map(|t| t.parse::<i64>()).transpose()?;
    let old = match since {
        Some(t) => store.inbox_ids_received_before(account, mark.unwrap_or(0), t)?,
        None => Default::default(),
    };
    ids.extend(new.into_iter().filter(|id| !old.contains(id)));
    let cfg = Config::load(&paths.config_file)?;
    let since = window_start(&cfg, account, since);
    let rules = rules_for(&cfg, account);
    let mut retry = vec![];
    for batch in ids.chunks(128) {
        let outcome = run(remote, store, &cfg, account, &rules, batch.to_vec()).await;
        retry.extend(outcome.deferred);
        for line in outcome.lines {
            log::info!(account, detail = line; "Mail rule result");
        }
    }
    // Commit both together. A failed download must not hold back later mail
    // or cause its successful actions to run again on the next sync.
    let value = (!retry.is_empty()).then(|| serde_json::to_string(&retry)).transpose()?;
    store.transaction(|s| {
        s.set_state(account, DEFERRED, value.as_deref())?;
        s.set_state(account, SINCE, since.map(|t| t.to_string()).as_deref())?;
        s.set_state(account, MARK, Some(&last.to_string()))
    })
}

/// Start of the account's header window, never earlier than `previous`.
fn window_start(cfg: &Config, account: &str, previous: Option<i64>) -> Option<i64> {
    let start = match cfg.account(account).ok()?.sync.headers {
        w @ Window::Days(_) => w.since(),
        Window::All | Window::None => None,
    };
    previous.max(start)
}

/// Server never answered, or refused only for now. Same action can work on next sync.
fn temporary(e: &anyhow::Error) -> bool {
    use async_imap::error::Error as Imap;
    crate::sync::retry::classify(e) != crate::sync::retry::Class::Permanent
        || e.chain().any(|c| {
            matches!(c.downcast_ref(), Some(Imap::ConnectionLost | Imap::Io(_)))
                || c.downcast_ref::<reqwest::Error>().is_some_and(|r| crate::sync::retry::transport(r).1)
                || matches!(c.downcast_ref(), Some(jmap_client::Error::Transport(r)) if crate::sync::retry::transport(r).1)
        })
}

/// The enabled rules for this account's inbox, in order.
pub fn rules_for(cfg: &Config, account: &str) -> Vec<Rule> {
    cfg.rules.iter().filter(|r| r.enabled() && r.account.as_deref().is_none_or(|a| a == account)).cloned().collect()
}

struct Outcome {
    lines: Vec<String>,
    deferred: Vec<i64>,
}

async fn run<R: Remote>(remote: &mut R, store: &mut Store, cfg: &Config, account: &str, rules: &[Rule], mut ids: Vec<i64>) -> Outcome {
    let mut out = vec![];
    let mut deferred = vec![];
    if rules.iter().any(|r| crate::search::needs_body(&r.when)) {
        // Exclude incomplete messages from every rule. In particular, a
        // later move must not bypass an earlier content-dependent stop.
        let mut ready = Vec::with_capacity(ids.len());
        for id in ids {
            match download(remote, store, id).await {
                Ok(true) => ready.push(id),
                Ok(false) => {} // Message was replaced while fetching it.
                Err(e) => {
                    log::warn!(account; "rules: message {id}: {e:#}");
                    out.push(format!("Message {id} skipped: could not download its contents"));
                    deferred.push(id);
                }
            }
        }
        ids = ready;
    }
    let mut attempted = std::collections::HashSet::new();
    for rule in rules {
        let hits = match store.matching(&rule.when, &ids) {
            Ok(h) => h,
            Err(e) => {
                out.push(format!("{}: {e:#}", rule.name));
                // A failed match cannot establish that a stop rule missed.
                // Only retry messages that have not had any actions applied.
                deferred.extend(ids.iter().filter(|id| !attempted.contains(*id)).copied());
                break;
            }
        };
        let mut finished = std::collections::HashSet::new();
        for id in hits {
            attempted.insert(id);
            let subject = store.row(id).ok().flatten().map(|r| r.subject).unwrap_or_default();
            match act(remote, store, cfg, account, rule, id).await {
                Ok(gone) => {
                    out.push(format!("{}: “{subject}”: {}", rule.name, rule.actions()));
                    if gone || rule.stop {
                        finished.insert(id);
                    }
                }
                Err(e) => {
                    // Do not let another rule move this message. Retry is safe:
                    // repeated actions change nothing, next sync drops a message
                    // already moved, an uncertain IMAP copy refuses a second copy.
                    finished.insert(id);
                    if temporary(&e) { deferred.push(id); }
                    out.push(format!("{}: “{subject}”: {e:#}", rule.name));
                }
            }
        }
        if !finished.is_empty() { ids.retain(|id| !finished.contains(id)); }
        if ids.is_empty() { break; }
    }
    Outcome { lines: out, deferred }
}

/// Fetch the complete message when rules need missing content.
pub(crate) async fn download<R: Remote>(remote: &mut R, store: &mut Store, id: i64) -> Result<bool> {
    if store.load_body(id)?.is_some() && !store.is_partial(id)? {
        return Ok(true);
    }
    let t = store.capture(id, R::KIND)?.context("the message is gone")?;
    let raw = remote.fetch_message(&t).await?;
    if !store.store_body_for(&t, &raw, false)? {
        log::debug!("rules: skipped stale download for {id}");
        return Ok(false);
    }
    store.flush()?;
    Ok(true)
}

/// Report whether the actions moved the message out of the inbox.
async fn act<R: Remote>(remote: &mut R, store: &mut Store, cfg: &Config, account: &str, rule: &Rule, id: i64) -> Result<bool> {
    let keyword = rule.tag.as_deref().map(str::trim).filter(|t| !t.is_empty()).map(|name| {
        cfg.tags.iter().find(|t| t.name.eq_ignore_ascii_case(name)).map(|t| t.keyword()).unwrap_or_else(|| name.to_string())
    });
    if let Some(kw) = &keyword {
        cfg.account(account)?.validate_keyword(kw)?;
    }
    // Apply flags and tags before moving the message so the destination inherits them.
    let add = if rule.mark_read { SEEN } else { 0 } | if rule.flag { FLAGGED } else { 0 };
    let t = store.capture(id, R::KIND)?;
    if add != 0 {
        store.set_flag(id, add, true)?;
        if let Some(t) = &t && t.uid > 0 {
            remote.edit(store, std::slice::from_ref(t), &crate::store::EditDelta::Flags(add, 0)).await?;
        }
    }
    if let Some(kw) = keyword {
        store.set_keyword(id, &kw, true)?;
        if let Some(t) = &t && t.uid > 0 {
            remote.edit(store, std::slice::from_ref(t), &crate::store::EditDelta::Keywords(vec![kw], vec![])).await?;
        }
    }
    let target = if rule.trash {
        Some(Target::Trash)
    } else {
        match rule.move_to.as_ref().filter(|m| !m.trim().is_empty()) {
            Some(m) => Some(Target::Folder(folder(store, account, m.trim())?)),
            None => None,
        }
    };
    match target {
        Some(t) => {
            crate::actions::apply(remote, store, account, id, &t, false).await?;
            Ok(true)
        }
        None => Ok(false),
    }
}

/// Match a full folder name or a unique final component, ignoring case.
pub fn folder(store: &Store, account: &str, name: &str) -> Result<String> {
    let all: Vec<_> = store.folders()?.into_iter().filter(|f| f.account == account && f.selectable).collect();
    if let Some(f) = all.iter().find(|f| f.name == name).or_else(|| all.iter().find(|f| f.name.eq_ignore_ascii_case(name))) {
        return Ok(f.name.clone());
    }
    let last = |n: &str| n.rsplit(['/', '.']).next().unwrap_or(n).to_lowercase();
    let want = last(name);
    let hits: Vec<_> = all.iter().filter(|f| last(&f.name) == want).collect();
    match hits.as_slice() {
        [f] => Ok(f.name.clone()),
        [] => anyhow::bail!("no folder {name:?} in {account}"),
        _ => anyhow::bail!("{name:?} could be {} (give the full name)", hits.iter().map(|f| f.name.as_str()).collect::<Vec<_>>().join(" or ")),
    }
}

/// Runs the rules (or just the one named) on everything in the account's
/// inbox now, as if it had just arrived.
pub async fn run_now(cfg: &Config, acct: &Account, paths: &Paths, only: Option<&str>) -> Result<Vec<String>> {
    let rules: Vec<Rule> = rules_for(cfg, &acct.name).into_iter().filter(|r| only.is_none_or(|n| r.name.eq_ignore_ascii_case(n))).collect();
    if rules.is_empty() {
        return Ok(vec![]);
    }
    let ids = Store::open_reader(paths)?.inbox_ids_after(&acct.name, 0)?;
    let mut out = Vec::new();
    run_filtered(cfg, acct, paths, ids, &rules, |lines| { out.extend(lines); Ok(()) }).await?;
    Ok(out)
}

/// Apply Rules and Run Rules on Folder use one connection per account.
/// Run rules in order on each message and report each batch before starting the next.
pub async fn run_batches(cfg: &Config, acct: &Account, paths: &Paths, ids: Vec<i64>,
    emit: impl FnMut(Vec<String>) -> Result<()>) -> Result<()> {
    run_filtered(cfg, acct, paths, ids, &rules_for(cfg, &acct.name), emit).await
}

async fn run_filtered(cfg: &Config, acct: &Account, paths: &Paths, ids: Vec<i64>, rules: &[Rule],
    mut emit: impl FnMut(Vec<String>) -> Result<()>) -> Result<()> {
    if rules.is_empty() || ids.is_empty() { return Ok(()); }
    let mut store = Store::open(paths)?;
    macro_rules! batches {
        ($connection:expr) => {{
            let mut remote = $connection;
            for batch in ids.chunks(128) {
                emit(run(&mut remote, &mut store, cfg, &acct.name, rules, batch.to_vec()).await.lines)?;
            }
        }}
    }
    if acct.receives_graph() {
        batches!(crate::graph_inbox::GraphRemote::connect(acct, paths).await?);
    } else if acct.is_jmap() {
        batches!(crate::jmap::JmapRemote::connect(acct, paths).await?);
    } else {
        batches!(crate::sync::Link::connect(acct, paths).await?);
    }
    Ok(())
}

/// How many messages in the account's inbox a search matches (to try a
/// rule before saving it).
pub fn try_rule(store: &Store, account: &str, when: &str) -> Result<usize> {
    let ids = store.inbox_ids_after(account, 0)?;
    Ok(store.matching(when, &ids)?.len())
}

#[cfg(test)]
#[tokio::test]
async fn deferred_mail_retries_after_restart_without_replaying_other_rules() -> Result<()> {
    use crate::sync::testing::{Server, fixture};
    let (_dir, ctx, mut db, inbox, archive, _) = fixture();
    let mut server = Server::default();
    std::fs::write(&ctx.paths.config_file, r#"
        [[account]]
        name = "a"
        [[account.identity]]
        address = "me@example.org"
        [account.imap]
        host = "unused.invalid"
        user = "me"
        [account.auth]
        method = "password"
        password = "unused"
        [[rule]]
        name = "stop"
        when = "body:urgent"
        flag = true
        stop = true
        [[rule]]
        name = "fallback"
        when = "subject:notice"
        mark_read = true
    "#)?;
    process_inbox(&mut server, &mut db, &ctx.paths, "a").await?;
    let raw = b"Subject: notice\r\n\r\nurgent\r\n";
    for uid in 1..=4 {
        db.insert_headers(inbox, &[crate::store::parse_header(uid, raw, None, raw.len() as u32, 0)])?;
        if uid == 1 || uid == 3 { db.store_body(inbox, uid, raw)?; }
    }
    let ids = db.inbox_ids_after("a", 0)?;
    process_inbox(&mut server, &mut db, &ctx.paths, "a").await?;
    assert_eq!(db.row(ids[1])?.unwrap().flags, 0);
    assert_eq!(db.row(ids[2])?.unwrap().flags, FLAGGED);
    db.set_flag(ids[2], FLAGGED, false)?;
    db.relocate(ids[3], archive)?;
    drop(db);
    let mut db = Store::open(&ctx.paths)?;
    server.message = raw.to_vec();
    process_inbox(&mut server, &mut db, &ctx.paths, "a").await?;
    assert_eq!(db.row(ids[1])?.unwrap().flags, FLAGGED);
    assert_eq!(db.row(ids[2])?.unwrap().flags, 0);
    assert!(db.state("a", DEFERRED)?.is_none());
    assert_eq!(db.state("a", MARK)?, Some(ids[3].to_string()));
    db.set_state("a", MARK, Some("broken"))?;
    assert!(process_inbox(&mut server, &mut db, &ctx.paths, "a").await.is_err());
    assert_eq!(db.state("a", MARK)?.as_deref(), Some("broken"));
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn failed_stop_action_cannot_trigger_a_fallback_rule() -> Result<()> {
    use crate::sync::testing::{Server, fixture};
    let (_dir, ctx, mut db, inbox, _, _) = fixture();
    let mut cfg: Config = toml::from_str("")?;
    cfg.accounts.push(ctx.acct);
    let stop: Rule = toml::from_str("name='stop'\nwhen='subject:test'\nmove='missing'\nstop=true")?;
    let fallback: Rule = toml::from_str("name='fallback'\nwhen='subject:test'\nmark_read=true")?;
    db.insert_headers(inbox, &[crate::store::parse_header(1, b"Subject: test\r\n\r\n", None, 20, 0)])?;
    let id = db.max_message_id()?;
    let outcome = run(&mut Server::default(), &mut db, &cfg, "a", &[stop, fallback], vec![id]).await;
    assert!(outcome.lines[0].contains("no folder"));
    assert!(outcome.deferred.is_empty());
    assert_eq!(db.row(id)?.unwrap().flags, 0);
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn rule_ack_leaves_unrelated_edit_pending() -> Result<()> {
    use crate::sync::testing::{Server, fixture};
    let (_dir, ctx, mut db, fid, _, _) = fixture();
    let mut cfg: Config = toml::from_str("")?;
    cfg.accounts.push(ctx.acct);
    let rule: Rule = toml::from_str("name='tag'\nwhen='subject:test'\ntag='$rule'")?;
    db.insert_headers(fid, &[crate::store::parse_header(1, b"Subject: test\r\n\r\n", None, 20, 0)])?;
    let id = db.max_message_id()?;
    db.set_keyword(id, "$pending", true)?;
    act(&mut Server::default(), &mut db, &cfg, "a", &rule, id).await?;
    let edits = db.merge_keywords(fid, &[], crate::store::IdentityKind::Imap, |_| true)?;
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0].1, ["$pending"]);
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn installed_rules_are_optional_and_match_exact_senders() -> Result<()> {
    use crate::config::edit::{add_rule_examples, set_rules};
    use crate::sync::testing::{Server, fixture};
    let (_dir, ctx, mut db, inbox, _, _) = fixture();
    let path = &ctx.paths.config_file;
    let mut cfg = Config::load_for_setup(path)?;
    assert!(cfg.rules.len() >= 3);
    assert!(rules_for(&cfg, "a").is_empty());
    assert_eq!(add_rule_examples(path)?, None);
    let mut cloud = cfg.rules.remove(0);
    set_rules(path, &[])?;
    assert!(Config::load_for_setup(path)?.rules.is_empty());
    cloud.enabled = None;
    cloud.stop = true;
    set_rules(path, &[cloud.clone()])?;
    assert_eq!(add_rule_examples(path)?, Some(1));
    let mut cfg = Config::load_for_setup(path)?;
    cfg.accounts.push(ctx.acct);
    let enabled = rules_for(&cfg, "a");
    assert_eq!(enabled, [cloud]);
    for (uid, from, subject) in [
        (1, "Google <cloudplatform-NOREPLY@google.com>", "Re: [Act Now] Security update"),
        (2, "CloudPlatform-noreply@google.com", "Act Now"),
        (3, "CloudPlatform-noreply@google.com.example.org", "[Act Now]"),
        (4, "\"CloudPlatform-noreply@google.com\" <other@example.org>", "[Act Now]"),
    ] {
        let raw = format!("From: {from}\r\nSubject: {subject}\r\n\r\n");
        db.insert_headers(inbox, &[crate::store::parse_header(uid, raw.as_bytes(), None, 100, 0)])?;
    }
    let ids = db.inbox_ids_after("a", 0)?;
    assert_eq!(ids.len(), 4);
    assert_eq!(try_rule(&db, "a", &enabled[0].when)?, 1);
    run(&mut Server::default(), &mut db, &cfg, "a", &enabled, ids.clone()).await;
    for (i, id) in ids.into_iter().enumerate() {
        assert_eq!(db.row(id)?.unwrap().flags, if i == 0 { FLAGGED } else { 0 });
    }
    Ok(())
}

#[cfg(test)]
fn rule_fixture(headers: &str, rule: &str) -> Result<(tempfile::TempDir, crate::sync::Ctx, Store, i64)> {
    let (dir, ctx, db, inbox, _, _) = crate::sync::testing::fixture();
    write_config(&ctx.paths, headers, rule)?;
    Ok((dir, ctx, db, inbox))
}

#[cfg(test)]
fn write_config(paths: &Paths, headers: &str, rule: &str) -> Result<()> {
    Ok(std::fs::write(&paths.config_file, format!(r#"
        [[account]]
        name = "a"
        [[account.identity]]
        address = "me@example.org"
        [account.imap]
        host = "unused.invalid"
        user = "me"
        [account.auth]
        method = "password"
        password = "unused"
        [account.sync]
        headers = "{headers}"
        [[rule]]
        name = "r"
        when = "subject:notice"
        {rule}
    "#))?)
}

#[cfg(test)]
fn arrive(db: &mut Store, inbox: i64, uid: u32, received: i64) -> Result<i64> {
    db.insert_headers(inbox, &[crate::store::parse_header(uid, b"Subject: notice\r\n\r\n", Some(received), 20, 0)])?;
    db.max_message_id()
}

#[cfg(test)]
#[tokio::test]
async fn mail_listed_again_after_a_reset_is_not_new() -> Result<()> {
    let mut server = crate::sync::testing::Server::default();
    let (_dir, ctx, mut db, inbox) = rule_fixture("all", "mark_read = true")?;
    let now = jiff::Timestamp::now().as_second();
    arrive(&mut db, inbox, 1, now)?;
    process_inbox(&mut server, &mut db, &ctx.paths, "a").await?;
    db.reset_folder(inbox)?;
    let old = arrive(&mut db, inbox, 1, now)?;
    process_inbox(&mut server, &mut db, &ctx.paths, "a").await?;
    assert_eq!(db.row(old)?.unwrap().flags, 0);
    let new = arrive(&mut db, inbox, 2, now)?;
    process_inbox(&mut server, &mut db, &ctx.paths, "a").await?;
    assert_eq!(db.row(new)?.unwrap().flags, SEEN);
    // Reset of another folder keeps inbox progress.
    let archive = db.folder_named("a", "Archive")?.unwrap();
    db.reset_folder(archive)?;
    assert!(db.state("a", MARK)?.is_some());
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn mail_from_a_wider_window_is_not_new() -> Result<()> {
    let mut server = crate::sync::testing::Server::default();
    let rule = "mark_read = true";
    let (_dir, ctx, mut db, inbox) = rule_fixture("30d", rule)?;
    let now = jiff::Timestamp::now().as_second();
    arrive(&mut db, inbox, 50, now)?;
    process_inbox(&mut server, &mut db, &ctx.paths, "a").await?;
    write_config(&ctx.paths, "all", rule)?;
    // New mail can come some syncs before the old mail.
    for uid in [51, 52] {
        let new = arrive(&mut db, inbox, uid, now)?;
        let old = arrive(&mut db, inbox, uid - 50, now - 90 * 86400)?;
        process_inbox(&mut server, &mut db, &ctx.paths, "a").await?;
        assert_eq!(db.row(new)?.unwrap().flags, SEEN);
        assert_eq!(db.row(old)?.unwrap().flags, 0);
    }
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn only_a_temporary_failure_is_retried() -> Result<()> {
    for (disconnect, moves) in [(true, 2), (false, 1)] {
        let mut server = crate::sync::testing::Server { disconnect, ..Default::default() };
        let (_dir, ctx, mut db, inbox) = rule_fixture("all", "move = \"Archive\"")?;
        process_inbox(&mut server, &mut db, &ctx.paths, "a").await?;
        arrive(&mut db, inbox, 1, 1)?;
        for _ in 0..3 { process_inbox(&mut server, &mut db, &ctx.paths, "a").await?; }
        assert_eq!(server.moves.len(), moves);
        assert!(db.state("a", DEFERRED)?.is_none());
        assert_eq!(db.inbox_ids_after("a", 0)?.is_empty(), disconnect);
    }
    Ok(())
}

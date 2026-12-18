//! Apply configured inbox rules in order after each sync. Rules mark messages as read,
//! set flags or tags, move messages, or send them to Trash. Existing mail is processed
//! only by `run_now`. Content and attachment searches fetch the complete message first.
//! Rules never send mail.

use crate::Paths;
use crate::actions::Target;
use crate::config::{Account, Config, Rule};
use crate::store::{FLAGGED, SEEN, Store};
use crate::sync::Remote;
use anyhow::{Context, Result};

/// Highest inbox row already evaluated by the automatic rules.
const MARK: &str = "rules_mark";

/// Apply rules to newly arrived inbox messages after sync. Log failures so one rule error cannot
/// abort sync.
pub(crate) async fn apply_new<R: Remote>(remote: &mut R, store: &mut Store, paths: &Paths, account: &str) {
    let mark = store.state(account, MARK).ok().flatten().and_then(|m| m.parse::<i64>().ok());
    let ids = match store.inbox_ids_after(account, mark.unwrap_or(0)) {
        Ok(ids) => ids,
        Err(e) => return log::warn!(account; "rules: {e:#}"),
    };
    let Some(&last) = ids.last() else {
        if mark.is_none() {
            let _ = store.set_state(account, MARK, Some("0"));
        }
        return;
    };
    // On first use, establish a baseline so existing inbox mail is unaffected.
    if mark.is_some() {
        let cfg = match Config::load(&paths.config_file) {
            Ok(cfg) => cfg,
            Err(e) => return log::warn!(account; "rules: {e:#}"),
        };
        let rules = rules_for(&cfg, account);
        for batch in ids.chunks(128) {
            for line in run(remote, store, &cfg, account, &rules, batch.to_vec()).await {
                log::info!(account; "rule {line}");
            }
        }
    }
    if let Err(e) = store.set_state(account, MARK, Some(&last.to_string())) {
        log::warn!(account; "rules: {e:#}");
    }
}

/// The enabled rules for this account's inbox, in order.
pub fn rules_for(cfg: &Config, account: &str) -> Vec<Rule> {
    cfg.rules.iter().filter(|r| r.enabled() && r.account.as_deref().is_none_or(|a| a == account)).cloned().collect()
}

/// Return an action summary for each rule that ran.
async fn run<R: Remote>(remote: &mut R, store: &mut Store, cfg: &Config, account: &str, rules: &[Rule], mut ids: Vec<i64>) -> Vec<String> {
    let mut out = vec![];
    if rules.iter().any(|r| crate::search::needs_body(&r.when)) {
        for id in &ids {
            if let Err(e) = download(remote, store, *id).await {
                log::warn!(account; "rules: message {id}: {e:#}");
            }
        }
    }
    for rule in rules {
        let hits = match store.matching(&rule.when, &ids) {
            Ok(h) => h,
            Err(e) => {
                out.push(format!("{}: {e:#}", rule.name));
                continue;
            }
        };
        let mut finished = std::collections::HashSet::new();
        for id in hits {
            let subject = store.row(id).ok().flatten().map(|r| r.subject).unwrap_or_default();
            match act(remote, store, cfg, account, rule, id).await {
                Ok(gone) => {
                    out.push(format!("{}: “{subject}”: {}", rule.name, rule.actions()));
                    if gone || rule.stop {
                        finished.insert(id);
                    }
                }
                Err(e) => out.push(format!("{}: “{subject}”: {e:#}", rule.name)),
            }
        }
        if !finished.is_empty() { ids.retain(|id| !finished.contains(id)); }
        if ids.is_empty() { break; }
    }
    out
}

/// Fetch the complete message when rules need missing content.
pub(crate) async fn download<R: Remote>(remote: &mut R, store: &mut Store, id: i64) -> Result<()> {
    if store.load_body(id)?.is_some() && !store.is_partial(id)? {
        return Ok(());
    }
    let t = store.capture(id, R::KIND)?.context("the message is gone")?;
    let raw = remote.fetch_message(&t).await?;
    if !store.store_body_for(&t, &raw, false)? {
        log::debug!("rules: skipped stale download for {id}");
        return Ok(());
    }
    store.flush()?;
    Ok(())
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

/// Runs the account's rules on these messages (Apply Rules, Run Rules on
/// Folder), wherever they are.
pub async fn run_on(cfg: &Config, acct: &Account, paths: &Paths, ids: Vec<i64>) -> Result<Vec<String>> {
    let mut out = Vec::new();
    run_batches(cfg, acct, paths, ids, |lines| { out.extend(lines); Ok(()) }).await?;
    Ok(out)
}

/// Keep one connection per account and deliver results before starting
/// another batch. Rules still run in order on every individual message.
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
                emit(run(&mut remote, &mut store, cfg, &acct.name, rules, batch.to_vec()).await)?;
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
async fn rule_ack_leaves_unrelated_edit_pending() -> Result<()> {
    use crate::sync::maildir_tests::{Server, fixture};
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
    use crate::accounts::{add_rule_examples, set_rules};
    use crate::sync::maildir_tests::{Server, fixture};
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

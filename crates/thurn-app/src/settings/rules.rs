//! Preview Inbox rules. A manual run is restricted to the
//! accounts and messages reviewed in the confirmation.
use crate::{Paths, config::{Config, Rule}, store::Store};

pub fn condition(query: &str) -> String {
    crate::search::term_ranges(query)
        .map(|range| {
            let term = &query[range];
            let Some((field, value)) = term.split_once(':') else {
                return term.to_owned();
            };
            let label = match field {
                "subject" => "Subject contains",
                "from-address" => "Sender address is",
                "from" => "Sender name or address contains",
                "to" => "Recipient contains",
                _ => return term.to_owned(),
            };
            format!("{label} “{}”", value.trim_matches('"'))
        })
        .collect::<Vec<_>>()
        .join(" and ")
}

pub fn describe(cfg: &Config, rule: &Rule) -> String {
    let mut display = rule.clone();
    if let Some(kw) = &rule.tag
        && let Some(tag) = cfg
            .tags
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(kw) || t.keyword() == *kw)
    {
        display.tag = Some(tag.name.clone());
    }
    let account = rule
        .account
        .as_ref()
        .map_or("All inboxes", |a| cfg.account_label(a));
    format!(
        "{account} · {} → {}",
        condition(&rule.when),
        display.actions()
    )
}

#[derive(Default)]
pub struct Preview {
    pub batches: Vec<(String, Vec<i64>)>,
    pub detail: String,
    pub count: usize,
}

impl Preview {
    pub fn load(paths: &Paths, rule: &Rule) -> anyhow::Result<Self> {
        let cfg = Config::load(&paths.config_file)?;
        let db = Store::open_reader(paths)?;
        let mut preview = Self::default();
        let mut examples = Vec::new();
        anyhow::ensure!(
            !crate::search::parse(&rule.when)?.is_empty(),
            "Enter a search in Matching."
        );
        for acct in cfg
            .mail_accounts()
            .filter(|a| rule.account.as_ref().is_none_or(|key| key == &a.name))
        {
            let ids = db.matching(&rule.when, &db.inbox_ids_after(&acct.name, 0)?)?;
            for &id in ids.iter().rev().take(3 - examples.len()) {
                if let Some(row) = db.row(id)? {
                    examples.push(format!(
                        "• {}",
                        row.subject
                            .replace(['\r', '\n'], " ")
                            .chars()
                            .take(80)
                            .collect::<String>()
                    ));
                }
            }
            let noun = if ids.len() == 1 { "match" } else { "matches" };
            preview
                .detail
                .push_str(&format!("{} · {} {noun}\n", acct.label(), ids.len()));
            preview.count += ids.len();
            preview.batches.push((acct.name.clone(), ids));
        }
        anyhow::ensure!(
            !preview.batches.is_empty(),
            "No active mail account for this rule."
        );
        if crate::search::needs_body(&rule.when) {
            preview
                .detail
                .push_str("Only locally indexed content is included.\n");
        }
        preview.detail.push_str(&examples.join("\n"));
        Ok(preview)
    }

    pub fn reviewed(self, db: &Store) -> anyhow::Result<Vec<(String, Vec<i64>)>> {
        let mut batches = self.batches;
        for (name, ids) in &mut batches {
            if !ids.is_empty() {
                let inbox = db.inbox_ids_after(name, 0)?;
                ids.retain(|id| inbox.binary_search(id).is_ok());
            }
        }
        Ok(batches)
    }

    pub fn apply(self, paths: &Paths, rule: Rule) -> anyhow::Result<Vec<String>> {
        let mut cfg = Config::load(&paths.config_file)?;
        anyhow::ensure!(
            rule.enabled() && cfg.rules.contains(&rule),
            "Rule changed. Review it again."
        );
        // run_batches normally applies every enabled rule. Run only the one reviewed.
        cfg.rules = vec![rule];
        let db = Store::open_reader(paths)?;
        let mut out = Vec::new();
        for (name, ids) in self.reviewed(&db)? {
            if ids.is_empty() {
                continue;
            }
            let acct = cfg.account(&name)?;
            acct.require_mail()?;
            crate::send::block_on(thurn_mail::rules::run_batches(
                &cfg,
                acct,
                paths,
                ids,
                |lines| {
                    out.extend(lines.into_iter().map(|l| format!("{}: {l}", acct.label())));
                    Ok(())
                },
            ))?;
        }
        Ok(out)
    }
}

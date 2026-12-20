//! Preview Inbox rules off the GTK thread. A manual run is restricted to the
//! accounts and messages reviewed in the confirmation dialog.
use super::Settings;
use gtk::prelude::*;
use std::rc::Rc;
use thurn_core::{
    Paths,
    config::{Config, Rule},
    store::Store,
};

fn condition(query: &str) -> String {
    thurn_core::search::term_ranges(query)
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

pub(super) fn describe(cfg: &Config, rule: &Rule) -> String {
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
struct Preview {
    batches: Vec<(String, Vec<i64>)>,
    detail: String,
    count: usize,
}

impl Preview {
    fn load(paths: &Paths, rule: &Rule) -> anyhow::Result<Self> {
        let cfg = Config::load(&paths.config_file)?;
        let db = Store::open_reader(paths)?;
        let mut preview = Self::default();
        let mut examples = Vec::new();
        anyhow::ensure!(
            !thurn_core::search::parse(&rule.when)?.is_empty(),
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
        if thurn_core::search::needs_body(&rule.when) {
            preview
                .detail
                .push_str("Only locally indexed content is included.\n");
        }
        preview.detail.push_str(&examples.join("\n"));
        Ok(preview)
    }

    fn reviewed(self, db: &Store) -> anyhow::Result<Vec<(String, Vec<i64>)>> {
        let mut batches = self.batches;
        for (name, ids) in &mut batches {
            if !ids.is_empty() {
                let inbox = db.inbox_ids_after(name, 0)?;
                ids.retain(|id| inbox.binary_search(id).is_ok());
            }
        }
        Ok(batches)
    }

    fn apply(self, paths: &Paths, rule: Rule) -> anyhow::Result<Vec<String>> {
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
            thurn_core::send::block_on(thurn_core::rules::run_batches(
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

#[derive(Clone, Default)]
pub(super) struct Check {
    generation: Rc<std::cell::Cell<u64>>,
    pub(super) note: gtk::Label,
}

impl Check {
    pub(super) fn clear(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        self.note.set_text("");
    }

    pub(super) fn start(&self, s: &Rc<Settings>, rule: Rule, run: bool) {
        let Some(gui) = s.gui.upgrade() else { return };
        if run && s.rule_dirty() {
            return s.say("Save Rule before running it on existing mail.", true);
        }
        if run && !rule.enabled() {
            return s.say(
                "Use Test for a disabled rule, or turn it on and save it first.",
                false,
            );
        }
        let paths = gui.paths.clone();
        self.clear();
        let generation = self.generation.clone();
        let ticket = generation.get();
        self.note.set_text("Checking inboxes…");
        let (weak, note, check) = (Rc::downgrade(s), self.note.downgrade(), rule.clone());
        crate::jobs::run(
            "rule-preview",
            move || Preview::load(&paths, &check).map_err(|e| e.to_string()),
            move |result| {
                let (Some(s), Some(note)) = (weak.upgrade(), note.upgrade()) else {
                    return;
                };
                if generation.get() != ticket {
                    return;
                }
                let preview = match result {
                    Ok(p) => p,
                    Err(e) => return note.set_text(&e),
                };
                note.set_text(preview.detail.trim_end());
                if !run || preview.count == 0 || s.rule_dirty() || !note.is_mapped() {
                    return;
                }
                let detail = format!(
                    "{}\n\n{}\nChanges sync to the server. Only the matching messages in this count will be checked again.",
                    rule.actions(),
                    preview.detail
                );
                let noun = if preview.count == 1 {
                    "message"
                } else {
                    "messages"
                };
                crate::dialogs::confirm(
                    &s.window,
                    &format!("Apply “{}” to {} inbox {noun}?", rule.name, preview.count),
                    &detail,
                    "Apply Rule",
                    move || {
                        let Some(s) = weak.upgrade() else { return };
                        let Some(gui) = s.gui.upgrade() else { return };
                        let paths = gui.paths.clone();
                        s.say(&format!("Running {}…", rule.name), false);
                        crate::jobs::run(
                            "rules",
                            move || preview.apply(&paths, rule).map_err(|e| format!("{e:#}")),
                            move |r| {
                                gui.reload_rows();
                                let status = match r {
                                    Ok(lines) => {
                                        for line in &lines {
                                            gui.record_activity(&format!("rule {line}"), false);
                                        }
                                        format!(
                                            "{} results. See Activity for details.",
                                            lines.len()
                                        )
                                    }
                                    Err(e) => {
                                        gui.record_activity(&format!("Rule stopped. {e}"), true);
                                        if let Some(s) = weak.upgrade() {
                                            s.say(&e, true);
                                        }
                                        return;
                                    }
                                };
                                if let Some(s) = weak.upgrade() {
                                    s.say(&status, false);
                                }
                            },
                        );
                    },
                );
            },
        );
    }
}

#[test]
#[ignore = "requires a GTK display and an empty temporary THURN_HOME"]
fn manual_rule_scope() -> anyhow::Result<()> {
    use crate::live::tests::{click_dialog, test_mailboxes, wait};
    use thurn_core::store;
    let (_app, gui, db, first, _) = test_mailboxes()?;
    let rule = Rule {
        account: Some("first".into()),
        name: "Flag tests".into(),
        when: "subject:Test".into(),
        flag: true,
        ..Rule::default()
    };
    let cfg = thurn_core::accounts::set_rules(&gui.paths.config_file, &[rule])?;
    let saved = cfg.rules[0].clone();
    let sample = Preview::load(&gui.paths, &saved)?;
    assert_eq!(sample.count, 200);
    assert_eq!(sample.batches.len(), 1);
    let original = db.inbox_ids_after("first", 0)?;
    db.insert_headers(
        first,
        &[store::parse_header(
            201,
            b"Subject: Test\r\n\r\n",
            Some(301),
            50,
            0,
        )],
    )?;
    assert_eq!(sample.reviewed(&db)?, vec![("first".into(), original)]);
    Settings::open_rules(&gui, None);
    let s = gui.windows.settings.borrow().clone().unwrap();
    let button = |label| crate::compose::find_button(s.window.upcast_ref(), label).unwrap();
    wait(|| button("Test").is_mapped());
    button("Run on Existing Mail…").emit_clicked();
    click_dialog("Cancel");
    assert_eq!(
        db.matching("is:flagged", &db.inbox_ids_after("first", 0)?)?
            .len(),
        0
    );
    button("Duplicate").emit_clicked();
    assert!(s.rule_dirty());
    button("Save Rule").emit_clicked();
    let rules = s.on_disk_config().unwrap().rules;
    assert_eq!(rules.len(), 2);
    assert!(!rules[1].enabled() && rules[0] == saved);
    assert_eq!(rules[1].when, saved.when);
    assert_eq!(rules[1].account, saved.account);
    let sample = Preview::load(&gui.paths, &saved)?;
    thurn_core::accounts::set_rules(&gui.paths.config_file, &[])?;
    assert!(
        sample
            .apply(&gui.paths, saved)
            .unwrap_err()
            .to_string()
            .contains("changed")
    );
    Ok(())
}

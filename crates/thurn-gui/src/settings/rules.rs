//! Test and run Inbox rules from Settings.
use super::Settings;
use gtk::prelude::*;
use std::rc::Rc;
use thurn_app::settings::rules::Preview;
pub(super) use thurn_app::settings::rules::describe;
use thurn_core::config::Rule;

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

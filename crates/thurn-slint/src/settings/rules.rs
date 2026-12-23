//! Rule list and editor. Rules save apart from the other settings.
use super::{Gui, area, changed, color, frame, list, reload_config, say, set_tab, show_account, window};
use slint::ComponentHandle;
use std::cell::{Cell, RefCell};
use thurn_app::{accounts, config::{Config, Rule}, settings::rules::{Preview, describe}};

#[derive(Default)]
pub struct State {
    rules: RefCell<Vec<Rule>>,
    /// Accounts behind the drop-down, after "every account".
    keys: RefCell<Vec<String>>,
    /// Saved rule in the editor. None for a new one.
    at: Cell<Option<usize>>,
    /// Editor contents before the user changed them.
    start: RefCell<Rule>,
    /// Selection after the list is built again.
    next: Cell<usize>,
    /// New rule to open once the page is ready.
    pub draft: RefCell<Option<Rule>>,
    /// Goes up when a running test no longer fits the editor.
    ticket: Cell<u64>,
}

pub fn reset(gui: &Gui) {
    let s = &gui.settings.rules;
    s.rules.take();
    s.at.take();
    s.start.take();
    s.next.take();
    s.ticket.set(s.ticket.get() + 1);
}

pub fn connect(gui: &Gui, window: &area::SettingsWindow) {
    let screen = window.global::<area::Rules>();
    let on = |f: fn(&Gui)| { let g = gui.weak(); move || if let Some(g) = g.upgrade() { f(&g); } };
    screen.on_create(on(|g| start(g, Rule { name: "New rule".into(), ..Default::default() })));
    screen.on_duplicate(on(|g| if let Some(rule) = selected(g) { start(g, rule); }));
    screen.on_delete(on(delete));
    screen.on_examples(on(examples));
    screen.on_save(on(save));
    screen.on_test(on(|g| check(g, read(g), false)));
    screen.on_run(on(|g| if let Some(rule) = selected(g) { check(g, rule, true); }));
    let g = gui.weak();
    screen.on_shift(move |by| if let Some(g) = g.upgrade() { shift(&g, by); });
    let g = gui.weak();
    screen.on_select(move |i| if let Some(g) = g.upgrade() { pick(&g, i as usize); });
    let g = gui.weak();
    screen.on_edited(move |scope| if let Some(g) = g.upgrade() {
        if scope { clear(&g); }
        changed(&g);
    });
}

pub fn load(gui: &Gui, cfg: &Config) {
    let Some(w) = window(gui) else { return };
    let screen = w.global::<area::Rules>();
    screen.set_accounts(list(std::iter::once("every account").chain(cfg.accounts.iter().map(|a| a.label())).map(Into::into)));
    let tags: Vec<_> = cfg.tags.iter().map(|t| t.name.as_str()).collect();
    screen.set_tags(if tags.is_empty() { "a tag".into() } else { tags.join(", ").into() });
    screen.set_rows(list(cfg.rules.iter().map(|r| {
        let tag = r.tag.as_ref().and_then(|key| cfg.tags.iter().find(|t| t.name.eq_ignore_ascii_case(key) || t.keyword() == *key));
        let dot = tag.and_then(|t| color(&t.color));
        area::RuleRow {
            name: r.name.as_str().into(), on: r.enabled(), summary: describe(cfg, r).into(),
            tagged: dot.is_some(), color: dot.unwrap_or_default(),
        }
    })));
    let state = &gui.settings.rules;
    state.rules.replace(cfg.rules.clone());
    state.keys.replace(cfg.accounts.iter().map(|a| a.name.clone()).collect());
    show(gui, None, None);
    let draft = state.draft.take();
    match draft {
        Some(rule) => start(gui, rule),
        None => if let Some(rule) = cfg.rules.get(state.next.get()) { show(gui, Some(state.next.get()), Some(rule)); },
    }
}

/// Put a rule in the editor. No rule turns the editor off.
fn show(gui: &Gui, at: Option<usize>, rule: Option<&Rule>) {
    let Some(w) = window(gui) else { return };
    let screen = w.global::<area::Rules>();
    let state = &gui.settings.rules;
    let empty = Rule::default();
    let r = rule.unwrap_or(&empty);
    let account = r.account.as_ref().and_then(|a| state.keys.borrow().iter().position(|k| k == a)).map_or(0, |i| i as i32 + 1);
    screen.set_draft(area::RuleDraft {
        name: r.name.as_str().into(), on: rule.is_some() && r.enabled(), account, when: r.when.as_str().into(),
        mark_read: r.mark_read, flag: r.flag, tag: r.tag.as_deref().unwrap_or("").into(),
        move_to: r.move_to.as_deref().unwrap_or("").into(), trash: r.trash, stop: r.stop,
    });
    screen.set_at(at.map_or(-1, |i| i as i32));
    screen.set_editing(rule.is_some());
    state.at.set(at);
    clear(gui);
    let start = read(gui);
    state.start.replace(start);
}

fn read(gui: &Gui) -> Rule {
    let Some(w) = window(gui) else { return Rule::default() };
    let d = w.global::<area::Rules>().get_draft();
    let word = |s: &str| Some(s.trim().to_owned()).filter(|s| !s.is_empty());
    Rule {
        name: d.name.trim().into(),
        when: d.when.trim().into(),
        account: usize::try_from(d.account - 1).ok().and_then(|i| gui.settings.rules.keys.borrow().get(i).cloned()),
        enabled: (!d.on).then_some(false),
        move_to: word(&d.move_to).filter(|_| !d.trash),
        mark_read: d.mark_read,
        flag: d.flag,
        tag: word(&d.tag),
        trash: d.trash,
        stop: d.stop,
    }
}

fn selected(gui: &Gui) -> Option<Rule> {
    let state = &gui.settings.rules;
    state.at.get().and_then(|i| state.rules.borrow().get(i).cloned())
}

pub fn dirty(gui: &Gui) -> bool { window(gui).is_some() && *gui.settings.rules.start.borrow() != read(gui) }

fn pick(gui: &Gui, at: usize) {
    if gui.settings.rules.at.get() == Some(at) { return; }
    if dirty(gui) { return say(gui, "Save Rule or Revert before selecting another rule.", true); }
    let rule = gui.settings.rules.rules.borrow().get(at).cloned();
    if let Some(rule) = rule { show(gui, Some(at), Some(&rule)); }
    changed(gui);
}

/// A new rule has no line in the list until it is saved, and starts turned off.
fn start(gui: &Gui, mut rule: Rule) {
    if dirty(gui) { return say(gui, "Save Rule or Revert before creating a rule.", true); }
    let base = rule.name.clone();
    let mut n = 1;
    while gui.settings.rules.rules.borrow().iter().any(|r| r.name == rule.name) {
        n += 1;
        rule.name = format!("{base} {n}");
    }
    rule.enabled = Some(false);
    show(gui, None, Some(&rule));
    // Unsaved from the start.
    gui.settings.rules.start.take();
    if let Some(w) = window(gui) {
        let screen = w.global::<area::Rules>();
        screen.set_name_rev(screen.get_name_rev() + 1);
    }
    changed(gui);
}

fn write(gui: &Gui, rules: &[Rule], next: usize) {
    match accounts::set_rules(&gui.paths.config_file, rules) {
        Ok(cfg) => {
            reload_config(gui);
            gui.settings.rules.next.set(next);
            load(gui, &cfg);
            changed(gui);
            say(gui, "Saved. Rules apply to new mail from the next sync.", false);
        }
        Err(e) => say(gui, &format!("Not saved: {e:#}"), true),
    }
}

pub fn save(gui: &Gui) {
    let rule = read(gui);
    if rule.name.is_empty() { return say(gui, "Enter a rule name.", true); }
    if rule.when.is_empty() { return say(gui, "Enter a search in Matching.", true); }
    let mut rules = gui.settings.rules.rules.borrow().clone();
    let at = gui.settings.rules.at.get().unwrap_or(rules.len());
    if at == rules.len() { rules.push(rule); } else { rules[at] = rule; }
    write(gui, &rules, at);
}

fn delete(gui: &Gui) {
    let Some(at) = gui.settings.rules.at.get() else { return };
    if dirty(gui) { return say(gui, "Save Rule or Revert before deleting a rule.", true); }
    let mut rules = gui.settings.rules.rules.borrow().clone();
    rules.remove(at);
    write(gui, &rules, at.saturating_sub(1));
}

fn shift(gui: &Gui, by: i32) {
    if dirty(gui) { return say(gui, "Save Rule or Revert before reordering.", true); }
    let Some(at) = gui.settings.rules.at.get() else { return };
    let mut rules = gui.settings.rules.rules.borrow().clone();
    let Some(to) = at.checked_add_signed(by as isize).filter(|to| *to < rules.len()) else { return };
    rules.swap(at, to);
    write(gui, &rules, to);
}

fn examples(gui: &Gui) {
    if super::dirty(gui) { return say(gui, "Save or revert your changes before adding examples.", true); }
    match accounts::add_rule_examples(&gui.paths.config_file) {
        Ok(Some(first)) => {
            reload_config(gui);
            gui.settings.rules.next.set(first);
            show_account(gui, "");
            set_tab(gui, "Rules");
            say(gui, "Examples added. Review a rule, turn it on and save it to apply it to new mail.", false);
        }
        Ok(None) => say(gui, "All examples are already in the list.", false),
        Err(e) => say(gui, &format!("Could not add examples: {e:#}"), true),
    }
}

fn note(gui: &Gui, text: &str) { if let Some(w) = window(gui) { w.global::<area::Rules>().set_note(text.into()); } }

fn clear(gui: &Gui) {
    let ticket = &gui.settings.rules.ticket;
    ticket.set(ticket.get() + 1);
    note(gui, "");
}

/// Count matching inbox messages. `run` then offers to apply the rule to them.
fn check(gui: &Gui, rule: Rule, run: bool) {
    if run && dirty(gui) { return say(gui, "Save Rule before running it on existing mail.", true); }
    if run && !rule.enabled() { return say(gui, "Use Test for a disabled rule, or turn it on and save it first.", false); }
    clear(gui);
    note(gui, "Checking inboxes…");
    let (g, ticket) = (gui.rc(), gui.settings.rules.ticket.get());
    thurn_app::runtime::spawn(async move {
        let (paths, wanted) = (g.paths.clone(), rule.clone());
        let found = thurn_app::jobs::work("rule-preview", move || Preview::load(&paths, &wanted).map_err(|e| e.to_string())).await;
        if g.settings.rules.ticket.get() != ticket { return; }
        let preview = match found.and_then(|r| r) {
            Ok(preview) => preview,
            Err(e) => return note(&g, &e),
        };
        note(&g, preview.detail.trim_end());
        let shown = window(&g).is_some_and(|w| w.get_account().is_empty() && w.global::<area::Form>().get_tab() == "Rules");
        if !run || preview.count == 0 || dirty(&g) || !shown { return; }
        let title = format!("Apply “{}” to {} inbox {}?", rule.name, preview.count, if preview.count == 1 { "message" } else { "messages" });
        let detail = format!("{}\n\n{}\nChanges sync to the server. Only the matching messages in this count will be checked again.",
            rule.actions(), preview.detail);
        if g.choose(frame(&g).as_ref(), &title, &detail, &["Cancel", "Apply Rule"], None).await == 1 { apply(&g, preview, rule).await; }
    });
}

async fn apply(gui: &Gui, preview: Preview, rule: Rule) {
    say(gui, &format!("Running {}…", rule.name), false);
    let paths = gui.paths.clone();
    let done = thurn_app::jobs::work("rules", move || preview.apply(&paths, rule).map_err(|e| format!("{e:#}"))).await;
    gui.ui(|ui| ui.reload_rows());
    match done.and_then(|r| r) {
        Ok(lines) => {
            for line in &lines { gui.record_activity(&format!("rule {line}"), false); }
            say(gui, &format!("{} results. See Activity for details.", lines.len()), false);
        }
        Err(e) => {
            gui.record_activity(&format!("Rule stopped. {e}"), true);
            say(gui, &e, true);
        }
    }
}

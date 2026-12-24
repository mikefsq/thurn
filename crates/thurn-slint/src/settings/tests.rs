use super::*;
use crate::{testing::Session, ui::dialogs::MessageDialog};
use slint::Model;

fn open(s: &Session, key: &str) -> area::SettingsWindow {
    s.run("settings");
    let w = s.window::<area::SettingsWindow>();
    if page(&s.gui).as_deref() != Some(key) { w.invoke_select(key.into()); }
    s.settle();
    w
}

fn tab(s: &Session, w: &area::SettingsWindow, title: &str) { set_tab(&s.gui, title); s.shot(w, &format!("general-{}", title.split(' ').next().unwrap())); }

fn set(s: &Session, w: &area::SettingsWindow, key: &str, index: i32) {
    w.global::<area::Form>().invoke_set_index(key.into(), index);
    s.settle();
}

fn check(s: &Session, w: &area::SettingsWindow, key: &str, on: bool) {
    w.global::<area::Form>().invoke_set_on(key.into(), on);
    s.settle();
}

fn disk(s: &Session) -> Config { config(&s.gui).unwrap() }

#[test]
fn general_pages_show_and_save() -> anyhow::Result<()> {
    use thurn_app::config::{Format, ReadingWidth, ReplyFormat};
    let s = Session::new(2)?;
    let w = open(&s, "");
    assert_eq!(w.get_label(), "General");
    assert_eq!(w.get_accounts().row_count(), 3);
    for title in w.global::<area::Form>().get_tabs().iter() { tab(&s, &w, &title); }
    set_tab(&s.gui, "Writing");
    assert!(!dirty(&s.gui));
    let form = || s.gui.settings.form.borrow();
    assert!(!form().enabled("view.private_notifications") && !form().enabled("filters.autoscan"));
    assert_eq!((form().index("view.notify"), form().index("compose.undo_send_seconds")), (2, 2));
    set(&s, &w, "view.notify", 1);
    assert!(w.get_dirty() && form().enabled("view.vip_verified"));
    check(&s, &w, "view.vip_verified", true);
    check(&s, &w, "view.private_notifications", true);
    assert!(!form().on("view.gpu_rendering"));
    check(&s, &w, "view.gpu_rendering", true);
    set(&s, &w, "compose.undo_send_seconds", 5);
    set(&s, &w, "compose.format", 1);
    set(&s, &w, "compose.reply_format", 2);
    set(&s, &w, "view.reading_width", 2);
    s.click(&w, "Save");
    let cfg = disk(&s);
    assert!(cfg.view.notify && cfg.view.vip_only && cfg.view.vip_verified && cfg.view.private_notifications && cfg.view.gpu_rendering);
    assert_eq!(cfg.compose.undo_delay().as_secs(), 60);
    assert_eq!((cfg.compose.format, cfg.compose.reply_format), (Format::Rich, ReplyFormat::Rich));
    assert_eq!(cfg.view.reading_width, ReadingWidth::Wide);
    assert_eq!(w.get_status(), "Settings applied.");
    assert_eq!(s.gui.cfg().view.reading_width, ReadingWidth::Wide);
    assert!(!w.get_dirty() && form().index("view.reading_width") == 2);
    set(&s, &w, "view.notify", 2);
    set(&s, &w, "compose.undo_send_seconds", 0);
    s.click(&w, "Save");
    assert!(!disk(&s).view.notify && disk(&s).compose.undo_delay().is_zero());
    assert!(form().on("view.private_notifications") && !form().enabled("view.private_notifications"));
    // Wrong values stay on the page.
    w.global::<area::Form>().invoke_set_text("calendar.sync_minutes".into(), "x".into());
    s.click(&w, "Save");
    assert_eq!(w.get_status(), "Sync every · Enter a port between 1 and 65535.");
    assert!(w.get_status_error() && w.get_dirty());
    s.click(&w, "Revert");
    assert!(!w.get_dirty() && w.get_status() == "reverted");
    set(&s, &w, "appearance.points", 17);
    s.click(&w, "Save");
    assert_eq!(s.gui.state.borrow().interface_points, Some(17));
    s.shot(&w, "general-large-text");
    w.window().set_size(slint::LogicalSize::new(560., 480.));
    s.shot(&w, "general-narrow");
    Ok(())
}

#[test]
fn default_calendar_and_list() -> anyhow::Result<()> {
    use thurn_pim::calendar::{CollectionKind::{Events, Tasks}, create_collection};
    let s = Session::new(1)?;
    let account = s.gui.cfg().pim_account(thurn_app::config::LOCAL_PIM)?;
    let make = |kind, name| thurn_mail::send::block_on(create_collection(&account, &s.gui.paths, kind, None, name, ""));
    let calendar = make(Events, "Appointments")?;
    let tasks = make(Tasks, "Errands")?;
    let w = open(&s, "");
    set(&s, &w, "calendar.default_calendar", 1);
    set(&s, &w, "calendar.default_task_list", 1);
    s.click(&w, "Save");
    assert_eq!(disk(&s).calendar.default_calendar, Some(calendar.preference_key()));
    assert_eq!(disk(&s).calendar.default_task_list, Some(tasks.preference_key()));
    set(&s, &w, "calendar.default_task_list", 0);
    s.click(&w, "Save");
    assert!(disk(&s).calendar.default_task_list.is_none() && disk(&s).calendar.default_calendar.is_some());
    Ok(())
}

#[test]
fn unsaved_edits_are_kept_saved_or_dropped() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let w = open(&s, "");
    let answer = |button: &str| { let d = s.window::<MessageDialog>(); s.click(&d, button); };
    check(&s, &w, "calendar.auto_apply", true);
    w.invoke_select("first".into());
    s.settle();
    assert_eq!(s.window::<MessageDialog>().get_heading(), "Save changes to General?");
    answer("Keep Editing");
    assert!(w.get_account().is_empty() && w.get_dirty());
    // Sync restarting for another reason keeps the edits.
    applying(&s.gui);
    assert!(w.get_busy());
    applied(&s.gui, Ok(()), Ok(None));
    assert!(w.get_dirty() && !w.get_busy());
    w.invoke_select("first".into());
    s.settle();
    answer("Discard Changes");
    assert_eq!(w.get_account(), "first");
    assert!(!disk(&s).calendar.auto_apply);
    w.invoke_select("".into());
    s.settle();
    check(&s, &w, "calendar.auto_apply", true);
    w.global::<area::Form>().invoke_set_text("calendar.sync_minutes".into(), "bad".into());
    s.click(&w, "Close");
    assert!(frame(&s.gui).is_some() && w.get_status_error());
    w.global::<area::Form>().invoke_set_text("calendar.sync_minutes".into(), "20".into());
    s.click(&w, "Close");
    s.wait(|| frame(&s.gui).is_none());
    assert!(disk(&s).calendar.auto_apply && disk(&s).calendar.sync_minutes == Some(20));
    Ok(())
}

#[test]
fn rules_are_edited_tested_and_run() -> anyhow::Result<()> {
    let s = Session::new(3)?;
    s.run("rules");
    let w = s.window::<area::SettingsWindow>();
    let screen = w.global::<area::Rules>();
    let edit = |change: &dyn Fn(&mut area::RuleDraft)| {
        let mut d = screen.get_draft();
        change(&mut d);
        screen.set_draft(d);
        screen.invoke_edited(true);
    };
    assert_eq!(w.global::<area::Form>().get_tab(), "Rules");
    s.click(&w, "New Rule");
    assert!(screen.get_editing() && w.get_dirty());
    s.click(&w, "Save Rule");
    assert_eq!(w.get_status(), "Enter a search in Matching.");
    edit(&|d| { d.when = "subject:Test".into(); d.flag = true; d.on = true; d.account = 1; });
    s.click(&w, "Save Rule");
    let first = disk(&s).rules;
    assert_eq!((first.len(), first[0].account.as_deref(), first[0].enabled()), (1, Some("first"), true));
    assert!(!w.get_dirty() && screen.get_at() == 0);
    s.shot(&w, "rules-saved");
    edit(&|d| d.when = "is:invalid".into());
    s.click(&w, "Save Rule");
    assert_eq!(disk(&s).rules, first);
    s.click(&w, "Delete the selected rule");
    assert_eq!(w.get_status(), "Save Rule or Revert before deleting a rule.");
    s.click(&w, "Revert");
    s.click(&w, "Test");
    s.wait(|| screen.get_note().contains("3 matches"));
    s.shot(&w, "rules-tested");
    s.click(&w, "Run on Existing Mail…");
    s.wait(|| s.gui.frames.find::<MessageDialog>().is_some());
    let d = s.window::<MessageDialog>();
    assert_eq!(d.get_heading(), "Apply “New rule” to 3 inbox messages?");
    s.click(&d, "Cancel");
    s.click(&w, "Duplicate");
    s.click(&w, "Save Rule");
    let both = disk(&s).rules;
    assert_eq!((both.len(), both[1].name.as_str(), both[1].enabled()), (2, "New rule 2", false));
    s.click(&w, "Earlier (rules run in order)");
    assert_eq!(disk(&s).rules[0].name, "New rule 2");
    s.click(&w, "Add Examples");
    let all = disk(&s).rules;
    assert!(all.len() > 2);
    s.wait(|| s.gui.cfg().rules == all);
    s.click(&w, "Add Examples");
    assert_eq!(w.get_status(), "All examples are already in the list.");
    s.click(&w, "Delete the selected rule");
    assert_eq!(disk(&s).rules.len(), all.len() - 1);
    // Drafts from a message.
    let id = s.db.ids_for_uids(s.second, &[1])?[0];
    rule_from_message(&s.gui, &s.db.row(id)?.unwrap());
    s.settle();
    let d = screen.get_draft();
    assert_eq!((d.when.as_str(), d.account, d.on), (r#"from-address:"ann@example.org""#, 2, false));
    s.shot(&w, "rules-from-message");
    Ok(())
}

#[test]
fn signatures_are_edited() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let w = open(&s, "");
    set_tab(&s.gui, "Signatures");
    let screen = w.global::<area::Signatures>();
    assert_eq!(screen.get_at(), -1);
    s.click(&w, "Create Signature");
    s.click(&w, "Create Signature");
    assert_eq!(disk(&s).signatures.len(), 2);
    assert_eq!(screen.get_at(), 1);
    screen.set_name("Work".into());
    screen.invoke_edited();
    assert!(w.get_dirty());
    w.global::<area::RichText>().invoke_act("set".into(), "Kind regards\nAnn".into());
    assert!(w.get_dirty());
    s.click(&w, "Revert");
    assert_eq!((screen.get_name().as_str(), signatures::changed(&s.gui)), ("Signature", false));
    screen.invoke_select(1);
    screen.set_name("Work".into());
    screen.invoke_edited();
    screen.set_rich(true);
    screen.invoke_set_rich(true);
    w.global::<area::RichText>().invoke_act("set".into(), "Kind regards\nAnn".into());
    s.shot(&w, "signature");
    screen.invoke_select(0);
    let work = disk(&s).signatures[1].clone();
    assert_eq!((work.name.as_str(), work.text.as_str()), ("Work", "Kind regards\nAnn"));
    assert!(work.html.unwrap().contains("Kind regards"));
    assert!(!w.get_dirty() && screen.get_name() == "Signature");
    s.click(&w, "Delete the selected signature");
    let d = s.window::<MessageDialog>();
    s.click(&d, "Delete");
    assert_eq!(signature_names(&s), ["Work"]);
    Ok(())
}

fn signature_names(s: &Session) -> Vec<String> { thurn_app::accounts::signature_names(&disk(s)) }

#[test]
fn a_search_saved_during_apply_starts_mail_once() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let g = &s.gui;
    let cfg = thurn_app::accounts::create_local(&g.paths, "Local", &s.dir.path().join("new-account"))?;
    apply(g, cfg, false);
    assert!(g.engine.applying.get());
    let file = &g.paths.config_file;
    crate::mail::folders::saved::update(g, thurn_app::accounts::add_search(file, "Active", "is:unread")?);
    reload_config(g);
    s.wait(|| !g.engine.applying.get());
    assert_eq!(g.engine.starts.get(), 1);
    assert_eq!((g.cfg().searches[0].name.as_str(), g.cfg().local.len()), ("Active", 1));
    Ok(())
}

#[test]
fn a_stale_reload_reads_the_file_again() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let g = &s.gui;
    let file = &g.paths.config_file;
    let (release, held) = async_channel::bounded::<()>(1);
    let reads = std::cell::Cell::new(0);
    let mut loading = std::pin::pin!(reload_with(g, async || {
        let snapshot = Config::existing(file)?;
        reads.set(reads.get() + 1);
        if reads.get() == 1 { held.recv().await?; }
        Ok(snapshot)
    }));
    // Hold the first read until program and file both moved on.
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(loading.as_mut().poll(&mut cx).is_pending() && reads.get() == 1);
    crate::mail::folders::saved::update(g, thurn_app::accounts::add_search(file, "New", "is:read")?);
    let latest = thurn_app::accounts::add_search(file, "Later", "is:unread")?;
    release.try_send(())?;
    assert!(loading.as_mut().poll(&mut cx).is_ready());
    assert_eq!((reads.get(), &g.cfg().searches), (2, &latest.searches));
    Ok(())
}

#[test]
fn icon_set_applies_to_open_and_new_windows_and_reverts() -> anyhow::Result<()> {
    use thurn_app::ui_state::IconSet;
    use crate::ui::tools::{AboutWindow, Theme as ToolsTheme};
    let s = Session::new(0)?;
    let w = open(&s, "");
    s.run("about");
    let about = s.window::<AboutWindow>();
    crate::tasks::show(&s.gui);
    let tasks = s.window::<crate::ui::tasks::TasksWindow>();
    let nav_icon = || tasks.global::<crate::ui::tasks::TaskNav>().get_rows().row_data(0).unwrap().icon;
    assert_eq!(s.gui.state.borrow().icon_set, IconSet::PhosphorDuotone);
    assert_eq!(w.global::<area::Theme>().get_icon_set(), 6);
    set(&s, &w, "appearance.icons", 1);
    s.click(&w, "Save");
    assert_eq!(s.gui.state.borrow().icon_set, IconSet::Breeze);
    assert_eq!(thurn_app::ui_state::UiState::load(&s.gui.state_path).icon_set, IconSet::Breeze);
    assert!(w.global::<area::Theme>().get_breeze_icons());
    assert!(about.global::<ToolsTheme>().get_breeze_icons());
    set(&s, &w, "appearance.icons", 0);
    s.click(&w, "Revert");
    assert_eq!(s.gui.settings.form.borrow().index("appearance.icons"), 1);
    assert!(about.global::<ToolsTheme>().get_breeze_icons());
    assert_eq!(nav_icon(), tasks.global::<crate::ui::tasks::Icons>().get_mail_unread());
    s.shot(&w, "breeze-settings");
    s.shot(&tasks, "breeze-tasks");
    s.key(&about, slint::platform::Key::Escape, &[]);
    s.run("about");
    let about = s.window::<AboutWindow>();
    assert!(about.global::<ToolsTheme>().get_breeze_icons());
    for (index, icons, name) in [(2, IconSet::Phosphor, "phosphor"), (3, IconSet::Lucide, "lucide"),
        (4, IconSet::Tabler, "tabler"), (5, IconSet::Fluent, "fluent"),
        (6, IconSet::PhosphorDuotone, "phosphor-duotone"), (7, IconSet::FluentColor, "fluent-color")] {
        set(&s, &w, "appearance.icons", index);
        s.click(&w, "Save");
        assert_eq!(s.gui.state.borrow().icon_set, icons);
        assert_eq!(thurn_app::ui_state::UiState::load(&s.gui.state_path).icon_set, icons);
        assert_eq!(w.global::<area::Theme>().get_icon_set(), index);
        assert_eq!(about.global::<ToolsTheme>().get_icon_set(), index);
        let catalog = tasks.global::<crate::ui::tasks::Icons>();
        assert_eq!(nav_icon(), catalog.get_mail_unread());
        assert_eq!(catalog.invoke_is_color(catalog.get_mail_unread()), icons == IconSet::FluentColor);
        assert!(!catalog.invoke_is_color(catalog.get_flag()));
        assert!(!catalog.invoke_is_color(catalog.get_folder()));
        s.shot(&tasks, &format!("{name}-tasks"));
        set(&s, &w, "appearance.icons", 0);
        s.click(&w, "Revert");
        assert_eq!(s.gui.settings.form.borrow().index("appearance.icons"), index);
    }
    s.key(&about, slint::platform::Key::Escape, &[]);
    s.run("about");
    let about = s.window::<AboutWindow>();
    assert_eq!(about.global::<ToolsTheme>().get_icon_set(), 7);
    set(&s, &w, "appearance.icons", 0);
    s.click(&w, "Save");
    assert_eq!(s.gui.state.borrow().icon_set, IconSet::Adwaita);
    assert!(!about.global::<ToolsTheme>().get_breeze_icons());
    assert_eq!(nav_icon(), tasks.global::<crate::ui::tasks::Icons>().get_mail_unread());
    s.shot(&tasks, "adwaita-tasks");
    Ok(())
}

//! Run each ignored GTK case on the AppKit main thread, outside libtest.
#![allow(dead_code, unused_imports)]

#[cfg(target_os = "macos")]
include!("main.rs");

fn main() -> anyhow::Result<()> {
    #[cfg(target_os = "macos")]
    if std::env::args().nth(1).as_deref() == Some("--ignored") {
        let case = std::env::args().nth(2).expect("supply a GTK test name");
        println!("Running {case} on the AppKit main thread");
        match case.as_str() {
            "blitz::tests::live_reader_switch" => blitz::run_live_reader_switch()?,
            "bulk::bulk_local_maildir" => bulk::run_bulk_local_maildir()?,
            "live::tests::flags_before_quit" => live::tests::run_flags_before_quit()?,
            "live::tests::quit_confirms_each_unsaved_draft" => live::tests::run_quit_confirms_each_unsaved_draft()?,
            "settings::leave::unsaved_settings" => settings::leave::run_unsaved_settings()?,
            "calendar::reminders::tests::local_calendar_replaces_and_cancels_queued_alerts" => {
                calendar::reminders::tests::run_local_calendar_replaces_and_cancels_queued_alerts()?
            }
            "list::tests::flexible_columns_fit_the_visible_pane" => {
                list::tests::run_flexible_columns_fit_the_visible_pane()
            }
            "list::tests::paged_swaps_and_deltas_keep_live_rows" => {
                list::tests::run_paged_swaps_and_deltas_keep_live_rows()?
            }
            "tray::macos::dock_actions_and_background_lifetime" => {
                tray::macos::run_dock_actions_and_background_lifetime()?
            }
            _ => anyhow::bail!("unknown macOS GUI test {case}"),
        }
    }
    Ok(())
}

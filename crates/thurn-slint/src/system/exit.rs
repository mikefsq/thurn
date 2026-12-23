//! Leaving: unsaved work first, then waiting sends and flags, then every window.
use crate::Gui;
use std::{cell::{Cell, RefCell}, process::{Command, Stdio}, rc::Rc};
use thurn_store::store::verify::Request;

pub enum Exit {
    Quit,
    Restart,
    Archive(Request),
}

#[derive(Default)]
pub struct State {
    pending: RefCell<Option<Exit>>,
    /// The pending exit waits only for message flags.
    flags: Cell<bool>,
}

pub fn request_quit(gui: &Gui) {
    // Second quit stops the wait for slow flag saves. The engine still writes queued ones when it stops.
    if gui.system.exit.flags.take() {
        let exit = gui.system.exit.pending.take().unwrap_or(Exit::Quit);
        return leave(gui, exit);
    }
    begin_exit(gui, Exit::Quit);
}

/// Ask about unsaved work, wait for sends and flags, then leave.
pub fn begin_exit(gui: &Gui, exit: Exit) {
    let s = &gui.system.exit;
    if gui.quitting.get() || s.pending.borrow().is_some() { return; }
    if gui.engine.applying.get() {
        gui.show_main();
        return gui.status("Wait for settings to finish applying before quitting.", false);
    }
    if gui.pending_flags.get() != 0 {
        s.flags.set(true);
        return wait(gui, exit, "Saving message flags before quitting… Quit again to stop waiting.");
    }
    leave(gui, exit);
}

/// Go on with an exit that waited for the caller.
pub fn resume_exit(gui: &Gui) {
    let pending = gui.system.exit.pending.take();
    gui.system.exit.flags.set(false);
    if let Some(exit) = pending { begin_exit(gui, exit); }
}

/// The user went back to editing.
pub fn cancel_exit(gui: &Gui) {
    gui.system.exit.pending.take();
    gui.system.exit.flags.set(false);
}

pub fn flags_saved(gui: &Gui, ok: bool) {
    if !gui.system.exit.flags.get() { return; }
    if !ok { cancel_exit(gui); } else if gui.pending_flags.get() == 0 { resume_exit(gui); }
}

fn wait(gui: &Gui, exit: Exit, why: &str) {
    gui.system.exit.pending.replace(Some(exit));
    gui.status(why, false);
}

fn leave(gui: &Gui, exit: Exit) {
    // The area that asks keeps one of these. The exit is gone when the user cancels there.
    let slot = Rc::new(Cell::new(Some(exit)));
    let again = || {
        let slot = slot.clone();
        move |g: &Rc<Gui>| if let Some(exit) = slot.take() { begin_exit(g, exit); }
    };
    if gui.tasks_prevent_quit() || gui.calendar_prevents_quit(again()) || gui.settings_prevent_quit(again())
        || gui.contacts_prevent_quit(again()) { return; }
    let Some(exit) = slot.take() else { return };
    if !gui.outbox.pending.borrow().is_empty() {
        gui.show_main();
        return wait(gui, exit, "Thurn will quit after sending. Undo Send keeps it open.");
    }
    if gui.compose_busy() { return wait(gui, exit, "Waiting for the compose operation to finish…"); }
    if gui.main_frame().is_some_and(|f| f.visible()) { gui.save_state(); }
    // One question at a time. Its answer resumes or cancels this exit.
    if !gui.close_composers() {
        gui.system.exit.pending.replace(Some(exit));
        return;
    }
    let started = match exit {
        Exit::Quit => Ok(()),
        Exit::Restart => start_replacement(None),
        Exit::Archive(request) => start_replacement(Some(request)),
    };
    if let Err(e) = started {
        gui.show_main();
        return gui.status(&format!("Could not restart: {e}"), true);
    }
    log::info!("Quitting Thurn (pid {})", std::process::id());
    gui.quitting.set(true);
    gui.cancel_scan();
    super::tray::remove(gui);
    for frame in gui.frames.all() { frame.hide(); }
    let _ = slint::quit_event_loop();
}

/// The new process waits until this one is gone, since both use the same profile.
fn start_replacement(request: Option<Request>) -> std::io::Result<()> {
    // The current program is the test runner here. A copy would start itself forever.
    if cfg!(test) { return Ok(()); }
    let exe = std::env::current_exe()?;
    let pid = std::process::id();
    let input = match &request {
        Some(request) => Stdio::from(request.pipe()?),
        None => Stdio::null(),
    };
    #[cfg(windows)]
    let mut command = {
        let mut command = Command::new(exe);
        command.arg(format!("--wait-for-exit={pid}"));
        command
    };
    #[cfg(unix)]
    let mut command = {
        let mut command = Command::new("sh");
        command.args(["-c", "while kill -0 \"$1\" 2>/dev/null; do sleep 0.2; done; shift; exec \"$0\" \"$@\""]).arg(exe).arg(pid.to_string());
        command
    };
    command.args(request.map(|_| "--finish-archive")).stdin(input).spawn()?;
    Ok(())
}

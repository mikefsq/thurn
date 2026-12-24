//! Shortcuts that menu items cannot carry, and editing commands for the focused control.
use super::shell;
use crate::{Gui, ui::mail::{MessageWindow, Shell}};
use slint::{ComponentHandle, language::KeyboardModifiers, platform::{Key, WindowEvent, WindowEventDispatchResult}};
use std::rc::Rc;

pub fn install(gui: &Rc<Gui>) {
    let g = gui.weak();
    shell(gui).on_key(move |text, mods| g.upgrade().is_some_and(|g| pressed(&g, &text, &mods)));
    use slint::winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent::Focused};
    let g = gui.weak();
    let pointer = std::cell::Cell::new(None);
    gui.main_window().window().on_winit_window_event(move |_window, event| {
        use slint::winit_030::winit::event::{ElementState, TouchPhase, WindowEvent as NativeEvent};
        let press = match event {
            NativeEvent::CursorMoved { position, .. } => { pointer.set(Some(*position)); None }
            NativeEvent::CursorLeft { .. } => { pointer.set(None); None }
            NativeEvent::MouseInput { state: ElementState::Pressed, .. } => pointer.get(),
            NativeEvent::Touch(touch) if touch.phase == TouchPhase::Started => Some(touch.location),
            _ => None,
        };
        if let Some(position) = press && let Some(g) = g.upgrade() {
            let position = position.to_logical::<f32>(f64::from(_window.scale_factor()));
            g.main_window().invoke_dismiss_search_at(position.x, position.y);
        }

        if let Some(g) = g.upgrade() && let Some(f) = g.main_frame() { f.activation_event(event); }
        if matches!(event, slint::winit_030::winit::event::WindowEvent::RedrawRequested) {
            crate::latency::redraw(crate::latency::Kind::Reader);
        }
        #[cfg(target_os = "macos")]
        if let Some(g) = g.upgrade() { drag_event(&g, _window, event); }
        match (event, g.upgrade()) {
            (Focused(false), Some(g)) => {
                release(&shell(&g));
                g.main_window().global::<crate::ui::mail::Folders>().invoke_close_hints();
            },
            (Focused(true), Some(g)) => if let Some(f) = g.main_frame() { f.focus_gained(); },
            _ => {}
        }
        EventResult::Propagate
    });
    for (name, key, shift) in EDITS {
        gui.commands.add(name, move |g, _| later(g, move |g| { edit(g.main_window().window(), &shell(g), key, shift); }));
    }
    gui.commands.add("edit-undo", |g, _| later(g, |g| if !edit(g.main_window().window(), &shell(g), "z", false) { g.undo_last(); }));
}

#[cfg(target_os = "macos")]
fn drag_event(gui: &Rc<Gui>, window: &slint::Window, event: &slint::winit_030::winit::event::WindowEvent) {
    use crate::mail::list::commands::{drag_out, drag_over};
    use slint::winit_030::winit::event::{ElementState::Released, WindowEvent::{CursorMoved, MouseInput}};
    match event {
        CursorMoved { position: p, .. } => {
            let size = window.size();
            if p.x < 0. || p.y < 0. || p.x >= f64::from(size.width) || p.y >= f64::from(size.height) { drag_out(gui); }
        }
        MouseInput { state: Released, .. } => drag_over(gui),
        _ => {}
    }
}

/// Another window gets the key releases after a switch.
pub fn release(s: &Shell) {
    s.set_control_held(false);
    s.set_shift_held(false);
}

/// Editing commands and their key with Ctrl, with or without Shift.
const EDITS: [(&str, &str, bool); 5] = [
    ("edit-redo", if cfg!(windows) { "y" } else { "z" }, !cfg!(windows)),
    ("edit-cut", "x", false), ("edit-copy", "c", false), ("edit-paste", "v", false), ("edit-select-all", "a", false),
];

/// Run an editing command in another window with this menu. False when `name` is none.
pub fn edit_in(gui: &Rc<Gui>, window: &MessageWindow, name: &str) -> bool {
    let Some((_, key, shift)) = EDITS.into_iter().chain([("edit-undo", "z", false)]).find(|(n, ..)| *n == name) else { return false };
    let (weak, undo) = (window.as_weak(), name == "edit-undo");
    later(gui, move |g| if let Some(w) = weak.upgrade() && !edit(w.window(), &w.global::<Shell>(), key, shift) && undo { g.undo_last(); });
    true
}

/// The menu still holds its items while a command runs, so new keys must wait.
fn later(gui: &Rc<Gui>, run: impl FnOnce(&Rc<Gui>) + 'static) {
    let g = gui.weak();
    thurn_app::runtime::spawn(async move { if let Some(g) = g.upgrade() { run(&g); } });
}

/// Send Ctrl+`key` to the focused control. False when nothing there took it.
fn edit(window: &slint::Window, s: &Shell, key: &str, shift: bool) -> bool {
    s.set_editing(true);
    let held = [(Key::Control, s.get_control_held(), true), (Key::Shift, s.get_shift_held(), shift)];
    let taken = send(window, &held, key);
    s.set_editing(false);
    taken
}

/// Press `key` with other modifiers than the user holds: (modifier, held now, wanted).
fn send(window: &slint::Window, mods: &[(Key, bool, bool)], key: &str) -> bool {
    let event = |down: bool, text: slint::SharedString| {
        let event = if down { WindowEvent::KeyPressed { text } } else { WindowEvent::KeyReleased { text } };
        matches!(window.dispatch_event_with_result(event), Ok(WindowEventDispatchResult::Accepted))
    };
    for &(m, held, wanted) in mods { if held != wanted { event(wanted, m.into()); } }
    let taken = event(true, key.into());
    event(false, key.into());
    for &(m, held, wanted) in mods { if held != wanted { event(held, m.into()); } }
    taken
}

/// A key that no control and no menu took.
fn pressed(gui: &Rc<Gui>, text: &str, mods: &KeyboardModifiers) -> bool {
    if shell(gui).get_editing() { return false; }
    if let Some(name) = extra(text, mods) { gui.run(name, ""); return true; }
    !mods.control && !mods.alt && !mods.meta && letter(gui, text)
}

/// Second shortcuts of commands. A menu item holds only one.
pub fn extra(text: &str, mods: &KeyboardModifiers) -> Option<&'static str> {
    let is = |key: Key| slint::SharedString::from(key) == text;
    let lower = text.to_lowercase();
    match (mods.control, mods.shift, mods.alt || mods.meta) {
        (true, true, false) if lower == "f" => Some("find"),
        (true, _, false) if text == "=" => Some("zoom-in"),
        (true, _, false) if text == "?" => Some("shortcuts"),
        (true, false, false) if lower == "y" => Some("edit-redo"),
        (false, false, false) if is(Key::F3) => Some("find-next"),
        (false, true, false) if is(Key::F3) => Some("find-prev"),
        (false, false, false) if is(Key::F1) => Some("shortcuts"),
        _ => None,
    }
}

fn letter(gui: &Rc<Gui>, key: &str) -> bool {
    let name = match key {
        "n" => "go-next-unread".into(),
        "p" => "go-prev-unread".into(),
        "f" | "]" => "go-next".into(),
        "b" | "[" => "go-prev".into(),
        digit if digit.len() == 1 && digit.as_bytes()[0].is_ascii_digit() => format!("tag-{digit}"),
        _ => return false,
    };
    if gui.commands.enabled(&name) { gui.run(&name, ""); }
    true
}

/// Letters that work only while the message list has the focus.
pub fn list_letter(gui: &Gui, key: &str) -> bool {
    let name = match key { "a" => "archive", "k" => "mute", "m" => "toggle-read", "s" => "toggle-flag", "j" => "junk", _ => return false };
    gui.run(name, "");
    true
}

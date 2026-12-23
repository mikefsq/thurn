//! AppKit integration. winit owns the main thread and the application delegate.
use super::{Event, post, tray::{Entry, Target}};
use std::{ffi::{CStr, CString, c_char, c_void}, ptr::{NonNull, null_mut}, sync::atomic::{AtomicBool, Ordering}};

/// Set by `init`. Tests and screenshots leave Dock, menu bar and alerts alone.
static LIVE: AtomicBool = AtomicBool::new(false);

fn live() -> bool { LIVE.load(Ordering::Relaxed) }

#[repr(C)]
struct MenuItem {
    id: i32,
    parent: i32,
    label: *const c_char,
    submenu: bool,
    disabled: bool,
    foreground: bool,
}

unsafe extern "C" {
    fn thurn_app_init(open: extern "C" fn(*const c_char), activate: extern "C" fn(), quit: extern "C" fn());
    fn thurn_watch_network(changed: extern "C" fn(bool));
    fn thurn_screen_width() -> i32;
    fn thurn_badge(count: i64);
    fn thurn_notifications_init(open: extern "C" fn(i64));
    fn thurn_notify(key: *const c_char, title: *const c_char, body: *const c_char, message: i64);
    fn thurn_menus_update(items: *const MenuItem, len: usize, status: bool, unread: i64, select: extern "C" fn(i32));
    fn thurn_menus_remove();
    fn thurn_paper(width: *mut f64, height: *mut f64);
    fn thurn_print(path: *const c_char) -> bool;
    fn thurn_keep_menu(main: bool);
    fn thurn_track_titles(edges: *const f32, count: usize, top: f32, bottom: f32, open: i32, next: extern "C" fn(i32));
    fn thurn_set_parent(view: *mut c_void, parent: *mut c_void);
    fn thurn_drag_files(paths: *const *const c_char, count: usize) -> bool;
}

/// Call on the main thread, after Slint chose its backend and before the event loop runs.
pub fn init() {
    extern "C" fn open(item: *const c_char) {
        // SAFETY: AppKit passes a string that lives for this call.
        let item = unsafe { CStr::from_ptr(item) }.to_string_lossy().into_owned();
        post(Event::Launch(vec![item]));
    }
    extern "C" fn activate() { post(Event::Launch(Vec::new())); }
    extern "C" fn quit() { post(Event::Quit); }
    extern "C" fn alert(id: i64) { post(Event::Open(id)); }
    LIVE.store(true, Ordering::Relaxed);
    // SAFETY: the callbacks are static and only queue an event.
    unsafe {
        thurn_app_init(open, activate, quit);
        thurn_notifications_init(alert);
    }
}

pub fn watch() {
    extern "C" fn changed(online: bool) { post(Event::Online(online)); }
    // SAFETY: the callback is static and only queues an event.
    unsafe { thurn_watch_network(changed) };
}

pub fn screen_width() -> i32 {
    // SAFETY: main thread, no pointers.
    unsafe { thurn_screen_width() }
}

pub fn badge(count: i64) {
    if !live() { return; }
    // SAFETY: main thread, no pointers.
    unsafe { thurn_badge(count) };
}

pub fn notify(key: &str, title: &str, body: &str, target: Option<i64>) {
    if !live() { return; }
    let (Ok(key), Ok(title), Ok(body)) = (CString::new(key), CString::new(title), CString::new(body)) else { return };
    // SAFETY: the bridge copies these UTF-8 strings before it returns.
    unsafe { thurn_notify(key.as_ptr(), title.as_ptr(), body.as_ptr(), target.unwrap_or(0)) };
}

/// AppKit keeps labels and IDs only. A menu can outlive a window, so look up the target on selection.
pub fn publish(entries: &[Entry], status: bool, unread: i64) {
    if !live() { return; }
    extern "C" fn select(id: i32) { post(Event::Menu(id)); }
    let labels: Vec<_> = entries.iter().map(|e| CString::new(e.label.as_str()).expect("menu labels exclude control characters")).collect();
    let items: Vec<_> = entries.iter().zip(&labels).map(|(e, label)| MenuItem {
        id: e.id,
        parent: e.parent,
        label: if e.target == Target::Separator { std::ptr::null() } else { label.as_ptr() },
        submenu: e.target == Target::Submenu,
        disabled: e.target == Target::Empty,
        foreground: e.target != Target::Action(super::Action::Sync),
    }).collect();
    // SAFETY: AppKit copies the array and strings before it returns. Main thread.
    unsafe { thurn_menus_update(items.as_ptr(), items.len(), status, unread, select) };
}

pub fn remove_menus() {
    if !live() { return; }
    // SAFETY: main thread, no pointers.
    unsafe { thurn_menus_remove() };
}

/// Portrait paper size of the default printer in points.
pub fn paper() -> (f32, f32) {
    let (mut width, mut height) = (0., 0.);
    // SAFETY: main thread, both values outlive the call.
    unsafe { thurn_paper(&mut width, &mut height) };
    (width as f32, height as f32)
}

/// Open the print dialog for a PDF file.
pub fn print(path: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else { return false };
    // SAFETY: main thread, AppKit reads the path before it returns.
    live() && unsafe { thurn_print(path.as_ptr()) }
}

/// The menu bar stays while a window without one is in front.
pub fn keep_menu(main: bool) {
    // SAFETY: main thread, no pointers.
    if live() { unsafe { thurn_keep_menu(main) } }
}

/// Call right before a menu of the menu strip opens. `edges` has one more entry than there are titles.
pub fn track_titles(edges: &[f32], top: f32, bottom: f32, open: i32) {
    if !live() || edges.is_empty() { return; }
    extern "C" fn next(title: i32) { post(Event::Title(title)); }
    // SAFETY: main thread, AppKit code copies the edges before it returns. The callback is static and only queues an event.
    unsafe { thurn_track_titles(edges.as_ptr(), edges.len(), top, bottom, open, next) }
}

/// Views of a dialog and of the window it belongs to.
pub fn set_parent(view: NonNull<c_void>, parent: Option<NonNull<c_void>>) {
    // SAFETY: main thread, both views are alive while winit lends them.
    unsafe { thurn_set_parent(view.as_ptr(), parent.map_or(null_mut(), NonNull::as_ptr)) }
}

/// Drag files out of the window while the mouse button is down.
pub fn drag_files(paths: &[std::path::PathBuf]) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let paths: Vec<_> = paths.iter().filter_map(|p| CString::new(p.as_os_str().as_bytes()).ok()).collect();
    let all: Vec<_> = paths.iter().map(|p| p.as_ptr()).collect();
    // SAFETY: main thread, AppKit copies the paths before it returns.
    live() && unsafe { thurn_drag_files(all.as_ptr(), all.len()) }
}

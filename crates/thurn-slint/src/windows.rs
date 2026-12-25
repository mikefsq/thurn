//! Open windows, modal children and small dialogs.
//! Slint has no modal windows, so a parent shows a Blocker while its modal child is open.
use crate::{Gui, ui};
use slint::{CloseRequestResponse, ComponentHandle, ModelRc, SharedString, VecModel, winit_030::{EventResult, WinitWindowAccessor, winit::event::WindowEvent}};
use std::{any::Any, cell::{Cell, RefCell}, rc::{Rc, Weak}};

/// What windows.rs needs from each generated window. Implement it with `screen!`.
pub trait Screen: ComponentHandle + 'static {
    /// Text size and command state. Runs again when either changes.
    fn restyle(&self, gui: &Gui);
    /// Connect Cmd callbacks. Runs once.
    fn dress(&self, gui: &Gui);
    fn set_blocked(&self, blocked: bool);
    fn on_close(&self, ask: impl Fn() + 'static);
    fn title(&self) -> String;
    fn on_titled(&self, changed: impl Fn() + 'static);
    fn on_raise(&self, raise: impl Fn() + 'static);
}

/// `screen!(crate::ui::tools => AboutWindow, DoctorWindow);` for windows that inherit AppWindow.
/// The area's .slint file must export Theme, Cmd and Frame.
#[macro_export]
macro_rules! screen {
    ($area:path => $($window:ident),+ $(,)?) => { $(
        const _: () = {
            use $area as area;
            impl $crate::windows::Screen for area::$window {
                fn restyle(&self, gui: &$crate::Gui) {
                    use slint::ComponentHandle as _;
                    let theme = self.global::<area::Theme>();
                    theme.set_icon_set(gui.state.borrow().icon_set as i32);
                    theme.set_text_size($crate::windows::text_size(gui));
                    let system = gui.system.text_size.get();
                    if system > 0. { theme.set_platform_size(system); }
                    self.global::<area::Cmd>().set_rev(gui.commands.rev());
                }
                fn dress(&self, gui: &$crate::Gui) {
                    use slint::ComponentHandle as _;
                    let cmd = self.global::<area::Cmd>();
                    let g = gui.weak();
                    cmd.on_run(move |name, target| if let Some(g) = g.upgrade() { g.run(&name, &target); });
                    let g = gui.weak();
                    cmd.on_enabled(move |_, name| g.upgrade().is_some_and(|g| g.commands.enabled(&name)));
                    let g = gui.weak();
                    cmd.on_checked(move |_, name, target| g.upgrade().is_some_and(|g| g.checked(&name, &target)));
                    $crate::windows::Screen::restyle(self, gui);
                }
                fn set_blocked(&self, blocked: bool) { use slint::ComponentHandle as _; self.global::<area::Frame>().set_blocked(blocked); }
                fn title(&self) -> String { use slint::ComponentHandle as _; self.global::<area::Frame>().get_title().into() }
                fn on_titled(&self, changed: impl Fn() + 'static) { use slint::ComponentHandle as _; self.global::<area::Frame>().on_titled(changed); }
                fn on_close(&self, ask: impl Fn() + 'static) { use slint::ComponentHandle as _; self.global::<area::Frame>().on_close(ask); }
                fn on_raise(&self, raise: impl Fn() + 'static) { use slint::ComponentHandle as _; self.global::<area::Frame>().on_raise(raise); }
            }
        };
    )+ };
}

screen!(crate::ui::dialogs => PreparingWindow, MessageDialog, TextDialog, VaultDialog, ProgressDialog);

/// Interface text size from View settings, in logical pixels. 0 keeps the platform size.
pub fn text_size(gui: &Gui) -> f32 {
    gui.state.borrow().interface_points.map_or(0., |points| points as f32 * 96. / 72.)
}

type Restyle = Box<dyn Fn(&Gui)>;
type WithWindow = Box<dyn Fn(&mut dyn FnMut(&slint::Window))>;

/// One open window. Frames owns it until it closes.
pub struct Frame {
    /// Generated component, for tests and `find`.
    screen: Box<dyn Any>,
    restyle: Restyle,
    show: Box<dyn Fn()>,
    hide: Box<dyn Fn()>,
    block: Box<dyn Fn(bool)>,
    /// The generated type hides its window behind a generic trait.
    with: WithWindow,
    title: Box<dyn Fn() -> String>,
    parent: Option<Weak<Frame>>,
    modal: bool,
    workspace: Cell<bool>,
    keep_above: Cell<bool>,
    owner: RefCell<Option<Weak<Frame>>>,
    #[cfg(all(unix, not(target_os = "macos")))]
    activation_target: RefCell<Option<(slint::winit_030::winit::event_loop::AsyncRequestSerial, Weak<Frame>)>>,
    modals: RefCell<Vec<Weak<Frame>>>,
    /// Unsaved edits: return false, ask the user, then call `close`.
    pub may_close: RefCell<Option<Rc<dyn Fn() -> bool>>>,
    pub closed: RefCell<Vec<Box<dyn FnOnce()>>>,
    open: Cell<bool>,
    /// Off screen on macOS. Slint does not know.
    away: Cell<bool>,
    gui: Weak<Gui>,
}

#[derive(Default)]
pub struct Frames { all: RefCell<Vec<Rc<Frame>>> }

impl Frames {
    pub fn restyle(&self, gui: &Gui) {
        for frame in self.all.borrow().clone() { (frame.restyle)(gui); }
    }

    pub fn all(&self) -> Vec<Rc<Frame>> { self.all.borrow().clone() }

    /// Windows on screen, in opening order. The Window menu lists these.
    pub fn visible(&self) -> Vec<Rc<Frame>> { self.all().into_iter().filter(|f| f.visible()).collect() }

    /// Window with the keyboard, else the newest one on screen.
    pub fn front(&self) -> Option<Rc<Frame>> {
        let visible = self.visible();
        visible.iter().find(|f| f.focused()).or(visible.last()).cloned()
    }

    fn workspace_owner(&self, except: Option<&Frame>) -> Option<Rc<Frame>> {
        let windows: Vec<_> = self.all().into_iter().filter(|f| f.workspace.get() && f.is_open() && f.visible()
            && !except.is_some_and(|e| std::ptr::eq(e, &**f))).collect();
        windows.iter().find(|f| f.focused()).or(windows.first()).cloned()
    }

    fn workspace_raised(&self, workspace: &Frame) {
        if !workspace.workspace.get() { return; }
        let all = self.all();
        let owner = all.iter().find(|f| std::ptr::eq(&***f, workspace));
        for f in &all { if f.keep_above.get() && f.is_open() && f.visible() { f.set_owner(owner); } }
    }

    fn workspace_leaving(&self, workspace: &Frame) {
        if !workspace.workspace.get() { return; }
        let next = self.workspace_owner(Some(workspace));
        for f in self.all() {
            let owned = f.owner.borrow().as_ref().is_some_and(|p| std::ptr::eq(p.as_ptr(), workspace));
            if owned { f.set_owner(next.as_ref()); }
        }
    }

    /// Newest open window of this type.
    pub fn find<T: ComponentHandle + 'static>(&self) -> Option<T> {
        self.all.borrow().iter().rev().find_map(|f| f.screen.downcast_ref::<T>().map(ComponentHandle::clone_strong))
    }
}

impl Frame {
    pub fn workspace(&self) { self.workspace.set(true); }

    /// A nonmodal application settings window survives its current owner's closure.
    pub fn keep_above_workspaces(&self) { self.keep_above.set(true); }

    fn set_owner(&self, owner: Option<&Rc<Frame>>) {
        self.owner.replace(owner.map(Rc::downgrade));
        self.window(|w| match owner {
            Some(parent) => parent.window(|p| crate::system::set_owner(w, Some(p), false)),
            None => crate::system::set_owner(w, None, false),
        });
    }

    /// Title bar button, Escape and Ctrl+W come here.
    pub fn ask_close(self: &Rc<Self>) {
        if !self.blocked() {
            let may = self.may_close.borrow().clone();
            if may.is_none_or(|may| may()) { self.close(); }
        } else {
            self.raise_modal();
        }
    }

    pub fn is_open(&self) -> bool { self.open.get() }

    /// A modal child waits for an answer.
    pub fn blocked(&self) -> bool { self.modals.borrow().iter().any(|m| m.upgrade().is_some_and(|m| m.open.get())) }

    pub fn title(&self) -> String { (self.title)() }

    fn window<T>(&self, mut read: impl FnMut(&slint::Window) -> T) -> T {
        let mut out = None;
        (self.with)(&mut |w| out = Some(read(w)));
        out.expect("every frame has a window")
    }

    pub fn visible(&self) -> bool { !self.away.get() && self.window(slint::Window::is_visible) }

    pub fn focused(&self) -> bool {
        self.window(|w| slint::winit_030::WinitWindowAccessor::with_winit_window(w, |w| w.has_focus())).unwrap_or(false)
    }

    /// False when there is no native window.
    fn order(&self, visible: bool) -> bool {
        self.window(|w| slint::winit_030::WinitWindowAccessor::with_winit_window(w, |w| w.set_visible(visible))).is_some()
    }

    pub fn minimize(&self) { self.window(|w| w.set_minimized(true)); }

    /// Off screen but still open. `present` brings it back.
    pub fn hide(&self) {
        if let Some(g) = self.gui.upgrade() { g.frames.workspace_leaving(self); }
        // Slint destroys a hidden window. On macOS the menu bar of the app goes with it.
        self.away.set(cfg!(target_os = "macos") && self.order(false));
        if !self.away.get() { (self.hide)(); }
        if let Some(gui) = self.gui.upgrade() { gui.windows_changed(); }
    }

    pub fn close(&self) {
        if !self.open.replace(false) { return; }
        let Some(gui) = self.gui.upgrade() else { return };
        gui.frames.workspace_leaving(self);
        if self.keep_above.get() { self.set_owner(None); }
        // Children go with their parent.
        let children: Vec<_> = gui.frames.all().into_iter()
            .filter(|f| f.parent.as_ref().is_some_and(|p| std::ptr::eq(p.as_ptr(), self))).collect();
        for child in children { child.close(); }
        if self.modal { self.window(|w| crate::system::set_parent(w, None)); }
        (self.hide)();
        if self.modal && let Some(parent) = self.parent.as_ref().and_then(Weak::upgrade) {
            parent.modals.borrow_mut().retain(|m| m.upgrade().is_some_and(|m| m.open.get()));
            (parent.block)(!parent.modals.borrow().is_empty());
            parent.present();
            parent.window(crate::system::repaint);
        }
        let owned = {
            let mut all = gui.frames.all.borrow_mut();
            all.iter().position(|f| std::ptr::eq(&**f, self)).map(|i| all.remove(i))
        };
        for done in self.closed.take() { done(); }
        // A callback of this window may be running. Free it after that.
        thurn_app::runtime::spawn(async move { drop(owned); });
        gui.window_closed();
        gui.windows_changed();
    }

    pub fn present(&self) {
        let shown = self.visible();
        (self.show)();
        if self.away.take() { self.order(true); }
        if self.modal && let Some(parent) = self.parent.as_ref().and_then(Weak::upgrade).filter(|p| p.visible()) {
            self.window(|w| parent.window(|p| crate::system::set_parent(w, Some(p))));
        }
        if let Some(g) = self.gui.upgrade() {
            if self.keep_above.get() { self.set_owner(g.frames.workspace_owner(None).as_ref()); }
            g.frames.workspace_raised(self);
        }
        if self.blocked() { self.raise_modal(); }
        else {
            self.window(crate::system::focus_window);
            self.request_activation();
        }
        if !shown && let Some(gui) = self.gui.upgrade() { gui.windows_changed(); }
    }

    /// Wayland focus needs a token from the window where the user acted.
    fn request_activation(&self) {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            use slint::winit_030::winit::{platform::startup_notify::WindowExtStartupNotify, raw_window_handle::{HasWindowHandle, RawWindowHandle}};
            let Some(g) = self.gui.upgrade() else { return };
            if !self.window(|w| w.with_winit_window(|w| matches!(w.window_handle().map(|h| h.as_raw()), Ok(RawWindowHandle::Wayland(_)))).unwrap_or(false)) { return; }
            if let Some(token) = g.system.activation_token.take() {
                self.window(|w| crate::system::activate_window(&g, w, token.clone()));
                return;
            }
            let frames = g.frames.all();
            let Some(target) = frames.iter().find(|f| std::ptr::eq(&***f, self)) else { return };
            let source = frames.iter().find(|f| f.visible() && f.focused()).unwrap_or(target);
            if std::ptr::eq(&**source, self) && self.focused() { return; }
            if let Some(Ok(serial)) = source.window(|w| w.with_winit_window(|w| w.request_activation_token())) {
                source.activation_target.replace(Some((serial, Rc::downgrade(target))));
            }
        }
    }

    /// Custom native event filters must forward modifier and activation events as well as focus.
    pub fn activation_event(&self, _event: &WindowEvent) {
        #[cfg(target_os = "macos")]
        if let WindowEvent::ModifiersChanged(modifiers) = _event {
            use slint::winit_030::winit::keyboard::{ModifiersKeyState::Unknown, ModifiersState};
            // AppKit can supply the Command flag on a letter without a physical
            // flagsChanged key press. Slint only clears missing modifiers on this
            // event. Supply the missing press using Slint's macOS Command mapping.
            if modifiers.state() == ModifiersState::SUPER
                && modifiers.lsuper_state() == Unknown && modifiers.rsuper_state() == Unknown
            {
                self.window(|w| w.dispatch_event(slint::platform::WindowEvent::KeyPressed {
                    text: slint::platform::Key::Control.into(),
                }));
            }
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        if let WindowEvent::ActivationTokenDone { serial, token } = _event {
            if !self.activation_target.borrow().as_ref().is_some_and(|(s, _)| s == serial) { return; }
            if let Some((_, target)) = self.activation_target.take()
                && let Some(target) = target.upgrade().filter(|f| f.is_open() && f.visible())
                && let Some(g) = self.gui.upgrade() {
                target.window(|w| crate::system::activate_window(&g, w, token.clone().into_raw()));
            }
        }
    }

    fn raise_modal(&self) {
        if let Some(modal) = self.modals.borrow().iter().rev().find_map(Weak::upgrade) { modal.present(); }
    }

    /// Every event filter of a window calls this on focus. Input belongs to the modal child.
    pub fn focus_gained(self: &Rc<Self>) {
        let frame = Rc::downgrade(self);
        thurn_app::runtime::spawn(async move {
            let Some(f) = frame.upgrade() else { return };
            crate::system::window_focused(f.gui.upgrade().and_then(|g| g.main_frame()).is_some_and(|m| Rc::ptr_eq(&m, &f)));
            if let Some(g) = f.gui.upgrade() { g.frames.workspace_raised(&f); }
            if f.blocked() { f.raise_modal(); }
        });
    }

    /// Parent for native file dialogs.
    #[cfg_attr(test, allow(dead_code))]
    pub fn handle(&self) -> slint::WindowHandle { self.window(slint::Window::window_handle) }

    pub fn on_closed(&self, done: impl FnOnce() + 'static) { self.closed.borrow_mut().push(Box::new(done)); }
}

impl Gui {
    pub fn open<S: Screen>(&self, screen: &S, parent: Option<&Rc<Frame>>) -> Rc<Frame> { self.open_frame(screen, parent, false) }

    /// `parent` takes no input until this window closes.
    pub fn open_modal<S: Screen>(&self, screen: &S, parent: Option<&Rc<Frame>>) -> Rc<Frame> { self.open_frame(screen, parent, true) }

    /// Registered but not shown. Call `present` on the frame.
    pub fn adopt<S: Screen>(&self, screen: &S, parent: Option<&Rc<Frame>>, modal: bool) -> Rc<Frame> {
        screen.dress(self);
        let copy = || screen.clone_strong();
        let (a, b, c, d, e, t) = (copy(), copy(), copy(), copy(), copy(), copy());
        let frame = Rc::new(Frame {
            screen: Box::new(copy()),
            restyle: Box::new(move |g| a.restyle(g)),
            show: Box::new(move || if let Err(e) = b.show() { log::error!("cannot show window: {e}") }),
            hide: Box::new(move || { let _ = c.hide(); }),
            block: Box::new(move |on| d.set_blocked(on)),
            with: Box::new(move |read| read(e.window())),
            title: Box::new(move || t.title()),
            parent: parent.map(Rc::downgrade),
            modal,
            workspace: Cell::new(false),
            keep_above: Cell::new(false),
            owner: RefCell::default(),
            #[cfg(all(unix, not(target_os = "macos")))]
            activation_target: RefCell::default(),
            modals: RefCell::default(),
            may_close: RefCell::default(),
            closed: RefCell::default(),
            open: Cell::new(true),
            away: Cell::default(),
            gui: self.weak(),
        });
        let f = Rc::downgrade(&frame);
        let ask = move || if let Some(f) = f.upgrade() { f.ask_close(); };
        screen.on_close(ask.clone());
        screen.window().on_close_requested(move || { ask(); CloseRequestResponse::KeepWindowShown });
        let f = Rc::downgrade(&frame);
        screen.on_raise(move || if let Some(f) = f.upgrade() { f.raise_modal(); });
        // A window has one filter. Areas that set their own call `focus_gained` too.
        let f = Rc::downgrade(&frame);
        screen.window().on_winit_window_event(move |_, event| {
            if let Some(f) = f.upgrade() { f.activation_event(event); }
            if let (WindowEvent::Focused(true), Some(f)) = (event, f.upgrade()) { f.focus_gained(); }
            EventResult::Propagate
        });
        if modal && let Some(parent) = parent {
            parent.modals.borrow_mut().push(Rc::downgrade(&frame));
            (parent.block)(true);
        }
        self.frames.all.borrow_mut().push(frame.clone());
        let g = self.weak();
        screen.on_titled(move || if let Some(g) = g.upgrade() { g.windows_changed(); });
        self.windows_changed();
        frame
    }

    fn open_frame<S: Screen>(&self, screen: &S, parent: Option<&Rc<Frame>>, modal: bool) -> Rc<Frame> {
        let frame = self.adopt(screen, parent, modal);
        frame.present();
        frame
    }

    /// Button index, or 0 after Escape. The first button must be the safe one.
    pub async fn choose(&self, parent: Option<&Rc<Frame>>, title: &str, detail: &str, buttons: &[&str], primary: Option<usize>) -> usize {
        self.choose_optional(parent, title, detail, buttons, primary).await.unwrap_or(0)
    }

    /// A dismissal is distinct from a button when every choice changes the draft.
    pub async fn choose_optional(&self, parent: Option<&Rc<Frame>>, title: &str, detail: &str, buttons: &[&str], primary: Option<usize>) -> Option<usize> {
        let dialog = ui::dialogs::MessageDialog::new().ok()?;
        dialog.set_heading(title.into());
        dialog.set_detail(detail.into());
        dialog.set_buttons(ModelRc::new(VecModel::from_iter(buttons.iter().map(|b| SharedString::from(*b)))));
        dialog.set_primary(primary.map_or(-1, |i| i as i32));
        let (tx, rx) = async_channel::bounded(1);
        let frame = self.open_modal(&dialog, parent);
        let f = Rc::downgrade(&frame);
        let closed = tx.clone();
        frame.on_closed(move || { closed.close(); });
        dialog.on_answered(move |i| {
            let _ = tx.try_send(i as usize);
            if let Some(f) = f.upgrade() { f.close(); }
        });
        drop((dialog, frame));
        rx.recv().await.ok()
    }

    pub fn alert_in(&self, parent: Option<&Rc<Frame>>, title: &str, detail: &str) {
        let (g, parent, title, detail) = (self.rc(), parent.cloned(), title.to_owned(), detail.to_owned());
        thurn_app::runtime::spawn(async move { g.choose(parent.as_ref(), &title, &detail, &["Close"], None).await; });
    }

    /// Call `done` only after the user picks `yes`.
    pub fn confirm_in(&self, parent: Option<&Rc<Frame>>, title: &str, detail: &str, yes: &str, done: impl FnOnce() + 'static) {
        let (g, parent, title, detail, yes) = (self.rc(), parent.cloned(), title.to_owned(), detail.to_owned(), yes.to_owned());
        thurn_app::runtime::spawn(async move {
            if g.choose(parent.as_ref(), &title, &detail, &["Cancel", &yes], None).await == 1 { done(); }
        });
    }

    /// Some(true) saves, Some(false) discards, None keeps editing.
    pub async fn unsaved(&self, parent: &Rc<Frame>, what: &str) -> Option<bool> {
        match self.choose(Some(parent), &format!("Save changes to {what}?"), "", &["Keep Editing", "Discard Changes", "Save"], None).await {
            1 => Some(false),
            2 => Some(true),
            _ => None,
        }
    }

    /// Small window for one line of text. `done` gets it trimmed and never empty.
    pub fn ask_text(&self, parent: Option<&Rc<Frame>>, title: &str, caption: &str, initial: &str, ok: &str, done: impl Fn(String) + 'static) {
        let Ok(dialog) = ui::dialogs::TextDialog::new() else { return };
        dialog.set_heading(title.into());
        dialog.set_caption(caption.into());
        dialog.set_text(initial.into());
        dialog.set_ok(ok.into());
        let frame = self.open_modal(&dialog, parent);
        dialog.invoke_select_all();
        dialog.on_accepted(move |text| {
            let text = text.trim().to_owned();
            if text.is_empty() { return; }
            frame.close();
            done(text);
        });
    }
}

#[cfg(all(test, feature = "mail", feature = "settings", feature = "calendar", feature = "tasks"))]
mod tests {
    use super::*;

    #[test]
    fn settings_follow_workspaces_and_survive_background_and_owner_closure() -> anyhow::Result<()> {
        let s = crate::testing::Session::new(1)?;
        let g = &s.gui;
        let main = g.main_frame().unwrap();
        main.hide();
        crate::settings::show(g, "first");
        let settings = crate::settings::frame(g).unwrap();
        let owner = || settings.owner.borrow().as_ref().and_then(Weak::upgrade);
        assert!(settings.keep_above.get() && !settings.modal && owner().is_none());
        main.present();
        assert!(owner().is_some_and(|f| Rc::ptr_eq(&f, &main)));
        crate::calendar::show(g);
        let calendar = g.calendar.frame.borrow().clone().unwrap();
        assert!(owner().is_some_and(|f| Rc::ptr_eq(&f, &calendar)));
        crate::tasks::show(g);
        let tasks = g.frames.all().into_iter().find(|f| f.workspace.get() && !Rc::ptr_eq(f, &main) && !Rc::ptr_eq(f, &calendar)).unwrap();
        assert!(owner().is_some_and(|f| Rc::ptr_eq(&f, &tasks)));
        tasks.close();
        assert!(settings.is_open() && settings.visible());
        assert!(owner().is_some());
        calendar.close();
        main.hide();
        assert!(settings.is_open() && settings.visible() && owner().is_none());
        main.present();
        assert!(owner().is_some_and(|f| Rc::ptr_eq(&f, &main)));
        let index = g.frames.visible().iter().position(|f| Rc::ptr_eq(f, &settings)).unwrap();
        g.run("window", &index.to_string());
        assert!(settings.visible());
        // Settings never blocks the application windows, but its confirmation does.
        assert!(!main.blocked());
        let dialog = ui::dialogs::MessageDialog::new()?;
        let modal = g.open_modal(&dialog, Some(&settings));
        assert!(settings.blocked());
        settings.present();
        assert!(modal.visible());
        modal.close();
        assert!(!settings.blocked());
        Ok(())
    }
}

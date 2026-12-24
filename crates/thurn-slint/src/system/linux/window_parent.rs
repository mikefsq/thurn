//! Native transient ownership: application input blocking alone does not affect stacking.
use anyhow::{Context, Result};
use slint::winit_030::winit::{
    platform::wayland::WindowExtWayland,
    raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle},
    window::Window,
};

pub fn set_parent(window: &Window, parent: Option<&Window>, modal: bool) {
    if let Err(e) = apply(window, parent, modal) { log::warn!("Could not set dialog owner: {e:#}"); }
}

fn apply(window: &Window, parent: Option<&Window>, modal: bool) -> Result<()> {
    if let Some(toplevel) = window.xdg_toplevel() {
        use wayland_client::{Connection, Proxy, backend::{Backend, ObjectId}};
        use wayland_protocols::xdg::shell::client::xdg_toplevel::XdgToplevel;
        let RawDisplayHandle::Wayland(display) = window.display_handle()?.as_raw() else { return Ok(()) };
        // SAFETY: winit lends both windows on the UI thread. Their display and
        // xdg_toplevel proxies outlive all guest wrappers below. Guest mode does
        // not disconnect the display; no proxy is destroyed or event queue dispatched.
        let backend = unsafe { Backend::from_foreign_display(display.display.as_ptr().cast()) };
        let connection = Connection::from_backend(backend);
        let wrap = |ptr: std::ptr::NonNull<std::ffi::c_void>| -> Result<XdgToplevel> {
            let id = unsafe { ObjectId::from_ptr(XdgToplevel::interface(), ptr.as_ptr().cast()) }?;
            Ok(XdgToplevel::from_id(&connection, id)?)
        };
        let child = wrap(toplevel)?;
        let owner = parent.map(|p| wrap(p.xdg_toplevel().context("Parent is not a Wayland window")?)).transpose()?;
        child.set_parent(owner.as_ref());
        // WouldBlock leaves the request queued for winit's next display flush.
        if let Err(e) = connection.flush()
            && !matches!(&e, wayland_client::backend::WaylandError::Io(e) if e.kind() == std::io::ErrorKind::WouldBlock) {
            return Err(e.into());
        }
        return Ok(());
    }
    let xid = |window: &Window| -> Result<u32> {
        match window.window_handle()?.as_raw() {
            RawWindowHandle::Xlib(h) => Ok(h.window.try_into()?),
            RawWindowHandle::Xcb(h) => Ok(h.window.get()),
            _ => anyhow::bail!("Unsupported Linux window handle"),
        }
    };
    let (connection, _) = x11rb::connect(None)?;
    set_x11_parent(&connection, xid(window)?, parent.map(xid).transpose()?, modal)
}

fn set_x11_parent(connection: &impl x11rb::connection::Connection, window: u32, parent: Option<u32>, is_modal: bool) -> Result<()> {
    use x11rb::{protocol::xproto::{AtomEnum, ClientMessageEvent, ConnectionExt, EventMask, PropMode}, wrapper::ConnectionExt as _};
    let atom = |name: &[u8]| -> Result<u32> { Ok(connection.intern_atom(false, name)?.reply()?.atom) };
    let modal = atom(b"_NET_WM_STATE_MODAL")?;
    let state = atom(b"_NET_WM_STATE")?;
    if let Some(parent) = parent {
        connection.change_property32(PropMode::REPLACE, window, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW, &[parent])?.check()?;
        connection.change_property32(PropMode::REPLACE, window, atom(b"_NET_WM_WINDOW_TYPE")?, AtomEnum::ATOM, &[atom(b"_NET_WM_WINDOW_TYPE_DIALOG")?])?.check()?;
    } else {
        connection.delete_property(window, AtomEnum::WM_TRANSIENT_FOR.into())?.check()?;
    }
    let reply = connection.get_property(false, window, state, AtomEnum::ATOM, 0, u32::MAX)?.reply()?;
    let mut states: Vec<_> = reply.value32().into_iter().flatten().filter(|a| *a != modal).collect();
    if parent.is_some() && is_modal { states.push(modal); }
    connection.change_property32(PropMode::REPLACE, window, state, AtomEnum::ATOM, &states)?.check()?;
    // Also notify the WM when the window has already been mapped by Slint.
    let root = connection.get_geometry(window)?.reply()?.root;
    connection.send_event(false, root, EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        ClientMessageEvent::new(32, window, state, [u32::from(parent.is_some() && is_modal), modal, 0, 1, 0]))?.check()?;
    connection.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a running X11/XWayland server"]
    fn native_x11_dialog_ownership() -> Result<()> {
        use x11rb::{connection::Connection, protocol::xproto::{AtomEnum, ConnectionExt, CreateWindowAux, WindowClass}};
        let (connection, screen) = x11rb::connect(None)?;
        let root = connection.setup().roots[screen].root;
        let parent = connection.generate_id()?;
        let child = connection.generate_id()?;
        for window in [parent, child] {
            connection.create_window(x11rb::COPY_DEPTH_FROM_PARENT, window, root, 0, 0, 20, 20, 0,
                WindowClass::INPUT_OUTPUT, 0, &CreateWindowAux::new())?.check()?;
        }
        set_x11_parent(&connection, child, Some(parent), true)?;
        let owner = connection.get_property(false, child, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW, 0, 1)?.reply()?;
        assert_eq!(owner.value32().unwrap().collect::<Vec<_>>(), vec![parent]);
        let modal = connection.intern_atom(false, b"_NET_WM_STATE_MODAL")?.reply()?.atom;
        let state = connection.intern_atom(false, b"_NET_WM_STATE")?.reply()?.atom;
        let values = connection.get_property(false, child, state, AtomEnum::ATOM, 0, 100)?.reply()?;
        assert!(values.value32().unwrap().any(|atom| atom == modal));
        set_x11_parent(&connection, child, Some(parent), false)?;
        let states = connection.get_property(false, child, state, AtomEnum::ATOM, 0, 100)?.reply()?;
        assert!(!states.value32().unwrap().any(|atom| atom == modal));
        assert_eq!(connection.get_property(false, child, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW, 0, 1)?.reply()?.value32().unwrap().next(), Some(parent));
        set_x11_parent(&connection, child, None, true)?;
        assert_eq!(connection.get_property(false, child, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW, 0, 1)?.reply()?.type_, 0);
        for window in [child, parent] { connection.destroy_window(window)?.check()?; }
        Ok(())
    }

    #[test]
    #[ignore = "requires a running Wayland compositor; run alone with WAYLAND_DEBUG=1 to inspect set_parent"]
    #[allow(deprecated)]
    fn native_wayland_dialog_ownership() -> Result<()> {
        use slint::winit_030::winit::{event_loop::EventLoop, platform::wayland::EventLoopBuilderExtWayland};
        let mut builder = EventLoop::builder();
        builder.with_wayland().with_any_thread(true);
        let event_loop = builder.build()?;
        // No buffers are attached, so these protocol-only test windows do not appear.
        let parent = event_loop.create_window(Window::default_attributes().with_visible(false).with_title("Thurn ownership test parent"))?;
        let child = event_loop.create_window(Window::default_attributes().with_visible(false).with_title("Thurn ownership test dialog"))?;
        assert!(parent.xdg_toplevel().is_some() && child.xdg_toplevel().is_some());
        apply(&child, Some(&parent), true)?;
        apply(&child, None, true)?;
        apply(&child, Some(&parent), true)?;
        Ok(())
    }
}

//! Activate an existing Wayland surface using the token from the user's source window.
use anyhow::Result;
use slint::winit_030::winit::{raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle}, window::Window};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, backend::{Backend, ObjectId}, globals::{GlobalList, GlobalListContents, registry_queue_init}, protocol::{wl_registry, wl_surface::WlSurface}};
use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::XdgActivationV1;

struct Events;
impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Events {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}
wayland_client::delegate_noop!(Events: ignore XdgActivationV1);

/// One registry/manager per Gui, not per activation. Gui is dropped before Slint's
/// event-loop backend and its shared display. No native window is kept alive here.
pub struct Activation {
    connection: Connection,
    globals: Option<GlobalList>,
    _queue: wayland_client::EventQueue<Events>,
    manager: XdgActivationV1,
}
impl Drop for Activation {
    fn drop(&mut self) {
        self.manager.destroy();
        if let Some(globals) = self.globals.take() { globals.destroy(); }
        let _ = self.connection.flush();
    }
}

pub fn activate(cache: &mut Option<Activation>, window: &Window, token: String) -> Result<()> {
    let (RawDisplayHandle::Wayland(display), RawWindowHandle::Wayland(surface)) = (window.display_handle()?.as_raw(), window.window_handle()?.as_raw()) else {
        window.focus_window();
        return Ok(());
    };
    if cache.is_none() {
        // SAFETY: this is winit's shared display, alive until the Slint event loop
        // is destroyed after Gui. Guest mode never disconnects it.
        let connection = Connection::from_backend(unsafe { Backend::from_foreign_display(display.display.as_ptr().cast()) });
        let (globals, queue) = registry_queue_init::<Events>(&connection)?;
        let manager = match globals.bind::<XdgActivationV1, _, _>(&queue.handle(), 1..=1, ()) {
            Ok(manager) => manager,
            Err(e) => { globals.destroy(); return Err(e.into()); }
        };
        *cache = Some(Activation { connection, globals: Some(globals), _queue: queue, manager });
    }
    let state = cache.as_ref().unwrap();
    // SAFETY: the borrowed winit window owns this surface for the whole call.
    let id = unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.surface.as_ptr().cast()) }?;
    let surface = WlSurface::from_id(&state.connection, id)?;
    state.manager.activate(token, &surface);
    if let Err(e) = state.connection.flush()
        && !matches!(&e, wayland_client::backend::WaylandError::Io(e) if e.kind() == std::io::ErrorKind::WouldBlock) { return Err(e.into()); }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a Wayland compositor; run alone"]
    #[allow(deprecated)]
    fn native_wayland_activation_targets_existing_window() -> Result<()> {
        use slint::winit_030::winit::{event::{Event, WindowEvent}, event_loop::EventLoop,
            platform::{wayland::EventLoopBuilderExtWayland, startup_notify::WindowExtStartupNotify, pump_events::EventLoopExtPumpEvents}};
        let mut builder = EventLoop::builder();
        builder.with_wayland().with_any_thread(true);
        let mut event_loop = builder.build()?;
        let source = event_loop.create_window(Window::default_attributes().with_visible(false))?;
        let target = event_loop.create_window(Window::default_attributes().with_visible(false))?;
        let serial = source.request_activation_token()?;
        let mut received = None;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while received.is_none() && std::time::Instant::now() < deadline {
            event_loop.pump_events(Some(std::time::Duration::from_millis(20)), |event, _| {
                if let Event::WindowEvent { event: WindowEvent::ActivationTokenDone { serial: reply, token }, .. } = event
                    && reply == serial { received = Some(token.into_raw()); }
            });
        }
        let token = received.ok_or_else(|| anyhow::anyhow!("No activation token received"))?;
        let mut cache = None;
        activate(&mut cache, &target, token)?;
        assert!(cache.is_some());
        Ok(())
    }
}

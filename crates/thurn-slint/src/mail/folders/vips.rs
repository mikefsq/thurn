//! VIP senders: a local preference, never a sender authentication result.
use crate::{Gui, ui::mail::VipWindow, windows::Frame};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use std::rc::Rc;

/// Add the sender, or remove one that is a VIP already.
pub fn toggle_vip(gui: &Gui, address: &str) {
    if let Err(e) = gui.store.is_vip(address).and_then(|on| set(gui, address, !on)) { gui.set_status(&e.to_string(), true); }
}

fn set(gui: &Gui, address: &str, on: bool) -> anyhow::Result<()> {
    gui.store.set_vip(address, on)?;
    let generation = &gui.folder_state.vip_generation;
    generation.set(generation.get().wrapping_add(1));
    crate::mail::reader::vip_changed(gui);
    gui.reload_folders();
    crate::mail::list::forget_views(gui, None);
    super::search::reload(gui);
    Ok(())
}

pub fn manage_vips(gui: &Gui, parent: Option<&Rc<Frame>>) {
    let Ok(window) = VipWindow::new() else { return };
    fill(gui, &window);
    let (g, w) = (gui.weak(), window.as_weak());
    window.on_add(move |address| {
        let (Some(g), Some(w)) = (g.upgrade(), w.upgrade()) else { return };
        match set(&g, &address, true) {
            Ok(()) => { w.set_address("".into()); fill(&g, &w); }
            Err(e) => w.set_error(e.to_string().into()),
        }
    });
    let (g, w) = (gui.weak(), window.as_weak());
    window.on_remove(move |i| {
        use slint::Model;
        let (Some(g), Some(w)) = (g.upgrade(), w.upgrade()) else { return };
        let Some(address) = w.get_addresses().row_data(i as usize) else { return };
        match set(&g, &address, false) {
            Ok(()) => fill(&g, &w),
            Err(e) => w.set_error(e.to_string().into()),
        }
    });
    gui.open_modal(&window, parent);
}

fn fill(gui: &Gui, window: &VipWindow) {
    match gui.store.vips(&[]) {
        Ok(vips) => {
            let rows: Vec<SharedString> = vips.iter().map(|v| v.address.as_str().into()).collect();
            window.set_addresses(ModelRc::new(VecModel::from(rows)));
            window.set_error("".into());
        }
        Err(e) => window.set_error(e.to_string().into()),
    }
}

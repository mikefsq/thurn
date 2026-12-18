#[cfg(has_html_view)]
use crate::html_api::HtmlApi as _;
use super::*;

impl Gui {
    /// The focused widget in the window in front (a message window's commands
    /// come here too).
    pub(super) fn focus_widget(&self) -> Option<gtk::Widget> {
        let win = self.window.application().and_then(|a| a.active_window()).unwrap_or_else(|| self.window.clone().upcast());
        gtk::prelude::GtkWindowExt::focus(&win)
    }

    /// Run a text command on the focused text (`action`, e.g. "clipboard.copy"),
    /// or a WebKit editing command on a focused message page. False if
    /// nothing focused can do it.
    pub(crate) fn edit_focused(&self, action: &str, web: Option<&str>) -> bool {
        #[cfg(has_html_view)]
        if self.html.edit(action) || self.windows.messages.borrow().iter()
            .filter_map(std::rc::Weak::upgrade).any(|window| window.pane().html.edit(action))
        {
            return true;
        }
        let Some(w) = self.focus_widget() else { return false };
        #[cfg(has_webkit)]
        if let Some(cmd) = web {
            let mut x = Some(w.clone());
            while let Some(c) = x {
                if let Some(v) = c.downcast_ref::<webkit6::WebView>() {
                    webkit6::prelude::WebViewExt::execute_editing_command(v, cmd);
                    return true;
                }
                x = c.parent();
            }
        }
        #[cfg(not(has_webkit))]
        let _ = web;
        let text = w.is::<gtk::Text>() || w.is::<gtk::TextView>();
        text && w.activate_action(action, None).is_ok()
    }

    pub(super) fn focus_in_list(&self) -> bool {
        self.focus_widget().is_some_and(|w| w.is_ancestor(&self.list.view) || w == *self.list.view.upcast_ref::<gtk::Widget>())
    }
}

/// Closes every open popover inside `w` (the menu bar's menus).
pub(super) fn close_popovers(w: &gtk::Widget) {
    let mut c = w.first_child();
    while let Some(child) = c {
        if let Some(p) = child.downcast_ref::<gtk::Popover>()
            && p.is_visible()
        {
            p.popdown();
        }
        close_popovers(&child);
        c = child.next_sibling();
    }
}

//! Display one message in a separate window. View selection and toolbar actions apply to
//! that message.

use crate::{Gui, Pane, preview};
#[cfg(feature = "blitz")]
use crate::html_api::HtmlApi as _;
use gtk::prelude::*;
use gtk::glib;
use thurn_store::store::Row;
use std::cell::Cell;
use std::rc::Rc;

pub struct MessageWindow {
    pub window: gtk::Window,
    pub(super) preview: preview::Preview,
    #[cfg(feature = "blitz")]
    html: crate::html_api::Reader,
    row: Row,
    choice: Cell<thurn_render::Choice>,
    original: Cell<bool>,
    conversation: bool,
}

impl MessageWindow {
    pub fn open(gui: &Rc<Gui>, row: Row) {
        Self::open_with(gui, row, false, true);
    }

    /// Message → Open in Conversation: the message with its thread under it.
    pub fn open_conversation(gui: &Rc<Gui>, row: Row) {
        Self::open_with(gui, row, true, true);
    }

    pub fn open_related(gui: &Rc<Gui>, row: Row) {
        Self::open_with(gui, row, false, false);
    }

    pub fn open_files(gui: &Rc<Gui>, row: Row) {
        let w = Self::open_with(gui, row, false, false);
        let bar = &w.preview.attach_bar.bar;
        if bar.get_visible() { bar.set_expanded(true); }
        bar.connect_visible_notify(|bar| {
            if bar.get_visible() { bar.set_expanded(true); }
        });
    }

    pub(crate) fn update_window_title(&self, gui: &Gui) {
        let subject = if self.row.subject.trim().is_empty() { "(No subject)" } else { &self.row.subject };
        let title = gui.account_of(self.row.folder_id).map_or_else(|| subject.to_string(), |id| format!("{subject} — {}", gui.account_label(&id)));
        self.window.set_title(Some(&title));
    }

    fn open_with(gui: &Rc<Gui>, row: Row, conversation: bool, follow_selection: bool) -> Rc<Self> {
        let window = gtk::Window::builder().default_width(900).default_height(800).build();
        window.set_application(gui.window.application().as_ref());
        let preview = preview::Preview::standalone();
        #[cfg(feature = "blitz")]
        let html = {
            let g = Rc::downgrade(gui);
            // The container owns the reader which holds this link callback.
            let view_cell = Rc::new(glib::WeakRef::<gtk::Widget>::new());
            let vc = view_cell.clone();
            let on_link: crate::html_api::OnLink = Rc::new(move |uri, label, x, y| {
                if let (Some(g), Some(v)) = (g.upgrade(), vc.upgrade()) {
                    g.show_link(&v, uri, label, x, y);
                }
            });
            let g2 = Rc::downgrade(gui);
            let on_hover: crate::html_api::OnHover = Rc::new(move |uri, label| {
                if let Some(g) = g2.upgrade() {
                    g.hover_link(uri, label);
                }
            });
            let h = crate::html_api::Reader::new(on_link, on_hover);
            h.configure(&gui.cfg().view);
            h.set_zoom(gui.zoom.get());
            view_cell.set(Some(h.widget.upcast_ref()));
            preview.stack.add_named(&h.widget, Some("html"));
            h
        };
        window.set_child(Some(&preview.root));
        crate::text_wheel(gui, &preview.text);
        let w = Rc::new(MessageWindow {
            window: window.clone(),
            preview,
            #[cfg(feature = "blitz")]
            html,
            row,
            choice: Cell::new(thurn_app::config::view_choice(gui.default_view()).0),
            original: Cell::new(thurn_app::config::view_choice(gui.default_view()).1),
            conversation,
        });
        w.update_window_title(gui);
        w.install_actions(gui);
        if w.row.id >= 0 {
            // With no reading pane, explicit activation is the first time
            // this message is displayed. Loading and error pages don't count.
            if follow_selection && !gui.preview.root.get_visible() && w.row.flags & thurn_store::store::SEEN == 0 {
                w.preview.arm_read.set(true);
                let (weak, owner) = (Rc::downgrade(&w), Rc::downgrade(gui));
                w.preview.content.connect_map(move |_| {
                    let Some(g) = owner.upgrade() else { return };
                    let (weak, owner) = (weak.clone(), owner.clone());
                    glib::timeout_add_local_once(g.cfg().view.mark_read_delay(), move || {
                        let (Some(w), Some(g)) = (weak.upgrade(), owner.upgrade()) else { return };
                        if w.preview.content.is_mapped() && w.preview.arm_read.replace(false)
                            && let Ok(Some(row)) = g.store.row(w.id())
                            && row.folder_id == w.row.folder_id && row.message_id == w.row.message_id
                        {
                            g.set_flags(vec![row], thurn_store::store::SEEN, true);
                        }
                    });
                });
            }
        }
        let (reader, owner) = (Rc::downgrade(&w), Rc::downgrade(gui));
        w.preview.retry.connect_clicked(move |_| {
            if let (Some(w), Some(g)) = (reader.upgrade(), owner.upgrade()) { w.render(&g); }
        });
        for (btn, choice, original) in [
            (&w.preview.text_btn, thurn_render::Choice::Text, false),
            (&w.preview.html_btn, thurn_render::Choice::Html, false),
            (&w.preview.original_btn, thurn_render::Choice::Html, true),
        ] {
            let (ww, g) = (Rc::downgrade(&w), Rc::downgrade(gui));
            btn.connect_clicked(move |_| {
                if let (Some(w), Some(g)) = (ww.upgrade(), g.upgrade()) {
                    w.choice.set(choice);
                    w.original.set(original);
                    w.render(&g);
                }
            });
        }
        // Route message commands to the frontmost window.
        let (ww, g) = (Rc::downgrade(&w), Rc::downgrade(gui));
        window.connect_is_active_notify(move |win| {
            if follow_selection && win.is_active()
                && let (Some(w), Some(g)) = (ww.upgrade(), g.upgrade())
                && w.row.id >= 0 && g.list.selected().is_none_or(|r| r.id != w.row.id)
            {
                g.list.go_to(w.row.id);
            }
        });
        let keys = gtk::EventControllerKey::new();
        keys.connect_key_pressed(|controller, k, _, _| {
            if k == gtk::gdk::Key::Escape
                && let Some(window) = controller.widget().and_downcast::<gtk::Window>()
            {
                window.close();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        window.add_controller(keys);
        let mut windows = gui.windows.messages.borrow_mut();
        windows.retain(|w| w.strong_count() > 0);
        windows.push(Rc::downgrade(&w));
        drop(windows);
        w.render(gui);
        // Keep the message state alive until its window closes.
        let keep = std::cell::RefCell::new(Some(w.clone()));
        let owner = Rc::downgrade(gui);
        w.window.connect_close_request(move |_| {
            if let Some(closed) = keep.take() && closed.id() < 0 && let Some(g) = owner.upgrade() {
                let mut windows = g.windows.messages.borrow_mut();
                windows.retain(|w| w.upgrade().is_some_and(|w| !Rc::ptr_eq(&w, &closed)));
                if !windows.iter().filter_map(std::rc::Weak::upgrade).any(|w| w.id() == closed.id()) {
                    g.files.borrow_mut().remove(&closed.id());
                }
            }
            glib::Propagation::Proceed
        });
        w.window.present();
        w
    }

    pub fn body_ready(self: &Rc<Self>, gui: &Gui, id: i64) {
        if self.row.id == id || (self.conversation
            && gui.list.thread_summary(self.row.id).is_some_and(|(root, _)|
                gui.list.thread_summary(id).is_some_and(|(other, _)| other == root))) {
            self.render(gui);
        }
    }

    pub fn id(&self) -> i64 {
        self.row.id
    }

    pub(crate) fn pane(&self) -> Pane<'_> {
        Pane {
            p: &self.preview,
            #[cfg(feature = "blitz")]
            html: &self.html,
            original: self.original.get(),
            conversation: self.conversation,
        }
    }

    fn install_actions(self: &Rc<Self>, gui: &Rc<Gui>) {
        use gtk::gio;
        use thurn_mail::actions::Target;

        let group = gio::SimpleActionGroup::new();
        for name in gui.window.list_actions() {
            if self.row.id < 0 && !matches!(name.as_str(), "headers" | "source" | "print" | "export-pdf" | "save-messages" | "save-attachments") { continue; }
            let Some(main) = gui.window.lookup_action(&name) else { continue };
            let message_action = name.starts_with("tag-") || matches!(name.as_str(),
                "reply" | "reply-all" | "reply-list" | "forward" | "browser" | "archive" | "delete" | "junk" |
                "links" | "source" | "headers" | "print" | "save-messages" |
                "forward-attached" | "edit-new" | "redirect" | "add-sender" | "toggle-read" | "toggle-flag" | "flag-color" | "set-priority" |
                "move" | "move-again" | "mute" | "block" | "copy" | "send-again" | "save-attachments" |
                "export-pdf" | "select-thread" | "open-window" | "open-conversation" | "rule-from-message" | "task-from-message" | "apply-rules"
            );
            if !message_action {
                group.add_action(&main);
                continue;
            }
            let action = gio::SimpleAction::new(&name, main.parameter_type().as_deref());
            let (window, gui) = (Rc::downgrade(self), Rc::downgrade(gui));
            action.connect_activate(move |_, arg| {
                let (Some(w), Some(g)) = (window.upgrade(), gui.upgrade()) else { return };
                if name == "rule-from-message" { return g.rule_from_message(&w.row); }
                let row = if w.id() < 0 { w.row.clone() } else { match g.store.row(w.id()) {
                    Ok(Some(row)) => row,
                    Ok(None) => { w.window.close(); return; }
                    Err(e) => { g.set_status(&format!("Could not read the message: {e}"), true); return; }
                }};
                if row.folder_id != w.row.folder_id || row.message_id != w.row.message_id {
                    w.window.close();
                    return;
                }
                match name.as_str() {
                    "task-from-message" => g.capture_message(&row, Some(&w.pane())),
                    "reply" | "reply-all" | "reply-list" | "forward" => g.compose_for_row(&name, Some(row), &w.pane()),
                    "flag-color" | "set-priority" => {
                        if let Some(mark) = arg.and_then(|v| crate::marks::parse(&name, v.str()?))
                            && let Err(e) = g.apply_mark(vec![row], mark)
                        {
                            g.set_status(&format!("Could not update message: {e:#}"), true);
                        }
                    }
                    "toggle-flag" => {
                        let on = row.flags & thurn_store::store::FLAGGED == 0;
                        g.set_flags(vec![row], thurn_store::store::FLAGGED, on);
                    }
                    "forward-attached" => g.prepare_composition("forward-attached", row),
                    "edit-new" => g.prepare_composition("edit", row),
                    "send-again" => g.prepare_composition("send-again", row),
                    "headers" | "source" => g.window_source(&w.window, row, name == "headers"),
                    "save-attachments" => g.save_attachments_for(&w.window, row.id),
                    "print" | "export-pdf" | "save-messages" => {
                        use crate::message_ops::Output;
                        let output = match name.as_str() {
                            "print" => Output::Print,
                            "export-pdf" => Output::Pdf,
                            _ => Output::Eml,
                        };
                        g.output_messages(&w.window, vec![row.id], row.subject, output);
                    }
                    "browser" => g.view_row_in_browser(&row),
                    "archive" => g.act_rows(vec![row], Target::Archive),
                    "delete" => g.act_rows(vec![row], Target::Trash),
                    "junk" => g.act_rows(vec![row], Target::Junk),
                    "links" => w.preview.links_btn.popup(),
                    _ => {
                        if !g.list.selected().is_some_and(|r| r.id == row.id) {
                            g.list.go_to(row.id);
                        }
                        if g.list.selected().is_some_and(|r| r.id == row.id) {
                            main.activate(arg);
                        }
                    }
                }
            });
            group.add_action(&action);
        }
        self.window.insert_action_group("win", Some(&group));
    }

    pub(crate) fn render(self: &Rc<Self>, gui: &Gui) {
        gui.render_in(&self.pane(), &self.row, self.choice.get(), Some(Rc::downgrade(self)), std::time::Duration::ZERO);
    }
}

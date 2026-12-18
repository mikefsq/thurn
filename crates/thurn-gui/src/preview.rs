//! Shared message preview for the main pane and standalone reader windows.

use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use std::{cell::RefCell, rc::Rc};
use thurn_core::crypto::Tone;
use thurn_render::{Kind, Link, Rendered};

/// HTML readers are read-only. Route commands to this pane even when the
/// popover has focus. Never expose the browser's navigation or download menu.
#[cfg(has_html_view)]
pub fn reader_actions(widget: &gtk::Box, copy: impl Fn() + 'static, select_all: impl Fn() + 'static) {
    let group = gio::SimpleActionGroup::new();
    let action = gio::SimpleAction::new("copy", None);
    action.connect_activate(move |_, _| copy());
    group.add_action(&action);
    let action = gio::SimpleAction::new("select-all", None);
    action.connect_activate(move |_, _| select_all());
    group.add_action(&action);
    let disabled = gio::SimpleAction::new("disabled", None);
    disabled.set_enabled(false);
    group.add_action(&disabled);
    widget.insert_action_group("reader", Some(&group));
}

#[cfg(has_html_view)]
pub fn reader_menu(widget: &gtk::Box, x: f64, y: f64, selected: bool) {
    if !widget.is_mapped() { return; }
    let menu = gio::Menu::new();
    menu.append(Some("Cut"), Some("reader.disabled"));
    menu.append(Some("Copy"), Some(if selected { "reader.copy" } else { "reader.disabled" }));
    menu.append(Some("Paste"), Some("reader.disabled"));
    menu.append(Some("Select All"), Some("reader.select-all"));
    let pop = gtk::PopoverMenu::from_model(Some(&menu));
    pop.set_has_arrow(false);
    pop.set_parent(widget);
    pop.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
    pop.connect_closed(|p| {
        let weak = p.downgrade();
        glib::idle_add_local_once(move || {
            if let Some(p) = weak.upgrade() && p.parent().is_some() { p.unparent(); }
        });
    });
    pop.popup();
}

/// Reuse the heading. Only the first expansion builds children for this message.
#[derive(Default)]
struct Pending(RefCell<Option<Box<dyn FnOnce()>>>);

pub(crate) struct Section {
    pub bar: gtk::Expander,
    label: gtk::Label,
    pending: Rc<Pending>,
}

impl Section {
    fn new(child: &impl IsA<gtk::Widget>, class: &str) -> Self {
        let label = gtk::Label::builder().ellipsize(gtk::pango::EllipsizeMode::End)
            .hexpand(true).width_chars(20).xalign(0.0).build();
        let bar = gtk::Expander::builder().child(child).label_widget(&label)
            .css_classes([class]).visible(false).build();
        let pending = Rc::new(Pending::default());
        let on_expand = pending.clone();
        bar.connect_expanded_notify(move |bar| {
            if bar.is_expanded() {
                let build = on_expand.0.take();
                if let Some(build) = build { build(); }
            }
        });
        Self { bar, label, pending }
    }

    fn reset(&self) {
        self.pending.0.take();
        self.bar.set_expanded(false);
        self.bar.set_visible(false);
    }

    pub fn prepare(&self, summary: &str, build: impl FnOnce() + 'static) {
        self.bar.set_expanded(false);
        self.label.set_text(summary);
        self.pending.0.replace(Some(Box::new(build)));
        self.bar.set_visible(true);
    }
}

/// Buttons are permanent, but each callback belongs to exactly one message.
#[derive(Default)]
pub(crate) struct Action {
    pub button: gtk::Button,
    handler: RefCell<Option<glib::SignalHandlerId>>,
}

impl Action {
    pub fn reset(&self) {
        if let Some(id) = self.handler.take() { self.button.disconnect(id); }
        self.button.set_visible(false);
    }

    pub fn show(&self, title: &str) -> &gtk::Button {
        self.button.set_label(title);
        self.button.set_sensitive(true);
        self.button.set_visible(true);
        &self.button
    }

    pub fn bind(&self, f: impl Fn(&gtk::Button) + 'static) {
        debug_assert!(self.handler.borrow().is_none());
        self.handler.replace(Some(self.button.connect_clicked(f)));
    }
}

pub(crate) struct Banner {
    pub root: gtk::Box,
    pub label: gtk::Label,
    pub action: Action,
}

impl Banner {
    fn new() -> Self {
        let root = gtk::Box::builder().spacing(8).css_classes(["banner", "warn"]).visible(false).build();
        let label = gtk::Label::builder().wrap(true).xalign(0.0).build();
        let action = Action::default();
        root.append(&label);
        root.append(&action.button);
        Self { root, label, action }
    }

    pub fn show(&self, text: &str, title: &str) {
        self.label.set_text(text);
        self.action.show(title);
        self.root.set_visible(true);
    }
}

/// Dropping the last owner invalidates queued callbacks as well as the monitor.
#[derive(Default)]
pub(crate) struct ScanWatch {
    #[cfg(not(windows))]
    monitor: RefCell<Option<gio::FileMonitor>>,
    #[cfg(windows)]
    timer: RefCell<Option<glib::SourceId>>,
}

impl ScanWatch {
    #[cfg(not(windows))]
    pub fn listen(&self, path: std::path::PathBuf, update: Rc<dyn Fn() -> bool>) {
        let signal = gio::File::for_path(path);
        match signal.monitor_file(gio::FileMonitorFlags::NONE, gio::Cancellable::NONE) {
            Ok(monitor) => {
                monitor.connect_changed(move |monitor, _, _, _| {
                    if update() { monitor.cancel(); }
                });
                self.monitor.replace(Some(monitor));
            }
            Err(e) => log::warn!("Scan notifications unavailable: {e}"),
        }
    }

    // Windows GIO can miss timestamp-only changes. Watch the signal only
    // while a verdict is pending, and consult SQLite only when it changes.
    #[cfg(windows)]
    pub fn listen(self: &Rc<Self>, path: std::path::PathBuf, update: Rc<dyn Fn() -> bool>) {
        let modified = move || path.metadata().and_then(|m| m.modified()).ok();
        let mut last = modified();
        let weak = Rc::downgrade(self);
        let timer = glib::timeout_add_local(std::time::Duration::from_secs(1), move || {
            let Some(watch) = weak.upgrade() else { return glib::ControlFlow::Break };
            let now = modified();
            if now != last && update() {
                watch.timer.take();
                return glib::ControlFlow::Break;
            }
            last = now;
            glib::ControlFlow::Continue
        });
        self.timer.replace(Some(timer));
    }
}

impl Drop for ScanWatch {
    fn drop(&mut self) {
        #[cfg(not(windows))]
        if let Some(monitor) = self.monitor.take() { monitor.cancel(); }
        #[cfg(windows)]
        if let Some(timer) = self.timer.take() { timer.remove(); }
    }
}

fn update_labels<T>(parent: &gtk::Box, items: &[T], update: impl Fn(&gtk::Label, &T)) {
    let mut next = parent.first_child();
    for item in items {
        let label = next.take().and_downcast::<gtk::Label>().unwrap_or_else(|| {
            let label = gtk::Label::new(None);
            parent.append(&label);
            label
        });
        next = label.next_sibling();
        update(&label, item);
        label.set_visible(true);
    }
    while let Some(child) = next {
        next = child.next_sibling();
        child.set_visible(false);
    }
}

pub struct Preview {
    pub(crate) arm_read: std::cell::Cell<bool>,
    pub(crate) job: crate::reader::Job,
    pub root: gtk::Box,
    content: gtk::ScrolledWindow,
    #[cfg(has_webkit)]
    cover: gtk::Picture,
    #[cfg(has_webkit)]
    painted: gtk::WidgetPaintable,
    pub sender: gtk::Label,
    pub address: gtk::Label,
    pub to: gtk::Label,
    pub date: gtk::Label,
    pub subject: gtk::Label,
    pub tags: gtk::Box,
    pub banners: gtk::Box,
    warnings: gtk::Box,
    pub(crate) spam: Banner,
    pub(crate) scan: Banner,
    pub(crate) scan_watch: RefCell<Option<Rc<ScanWatch>>>,
    pub(crate) invite_controls: std::cell::OnceCell<Rc<crate::invitebar::Controls>>,
    pub invite: gtk::Box,
    pub text_btn: gtk::ToggleButton,
    pub html_btn: gtk::ToggleButton,
    /// the HTML as the sender designed it (only with WebKit)
    pub original_btn: gtk::ToggleButton,
    pub links_btn: gtk::MenuButton,
    links: Rc<RefCell<Vec<Link>>>,
    /// Display List-Unsubscribe destinations for inspection.
    pub unsub_btn: gtk::MenuButton,
    pub browser_btn: gtk::Button,
    pub attachments: gtk::FlowBox,
    pub(crate) rescan: Action,
    /// the attachments, folded to one line ("28 attachments · 1.1 MB: …")
    pub attach_bar: Section,
    pub text: gtk::TextView,
    pub images: gtk::Box,
    pub conversation: gtk::Box,
    pub conversation_bar: Section,
    /// "text" (text and HTML-as-text) or "html" (the rendered HTML view).
    pub stack: gtk::Stack,
    pub empty: gtk::Label,
    /// Track the current find query and match position in the message pane.
    pub find_bar: gtk::Box,
    pub find_entry: gtk::SearchEntry,
    pub find_prev: gtk::Button,
    pub find_next: gtk::Button,
    pub find_note: gtk::Label,
}

fn button(icon: &str, label: &str, action: &str) -> gtk::Button {
    let b = gtk::Button::new();
    let content = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    content.append(&gtk::Image::from_icon_name(icon));
    content.append(&gtk::Label::new(Some(label)));
    b.set_child(Some(&content));
    b.set_action_name(Some(action));
    b
}

pub(crate) fn open_link_button(target: &str) -> Option<gtk::Button> {
    let uri = glib::Uri::parse(target, glib::UriFlags::NONE).ok()?;
    if !matches!(uri.scheme().as_str(), "https" | "http") || uri.host().is_none() { return None; }
    let target = target.to_owned();
    let button = gtk::Button::with_label("Open in browser");
    button.connect_clicked(move |b| {
        if let Err(error) = gio::AppInfo::launch_default_for_uri(&target, None::<&gio::AppLaunchContext>) {
            let window = b.root().and_downcast::<gtk::Window>();
            gtk::AlertDialog::builder().message("Could not open link").detail(error.to_string()).build().show(window.as_ref());
        }
    });
    Some(button)
}

impl Preview {
    pub fn new() -> Self {
        Self::build(false)
    }

    pub fn standalone() -> Self {
        Self::build(true)
    }

    fn build(standalone: bool) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.add_css_class("preview");

        let header = gtk::Box::new(gtk::Orientation::Vertical, 2);
        header.add_css_class("msg-header");
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let who = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let sender = gtk::Label::builder().xalign(0.0).css_classes(["sender"]).selectable(true)
            .ellipsize(gtk::pango::EllipsizeMode::End).build();
        let address = gtk::Label::builder().xalign(0.0).css_classes(["dim"]).selectable(true)
            .ellipsize(gtk::pango::EllipsizeMode::Middle).build();
        who.append(&sender);
        who.append(&address);
        who.set_hexpand(true);
        top.append(&who);
        if standalone {
            let actions = gtk::Box::new(gtk::Orientation::Horizontal, 4);
            for (icon, label, action) in [
                ("mail-reply-sender-symbolic", "Reply", "win.reply"),
                ("mail-reply-all-symbolic", "Reply All", "win.reply-all"),
                ("mail-forward-symbolic", "Forward", "win.forward"),
                ("folder-documents-symbolic", "Archive", "win.archive"),
                ("mail-mark-junk-symbolic", "Spam", "win.junk"),
                ("user-trash-symbolic", "Delete", "win.delete"),
            ] {
                actions.append(&button(icon, label, action));
            }
            top.append(&actions);
        }
        let to_line = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let to_label = gtk::Label::builder().label("To").css_classes(["dim"]).build();
        let to = gtk::Label::builder().xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).selectable(true).build();
        let date = gtk::Label::builder().xalign(1.0).css_classes(["dim"]).build();
        to_line.append(&to_label);
        to_line.append(&to);
        to_line.append(&date);
        let subject = gtk::Label::builder().xalign(0.0).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar)
            .css_classes(["subject"]).selectable(true).build();
        header.append(&top);
        header.append(&to_line);
        header.append(&subject);
        let tags = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        tags.set_visible(false);
        header.append(&tags);

        let banners = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let warnings = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let spam = Banner::new();
        let scan = Banner::new();
        scan.label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        scan.label.set_lines(3);
        scan.label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        banners.append(&warnings);
        banners.append(&spam.root);
        banners.append(&scan.root);
        let invite = gtk::Box::new(gtk::Orientation::Vertical, 4);
        invite.add_css_class("invite-bar");
        invite.set_visible(false);

        let tools = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        tools.add_css_class("msg-tools");
        let text_btn = gtk::ToggleButton::with_label("Text");
        // WebKit provides Clean and Original views. The fallback renders HTML as text.
        let html_btn = gtk::ToggleButton::with_label(if cfg!(has_html_view) { "Clean" } else { "HTML" });
        html_btn.set_group(Some(&text_btn));
        let original_btn = gtk::ToggleButton::with_label("Original");
        original_btn.set_group(Some(&text_btn));
        original_btn.set_visible(false);
        let switch = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        switch.add_css_class("linked");
        switch.append(&text_btn);
        switch.append(&html_btn);
        switch.append(&original_btn);
        let links_btn = gtk::MenuButton::builder().label("No links").build();
        let links = Rc::new(RefCell::new(Vec::<Link>::new()));
        let current = links.clone();
        // Both the button and View → Links request this popup through GTK.
        links_btn.set_create_popup_func(move |button| {
            let links = current.borrow();
            if !links.is_empty() && button.popover().is_none() {
                button.set_popover(Some(&Self::links_popup(&links)));
            }
        });
        links_btn.set_sensitive(false);
        let unsub_btn = gtk::MenuButton::builder().label("Unsubscribe…").visible(false).build();
        unsub_btn.set_tooltip_text(Some("Show unsubscribe options"));
        let browser_btn = gtk::Button::with_label("Open in Browser");
        browser_btn.set_action_name(Some("win.browser"));
        browser_btn.set_tooltip_text(Some("Open a sanitized copy with remote content and links disabled"));
        tools.append(&switch);
        tools.append(&links_btn);
        tools.append(&unsub_btn);
        tools.append(&browser_btn);

        let attachments = gtk::FlowBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .max_children_per_line(8)
            .row_spacing(4)
            .column_spacing(4)
            .css_classes(["attachments"])
            .build();
        let tray = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let rescan = Action::default();
        rescan.button.set_visible(false);
        rescan.button.set_halign(gtk::Align::Start);
        rescan.button.set_tooltip_text(Some("Check all attachments in this message with the current ClamAV signatures"));
        tray.append(&attachments);
        tray.append(&rescan.button);
        let attach_bar = Section::new(&tray, "attach-bar");

        let text = gtk::TextView::builder()
            .editable(false)
            .cursor_visible(false)
            .wrap_mode(gtk::WrapMode::WordChar)
            .left_margin(12)
            .right_margin(12)
            .top_margin(8)
            .bottom_margin(8)
            .css_classes(["body"])
            .build();
        let buf = text.buffer();
        let table = buf.tag_table();
        for tag in [
            gtk::TextTag::builder().name("strong").weight(700).build(),
            gtk::TextTag::builder().name("em").style(gtk::pango::Style::Italic).build(),
            gtk::TextTag::builder().name("code").family("monospace").build(),
            gtk::TextTag::builder().name("link").foreground("#3a7bd5").underline(gtk::pango::Underline::Single).build(),
            gtk::TextTag::builder().name("marker").foreground("#3a7bd5").scale(0.85).build(),
            gtk::TextTag::builder().name("dim").foreground("#888888").build(),
        ] {
            table.add(&tag);
        }
        let images = gtk::Box::new(gtk::Orientation::Vertical, 8);
        let conversation = gtk::Box::new(gtk::Orientation::Vertical, 2);
        let conversation_bar = Section::new(&conversation, "conversation");
        conversation_bar.label.add_css_class("conv-title");
        let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
        body.append(&text);
        body.append(&images);
        let scroll = gtk::ScrolledWindow::builder().child(&body).vexpand(true).hscrollbar_policy(gtk::PolicyType::Never).build();
        let stack = gtk::Stack::new();
        stack.set_vexpand(true);
        stack.set_height_request(96);
        stack.add_named(&scroll, Some("text"));

        let find_bar = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        find_bar.add_css_class("find-bar");
        find_bar.set_visible(false);
        let find_entry = gtk::SearchEntry::builder().placeholder_text("Find in this message").width_chars(30).build();
        let find_prev = gtk::Button::from_icon_name("go-up-symbolic");
        find_prev.set_tooltip_text(Some("Previous (Shift+Enter)"));
        let find_next = gtk::Button::from_icon_name("go-down-symbolic");
        find_next.set_tooltip_text(Some("Next (Enter)"));
        let find_note = gtk::Label::builder().css_classes(["dim"]).hexpand(true).xalign(0.0).build();
        let find_close = gtk::Button::from_icon_name("window-close-symbolic");
        find_close.add_css_class("flat");
        find_close.set_tooltip_text(Some("Close (Escape)"));
        for w in [find_entry.upcast_ref::<gtk::Widget>(), find_prev.upcast_ref(), find_next.upcast_ref(), find_note.upcast_ref(), find_close.upcast_ref()] {
            find_bar.append(w);
        }
        let fb = find_bar.clone();
        find_close.connect_clicked(move |_| fb.set_visible(false));

        // The split pane can be shorter than the combined headers and controls.
        // Give those rows their measured height and scroll the preview when necessary.
        let rows = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let content = gtk::ScrolledWindow::builder()
            .child(&rows)
            .vexpand(true)
            // A wide preview must never increase the minimum width of the
            // shared pane containing the search controls and message list.
            .hscrollbar_policy(gtk::PolicyType::Automatic)
            .build();
        content.set_visible(false);
        let empty = gtk::Label::builder().label("No message selected").css_classes(["dim"]).vexpand(true).build();
        #[cfg(has_webkit)]
        let (display, cover, painted) = {
            let display = gtk::Box::new(gtk::Orientation::Vertical, 0);
            let painted = gtk::WidgetPaintable::new(Some(&display));
            let overlay = gtk::Overlay::builder().child(&display).vexpand(true).build();
            let cover = gtk::Picture::builder().can_target(false).visible(false).content_fit(gtk::ContentFit::Fill).build();
            overlay.add_overlay(&cover);
            root.append(&overlay);
            (display, cover, painted)
        };
        #[cfg(not(has_webkit))]
        let display = &root;
        display.append(&empty);
        display.append(&content);
        for w in [header.upcast_ref::<gtk::Widget>(), banners.upcast_ref(), invite.upcast_ref(), tools.upcast_ref(), attach_bar.bar.upcast_ref(), find_bar.upcast_ref(), stack.upcast_ref(), conversation_bar.bar.upcast_ref()] {
            rows.append(w);
        }
        Self {
            arm_read: Default::default(),
            job: Default::default(),
            root,
            #[cfg(has_webkit)]
            cover,
            #[cfg(has_webkit)]
            painted,
            content,
            sender,
            address,
            to,
            date,
            subject,
            tags,
            banners,
            warnings,
            spam,
            scan,
            scan_watch: RefCell::default(),
            invite_controls: Default::default(),
            invite,
            text_btn,
            html_btn,
            original_btn,
            links_btn,
            links,
            unsub_btn,
            browser_btn,
            attachments,
            rescan,
            attach_bar,
            text,
            images,
            conversation,
            conversation_bar,
            stack,
            find_bar,
            find_entry,
            find_prev,
            find_next,
            find_note,
            empty,
        }
    }

    pub fn scroll_to_top(&self) {
        self.content.vadjustment().set_value(0.0);
    }

    // Keep the old headers and body at their current scroll position while
    // the worker checks the local store. Don't act on the old message.
    pub fn hold_content(&self) {
        self.content.set_can_target(false);
        self.scan_watch.take();
    }

    pub fn holding_content(&self) -> bool {
        !self.content.can_target()
    }

    #[cfg(all(target_os = "macos", has_html_view))]
    pub fn show_html_loading(&self) {
        self.job.cancel();
        // Unmapping the GTK container would take the native loading surface
        // with it. Keep its allocation and hide the previous header/actions.
        self.content.set_sensitive(false);
        self.content.set_opacity(0.0);
        self.scan_watch.take();
        self.clear_links();
    }

    /// WebKit needs a mapped viewport to paint, even when switching from
    /// text or a status screen. Cover the whole preview until the swap.
    #[cfg(has_webkit)]
    pub fn stage_html(&self, background: gdk::RGBA) {
        if !self.cover.get_visible() {
            let (w, h) = (self.root.width().max(1), self.root.height().max(1));
            let snap = gtk::Snapshot::new();
            snap.append_color(&background, &gtk::graphene::Rect::new(0., 0., w as f32, h as f32));
            self.painted.current_image().snapshot(&snap, w.into(), h.into());
            self.cover.set_paintable(snap.to_paintable(None).as_ref());
            self.cover.set_visible(true);
        }
        self.content.set_can_target(false);
        self.empty.set_visible(false);
        self.content.set_visible(true);
        self.stack.set_visible_child_name("html");
    }

    #[cfg(has_webkit)]
    fn uncover(&self) {
        self.cover.set_visible(false);
        self.cover.set_paintable(gdk::Paintable::NONE);
    }

    pub fn show_status(&self, message: &str) {
        self.job.cancel();
        self.reset_actions();
        self.clear_invite();
        self.content.set_visible(false);
        self.clear_links();
        self.set_images(&[]);
        self.clear_attachments();
        self.clear_conversation();
        self.empty.set_text(message);
        self.empty.set_visible(true);
        #[cfg(has_webkit)]
        self.uncover();
    }

    pub fn show_content(&self) {
        self.empty.set_visible(false);
        if self.holding_content() {
            self.scroll_to_top();
            self.content.set_can_target(true);
        }
        #[cfg(all(target_os = "macos", has_html_view))]
        {
            self.content.set_opacity(1.0);
            self.content.set_sensitive(true);
        }
        self.content.set_visible(true);
        #[cfg(has_webkit)]
        self.uncover();
    }

    /// The message's tags: (name, color).
    pub fn set_tags(&self, tags: &[(String, String)]) {
        self.tags.set_visible(!tags.is_empty());
        update_labels(&self.tags, tags, |l, (name, color)| {
            l.set_markup(&format!(
                "<span background=\"{color}\" foreground=\"#ffffff\"> {} </span>",
                glib::markup_escape_text(name)
            ));
            l.add_css_class("tag-chip");
        });
    }

    fn reset_actions(&self) {
        self.scan_watch.take();
        for banner in [&self.scan, &self.spam] {
            banner.action.reset();
            banner.root.set_visible(false);
        }
    }

    pub fn set_banners(&self, lines: &[(Tone, String)]) {
        self.reset_actions();
        update_labels(&self.warnings, lines, |l, (tone, text)| {
            let (mark, class) = match tone {
                Tone::Good => ("✔", "good"),
                Tone::Warn => ("!", "warn"),
                Tone::Bad => ("✘", "bad"),
            };
            l.set_text(&format!("{mark}  {text}"));
            l.set_xalign(0.0);
            l.set_wrap(true);
            l.set_wrap_mode(gtk::pango::WrapMode::WordChar);
            l.set_css_classes(&["banner", class]);
        });
        self.banners.set_visible(!lines.is_empty());
    }

    pub fn set_text(&self, r: &Rendered, note: Option<&str>) {
        let buf = self.text.buffer();
        buf.set_text("");
        let mut end = buf.end_iter();
        if let Some(n) = note {
            buf.insert_with_tags_by_name(&mut end, &format!("{n}\n\n"), &["dim"]);
        }
        for (i, line) in r.lines.iter().enumerate() {
            for (t, k) in line {
                let tag = match k {
                    Kind::Plain => None,
                    Kind::Strong => Some("strong"),
                    Kind::Emphasis => Some("em"),
                    Kind::Code => Some("code"),
                    Kind::Link(_) => Some("link"),
                    Kind::Marker(_) => Some("marker"),
                    Kind::Image => Some("dim"),
                };
                match tag {
                    Some(tag) => buf.insert_with_tags_by_name(&mut end, t, &[tag]),
                    None => buf.insert(&mut end, t),
                }
            }
            if i + 1 < r.lines.len() {
                buf.insert(&mut end, "\n");
            }
        }
        buf.place_cursor(&buf.start_iter());
        // Remeasure after layout so GTK reports the new content height.
        let t = self.text.clone();
        glib::idle_add_local_once(move || t.queue_resize());
    }

    /// Invalidate the popup even when navigation leaves the reader on a status message.
    fn clear_links(&self) {
        if self.links_btn.popover().is_some() {
            self.links_btn.set_popover(gtk::Popover::NONE);
        }
        self.links.take();
        self.links_btn.set_sensitive(false);
    }

    /// Show the count and any warning immediately. GTK builds the rows on demand.
    pub fn set_links(&self, links: Vec<Link>) {
        // Changing the display format can also replace the current link list.
        self.clear_links();
        self.links_btn.set_label(&match links.len() {
            0 => "No links".to_string(),
            1 => "1 Link".to_string(),
            n => format!("{n} Links"),
        });
        let warn = links.iter().any(|l| !l.warnings.is_empty());
        if warn {
            self.links_btn.add_css_class("warn");
        } else {
            self.links_btn.remove_css_class("warn");
        }
        if !links.is_empty() {
            self.links.replace(links);
            self.links_btn.set_sensitive(true);
        }
    }

    fn links_popup(links: &[Link]) -> gtk::Popover {
        let list = gtk::Box::new(gtk::Orientation::Vertical, 6);
        list.add_css_class("links");
        list.append(&gtk::Label::builder().label("Check the destination before opening a link.").xalign(0.0).css_classes(["dim"]).build());
        for l in links {
            let row = gtk::Box::new(gtk::Orientation::Vertical, 1);
            let head = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            let title = if l.text.is_empty() { format!("[{}]", l.n) } else { format!("[{}]  “{}”", l.n, l.text) };
            head.append(&gtk::Label::builder().label(title).xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).build());
            let copy = gtk::Button::with_label("Copy");
            let target = l.target.clone();
            copy.connect_clicked(move |b| b.clipboard().set_text(&target));
            head.append(&copy);
            if let Some(open) = open_link_button(&l.target) { head.append(&open); }
            row.append(&head);
            let goes = gtk::Label::builder().xalign(0.0).wrap(true).wrap_mode(gtk::pango::WrapMode::Char).selectable(true).max_width_chars(80).build();
            let esc = |s: &str| glib::markup_escape_text(s).to_string();
            let marked = match l.target.split_once(&l.host).filter(|_| !l.host.is_empty()) {
                Some((a, b)) => format!("→ {}<b>{}</b>{}", esc(a), esc(&l.host), esc(b)),
                None => format!("→ {}", esc(&l.target)),
            };
            goes.set_markup(&marked);
            row.append(&goes);
            if !l.wrappers.is_empty() {
                row.append(&gtk::Label::builder().label(format!("unwrapped from {}", l.wrappers.join(", "))).xalign(0.0).css_classes(["dim"]).build());
            }
            if let Some(u) = &l.host_unicode {
                row.append(&gtk::Label::builder().label(format!("site {} (written as {u})", l.host)).xalign(0.0).css_classes(["dim"]).build());
            }
            for w in &l.warnings {
                row.append(&gtk::Label::builder().label(format!("⚠ {w}")).xalign(0.0).wrap(true).css_classes(["warn"]).build());
            }
            list.append(&row);
            list.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        }
        let scroll = gtk::ScrolledWindow::builder()
            .child(&list)
            .propagate_natural_height(true)
            .max_content_height(500)
            .min_content_width(520)
            .build();
        gtk::Popover::builder().child(&scroll).build()
    }

    /// Show images embedded in the message without requesting remote resources.
    pub fn set_images(&self, images: &[(String, gdk::Texture)]) {
        while let Some(c) = self.images.first_child() {
            self.images.remove(&c);
        }
        for (name, tex) in images {
            let pic = gtk::Picture::for_paintable(tex);
            pic.set_can_shrink(true);
            pic.set_content_fit(gtk::ContentFit::ScaleDown);
            pic.set_halign(gtk::Align::Start);
            pic.set_tooltip_text(Some(name));
            pic.set_margin_start(12);
            pic.set_size_request(-1, (tex.height()).min(600));
            self.images.append(&pic);
        }
    }
}

pub fn size_text(bytes: usize) -> String {
    let kb = bytes.div_ceil(1024);
    if kb >= 1024 { format!("{:.1} MB", kb as f64 / 1024.0) } else { format!("{kb} KB") }
}

pub fn attachment_tile(
    name: &str,
    content_type: &str,
    size: usize,
    on_server: bool,
    open: impl Fn() + 'static,
    save_as: impl Fn() + 'static,
    drag_file: impl Fn() -> Option<gio::File> + 'static,
) -> gtk::Widget {
    let tile = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    tile.add_css_class("attachment");
    let icon = gio::content_type_get_icon(&gio::content_type_from_mime_type(content_type).unwrap_or_else(|| content_type.into()));
    tile.append(&gtk::Image::from_gicon(&icon));
    let save_only = thurn_core::attachments::save_only(name, content_type);
    let mut size = size_text(size);
    if save_only { size.push_str(" · Save only"); }
    let label = gtk::Label::builder().label(format!("{name}\n{size}{}", if on_server { " · on the server" } else { "" })).xalign(0.0).build();
    tile.append(&label);
    tile.set_tooltip_text(Some(if save_only {
        "This file could run code. Choose Save As from the attachment menu."
    } else {
        "Double-click to open, right-click to save, or drag to a folder"
    }));

    let open = std::rc::Rc::new(open);
    let click = gtk::GestureClick::new();
    let o = open.clone();
    click.connect_pressed(move |_, n, _, _| {
        if n == 2 {
            o();
        }
    });
    if !save_only { tile.add_controller(click); }

    let menu = gtk::Box::new(gtk::Orientation::Vertical, 2);
    let open_b = gtk::Button::with_label("Open");
    let save_b = gtk::Button::with_label("Save As…");
    open_b.add_css_class("flat");
    save_b.add_css_class("flat");
    if !save_only { menu.append(&open_b); }
    menu.append(&save_b);
    let pop = gtk::Popover::builder().child(&menu).has_arrow(false).build();
    pop.set_parent(&tile);
    // The popover owns both buttons. Their callbacks must not keep it alive.
    let open_menu = pop.downgrade();
    open_b.connect_clicked(move |_| {
        if let Some(menu) = open_menu.upgrade() {
            menu.popdown();
        }
        open();
    });
    let save_menu = pop.downgrade();
    save_b.connect_clicked(move |_| {
        if let Some(menu) = save_menu.upgrade() {
            menu.popdown();
        }
        save_as();
    });
    let right = gtk::GestureClick::builder().button(3).build();
    right.connect_pressed(move |_, _, x, y| {
        pop.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
        pop.popup();
    });
    tile.add_controller(right);
    if save_only { return tile.upcast(); }

    // Materialize the private temporary file only when a drag starts.
    let drag = gtk::DragSource::new();
    drag.set_actions(gdk::DragAction::COPY);
    drag.connect_prepare(move |_, _, _| {
        let file = drag_file()?;
        Some(gdk::ContentProvider::for_value(&gdk::FileList::from_array(&[file]).to_value()))
    });
    tile.add_controller(drag);
    tile.upcast()
}

/// Collapse quoted text in conversations because adjacent messages already contain the original.
pub fn fold_quotes(r: &Rendered) -> Rendered {
    let mut out = Rendered { links: r.links.clone(), lines: vec![] };
    let mut quoted = 0;
    let flush = |out: &mut Rendered, n: &mut usize| {
        if *n > 0 {
            out.lines.push(vec![(format!("… {} quoted line{}", n, if *n == 1 { "" } else { "s" }), Kind::Image)]);
            *n = 0;
        }
    };
    for line in &r.lines {
        let text: String = line.iter().map(|(t, _)| t.as_str()).collect();
        if text.trim_start().starts_with('>') {
            quoted += 1;
        } else {
            flush(&mut out, &mut quoted);
            out.lines.push(line.clone());
        }
    }
    flush(&mut out, &mut quoted);
    out
}

/// One folded message of the conversation: (id, "Sender · date · subject").
pub type Jump = std::rc::Rc<dyn Fn(i64)>;

impl Preview {
    pub fn clear_attachments(&self) {
        self.rescan.reset();
        self.attach_bar.reset();
        while let Some(c) = self.attachments.first_child() {
            self.attachments.remove(&c);
        }
    }

    pub fn clear_conversation(&self) {
        self.conversation_bar.reset();
        while let Some(c) = self.conversation.first_child() {
            self.conversation.remove(&c);
        }
    }

    /// Expand conversation messages inline with their quoted history collapsed.
    pub fn populate_conversation(container: &gtk::Box, others: &[(i64, String, bool)], paths: thurn_core::Paths, jump: Jump) {
        for (id, title, unread) in others {
            let head = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            let l = gtk::Label::builder().label(title).xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).build();
            if *unread {
                l.add_css_class("unread");
            }
            head.append(&l);
            let open = gtk::Button::with_label("Open");
            open.add_css_class("flat");
            open.set_tooltip_text(Some("Show this message in the list"));
            let (jump, id2) = (jump.clone(), *id);
            open.connect_clicked(move |_| jump(id2));
            head.append(&open);
            let exp = gtk::Expander::builder().label_widget(&head).build();
            exp.add_css_class("conv-item");
            let (paths, id3) = (paths.clone(), *id);
            let job = crate::reader::Job::default();
            exp.connect_expanded_notify(move |e| {
                if !e.is_expanded() {
                    job.cancel();
                    e.set_child(gtk::Widget::NONE);
                    return;
                }
                if e.child().is_some() {
                    return;
                }
                let tv = gtk::TextView::builder()
                    .editable(false)
                    .cursor_visible(false)
                    .wrap_mode(gtk::WrapMode::WordChar)
                    .left_margin(16)
                    .right_margin(12)
                    .top_margin(4)
                    .bottom_margin(8)
                    .css_classes(["body"])
                    .build();
                tv.buffer().set_text("Loading message…");
                e.set_child(Some(&tv));
                let weak = tv.downgrade();
                let paths = paths.clone();
                let cancel = job.start();
                glib::spawn_future_local(async move {
                    let flag = cancel.clone();
                    let result = gio::spawn_blocking(move || crate::reader::conversation(&paths, id3, &flag)).await;
                    if cancel.load(std::sync::atomic::Ordering::Acquire) { return; }
                    let Some(tv) = weak.upgrade() else { return };
                    match result {
                        Ok(Ok(Some(r))) => Preview::text_only(&tv)(&fold_quotes(&r)),
                        Ok(Ok(None)) => tv.buffer().set_text("(not downloaded yet)"),
                        _ => tv.buffer().set_text("Couldn’t read this message"),
                    }
                });
            });
            container.append(&exp);
        }
    }

    fn text_only(tv: &gtk::TextView) -> impl Fn(&Rendered) + '_ {
        let buf = tv.buffer();
        let table = buf.tag_table();
        for tag in [
            gtk::TextTag::builder().name("strong").weight(700).build(),
            gtk::TextTag::builder().name("em").style(gtk::pango::Style::Italic).build(),
            gtk::TextTag::builder().name("link").foreground("#3a7bd5").underline(gtk::pango::Underline::Single).build(),
            gtk::TextTag::builder().name("dim").foreground("#888888").build(),
        ] {
            table.add(&tag);
        }
        move |r: &Rendered| {
            let buf = tv.buffer();
            buf.set_text("");
            let mut end = buf.end_iter();
            for (i, line) in r.lines.iter().enumerate() {
                for (t, k) in line {
                    match k {
                        Kind::Strong => buf.insert_with_tags_by_name(&mut end, t, &["strong"]),
                        Kind::Emphasis => buf.insert_with_tags_by_name(&mut end, t, &["em"]),
                        Kind::Link(_) | Kind::Marker(_) => buf.insert_with_tags_by_name(&mut end, t, &["link"]),
                        Kind::Image => buf.insert_with_tags_by_name(&mut end, t, &["dim"]),
                        _ => buf.insert(&mut end, t),
                    }
                }
                if i + 1 < r.lines.len() {
                    buf.insert(&mut end, "\n");
                }
            }
        }
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    #[test]
    #[ignore = "requires a GTK display"]
    fn preview_reuses_labels_and_invalidates_previous_actions() {
        gtk::init().unwrap();
        let p = Preview::new();
        p.set_banners(&[(Tone::Bad, "First".into()), (Tone::Warn, "Extra".into())]);
        p.set_tags(&[("Important".into(), "#aa0033".into())]);
        let tag = p.tags.first_child().unwrap();
        let warning = p.warnings.first_child().unwrap();
        p.spam.show("Spam", "Not Spam");
        let clicks = Rc::new(std::cell::Cell::new(0));
        let first = clicks.clone();
        p.spam.action.bind(move |_| first.set(100));
        let watch = Rc::new(ScanWatch::default());
        let active = Rc::downgrade(&watch);
        p.scan_watch.replace(Some(watch));
        p.show_status("Loading");
        assert!(active.upgrade().is_none());
        p.set_tags(&[]);
        p.set_banners(&[(Tone::Good, "Second".into())]);
        p.set_tags(&[("Later".into(), "#335533".into())]);
        assert_eq!(p.tags.first_child().unwrap(), tag);
        assert_eq!(p.warnings.first_child().unwrap(), warning);
        assert!(warning.has_css_class("good") && !warning.has_css_class("bad"));
        assert!(!warning.next_sibling().unwrap().get_visible());
        p.spam.show("Junk", "Not Spam");
        let second = clicks.clone();
        p.spam.action.bind(move |_| second.set(second.get() + 1));
        p.spam.action.button.emit_clicked();
        assert_eq!(clicks.get(), 1);
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn links_popup_is_lazy_and_scoped_to_the_current_message() {
        gtk::init().unwrap();
        let p = Preview::new();
        let window = gtk::Window::builder().child(&p.root).default_width(900).default_height(600).build();
        let mut link = thurn_render::links::inspect(1, "Example", "https://example.org/");
        link.warnings.push("Check this link".into());
        p.set_links(vec![link]);
        p.show_content();
        window.present();
        while glib::MainContext::default().iteration(false) {}
        let button = &p.links_btn;
        assert_eq!(button.label().as_deref(), Some("1 Link"));
        assert!(button.is_sensitive() && button.has_css_class("warn"));
        assert!(button.popover().is_none());
        button.popup();
        let first = button.popover().expect("View → Links creates the popup");
        button.popdown();
        button.popup();
        assert_eq!(button.popover().as_ref(), Some(&first));
        p.show_status("Loading message…");
        assert!(button.popover().is_none() && !button.is_sensitive());
        assert!(p.links.borrow().is_empty());
        p.set_links(vec![thurn_render::links::inspect(1, "Next", "https://example.net/")]);
        p.show_content();
        assert!(!button.has_css_class("warn") && button.popover().is_none());
        button.popup();
        assert_ne!(button.popover().unwrap(), first);
        p.set_links(vec![]);
        assert_eq!(button.label().as_deref(), Some("No links"));
        assert!(button.popover().is_none() && !button.is_sensitive());
        window.close();
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires a GTK display"]
    fn attachment_tiles_only_offer_safe_actions() {
        gtk::init().unwrap();
        for (name, mime, can_open) in [
            ("photo.png", "image/png", true),
            ("report.pdf", "application/pdf", true),
            ("link.desktop", "text/plain", false),
            ("report.pdf", "application/x-shellscript", false),
        ] {
            let tile = attachment_tile(name, mime, 128, false, || {}, || {}, || None);
            let popover = tile.last_child().unwrap().downcast::<gtk::Popover>().unwrap();
            let menu = popover.child().unwrap();
            let save = menu.last_child().unwrap().downcast::<gtk::Button>().unwrap();
            assert_eq!(save.label().as_deref(), Some("Save As…"));
            assert_eq!(save.prev_sibling().is_some(), can_open);
            let controllers = tile.observe_controllers();
            let has_drag = (0..controllers.n_items()).any(|i| controllers.item(i).unwrap().is::<gtk::DragSource>());
            assert_eq!(has_drag, can_open);
        }
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn removing_attachment_tiles_releases_menu_callbacks() {
        gtk::init().unwrap();
        let tray = gtk::FlowBox::new();
        let message = std::rc::Rc::new(());
        for _ in 0..32 {
            let open = message.clone();
            let save = message.clone();
            tray.append(&attachment_tile(
                "item.pdf", "application/pdf", 2048, false,
                move || { let _ = &open; },
                move || { let _ = &save; },
                || None,
            ));
            assert!(std::rc::Rc::strong_count(&message) > 1);
            tray.remove(&tray.first_child().unwrap());
            assert_eq!(std::rc::Rc::strong_count(&message), 1);
        }
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn switching_senders_keeps_the_preview_within_the_mail_pane() {
        gtk::init().unwrap();
        let main = Preview::new();
        let who = main.sender.parent().unwrap();
        assert!(who.next_sibling().is_none());
        let p = Preview::standalone();
        p.show_content();
        let minimum = || p.root.measure(gtk::Orientation::Horizontal, -1).0;
        let width = minimum().max(940);
        let actions = p.sender.parent().unwrap().next_sibling().unwrap();
        assert_eq!(actions.observe_children().n_items(), 6);
        for length in [5, 180, 5] {
            p.sender.set_text(&"W".repeat(length));
            p.address.set_text(&format!("{}@example.org", "a".repeat(length)));
            p.subject.set_text(&"s".repeat(length));
            assert!(minimum() <= width, "header requires {}px in a {width}px pane", minimum());
            p.root.allocate(width, 640, -1, None);
            let bounds = actions.compute_bounds(&p.root).unwrap();
            assert!(bounds.width() > 0.0 && bounds.x() + bounds.width() <= width as f32);
            assert_eq!(p.content.hadjustment().upper(), p.content.hadjustment().page_size());
        }
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn scan_warning_and_invitation_have_separate_rows_in_a_short_pane() {
        gtk::init().unwrap();
        let preview = Preview::new();
        let scan = gtk::Button::with_label("Scan");
        let warning = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        warning.append(&gtk::Label::new(Some("Attachments haven’t been scanned.")));
        warning.append(&scan);
        let heading = gtk::Label::new(Some("Invitation from the organizer"));
        let guests = gtk::Label::new(Some(&"Guest (no answer yet), ".repeat(70)));
        guests.set_wrap(true);
        preview.invite.append(&heading);
        preview.invite.append(&guests);
        preview.invite.set_visible(true);
        preview.show_content();
        preview.root.allocate(900, 220, -1, None);
        preview.banners.append(&warning);
        preview.root.allocate(900, 220, -1, None);

        let bounds = |w: &gtk::Widget| w.compute_bounds(&preview.root).unwrap();
        let scan_bounds = bounds(scan.upcast_ref());
        assert!(scan_bounds.height() > 0.0);
        assert!(scan_bounds.y() + scan_bounds.height() <= bounds(heading.upcast_ref()).y());
        assert!(preview.stack.height() >= 96);
        let scroll = preview.content.vadjustment();
        assert!(scroll.upper() > scroll.page_size());
        let body = bounds(preview.stack.upcast_ref());
        scroll.set_value(scroll.upper());
        assert!(body.y() >= scroll.value() as f32);
        assert!(body.y() + body.height() - scroll.value() as f32 <= scroll.page_size() as f32);
        preview.scroll_to_top();
        assert_eq!(scroll.value(), 0.0);

        preview.root.allocate(900, 900, -1, None);
        assert_eq!(scroll.upper(), scroll.page_size());
    }
}

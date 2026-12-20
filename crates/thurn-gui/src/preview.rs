//! Shared message preview for the main pane and standalone reader windows.

use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use std::{cell::RefCell, rc::Rc};
use thurn_core::crypto::Tone;
use thurn_render::{Kind, Link, Rendered};

/// HTML readers are read-only. Route commands to this pane even when the
/// popover has focus. Never expose the browser's navigation or download menu.
#[cfg(feature = "blitz")]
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

#[cfg(feature = "blitz")]
pub fn reader_menu(widget: &gtk::Box, x: f64, y: f64, selected: bool) {
    if !widget.is_mapped() { return; }
    let menu = gio::Menu::new();
    menu.append(Some("Cut"), Some("reader.disabled"));
    menu.append(Some("Copy"), Some(if selected { "reader.copy" } else { "reader.disabled" }));
    menu.append(Some("Paste"), Some("reader.disabled"));
    menu.append(Some("Select All"), Some("reader.select-all"));
    let pop = gtk::PopoverMenu::from_model(Some(&menu));
    pop.set_has_arrow(false);
    crate::dialogs::attach_popover(pop.upcast_ref(), widget, None);
    crate::popup_at(&pop, widget.upcast_ref(), widget, x, y);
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
    fn new(class: &str) -> Self {
        let label = gtk::Label::builder().ellipsize(gtk::pango::EllipsizeMode::End)
            .hexpand(true).width_chars(20).xalign(0.0).build();
        let bar = gtk::Expander::builder().label_widget(&label)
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

struct SenderInfo {
    root: gtk::Box,
    summary: gtk::Label,
    why: gtk::MenuButton,
    detail: gtk::Label,
}

impl SenderInfo {
    fn new() -> Self {
        let root = gtk::Box::builder().spacing(8).visible(false).build();
        let label = || gtk::Label::builder().wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar).xalign(0.).build();
        let summary = label();
        let detail = label();
        detail.add_css_class("links");
        detail.set_max_width_chars(54);
        let pop = gtk::Popover::builder().child(&detail).build();
        let why = gtk::MenuButton::builder().label("Why?").popover(&pop).css_classes(["flat"]).build();
        why.set_tooltip_text(Some("Explain the sender checks for this message"));
        root.append(&summary);
        root.append(&why);
        Self { root, summary, why, detail }
    }

    fn reset(&self) {
        self.why.popdown();
        self.root.set_visible(false);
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
    pub(super) content: gtk::ScrolledWindow,
    pub sender: gtk::Label,
    pub address: gtk::Label,
    logo: gtk::Image,
    pub account: gtk::Label,
    account_key: RefCell<Option<String>>,
    pub to: gtk::Label,
    pub date: gtk::Label,
    pub subject: gtk::Label,
    pub tags: gtk::Box,
    pub banners: gtk::Box,
    warnings: gtk::Box,
    sender_info: SenderInfo,
    pub(crate) spam: Banner,
    pub(crate) scan: Banner,
    pub(crate) scan_watch: RefCell<Option<Rc<ScanWatch>>>,
    pub(crate) invite_controls: std::cell::OnceCell<Rc<crate::invitebar::Controls>>,
    pub invite: gtk::Box,
    pub text_btn: gtk::ToggleButton,
    pub html_btn: gtk::ToggleButton,
    /// Preserve the sender’s HTML layout.
    pub original_btn: gtk::ToggleButton,
    #[cfg(feature = "blitz")]
    pub(crate) colors: Action,
    pub links_btn: gtk::MenuButton,
    links: Rc<RefCell<Vec<Link>>>,
    pub more: gtk::MenuButton,
    /// Display List-Unsubscribe destinations for inspection.
    pub unsub_btn: gtk::MenuButton,
    pub browser_btn: gtk::Button,
    pub shared: gtk::Box,
    pub attachments: gtk::FlowBox,
    pub(crate) rescan: Action,
    pub(crate) save_all: gtk::Button,
    /// the attachments, folded to one line ("28 attachments · 1.1 MB: …")
    pub attach_bar: Section,
    pub conversation_files: gtk::Button,
    pub text: gtk::TextView,
    pub images: gtk::Box,
    pub conversation: gtk::Box,
    pub conversation_bar: Section,
    pub conversation_count: std::cell::Cell<usize>,
    /// "text" (text and HTML-as-text) or "html" (the rendered HTML view).
    pub stack: gtk::Stack,
    pub empty: gtk::Label,
    pub retry: gtk::Button,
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

fn open_link_button(link: &Link) -> Option<gtk::Button> {
    let uri = glib::Uri::parse(&link.target, glib::UriFlags::NONE).ok()?;
    if !matches!(uri.scheme().as_str(), "https" | "http") || link.host.is_empty() || uri.host().is_none() { return None; }
    let target = link.target.clone();
    let question = format!("Open a link to {}?", link.host);
    let warnings = link.warnings.join("\n");
    let button = gtk::Button::with_label(if warnings.is_empty() { "Open Link" } else { "Open Link…" });
    button.connect_clicked(move |b| {
        let Some(window) = b.root().and_downcast::<gtk::Window>() else { return };
        let parent = window.downgrade();
        let url = target.clone();
        let launch = move || {
            if let Some(parent) = parent.upgrade()
                && let Err(error) = gio::AppInfo::launch_default_for_uri(&url, None::<&gio::AppLaunchContext>) {
                gtk::AlertDialog::builder().message("Could not open link").detail(error.to_string()).build().show(Some(&parent));
            }
        };
        if warnings.is_empty() {
            launch();
        } else {
            crate::dialogs::confirm(&window, &question, &warnings, "Open Link", launch);
        }
    });
    Some(button)
}

/// Both a clicked link and the message inspector lead with the parsed host.
/// Never find the host by highlighting a substring of a sender-supplied URL.
pub(super) fn link_details(link: &Link) -> (gtk::Box, gtk::Button) {
    let row = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let label = |text: &str| gtk::Label::builder().label(text).xalign(0.0).wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar).max_width_chars(70).build();
    let host = if link.host.is_empty() { "No web host" } else { &link.host };
    let title = if link.n == 0 { host.to_owned() } else { format!("[{}]  {host}", link.n) };
    let heading = label(&title);
    heading.add_css_class("link-host");
    row.append(&heading);
    for warning in &link.warnings {
        let warning = label(&format!("⚠ {warning}"));
        warning.add_css_class("warn");
        row.append(&warning);
    }
    if !link.text.is_empty() && link.text != link.target {
        let text = label(&format!("Link text: {}", thurn_core::terminal_text(&link.text, false)));
        text.set_lines(2);
        text.set_ellipsize(gtk::pango::EllipsizeMode::End);
        text.add_css_class("dim");
        row.append(&text);
    }
    let url = label(&link.target);
    url.set_selectable(true);
    row.append(&url);
    if !link.wrappers.is_empty() {
        row.append(&label(&format!("Unwrapped from {}", link.wrappers.join(", "))));
    }
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let copied = label("");
    copied.add_css_class("dim");
    copied.set_hexpand(true);
    actions.append(&copied);
    let copy = gtk::Button::with_label("Copy Address");
    let target = link.target.clone();
    copy.connect_clicked(move |button| {
        button.clipboard().set_text(&target);
        copied.set_text("Address copied");
    });
    actions.append(&copy);
    if let Some(open) = open_link_button(link) { actions.append(&open); }
    row.append(&actions);
    (row, copy)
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
        let sender = gtk::Label::builder().xalign(0.0).hexpand(true).css_classes(["sender"]).selectable(true)
            .ellipsize(gtk::pango::EllipsizeMode::End).build();
        top.append(&sender);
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
        let address_line = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let address = gtk::Label::builder().xalign(0.0).hexpand(true).css_classes(["dim"]).selectable(true)
            .ellipsize(gtk::pango::EllipsizeMode::Middle).build();
        let account = gtk::Label::builder().visible(false).xalign(1.0).max_width_chars(32)
            .single_line_mode(true).ellipsize(gtk::pango::EllipsizeMode::Middle).build();
        address_line.append(&address);
        address_line.append(&account);
        let to_line = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let to_label = gtk::Label::builder().label("To").css_classes(["dim"]).build();
        let to = gtk::Label::builder().xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).selectable(true).build();
        let date = gtk::Label::builder().xalign(1.0).css_classes(["dim"]).build();
        to_line.append(&to_label);
        to_line.append(&to);
        to_line.append(&date);
        let subject_line = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let subject = gtk::Label::builder().xalign(0.0).hexpand(true).wrap(true).wrap_mode(gtk::pango::WrapMode::WordChar)
            .css_classes(["subject"]).selectable(true).build();
        subject_line.append(&subject);
        let conversation_bar = Section::new("conv-title");
        conversation_bar.bar.set_valign(gtk::Align::Start);
        conversation_bar.bar.set_hexpand(false);
        conversation_bar.label.set_width_chars(1);
        conversation_bar.bar.set_tooltip_text(Some("Show conversation"));
        conversation_bar.bar.connect_expanded_notify(|bar| {
            bar.set_tooltip_text(Some(if bar.is_expanded() { "Hide conversation" } else { "Show conversation" }));
        });
        subject_line.append(&conversation_bar.bar);
        // A checked brand logo sits beside the sender's name and address.
        let logo = gtk::Image::builder().pixel_size(crate::brand::SIZE).visible(false).valign(gtk::Align::Center)
            .css_classes(["brand-logo"]).overflow(gtk::Overflow::Hidden).build();
        let names = gtk::Box::new(gtk::Orientation::Vertical, 2);
        names.set_hexpand(true);
        names.append(&top);
        names.append(&address_line);
        let identity = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        identity.append(&logo);
        identity.append(&names);
        header.append(&identity);
        header.append(&to_line);
        header.append(&subject_line);
        let tags = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        tags.set_visible(false);
        header.append(&tags);

        let banners = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let warnings = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let sender_info = SenderInfo::new();
        let spam = Banner::new();
        let scan = Banner::new();
        scan.label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        scan.label.set_lines(3);
        scan.label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        banners.append(&warnings);
        banners.append(&sender_info.root);
        banners.append(&spam.root);
        banners.append(&scan.root);
        let invite = gtk::Box::new(gtk::Orientation::Vertical, 4);
        invite.add_css_class("invite-bar");
        invite.set_visible(false);

        let tools = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        tools.add_css_class("msg-tools");
        let text_btn = gtk::ToggleButton::with_label("Text");
        // Blitz provides Clean and Original views. The fallback renders HTML as text.
        let html_btn = gtk::ToggleButton::with_label(if cfg!(feature = "blitz") { "Clean" } else { "HTML" });
        html_btn.set_group(Some(&text_btn));
        let original_btn = gtk::ToggleButton::with_label("Original");
        original_btn.set_group(Some(&text_btn));
        original_btn.set_visible(false);
        text_btn.set_tooltip_text(Some("Read the plain text used for replies, converted from HTML when needed"));
        html_btn.set_tooltip_text(Some("Keep links and basic formatting using Thurn’s reading style"));
        original_btn.set_tooltip_text(Some("Keep the sender’s layout and styling with remote content blocked"));
        let switch = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        switch.add_css_class("linked");
        switch.append(&text_btn);
        switch.append(&html_btn);
        switch.append(&original_btn);
        let links_btn = gtk::MenuButton::builder().label("No links in this view").build();
        let links = Rc::new(RefCell::new(Vec::<Link>::new()));
        let current = links.clone();
        // Both the button and View → Links request this popup through GTK.
        links_btn.set_create_popup_func(move |button| {
            let links = current.borrow();
            if !links.is_empty() && button.popover().is_none() {
                button.set_popover(Some(&Self::links_popup(&links)));
            }
        });
        links_btn.set_tooltip_text(Some("Inspect the links in this view"));
        links_btn.set_sensitive(false);
        let more = gtk::MenuButton::builder().label("More").tooltip_text("More message actions").build();
        let menu = gtk::Box::new(gtk::Orientation::Vertical, 2);
        let popup = gtk::Popover::builder().child(&menu).build();
        more.set_popover(Some(&popup));
        let command = |title: &str, action: &str| {
            let button = gtk::Button::builder().label(title).action_name(action).css_classes(["flat"]).build();
            if let Some(label) = button.child().and_downcast::<gtk::Label>() { label.set_xalign(0.0); }
            let pop = popup.downgrade();
            button.connect_clicked(move |_| { if let Some(pop) = pop.upgrade() { pop.popdown(); } });
            menu.append(&button);
            button
        };
        let browser_btn = command("Open Message in Browser", "win.browser");
        browser_btn.set_tooltip_text(Some("Open the entire message with remote content and links disabled"));
        let unsub_btn = gtk::MenuButton::builder().label("Unsubscribe…").direction(gtk::ArrowType::Right)
            .visible(false).css_classes(["flat"]).build();
        unsub_btn.set_tooltip_text(Some("Review the destination and unsubscribe method"));
        menu.append(&unsub_btn);
        command("Show All Headers", "win.headers");
        command("View Message Source", "win.source");
        menu.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        command("Save Message as EML…", "win.save-messages").set_tooltip_text(Some("Original message with all headers and attachments"));
        command("Export as PDF…", "win.export-pdf");
        command("Print Message…", "win.print");
        tools.append(&switch);
        #[cfg(feature = "blitz")]
        let colors = {
            let action = Action::default();
            action.reset();
            tools.append(&action.button);
            action
        };
        tools.append(&links_btn);
        tools.append(&more);

        let shared = gtk::Box::new(gtk::Orientation::Vertical, 3);
        shared.set_visible(false);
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
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let save_all = gtk::Button::builder().label("Save All…").action_name("win.save-attachments").build();
        attachments.bind_property("sensitive", &save_all, "sensitive").sync_create().build();
        actions.append(&save_all);
        actions.append(&rescan.button);
        let conversation_files = gtk::Button::with_label("Show Conversation Attachments");
        if !standalone { actions.append(&conversation_files); }
        tray.append(&actions);
        let attach_bar = Section::new("attach-bar");
        attach_bar.bar.set_child(Some(&tray));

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
        // Let the expanded thread use the whole pane, not just the end of the subject line.
        let thread = gtk::ScrolledWindow::builder().child(&conversation)
            .css_classes(["conversation"]).propagate_natural_height(true).max_content_height(240)
            .hscrollbar_policy(gtk::PolicyType::Never).build();
        conversation_bar.bar.bind_property("expanded", &thread, "visible").sync_create().build();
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
        let find_entry = gtk::SearchEntry::builder().placeholder_text("Find in this message").width_chars(8).hexpand(true).build();
        find_entry.update_property(&[gtk::accessible::Property::Label("Find in this message")]);
        let find_prev = gtk::Button::from_icon_name("go-up-symbolic");
        find_prev.set_tooltip_text(Some("Previous (Shift+Enter)"));
        let find_next = gtk::Button::from_icon_name("go-down-symbolic");
        find_next.set_tooltip_text(Some("Next (Enter)"));
        let find_note = gtk::Label::builder().css_classes(["dim"]).ellipsize(gtk::pango::EllipsizeMode::End).xalign(0.0).build();
        let find_close = gtk::Button::from_icon_name("window-close-symbolic");
        find_close.add_css_class("flat");
        for (button, name) in [(&find_prev, "Previous match"), (&find_next, "Next match"), (&find_close, "Close Find")] {
            button.update_property(&[gtk::accessible::Property::Label(name)]);
        }
        find_close.set_tooltip_text(Some("Close (Escape)"));
        for w in [find_entry.upcast_ref::<gtk::Widget>(), find_prev.upcast_ref(), find_next.upcast_ref(), find_note.upcast_ref(), find_close.upcast_ref()] {
            find_bar.append(w);
        }
        let fb = find_bar.downgrade();
        find_close.connect_clicked(move |_| {
            if let Some(bar) = fb.upgrade() { bar.set_visible(false); }
        });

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
        let status = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(8)
            .valign(gtk::Align::Center).vexpand(true).build();
        let empty = gtk::Label::builder().label("No message selected").css_classes(["dim"])
            .wrap(true).justify(gtk::Justification::Center).build();
        let retry = gtk::Button::builder().label("Retry").visible(false).halign(gtk::Align::Center).build();
        status.append(&empty);
        status.append(&retry);
        empty.bind_property("visible", &status, "visible").sync_create().build();
        root.append(&status);
        root.append(&content);
        for w in [header.upcast_ref::<gtk::Widget>(), banners.upcast_ref(), invite.upcast_ref(), thread.upcast_ref(), tools.upcast_ref(), attach_bar.bar.upcast_ref(), shared.upcast_ref(), find_bar.upcast_ref(), stack.upcast_ref()] {
            rows.append(w);
        }
        Self {
            arm_read: Default::default(),
            job: Default::default(),
            root,
            content,
            sender,
            address,
            logo,
            account,
            account_key: RefCell::default(),
            to,
            date,
            subject,
            tags,
            banners,
            warnings,
            sender_info,
            spam,
            scan,
            scan_watch: RefCell::default(),
            invite_controls: Default::default(),
            invite,
            text_btn,
            html_btn,
            original_btn,
            #[cfg(feature = "blitz")]
            colors,
            links_btn,
            links,
            more,
            unsub_btn,
            browser_btn,
            shared,
            attachments,
            rescan,
            save_all,
            attach_bar,
            conversation_files,
            text,
            images,
            conversation,
            conversation_bar,
            conversation_count: std::cell::Cell::new(1),
            stack,
            find_bar,
            find_entry,
            find_prev,
            find_next,
            find_note,
            empty,
            retry,
        }
    }

    pub(super) fn set_account(&self, key: Option<String>, cfg: &thurn_core::config::Config) {
        self.account_key.replace(key);
        self.refresh_account(cfg);
    }

    // Use the account of the displayed message, even while another selection loads.
    pub(super) fn refresh_account(&self, cfg: &thurn_core::config::Config) {
        let key = self.account_key.borrow();
        let Some(key) = key.as_deref().filter(|k| cfg.mailbox_names().any(|name| name == *k)) else {
            self.account.set_visible(false);
            self.account.set_text("");
            self.account.set_tooltip_text(None);
            self.account.set_css_classes(&[]);
            return;
        };
        let label = cfg.account_label(key);
        self.account.set_css_classes(&[&crate::folders::acct_class(key)]);
        self.account.set_text(label);
        let description = format!("Account: {label}");
        self.account.set_tooltip_text(Some(&description));
        self.account.update_property(&[gtk::accessible::Property::Label(&description)]);
        self.account.set_visible(true);
    }

    pub fn scroll_to_top(&self) {
        self.content.vadjustment().set_value(0.0);
    }

    // Keep the old headers and body at their current scroll position while
    // the worker checks the local store. Don't act on the old message.
    pub fn hold_content(&self) {
        self.close_more();
        self.retry.set_visible(false);
        self.content.set_can_focus(false);
        self.content.set_can_target(false);
        self.scan_watch.take();
    }

    pub fn holding_content(&self) -> bool {
        !self.content.can_target()
    }

    pub fn show_problem(&self, message: &str) {
        self.show_status(message);
        self.retry.set_visible(true);
    }

    pub fn show_status(&self, message: &str) {
        self.retry.set_visible(false);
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
    }

    pub fn show_content(&self) {
        self.retry.set_visible(false);
        self.empty.set_visible(false);
        if self.holding_content() {
            self.scroll_to_top();
            self.content.set_can_target(true);
            self.content.set_can_focus(true);
        }
        self.content.set_visible(true);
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

    fn close_more(&self) {
        self.unsub_btn.popdown();
        self.more.popdown();
    }

    fn reset_actions(&self) {
        self.close_more();
        self.unsub_btn.set_popover(gtk::Popover::NONE);
        self.sender_info.reset();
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

    /// Show the sender's logo, or hide the previous message's.
    pub fn set_logo(&self, logo: Option<&gtk::gdk::Texture>, address: &str) {
        self.logo.set_paintable(logo);
        self.logo.set_visible(logo.is_some());
        let domain = address.rsplit_once('@').map_or(address, |(_, d)| d);
        let text = logo.map(|_| format!("Logo of {domain}. Fastmail checked it against the brand’s certificate."));
        self.logo.set_tooltip_text(text.as_deref());
        self.logo.update_property(&[gtk::accessible::Property::Label(text.as_deref().unwrap_or(""))]);
    }

    /// Keep sender history and authentication separate from attachment threats.
    pub fn show_sender_info(&self, missing: bool, report: Option<&thurn_core::checks::Report>) {
        use thurn_core::checks::SenderNotice;
        let info = &self.sender_info;
        let mut summary = Vec::new();
        let mut detail = Vec::new();
        let mut severity = 0;
        if missing {
            summary.push("ⓘ  Sender verification is incomplete".to_owned());
            detail.push("Thurn found no trusted DMARC result. This can happen with forwarded mail. It doesn’t mean the sender failed a check.".to_owned());
        }
        for finding in report.into_iter().flat_map(|r| &r.findings) {
            if finding.level == 0 {
                detail.push(finding.text.clone());
                continue;
            }
            match finding.sender_notice() {
                Some(SenderNotice::FirstContact(from)) => {
                    summary.push(format!("✉  First email from {from}"));
                    detail.push("Thurn hasn’t seen earlier correspondence with this sender in your local mail history.".into());
                }
                Some(SenderNotice::Unconfirmed(domain)) => {
                    summary.push(format!("ⓘ  Your server couldn’t verify {domain}"));
                    detail.push("Your mail server returned no conclusive result for this sender domain. Check the address before replying or opening links.".into());
                }
                Some(SenderNotice::Failed) => {
                    summary.push("✘  Your mail server reported a failed sender check".into());
                    detail.push(finding.text.clone());
                }
                None => continue,
            }
            severity = severity.max(finding.level);
        }
        if summary.is_empty() { return; }
        let class = match severity { 3.. => "bad", 2 => "warn", _ => "notice" };
        info.root.set_css_classes(&["banner", class]);
        info.summary.set_text(&thurn_core::visible_text(&summary.join("\n")));
        info.detail.set_text(&thurn_core::visible_text(&detail.join("\n\n")));
        info.root.set_visible(true);
        self.banners.set_visible(true);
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
            0 => "No links in this view".to_string(),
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
        list.append(&gtk::Label::builder().label("Links in this view").xalign(0.0).css_classes(["dim"]).build());
        for link in links {
            list.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
            list.append(&link_details(link).0);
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
        crate::dialogs::clear_box(&self.images);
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
    drag_file: impl Fn() -> Option<gdk::ContentProvider> + 'static,
) -> gtk::Widget {
    let tile = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    tile.add_css_class("attachment");
    let info = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let icon = gio::content_type_get_icon(&gio::content_type_from_mime_type(content_type).unwrap_or_else(|| content_type.into()));
    info.append(&gtk::Image::from_gicon(&icon));
    let save_only = thurn_core::attachments::save_only(name, content_type);
    let lines = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let label = gtk::Label::builder().label(name).xalign(0.0).max_width_chars(32)
        .ellipsize(gtk::pango::EllipsizeMode::Middle).tooltip_text(name).build();
    lines.append(&label);
    let mut size = size_text(size);
    if on_server { size.push_str(" · on server"); }
    if save_only { size.push_str(" · Save only (can run code)"); }
    let details = gtk::Label::builder().xalign(0.0).css_classes(["caption"]).build();
    // The tray publishes one scan state for every attachment, including tiles
    // created after a background scan has finished.
    tile.bind_property("tooltip-text", &details, "label").sync_create()
        .transform_to(move |_, status: Option<String>| Some(match status {
            Some(status) => format!("{size} · {status}"),
            None => size.clone(),
        })).build();
    lines.append(&details);
    info.append(&lines);
    tile.append(&info);

    let open = std::rc::Rc::new(open);
    let save_as = std::rc::Rc::new(save_as);
    if !save_only {
        let o = open.clone();
        let click = gtk::GestureClick::new();
        click.connect_pressed(move |_, n, _, _| { if n == 2 { o(); } });
        info.add_controller(click);
        let button = gtk::Button::builder().icon_name("document-open-symbolic").tooltip_text("Open attachment").css_classes(["flat"]).build();
        let o = open.clone();
        button.connect_clicked(move |_| o());
        tile.append(&button);
    }
    let save = gtk::Button::builder().icon_name("document-save-as-symbolic").tooltip_text("Save attachment as…").css_classes(["flat"]).build();
    let save_file = save_as.clone();
    save.connect_clicked(move |_| save_file());
    tile.append(&save);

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
    drag.connect_prepare(move |_, _, _| drag_file());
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
        self.shared.set_visible(false);
        crate::dialogs::clear_box(&self.shared);
        self.rescan.reset();
        self.attach_bar.reset();
        self.attachments.remove_all();
    }

    pub fn clear_conversation(&self) {
        self.conversation_count.set(1);
        self.conversation_bar.reset();
        crate::dialogs::clear_box(&self.conversation);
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
    fn sender_notices_distinguish_missing_results_and_failures() {
        use thurn_core::checks::{History, Seen, Trust, check};
        gtk::init().unwrap();
        let p = Preview::new();
        let info = &p.sender_info;
        let show = |result: &str, seen| {
            let raw = format!("Authentication-Results: mx.test.example; {result}\r\nFrom: Alice <alice@bank.example>\r\n\r\nHello");
            let report = check(raw.as_bytes(), &Trust::Server("test.example".into()), &History::default(),
                Seen { address: Some(seen), domain: Some(seen) });
            p.set_banners(&[]);
            p.show_sender_info(report.needs_dmarc_notice(), Some(&report));
        };
        show("dkim=pass header.d=bank.example", 3);
        assert!(info.root.has_css_class("notice"));
        assert!(info.summary.text().contains("incomplete") && info.detail.text().contains("DMARC"));
        assert!(info.detail.text().contains("DKIM"));
        show("dmarc=fail header.from=bank.example", 3);
        assert!(info.root.has_css_class("bad") && info.summary.text().contains("failed"));
        assert!(info.detail.text().contains("bank.example"));
        show("dmarc=pass header.from=bank.example", 0);
        assert!(info.root.has_css_class("notice") && info.summary.text().contains("First email"));
        show("dmarc=pass header.from=bank.example", 3);
        assert!(!info.root.get_visible() && !p.banners.get_visible());
    }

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
        let suspicious = thurn_render::links::inspect(1, "bank.example", "https://bank.example@other.example/path");
        let (row, copy) = link_details(&suspicious);
        assert_eq!(row.first_child().and_downcast::<gtk::Label>().unwrap().text(), "[1]  other.example");
        let open = copy.next_sibling().and_downcast::<gtk::Button>().unwrap();
        assert_eq!(open.label().as_deref(), Some("Open Link…"));
        for url in ["file:///tmp/file", "mailto:test@example.org", "data:text/plain,test"] {
            assert!(open_link_button(&thurn_render::links::inspect(0, "", url)).is_none());
        }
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
        assert_eq!(button.label().as_deref(), Some("No links in this view"));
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
            let action = |icon: &str| crate::local_pim_test::find(&tile, &|b: &gtk::Button| b.icon_name().as_deref() == Some(icon));
            assert_eq!(action("document-open-symbolic").is_some(), can_open);
            assert!(action("document-save-as-symbolic").is_some());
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
        assert!(main.sender.next_sibling().is_none());
        let p = Preview::standalone();
        p.show_content();
        let minimum = || p.root.measure(gtk::Orientation::Horizontal, -1).0;
        let width = minimum().max(940);
        let actions = p.sender.next_sibling().unwrap();
        assert_eq!(actions.observe_children().n_items(), 6);
        for length in [5, 180, 5] {
            p.sender.set_text(&"W".repeat(length));
            p.address.set_text(&format!("{}@example.org", "a".repeat(length)));
            p.account.set_visible(true);
            p.account.set_text(&"W".repeat(length));
            p.date.set_text("Fri 2026-12-18 14:19");
            p.subject.set_text(&"s".repeat(length));
            assert!(minimum() <= width, "header requires {}px in a {width}px pane", minimum());
            p.root.allocate(width, 640, -1, None);
            let bounds = actions.compute_bounds(&p.root).unwrap();
            assert!(bounds.width() > 0.0 && bounds.x() + bounds.width() <= width as f32);
            let account = p.account.compute_bounds(&p.root).unwrap();
            let date = p.date.compute_bounds(&p.root).unwrap();
            assert!(account.y() + account.height() <= date.y());
            assert_eq!(account.x() + account.width(), date.x() + date.width());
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

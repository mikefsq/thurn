//! Add Account: provider choice, one form per kind, checks before saving.
use super::{Auth, Form, Kind, Provider, accounts, area, config, fill_list, form, frame, leave, open_link, registration::Registration, say, storage};
use crate::{Gui, windows::Frame};
use accounts::{DavSpec, Preset, PresetServices, Spec};
use slint::{ComponentHandle, StyledText};
use std::{cell::{Cell, RefCell}, rc::{Rc, Weak}};
use thurn_app::{config::Config, jobs::work, oauth::{self, Cancellation}, runtime::spawn};
use thurn_net::dav::{self, Kind as Dav};

#[derive(Clone, Copy, PartialEq)]
pub enum Type { Choose, Storage, Local, Imap, Jmap, Dav(Dav), Preset(Preset) }

const TYPES: [(&str, Type); 11] = [
    ("Choose an account", Type::Choose),
    ("Google", Type::Preset(Preset::Google)),
    ("Microsoft 365", Type::Preset(Preset::Microsoft)),
    ("Fastmail", Type::Preset(Preset::Fastmail)),
    ("iCloud", Type::Preset(Preset::ICloud)),
    ("File Storage", Type::Storage),
    ("Local Maildir", Type::Local),
    ("IMAP", Type::Imap),
    ("JMAP", Type::Jmap),
    ("CalDAV", Type::Dav(Dav::Calendars)),
    ("CardDAV", Type::Dav(Dav::Contacts)),
];

struct Setup {
    gui: Weak<Gui>,
    window: slint::Weak<area::SetupWindow>,
    frame: RefCell<Weak<Frame>>,
    form: Rc<RefCell<Form>>,
    kind: Cell<Type>,
    /// Mail account that gets the new storage account.
    mail: Option<String>,
    fastmail: Registration,
    microsoft: Registration,
    google: Registration,
    /// Running sign-in or calendar check.
    pending: RefCell<Option<Cancellation>>,
    signing_in: Cell<bool>,
    /// The action button offers another try.
    retry: Cell<bool>,
    /// A storage call runs. The window must stay.
    locked: Cell<bool>,
}

/// Setup from another window. `kind` is account, local, calendars, contacts or storage.
pub fn setup(gui: &Gui, kind: &str) {
    let kind = match kind {
        "storage" => return storage::add(gui),
        "local" => Type::Local,
        "calendars" => Type::Dav(Dav::Calendars),
        "contacts" => Type::Dav(Dav::Contacts),
        _ => Type::Choose,
    };
    if let Some(frame) = frame(gui) { frame.present(); }
    leave(gui, move |g| open(g, kind, None));
}

pub fn open(gui: &Gui, kind: Type, mail: Option<String>) {
    let Ok(window) = area::SetupWindow::new() else { return };
    let cfg = config(gui);
    let mut form = Form::default();
    fields(&mut form, cfg.as_ref());
    let s = Rc::new(Setup {
        fastmail: Registration::load(&mut form, "fastmail", Provider::Fastmail, None),
        microsoft: Registration::load(&mut form, "microsoft", Provider::Microsoft, None),
        google: Registration::load(&mut form, "google", Provider::Google, None),
        gui: gui.weak(), window: window.as_weak(), frame: Default::default(), form: Rc::new(RefCell::new(form)),
        kind: Cell::new(Type::Choose), mail,
        pending: Default::default(), signing_in: Cell::default(), retry: Cell::default(), locked: Cell::default(),
    });
    window.set_has_sources(cfg.as_ref().is_some_and(|c| !c.accounts.is_empty()));
    let global = window.global::<area::Form>();
    let e = s.clone();
    form::wire(&global, &s.form, move |key| e.edited(key));
    let b = s.clone();
    global.on_browse(move |_| b.browse());
    let c = s.clone();
    window.on_choose(move |name| c.show(TYPES.iter().find(|t| name == t.0).map_or(Type::Choose, |t| t.1)));
    let a = s.clone();
    window.on_add(move || match a.kind.get() {
        Type::Storage => a.storage(false),
        Type::Local => a.local(),
        Type::Dav(kind) => a.dav(kind),
        _ => a.submit(),
    });
    let t = s.clone();
    window.on_test(move || t.storage(true));
    let c = s.clone();
    window.on_cancel_check(move || c.cancel());
    window.on_open_link(|url| open_link(&url));
    if cfg.is_some_and(|c| c.accounts.is_empty() && c.dav.is_empty() && c.local.is_empty()) { s.clone().look_for_clamd(&window); }
    s.show(kind);
    let parent = frame(gui).or_else(|| gui.main_frame());
    let opened = gui.open_modal(&window, parent.as_ref());
    let l = s.clone();
    opened.may_close.replace(Some(Rc::new(move || !l.locked.get())));
    s.frame.replace(Rc::downgrade(&opened));
    opened.on_closed(move || if let Some(check) = s.pending.take() { check.cancel(); });
}

fn fields(form: &mut Form, cfg: Option<&Config>) {
    let texts = ["email", "apple", "display", "name", "password", "imap", "smtp", "jmap_url", "carddav", "caldav", "local.name", "local.path"];
    for key in texts { form.extra(key); }
    for key in ["google_mode", "outgoing", "transport", "fast_auth", "generic_auth", "ms_receive", "ms_send"] { form.extra(key); }
    // On means the JMAP protocol.
    for (key, on) in [("contacts.native", true), ("contacts.on", true), ("calendars.native", false), ("calendars.on", true),
        ("use.mail", true), ("use.tasks", false), ("google.contacts", false), ("google.calendars", false),
        ("microsoft.contacts", true), ("microsoft.calendars", true), ("icloud.contacts", false), ("icloud.calendars", false),
        ("clamd", false), ("local.create", false)] {
        form.extra(key).starts_on(on);
    }
    let sources: Vec<_> = cfg.into_iter().flat_map(|c| &c.accounts).map(|a| (a.name.clone(), a.label().to_owned())).collect();
    for key in ["sources", "caldav-only.sources"] {
        form.field(&Default::default(), key, Kind::Picks).picks(sources.clone(), &[]).hint("Choose mail accounts…");
    }
    for prefix in ["caldav-only", "carddav-only"] {
        for key in ["name", "provider", "url", "user", "password"] { form.extra(&format!("{prefix}.{key}")); }
    }
    storage::fields(form, &Default::default());
    form.enable("clamd", false);
}

fn text(form: &Form, key: &str) -> String { form.text(key).trim().to_owned() }

fn filled(form: &Form, key: &str) -> Option<String> { Some(text(form, key)).filter(|t| !t.is_empty()) }

impl Setup {
    fn preset(&self) -> Option<Preset> { match self.kind.get() { Type::Preset(p) => Some(p), _ => None } }

    fn shown(&self) -> Option<Rc<Frame>> { self.frame.borrow().upgrade().filter(|f| f.is_open()) }

    fn close(&self) { if let Some(f) = self.shown() { f.close(); } }

    fn status(&self, text: &str, error: bool) {
        if let Some(w) = self.window.upgrade() {
            w.set_status(text.into());
            w.set_status_error(error);
        }
    }

    /// Message under one field, which gets the focus.
    fn blame(&self, key: &str, text: &str) {
        if let Some(w) = self.window.upgrade() { form::show_error(&w.global::<area::Form>(), key, text); }
    }

    fn clear(&self) {
        self.blame("", "");
        self.status("", false);
    }

    fn refresh(&self) { if let Some(w) = self.window.upgrade() { form::refresh(&w.global::<area::Form>()); } }

    fn look_for_clamd(self: Rc<Self>, window: &area::SetupWindow) {
        window.set_first(true);
        spawn(async move {
            let running = work("clamav", thurn_mail::filters::Filters::daemon_available).await.unwrap_or(false);
            let Some(w) = self.window.upgrade() else { return };
            self.form.borrow_mut().enable("clamd", running);
            w.set_clamd_note(if running { "" } else { "ClamAV daemon not detected." }.into());
            self.refresh();
        });
    }

    fn show(&self, kind: Type) {
        let Some(w) = self.window.upgrade() else { return };
        if let Some(check) = self.pending.take() { check.cancel(); }
        let last = TYPES.iter().find(|t| t.1 == self.kind.get()).map_or("", |t| t.0);
        self.kind.set(kind);
        self.retry.set(false);
        self.form.borrow_mut().set_text("password", "");
        self.clear();
        w.set_busy(false);
        w.set_stop("".into());
        w.set_last(last.into());
        w.set_heading(TYPES.iter().find(|t| t.1 == kind).map_or("", |t| t.0).into());
        w.set_can_go_back(self.mail.is_none() && kind != Type::Choose);
        self.update();
        self.refresh();
        let (page, first) = match kind {
            Type::Choose => (area::SetupPage::Choose, ""),
            Type::Storage => (area::SetupPage::Storage, "storage.name"),
            Type::Local => (area::SetupPage::Local, "local.name"),
            Type::Dav(Dav::Contacts) => (area::SetupPage::Contacts, "carddav-only.name"),
            Type::Dav(Dav::Calendars) => (area::SetupPage::Calendars, "caldav-only.name"),
            _ => (area::SetupPage::Mail, "email"),
        };
        w.set_page(page);
        form::focus(&w.global::<area::Form>(), first);
    }

    fn edited(&self, key: &str) {
        match key {
            "storage.provider" | "storage.region" => storage::edited(&mut self.form.borrow_mut(), &Default::default(), key),
            _ => {}
        }
        // The credential belongs to the old way of signing in.
        if matches!(key, "google_mode" | "transport" | "fast_auth" | "generic_auth") {
            self.form.borrow_mut().set_text("password", "");
            self.clear();
        }
        if key.ends_with(".override") { self.blame("", ""); }
        for (prefix, kind) in [("caldav-only", Dav::Calendars), ("carddav-only", Dav::Contacts)] {
            if key != format!("{prefix}.provider") { continue; }
            self.clear();
            let mut form = self.form.borrow_mut();
            let host = match form.index(key) { 1 => "fastmail.com", 2 => "icloud.com", _ => "" };
            form.set_text(&format!("{prefix}.password"), "");
            form.set_text(&format!("{prefix}.url"), dav::preset(host, kind).unwrap_or_default());
        }
        self.update();
    }

    /// Rows and rules that follow the chosen type and options.
    fn update(&self) {
        let Some(w) = self.window.upgrade() else { return };
        let mut guard = self.form.borrow_mut();
        let form = &mut *guard;
        let preset = self.preset();
        let is = |p| preset == Some(p);
        let (google, microsoft, fast, icloud) = (is(Preset::Google), is(Preset::Microsoft), is(Preset::Fastmail), is(Preset::ICloud));
        let generic_jmap = self.kind.get() == Type::Jmap;
        let jmap = generic_jmap || fast && form.index("transport") == 0;
        let token = jmap && form.index(if fast { "fast_auth" } else { "generic_auth" }) == 1;
        let app_password = fast && !jmap && form.index("fast_auth") == 1;
        let fast_oauth = fast && form.index("fast_auth") == 0;
        let google_sign_in = google && form.index("google_mode") == 0;
        form.set_labels("fast_auth", &["Sign in with Fastmail", if jmap { "API token" } else { "App password" }]);
        if app_password { for key in ["contacts.native", "calendars.native"] { form.set_on(key, false); } }
        for key in ["contacts.native", "calendars.native"] { form.enable(key, !app_password); }
        if token { form.set_index("outgoing", 0); }
        form.enable("outgoing", !token);
        if google && !google_sign_in { form.set_on("use.mail", true); }
        form.enable("use.mail", !google || google_sign_in);

        let on = |key| form.on(key);
        let mail = on("use.mail");
        let (native_contacts, contacts, native_calendars, calendars) = (on("contacts.native"), on("contacts.on"), on("calendars.native"), on("calendars.on"));
        let apple_only = icloud && !mail;
        let has_sources = w.get_has_sources();
        let (password_label, password_hint) = if icloud { ("App-specific password", "Apple app-specific password") }
            else if google { ("App password", "Google app password") }
            else if token { ("API token", "API token") }
            else { ("Password", "password or app password") };
        let password = !microsoft && !google_sign_in && !fast_oauth;
        let rows = area::SetupRows {
            preset: match preset {
                None => area::SetupPreset::None,
                Some(Preset::Google) => area::SetupPreset::Google,
                Some(Preset::Microsoft) => area::SetupPreset::Microsoft,
                Some(Preset::Fastmail) => area::SetupPreset::Fastmail,
                Some(Preset::ICloud) => area::SetupPreset::Icloud,
            },
            email: !apple_only,
            apple: apple_only || icloud && (on("icloud.contacts") || on("icloud.calendars") || on("use.tasks")),
            google_mode: google,
            password,
            password_label: password_label.into(),
            password_hint: password_hint.into(),
            imap: preset.is_none() && !jmap,
            outgoing: jmap,
            smtp: preset.is_none() && (!jmap || form.index("outgoing") == 1),
            generic_jmap,
            services: preset.is_none() || fast,
            protocols: fast || generic_jmap,
            enable_contacts: !fast || !token || native_contacts,
            enable_calendars: !fast || !token || native_calendars,
            carddav: self.kind.get() == Type::Imap || generic_jmap && !native_contacts && contacts,
            caldav: self.kind.get() == Type::Imap || generic_jmap && !native_calendars && calendars,
            app_password,
            routes: microsoft && mail,
            google_sign_in,
            fast_oauth,
            tasks: !google || google_sign_in,
            tasks_tip: if icloud { "CalDAV tasks only. Upgraded Apple Reminders use another service." }
                else if fast { "Uses CalDAV. A JMAP token requires a separate app password." }
                else { "Sync task lists for this account" }.into(),
            sources: has_sources && match preset {
                Some(Preset::ICloud) => on("icloud.calendars"),
                Some(Preset::Microsoft) => on("microsoft.calendars"),
                Some(Preset::Google) => google_sign_in && on("google.calendars"),
                _ if fast || generic_jmap => !(fast && token) && calendars && !native_calendars,
                _ => true,
            },
            action: if self.retry.get() && (google_sign_in || microsoft || fast_oauth) { "Retry Sign-In" }
                else if google_sign_in { "Continue with Google" } else if microsoft { "Continue with Microsoft" }
                else if fast_oauth { "Continue with Fastmail" } else { "Add Account" }.into(),
        };
        let hint = match preset {
            Some(Preset::ICloud) => "Create an app-specific password under Sign-In and Security in your [Apple Account](apple). Two-factor authentication is required. Keep your regular Apple password private.",
            Some(Preset::Microsoft) if oauth::default_client_id(Provider::Microsoft).is_none() =>
                "This build has no Microsoft registration. Use your own OAuth registration to sign in.",
            Some(Preset::Google) if google_sign_in && oauth::default_client_id(Provider::Google).is_none() =>
                "This build has no Google registration. Use your own OAuth registration or an app password for mail.",
            Some(Preset::Google) if !google_sign_in => "Create an **app password** at [https://myaccount.google.com/apppasswords](google-passwords) (2-Step Verification must be on). Calendars, contacts and tasks need Google sign-in. You can add it later in Account Settings.",
            Some(Preset::Fastmail) if fast_oauth => "Sign in to Fastmail in your browser as Thurn.",
            Some(Preset::Fastmail) if jmap && native_calendars && calendars => "Use a token with calendar access. Thurn will check whether your account supports JMAP calendars.",
            Some(Preset::Fastmail) if jmap && native_contacts && contacts => "Use a token with mail, submission, and contacts access. To enable DAV sync, add an app password in Account Settings.",
            Some(Preset::Fastmail) if jmap => "Use a token with mail and submission access. To enable DAV sync, add an app password in Account Settings.",
            Some(Preset::Fastmail) => "Use a Fastmail app password.",
            _ => "",
        };
        let fallback = text(form, "email");
        form.set_hint("apple", if !apple_only { "Defaults to your iCloud Mail address" }
            else if fallback.is_empty() { "Apple Account email address" } else { &fallback });
        drop(guard);
        w.set_rows(rows);
        w.set_has_hint(!hint.is_empty());
        w.set_hint(StyledText::from_markdown(hint).unwrap_or_default());
    }

    fn cancel(&self) {
        if let Some(check) = self.pending.take() { check.cancel(); }
        let sign_in = self.signing_in.get();
        self.status(if sign_in { "Sign-in cancelled. Try again to choose an account." } else { "Calendar check cancelled." }, false);
        self.offer_retry(sign_in);
    }

    fn offer_retry(&self, sign_in: bool) {
        let Some(w) = self.window.upgrade() else { return };
        w.set_busy(false);
        w.set_stop("".into());
        self.retry.set(sign_in);
        self.update();
        w.set_action_focus(w.get_action_focus() + 1);
    }

    fn submit(self: &Rc<Self>) {
        self.clear();
        let (Some(gui), Some(w)) = (self.gui.upgrade(), self.window.upgrade()) else { return };
        let spec = match self.spec(&w.get_rows()) {
            Ok(spec) => spec,
            Err((Some(key), text)) => return self.blame(&key, &text),
            Err((None, text)) => return self.status(&text, true),
        };
        let oauth = spec.oauth.is_some();
        let check = oauth || spec.jmap_calendars && !spec.calendars_disabled;
        let cancel = Cancellation::default();
        self.pending.replace(Some(cancel.clone()));
        self.signing_in.set(oauth);
        w.set_busy(true);
        if check {
            w.set_stop(if oauth { "Cancel Sign-In" } else { "Stop Check" }.into());
            self.status(&if oauth { format!("Waiting for your browser. Choose {} to continue. Wrong account? Cancel sign-in and try again.", spec.email) }
                else { "Checking JMAP calendar access…".into() }, false);
        }
        let s = self.clone();
        spawn(async move {
            let token = if check {
                let (paths, spec, cancel) = (gui.paths.clone(), spec.clone(), cancel.clone());
                work("setup", move || accounts::check_new_account(&paths, &spec, cancel)).await
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("Account setup interrupted")))
            } else { Ok(None) };
            // Closed, cancelled or on another page by now.
            if cancel.is_cancelled() { return; }
            let added = token.and_then(|token| Ok((token, accounts::add(&gui.paths.config_file, &spec)?)));
            s.pending.take();
            match added {
                Ok((token, cfg)) => s.added(&gui, token, cfg),
                Err(e) => {
                    let detail = format!("{e:#}");
                    s.offer_retry(oauth);
                    s.status(if oauth && detail.contains("access_denied") && !detail.contains("AADSTS") {
                        "Access was declined. Retry sign-in to grant access or choose a different account."
                    } else { &detail }, true);
                }
            }
        });
    }

    fn added(&self, gui: &Gui, token: Option<oauth::Token>, cfg: Config) {
        let Some(acct) = cfg.accounts.last().cloned() else { return };
        self.close();
        // Browser sign-ins end on the new page, also from the welcome screen.
        if matches!(acct.auth, Auth::Oauth2 { .. }) && frame(gui).is_none() { super::super::show(gui, &acct.name); }
        fill_list(gui, Some(&acct.name));
        let Some(token) = token else { return super::account_saved(gui, cfg) };
        let stored = token.store(&acct, &gui.paths);
        super::account_saved(gui, config(gui).unwrap_or(cfg));
        match stored {
            Ok(Some(warning)) => {
                fill_list(gui, Some(&acct.name));
                gui.alert_in(frame(gui).as_ref(), warning, "");
            }
            Err(e) => say(gui, &format!("Account added. Sign in again to save credentials: {e:#}"), true),
            Ok(None) => {}
        }
    }

    /// The account to add, or the blamed field and what is wrong.
    fn spec(&self, rows: &area::SetupRows) -> Result<Spec, (Option<String>, String)> {
        let form = self.form.borrow();
        let on = |key| form.on(key);
        let blame = |key: &str, text: &str| Err((Some(key.to_owned()), text.to_owned()));
        let (kind, preset) = (self.kind.get(), self.preset());
        let (fast, jmap) = (preset == Some(Preset::Fastmail), kind == Type::Jmap);
        let mail = on("use.mail");
        let apple_only = preset == Some(Preset::ICloud) && !mail;
        let login = filled(&form, "apple");
        let email = login.clone().filter(|_| apple_only).unwrap_or_else(|| text(&form, "email"));
        let password = form.text("password");
        if kind == Type::Imap && text(&form, "imap").is_empty() { return blame("imap", "Enter the IMAP server."); }
        if !accounts::valid_mailbox(&email) {
            return if apple_only { blame("apple", "Enter your Apple Account email address.") }
                else { blame("email", "Enter one email address, such as me@example.com.") };
        }
        if jmap && text(&form, "jmap_url").is_empty() { return blame("jmap_url", "Enter the JMAP base URL."); }
        if jmap && form.index("outgoing") != 0 && text(&form, "smtp").is_empty() {
            return blame("smtp", "Enter the SMTP server or choose JMAP submission.");
        }
        if rows.password && password.is_empty() {
            return blame("password", match preset {
                Some(Preset::Google) => "Enter your Google app password.",
                Some(Preset::ICloud) => "Enter your Apple app-specific password.",
                Some(_) => "Enter your Fastmail credential.",
                None if jmap && form.index("generic_auth") == 1 => "Enter your API token.",
                None => "Enter your password.",
            });
        }
        let mut spec = Spec {
            name: filled(&form, "display").unwrap_or_else(|| email.clone()),
            email,
            enable_clamd: on("clamd") && mail,
            mail_disabled: !mail,
            tasks_enabled: Some(rows.tasks && on("use.tasks")),
            display_name: filled(&form, "name").filter(|_| !apple_only),
            password: rows.password.then(|| password.to_owned()),
            jmap_calendars: (fast || jmap) && on("calendars.native"),
            ..Default::default()
        };
        if preset.is_none() {
            spec.imap_host = text(&form, "imap");
            spec.smtp_host = text(&form, "smtp");
            spec.carddav_url = filled(&form, "carddav");
            spec.caldav_url = filled(&form, "caldav");
        }
        if jmap || fast && form.index("transport") == 0 {
            spec.jmap_url = Some(if fast { "https://api.fastmail.com".into() } else { text(&form, "jmap_url") });
            spec.imap_host.clear();
            spec.api_token = form.index(if fast { "fast_auth" } else { "generic_auth" }) == 1;
            if form.index("outgoing") == 0 { spec.smtp_host.clear(); } else if fast { spec.smtp_host = "smtp.fastmail.com".into(); }
        }
        let services = |name: &str| PresetServices { contacts: form.on(&format!("{name}.contacts")), calendars: form.on(&format!("{name}.calendars")) };
        match preset {
            Some(Preset::Microsoft) => {
                spec.preset_services = Some(services("microsoft"));
                spec.graph_send = form.index("ms_send") == 0;
                spec.graph_receive = form.index("ms_receive") == 0;
            }
            Some(Preset::Google) if rows.google_sign_in => spec.preset_services = Some(services("google")),
            Some(Preset::ICloud) => {
                spec.preset_services = Some(services("icloud"));
                if !apple_only && rows.apple { spec.dav_user = login; }
            }
            _ => {}
        }
        if rows.sources && spec.preset_services.is_none_or(|s| s.calendars) { spec.calendar_mail_accounts = form.chosen("sources").to_vec(); }
        let registration = match preset {
            Some(Preset::Microsoft) => Some(&self.microsoft),
            Some(Preset::Google) if rows.google_sign_in => Some(&self.google),
            Some(Preset::Fastmail) if rows.fast_oauth => Some(&self.fastmail),
            _ => None,
        };
        let [id, extra] = match registration {
            Some(r) => r.values(&form).map_err(|e| (r.blank(&form), e.to_string()))?,
            None => [None, None],
        };
        if preset == Some(Preset::Microsoft) { spec.microsoft_tenant = extra; } else { spec.client_secret = extra; }
        let contacts = (on("contacts.native"), on("contacts.on"));
        let services = match preset {
            Some(p) => spec.apply_preset(p, id).and_then(|()| if fast { spec.set_fastmail_services(contacts.0, contacts.1, on("calendars.on")) } else { Ok(()) }),
            None if jmap => {
                if !contacts.1 { spec.carddav_url = None; }
                if !on("calendars.on") { spec.caldav_url = None; }
                spec.set_jmap_services(contacts.0, contacts.1, on("calendars.on"))
            }
            None => Ok(()),
        };
        services.map_err(|e| (None, format!("{e:#}")))?;
        Ok(spec)
    }

    fn browse(self: &Rc<Self>) {
        let (Some(gui), s) = (self.gui.upgrade(), self.clone()) else { return };
        spawn(async move {
            let title = if s.form.borrow().on("local.create") { "Choose an empty archive folder" } else { "Choose an existing Maildir" };
            let Some(path) = gui.pick_folder(s.shown().as_ref(), title, None).await else { return };
            s.form.borrow_mut().set_text("local.path", path.to_string_lossy());
            s.refresh();
        });
    }

    fn local(&self) {
        let Some(gui) = self.gui.upgrade() else { return };
        let (name, path, create) = {
            let form = self.form.borrow();
            (filled(&form, "local.name").unwrap_or_else(|| "Local mail".into()), text(&form, "local.path"), form.on("local.create"))
        };
        if path.is_empty() {
            if let Some(w) = self.window.upgrade() { form::focus(&w.global::<area::Form>(), "local.path"); }
            return self.status("Choose a Maildir folder.", true);
        }
        let path = thurn_base::expand_home(&path);
        match if create { accounts::create_local(&gui.paths, &name, &path) } else { accounts::add_local(&gui.paths, &name, &path) } {
            Ok(cfg) => {
                self.close();
                fill_list(&gui, cfg.local.last().map(|l| l.name.as_str()));
                super::account_saved(&gui, cfg);
            }
            Err(e) => self.status(&format!("{e:#}"), true),
        }
    }

    fn dav(&self, kind: Dav) {
        let Some(gui) = self.gui.upgrade() else { return };
        self.clear();
        let calendars = kind == Dav::Calendars;
        let key = |name: &str| format!("{}.{name}", if calendars { "caldav-only" } else { "carddav-only" });
        let form = self.form.borrow();
        let mut missing = [("name", "Enter a display name."), ("url", "Enter the server URL."), ("user", "Enter the user name.")]
            .into_iter().find(|(name, _)| text(&form, &key(name)).is_empty());
        if missing.is_none() && form.index(&key("provider")) == 2 && text(&form, &key("password")).is_empty() {
            missing = Some(("password", "Enter your Apple app-specific password."));
        }
        let sources = form.chosen(&key("sources")).to_vec();
        let spec = DavSpec {
            mail_accounts: (calendars && !sources.is_empty()).then_some(sources),
            name: text(&form, &key("name")),
            kind: if calendars { "caldav" } else { "carddav" }.into(),
            url: text(&form, &key("url")),
            user: text(&form, &key("user")),
            password: Some(form.text(&key("password")).to_owned()).filter(|p| !p.is_empty()),
            password_cmd: None,
            oauth_account: None,
        };
        drop(form);
        if let Some((name, error)) = missing { return self.blame(&key(name), error); }
        match accounts::add_dav(&gui.paths.config_file, &spec) {
            Ok(cfg) => {
                self.close();
                fill_list(&gui, cfg.dav.last().map(|d| d.name.as_str()));
                super::super::saved(&gui);
            }
            Err(e) => self.status(&format!("{e:#}"), true),
        }
    }

    fn storage(self: &Rc<Self>, test: bool) {
        let (Some(gui), Some(w)) = (self.gui.upgrade(), self.window.upgrade()) else { return };
        let (bucket, secret) = {
            let form = self.form.borrow();
            (storage::values(&form, &thurn_mail::sharing::Settings::default().id), form.text("storage.secret").to_owned())
        };
        self.locked.set(true);
        w.set_busy(true);
        let (s, paths) = (self.clone(), gui.paths.clone());
        spawn(async move {
            let result = work("storage", move || thurn_app::stored_files::submit(&paths, bucket, &secret, test)).await
                .unwrap_or_else(|e| Err(anyhow::anyhow!(e)));
            s.locked.set(false);
            w.set_busy(false);
            match result {
                Ok(_) if test => s.status(storage::TESTED, false),
                Ok(id) => s.stored(&gui, &id),
                Err(e) => s.status(&format!("{e:#}"), true),
            }
        });
    }

    fn stored(&self, gui: &Gui, id: &str) {
        self.close();
        let writable = thurn_mail::sharing::Accounts::load(&gui.paths).is_ok_and(|a| a.find(id).is_ok_and(|b| !b.read_only));
        let mail = self.mail.as_deref().filter(|_| writable);
        let key = mail.map_or_else(|| format!("{}{id}", storage::PREFIX), str::to_owned);
        if frame(gui).is_none() { super::super::show(gui, &key); }
        fill_list(gui, Some(&key));
        if mail.is_none() { return say(gui, "Select this storage account under File Sharing for each mail account.", false); }
        storage::focus_sharing(gui);
        storage::select(gui, id);
        say(gui, "Storage added. Save to use it for this mail account.", false);
    }
}

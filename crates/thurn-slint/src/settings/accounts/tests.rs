use super::{super::{dirty, set_tab}, *};
use crate::{testing::Session, ui::dialogs::MessageDialog};
use slint::Model;
use thurn_mail::sharing::{Accounts, Mode};

const KINDS: &str = r##"
[[account]]
name="google"
color="#aa3366"
identity=[{address="me@example.org"},{address="*@alias.example",name="Me"}]
imap={host="imap.gmail.com",user="me@example.org"}
smtp={host="smtp.gmail.com"}
auth={method="password"}
[[account]]
name="work"
identity=[{address="work@example.org"}]
imap={host="outlook.office365.com",user="work@example.org"}
smtp={host="smtp.office365.com"}
auth={method="oauth2",provider="microsoft",client_id="fixture"}
[[account]]
name="fast"
identity=[{address="fast@example.org"}]
jmap={url="https://api.fastmail.com",user="fast@example.org"}
dav={jmap=true}
cal={jmap=true}
auth={method="token"}
[[account]]
name="apple"
identity=[{address="me@icloud.com"}]
imap={host="imap.mail.me.com",user="me"}
smtp={host="smtp.mail.me.com",user="me@icloud.com"}
auth={method="password"}
[[dav]]
name="home"
kind="caldav"
url="https://dav.example.org/"
user="me"
mail_accounts=["first"]
"##;

fn open(s: &Session, key: &str) -> area::SettingsWindow {
    super::super::show(&s.gui, key);
    s.settle();
    let w = s.window::<area::SettingsWindow>();
    assert_eq!(w.get_account(), key, "{}", w.get_status());
    w
}

/// Every row asks again, as after an edit in the window.
fn edited(s: &Session, f: &area::Form) { form::refresh(f); s.settle(); }
fn put(s: &Session, w: &area::SettingsWindow, key: &str, text: &str) { let f = w.global::<area::Form>(); f.invoke_set_text(key.into(), text.into()); edited(s, &f); }
fn check(s: &Session, w: &area::SettingsWindow, key: &str, on: bool) { let f = w.global::<area::Form>(); f.invoke_set_on(key.into(), on); edited(s, &f); }
fn choose(s: &Session, w: &area::SettingsWindow, key: &str, index: i32) { let f = w.global::<area::Form>(); f.invoke_set_index(key.into(), index); edited(s, &f); }
fn disk(s: &Session) -> Config { config(&s.gui).unwrap() }

fn save(s: &Session, w: &area::SettingsWindow) -> String {
    w.invoke_save();
    s.wait(|| !s.gui.engine.applying.get() && !w.get_busy());
    w.get_status().into()
}

fn answer(s: &Session, button: &str) {
    let d = s.window::<MessageDialog>();
    s.click(&d, button);
}

#[test]
fn account_enable_toggle_preserves_services_and_needs_no_oauth_registration() -> anyhow::Result<()> {
    let s = Session::seeded(r#"
[[account]]
name = "pause-google"
identity = [{address="pause@example.org"}]
imap = {host="imap.gmail.com", user="pause@example.org"}
auth = {method="oauth2", provider="google"}
cal = {}
dav = {}
tasks_enabled = true
"#, |_, _| Ok(()))?;
    let name = "pause-google";
    let folder = s.db.upsert_folder(name, "INBOX", None, Some("inbox"), true)?;
    let raw = b"From: sender@example.org\r\nSubject: Kept offline\r\n\r\nBody";
    s.db.insert_headers(folder, &[thurn_store::store::parse_header(1, raw, Some(1), raw.len() as u32, 0)])?;
    s.gui.reload_folders();
    s.wait(|| s.gui.folder_state.list.borrow().iter().any(|f| f.id == folder));
    assert!(crate::mail::folders::select_folder(&s.gui, folder));
    let cached = s.db.uids(folder)?;
    let w = open(&s, name);
    s.labelled(&w, "Enable account");
    for enabled in [false, true] {
        check(&s, &w, "enabled", enabled);
        let status = save(&s, &w);
        if enabled { assert!(status.starts_with("Settings applied."), "{status}"); }
        else { assert_eq!(status, "Settings applied."); }
        let cfg = disk(&s);
        let account = cfg.account(name)?;
        assert_eq!(account.enabled, enabled);
        assert!(account.mail_enabled && account.calendars_enabled() && account.tasks_enabled());
        assert!(account.dav.as_ref().is_some_and(|d| d.enabled != Some(false)));
        assert!(matches!(&account.auth, Auth::Oauth2 { client_id: None, client_secret: None, .. }));
        s.wait(|| s.gui.folder_state.list.borrow().iter().any(|f| f.id == folder) == enabled);
        assert_eq!(s.gui.sidebar().iter().any(|n| n.key.first().is_some_and(|k| k == name)), enabled);
        if !enabled { assert_ne!(s.gui.view.get(), thurn_app::mailbox::View::Folder(folder)); }
        assert!(s.db.folders()?.iter().any(|f| f.id == folder), "disabling preserves the cache");
        assert_eq!(s.db.uids(folder)?, cached);
    }
    Ok(())
}

#[test]
fn every_kind_of_account_has_its_pages() -> anyhow::Result<()> {
    let s = Session::seeded(KINDS, |_, _| Ok(()))?;
    for (key, tabs) in [("first", 7), ("google", 7), ("work", 7), ("fast", 7), ("apple", 7), ("home", 1)] {
        let w = open(&s, key);
        let titles = w.global::<area::Form>().get_tabs();
        assert_eq!(titles.row_count(), tabs);
        for title in titles.iter() {
            set_tab(&s.gui, &title);
            s.shot(&w, &format!("{key}-{title}"));
        }
        assert!(!dirty(&s.gui), "{key}");
        assert_eq!(save(&s, &w), "nothing changed");
    }
    let w = open(&s, "home");
    assert_eq!(s.gui.settings.form.borrow().chosen("mail_accounts"), ["first"]);
    w.global::<area::Form>().invoke_pick("mail_accounts".into(), 1, true);
    save(&s, &w);
    assert_eq!(disk(&s).dav[0].mail_accounts.as_deref(), Some(&["first".to_owned(), "second".into()][..]));
    Ok(())
}

#[test]
fn a_mail_account_saves_each_kind_of_field() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let w = open(&s, "first");
    let a = || w.global::<area::Account>();
    let form = || s.gui.settings.form.borrow();
    put(&s, &w, "imap.port", "100000");
    assert_eq!(save(&s, &w), "Port · Enter a port between 1 and 65535.");
    assert!(dirty(&s.gui));
    put(&s, &w, "imap.port", "1");
    put(&s, &w, "display_name", "Personal");
    put(&s, &w, "color", "#102030");
    check(&s, &w, "color", false);
    check(&s, &w, "tasks_enabled", true);

    // Amounts, units and the summary above them.
    assert_eq!(a().get_sync_summary(), "List all messages. Keep the last 1 year offline. Include all attachments. Messages over 25 MiB download when opened.");
    put(&s, &w, "sync.bodies.n", "2");
    assert!(a().get_sync_summary().contains("the last 2 years"));
    set_tab(&s.gui, "Sync");
    s.shot(&w, "sync-years");
    assert_eq!(w.global::<area::Form>().invoke_choices(0, "sync.bodies.unit".into()).row_data(3).unwrap(), "years");
    put(&s, &w, "sync.poll_interval.n", "0");
    assert_eq!(save(&s, &w), "Choose a mail check interval of at least one second.");
    put(&s, &w, "sync.poll_interval.n", "7");
    assert_eq!(form().index("sync.poll_interval.unit"), 1);
    w.global::<area::Form>().invoke_add_pick("sync.exclude".into(), "Future folder".into());
    s.settle();
    assert_eq!(w.global::<area::Form>().invoke_hint(0, "sync.exclude".into()), "Future folder");
    choose(&s, &w, "sync.local_delete", 2);
    put(&s, &w, "auth.password", "new secret");
    assert_eq!(save(&s, &w), "Settings applied.");
    let cfg = disk(&s);
    let acct = cfg.account("first")?;
    assert_eq!((cfg.account_label("first"), acct.color.as_deref()), ("Personal", Some("#102030")));
    assert!(acct.tasks_enabled());
    assert_eq!(acct.sync.poll_interval.as_secs(), 420);
    assert_eq!(acct.sync.exclude, ["Future folder"]);
    assert!(matches!(acct.sync.bodies, thurn_app::config::Window::Days(730)));
    assert_eq!(thurn_auth::secrets::get("password", "first").as_deref(), Some("new secret"));
    let text = std::fs::read_to_string(&s.gui.paths.config_file)?;
    assert!(!text.contains("new secret"));
    assert!(!dirty(&s.gui) && form().text("auth.password").is_empty());
    check(&s, &w, "color", true);
    save(&s, &w);
    assert_eq!(disk(&s).account("first")?.color, None);

    // Leaving a changed page asks first.
    put(&s, &w, "smtp.host", "smtp.example.org");
    w.invoke_select("second".into());
    s.settle();
    answer(&s, "Keep Editing");
    assert_eq!((w.get_account().as_str(), form().text("smtp.host")), ("first", "smtp.example.org"));
    w.invoke_select("second".into());
    s.settle();
    answer(&s, "Save");
    s.wait(|| w.get_account() == "second");
    assert_eq!(disk(&s).account("first")?.smtp.as_ref().unwrap().host, "smtp.example.org");
    Ok(())
}

#[test]
fn identities_are_added_edited_and_removed() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let w = open(&s, "first");
    let a = || w.global::<area::Account>();
    let remove = || { a().invoke_remove_identity(); s.settle(); w.get_status() };
    set_tab(&s.gui, "Identities");
    assert_eq!(a().get_open_identity(), -1);
    assert_eq!(remove(), "open the identity to remove (click it)");
    a().set_open_identity(0);
    assert_eq!(remove(), "an account needs at least one identity");
    a().invoke_add_identity();
    let d = s.window::<area::IdentityWindow>();
    s.shot(&d, "add-identity");
    d.invoke_add("wrong".into(), "".into());
    assert!(w.get_status_error());
    d.invoke_add(" other@example.org ".into(), "Other".into());
    s.settle();
    assert_eq!(a().get_identities().row_count(), 2);
    assert_eq!(remove(), "open the identity to remove (click it)");
    a().set_open_identity(1);
    s.shot(&w, "identity-open");
    choose(&s, &w, "identity.1.encrypt", 1);
    assert_eq!(remove(), "Save or revert your changes before removing an identity.");
    save(&s, &w);
    assert_eq!(disk(&s).account("first")?.identities[1].encrypt, thurn_mail::crypto::EncryptPolicy::Always);
    a().set_open_identity(1);
    remove();
    assert_eq!(disk(&s).account("first")?.identities.len(), 1);
    Ok(())
}

#[test]
fn google_uses_an_app_password_for_mail_and_oauth_for_the_rest() -> anyhow::Result<()> {
    let s = Session::seeded(KINDS, |_, _| Ok(()))?;
    let w = open(&s, "google");
    let form = || s.gui.settings.form.borrow();
    let ticked = || ["mail", "calendar", "contacts", "tasks"].map(|k| form().on(&format!("google.{k}")));
    let access = || GoogleAccess::of(disk(&s).account("google").unwrap());
    assert!(form().on("google.use_password") && form().enabled("auth.password") && ticked() == [false; 4]);
    assert!(!w.global::<area::Account>().get_google_ready());
    assert!(crate::testing::ElementHandle::find_by_accessible_label(&w, "App password").next().is_some());
    check(&s, &w, "google.use_password", false);
    assert!(crate::testing::ElementHandle::find_by_accessible_label(&w, "App password").next().is_none());
    assert!(!form().enabled("auth.password"));
    assert!(save(&s, &w).contains("Choose an app password or OAuth for mail"));
    check(&s, &w, "google.use_password", true);
    put(&s, &w, "auth.password", "app-password");
    check(&s, &w, "google.calendar", true);
    check(&s, &w, "google.tasks", true);
    put(&s, &w, "auth.client_id", "client");
    assert!(save(&s, &w).contains("Enter the OAuth client secret"));
    put(&s, &w, "auth.client_secret", "client-secret");
    assert_eq!(save(&s, &w), "Settings applied. Sign in on the Account tab to finish.");
    assert_eq!(access(), GoogleAccess { app_password: true, calendar: true, tasks: true, ..Default::default() });
    let text = std::fs::read_to_string(&s.gui.paths.config_file)?;
    assert!(!text.contains("app-password") && !text.contains("client-secret"));
    assert!(ticked() == [false, true, false, true] && form().text("auth.client_secret").is_empty() && !dirty(&s.gui));
    set_tab(&s.gui, "Account");
    s.shot(&w, "google-both");

    // The mail choices exclude each other. A disabled field never replaces the saved password.
    put(&s, &w, "auth.password", "ignored");
    check(&s, &w, "google.mail", true);
    assert!(!form().on("google.use_password") && !form().enabled("auth.password"));
    check(&s, &w, "google.calendar", false);
    save(&s, &w);
    assert_eq!(access(), GoogleAccess { mail: true, tasks: true, ..Default::default() });
    assert_eq!(thurn_auth::secrets::get("password", "google").as_deref(), Some("app-password"));

    // Mail off clears both choices and keeps the stored one.
    check(&s, &w, "mail_enabled", false);
    assert!(!form().enabled("google.mail") && !form().enabled("google.use_password") && ticked() == [false, false, false, true]);
    save(&s, &w);
    assert!(!disk(&s).account("google")?.mail_enabled && disk(&s).account("google")?.mail_oauth().is_some());
    check(&s, &w, "mail_enabled", true);
    assert!(ticked()[0] && form().enabled("google.mail"));
    Ok(())
}

#[test]
fn an_own_oauth_registration_is_checked_and_saved() -> anyhow::Result<()> {
    let s = Session::seeded(KINDS, |_, _| Ok(()))?;
    let w = open(&s, "work");
    put(&s, &w, "auth.client_id", " ");
    assert_eq!(save(&s, &w), "Enter an application ID.");
    put(&s, &w, "auth.client_id", "other");
    put(&s, &w, "auth.tenant", "organizations");
    w.global::<area::Account>().invoke_sign_in_again();
    assert_eq!(w.get_status(), "Save the OAuth registration changes before signing in again.");
    choose(&s, &w, "graph.send", 1);
    put(&s, &w, "smtp.host", "");
    assert_eq!(save(&s, &w), "Enter an SMTP server to send via SMTP.");
    put(&s, &w, "smtp.host", "smtp.office365.com");
    choose(&s, &w, "graph.send", 0);
    save(&s, &w);
    let cfg = disk(&s);
    let acct = cfg.account("work")?;
    assert!(acct.sends_through_graph());
    assert!(matches!(&acct.auth, Auth::Oauth2 { client_id: Some(id), tenant, .. } if id == "other" && tenant == "organizations"));

    // A secret belongs to the ID it was entered with.
    let values = AccountSettings::read(&s.gui.paths.config_file, "work")?;
    let mut form = Form::default();
    let google = registration::Registration::load(&mut form, "google", Provider::Google, Some(&values));
    assert!(form.on("google.override") && !google.changed(&form));
    form.set_text("google.client_id", "third");
    assert_eq!(google.values(&form).unwrap_err().to_string(), "Enter a client secret.");
    assert_eq!(google.blank(&form).as_deref(), Some("google.client_secret"));
    Ok(())
}

#[test]
fn sign_in_reports_a_refusal_and_stops_when_closed() -> anyhow::Result<()> {
    use std::io::Write;
    let s = Session::seeded(KINDS, |_, _| Ok(()))?;
    let w = open(&s, "work");
    let begin = || { w.global::<area::Account>().invoke_sign_in(); s.window::<area::SignInWindow>() };
    let d = begin();
    assert_eq!(d.get_user(), "work@example.org");
    s.shot(&d, "sign-in");
    let url = d.get_url().to_string();
    let part = |name: &str| url.split(&format!("{name}=")).nth(1).unwrap().split('&').next().unwrap().to_owned();
    let host = part("redirect_uri").replace("%3A", ":").replace("%2F", "/").trim_start_matches("http://").trim_end_matches('/').to_owned();
    let mut peer = std::net::TcpStream::connect(&host)?;
    write!(peer, "GET /?error=access_denied&state={} HTTP/1.1\r\nHost: {host}\r\n\r\n", part("state"))?;
    s.wait(|| d.get_failure().contains("access_denied"));
    s.shot(&d, "sign-in-failed");
    s.click(&d, "Retry Sign-In");
    let again = s.window::<area::SignInWindow>();
    assert!(again.get_failure().is_empty());
    s.click(&again, "Cancel");
    s.wait(|| s.gui.frames.find::<area::SignInWindow>().is_none());
    assert!(w.get_status().is_empty());
    Ok(())
}

#[test]
fn storage_accounts_and_the_sharing_rule() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    std::fs::write(s.gui.paths.data_dir.join("file-sharing.json"),
        r#"{"enabled":true,"endpoint":"https://storage.googleapis.com","bucket":"bucket","access_key":"offline","region":"auto","threshold_mb":1,"days":2}"#)?;
    Accounts::migrate(&s.gui.paths)?;
    let id = Accounts::load(&s.gui.paths)?.storage[0].id.clone();
    let key = format!("{STORAGE_PREFIX}{id}");
    let w = open(&s, &key);
    let a = || w.global::<area::Account>();
    s.shot(&w, "storage");
    assert_eq!((a().get_storage_access().as_str(), a().get_storage_users().row_count()), ("Read and write configured", 2));
    assert_eq!(a().get_storage_users().row_data(0).unwrap().detail, "Automatic · 1 MB · 2 days");
    let form = || s.gui.settings.form.borrow();
    assert_eq!(w.global::<area::Form>().get_tabs().iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        ["Account", "Shared Files", "Sync & Backup"]);
    assert_eq!(w.global::<area::Form>().get_tab(), "Account");
    s.click(&w, "Shared Files");
    s.labelled(&w, "Stored Files…");
    s.shot(&w, "storage-shared-files");
    s.click(&w, "Sync & Backup");
    assert!(form().get("storage.mail_settings").is_none());
    s.labelled(&w, "Enable Private Sync");
    s.click(&w, "Enable Private Sync");
    let dialog = s.window::<area::PassphraseWindow>();
    assert!(!dialog.get_task_database());
    s.click(&dialog, "Task details and project organization");
    assert!(dialog.get_task_database());
    s.click(&dialog, "Cancel");
    assert!(!Accounts::load(&s.gui.paths)?.find(&id)?.tasks_database);
    assert_eq!(Accounts::load(&s.gui.paths)?.rule("first").mode, Mode::Automatic);
    s.shot(&w, "storage-application");
    s.click(&w, "Account");
    assert!(form().on("storage.include_sha256"));
    w.global::<area::Form>().invoke_set_on("storage.include_sha256".into(), false);
    assert!(!storage::values(&form(), &id).include_sha256);
    w.invoke_revert();
    assert!(form().on("storage.include_sha256"));
    choose(&s, &w, "storage.provider", 1);
    assert_eq!((form().text("storage.region"), form().text("storage.endpoint")), ("us-west-004", "https://s3.us-west-004.backblazeb2.com"));
    assert_eq!(w.global::<area::Form>().invoke_hint(0, "storage.secret".into()), "Re-enter the secret key");
    w.invoke_revert();
    put(&s, &w, "storage.bucket", "other-bucket");
    w.invoke_save();
    s.settle();
    let d = s.window::<MessageDialog>();
    assert_eq!(d.get_heading(), "Change storage location?");
    assert!(d.get_detail().contains("Accounts affected: first, second."));
    assert!(d.get_detail().contains("This clears the previous sharing settings."));
    s.click(&d, "Cancel");
    assert_eq!(Accounts::load(&s.gui.paths)?.storage[0].bucket, "bucket");
    w.invoke_revert();

    a().invoke_open_account("first".into());
    s.settle();
    assert_eq!(w.get_account(), "first");
    s.shot(&w, "sharing");
    assert!(s.gui.settings.form.borrow().get("share.storage").is_none());
    storage::file_sharing(&s.gui, "first");
    s.settle();
    assert_eq!(w.global::<area::Form>().get_tab(), "Shared Files");
    choose(&s, &w, "storage.mode", 3);
    put(&s, &w, "storage.secret", "offline-test-key");
    assert_eq!(save(&s, &w), "Storage settings saved.");
    let accounts = Accounts::load(&s.gui.paths)?;
    assert_eq!((accounts.rule("first").mode, accounts.rule("second").mode), (Mode::Manual, Mode::Manual));

    // A newly added service opens its common sharing controls.
    a().invoke_add_storage();
    let d = s.window::<area::SetupWindow>();
    assert!(!d.get_can_go_back());
    s.shot(&d, "setup-storage");
    let f = d.global::<area::Form>();
    for (key, text) in [("name", "New"), ("bucket", "new-bucket"), ("access", "example"), ("secret", "key")] { f.invoke_set_text(format!("storage.{key}").into(), text.into()); }
    d.invoke_add();
    s.wait(|| s.gui.frames.find::<area::SetupWindow>().is_none());
    assert_eq!(w.get_status(), "Storage added. Configure sharing for the selected accounts here.");
    assert_eq!(w.global::<area::Form>().get_tab(), "Shared Files");
    assert_eq!(form().chosen("storage.accounts"), ["*"]);
    w.invoke_revert();

    w.invoke_select(key.as_str().into());
    s.settle();
    w.invoke_remove();
    s.settle();
    answer(&s, "Remove");
    s.wait(|| w.get_status() == "Storage account removed.");
    assert_eq!(Accounts::load(&s.gui.paths)?.storage.len(), 1);
    Ok(())
}

#[test]
fn a_maildir_is_renamed_moved_verified_and_removed() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let w = open(&s, "first");
    let a = || w.global::<area::Account>();
    set_tab(&s.gui, "Advanced");
    assert!(a().get_path_ready() && !a().get_can_rename() && !a().get_verified());
    put(&s, &w, "maildir", "Saved");
    assert!(a().get_can_rename());
    a().invoke_rename();
    s.wait(|| w.get_status() == "Maildir renamed.");
    assert_eq!(disk(&s).account("first")?.maildir_name.as_deref(), Some("Saved"));
    assert!(a().get_path().ends_with("Saved") && !dirty(&s.gui));

    let taken = s.dir.path().join("taken");
    std::fs::create_dir_all(taken.join("Saved/cur"))?;
    put(&s, &w, "mail_dir", taken.to_str().unwrap());
    assert!(a().get_move_note().contains("Large moves can take a while."));
    assert!(save(&s, &w).contains("already in use"));
    assert!(disk(&s).account("first")?.mail_dir.is_none());
    let moved = s.dir.path().join("moved");
    put(&s, &w, "mail_dir", moved.to_str().unwrap());
    assert_eq!(save(&s, &w), "Settings applied.");
    assert!(s.gui.store.dir(s.first)?.starts_with(moved.join("Saved")));

    // The empty test Maildir lacks the body, so it cannot become an archive.
    a().invoke_verify();
    s.wait(|| s.gui.frames.find::<MessageDialog>().is_some());
    let d = s.window::<MessageDialog>();
    assert_eq!(d.get_heading(), "Mail is not ready to archive");
    s.click(&d, "Close");
    assert!(!a().get_verified());

    w.invoke_remove();
    s.settle();
    let d = s.window::<MessageDialog>();
    s.shot(&d, "remove");
    assert_eq!(d.get_heading(), "Remove first from Thurn?");
    assert!(d.get_detail().contains("Scheduled sends to cancel: 0.") && d.get_buttons().row_count() == 3);
    s.click(&d, "Remove");
    // The removal can finish within the click or start after it. A failed one reports why.
    s.wait(|| !s.gui.engine.applying.get() && (disk(&s).account("first").is_err() || w.get_status_error()));
    assert_eq!(disk(&s).accounts.len(), 1, "{}", w.get_status());
    assert!(moved.join("Saved").is_dir());
    Ok(())
}

#[test]
fn a_verified_account_can_become_an_archive() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let w = open(&s, "first");
    let a = || w.global::<area::Account>();
    let record = || {
        let v = Verified { messages: 300, folders: 5, archive_name: "First".into(), maildir: "/tmp/example".into(), calendars: Some(1), books: None, proof: "first:proof".into() };
        s.gui.settings.accounts.checks.borrow_mut().insert("first".into(), v.into());
        archive::show(&s.gui);
    };
    record();
    set_tab(&s.gui, "Advanced");
    s.shot(&w, "verified");
    assert_eq!(a().get_verified_text(), "Verified 300 messages in 5 folders.");
    a().invoke_convert();
    s.settle();
    answer(&s, "Continue");
    let d = s.window::<area::ArchiveWindow>();
    s.shot(&d, "archive");
    assert_eq!((d.get_folder().as_str(), d.get_calendars_label().as_str(), d.get_books_label().as_str()),
        ("example", "Convert calendars (1)", "Convert address books (sync disabled)"));
    assert!(d.get_calendars() && !d.get_books());
    d.set_folder("../bad".into());
    d.invoke_accepted();
    assert!(!d.get_error().is_empty());
    s.click(&d, "Cancel");
    w.invoke_select("second".into());
    s.settle();
    assert!(!a().get_verified());
    w.invoke_select("first".into());
    s.settle();
    assert!(a().get_verified());
    put(&s, &w, "display_name", "Renamed");
    save(&s, &w);
    assert!(!a().get_verified());
    Ok(())
}

#[test]
fn setup_asks_only_for_what_each_provider_needs() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    s.run("welcome-account");
    let d = s.window::<area::SetupWindow>();
    assert!(s.gui.frames.find::<area::SettingsWindow>().is_none());
    s.shot(&d, "setup-choose");
    let f = d.global::<area::Form>();
    let put = |key: &str, text: &str| { f.invoke_set_text(key.into(), text.into()); edited(&s, &f); };
    let check = |key: &str, on| { f.invoke_set_on(key.into(), on); edited(&s, &f); };
    let choose = |key: &str, index| { f.invoke_set_index(key.into(), index); edited(&s, &f); };
    let submit = || { d.invoke_add(); s.settle(); (f.get_error_key().to_string(), f.get_error().to_string()) };
    let blamed = |key: &str, text: &str| (key.to_owned(), text.to_owned());
    s.click(&d, "IMAP");
    put("email", "me@example.org");
    assert_eq!(submit(), blamed("imap", "Enter the IMAP server."));
    s.shot(&d, "setup-imap");
    put("imap", "imap.example.org");
    put("email", "invalid@");
    assert_eq!(submit(), blamed("email", "Enter one email address, such as me@example.com."));
    put("email", "me@example.org");
    assert_eq!(submit(), blamed("password", "Enter your password."));
    for (name, action) in [("Google", "Continue with Google"), ("Microsoft 365", "Continue with Microsoft"), ("Fastmail", "Continue with Fastmail"),
        ("iCloud", "Add Account"), ("Local Maildir", ""), ("CalDAV", ""), ("CardDAV", ""), ("JMAP", "Add Account")] {
        let last = d.get_heading();
        s.click(&d, "Back");
        assert_eq!((d.get_heading().as_str(), d.get_last()), ("Choose an account", last));
        s.click(&d, name);
        assert_eq!(d.get_heading(), name);
        s.shot(&d, &format!("setup-{}", name.split(' ').next().unwrap()));
        assert!(f.get_error().is_empty() && f.invoke_text(0, "email".into()) == "me@example.org");
        if !action.is_empty() { assert_eq!(d.get_rows().action, action); }
        match name {
            "Google" => {
                choose("google_mode", 1);
                assert!(d.get_rows().password && !d.get_rows().tasks && !f.invoke_enabled(0, "use.mail".into()));
                assert_eq!(submit().1, "Enter your Google app password.");
                s.shot(&d, "setup-Google-password");
            }
            "Fastmail" => {
                choose("fast_auth", 1);
                assert_eq!(d.get_rows().password_label, "API token");
                choose("transport", 1);
                assert!(d.get_rows().app_password && !f.invoke_on(0, "contacts.native".into()) && !f.invoke_enabled(0, "contacts.native".into()));
                assert_eq!(f.invoke_choices(0, "fast_auth".into()).row_data(1).unwrap(), "App password");
                assert_eq!(submit().1, "Enter your Fastmail credential.");
                s.shot(&d, "setup-Fastmail-password");
            }
            "iCloud" => {
                assert!(!d.get_rows().apple);
                check("icloud.contacts", true);
                assert!(d.get_rows().apple);
                check("use.mail", false);
                assert!(!d.get_rows().email && f.invoke_hint(0, "apple".into()) == "me@example.org");
                check("use.mail", true);
                assert_eq!(submit().1, "Enter your Apple app-specific password.");
            }
            "CalDAV" => {
                choose("caldav-only.provider", 2);
                assert_eq!(f.invoke_text(0, "caldav-only.url".into()), "https://caldav.icloud.com/");
                assert_eq!(submit().1, "Enter a display name.");
                choose("caldav-only.provider", 0);
                assert!(f.invoke_text(0, "caldav-only.url".into()).is_empty() && f.get_error().is_empty());
            }
            "JMAP" => {
                assert_eq!(submit().1, "Enter the JMAP base URL.");
                put("jmap_url", "https://mail.example.org");
                put("password", "secret");
                submit();
                assert_eq!(d.get_status(), "Enter the CardDAV server URL or disable contacts.");
            }
            _ => {}
        }
    }
    s.key(&d, slint::platform::Key::Escape, &[]);
    assert!(s.gui.frames.find::<area::SetupWindow>().is_none());
    assert_eq!(disk(&s).accounts.len(), 2);
    Ok(())
}

#[test]
fn setup_adds_mail_archives_and_calendars() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let fill = |d: &area::SetupWindow, values: &[(&str, &str)]| for (key, text) in values { d.global::<area::Form>().invoke_set_text((*key).into(), (*text).into()); };
    s.run("welcome-maildir");
    let d = s.window::<area::SetupWindow>();
    d.invoke_add();
    assert_eq!(d.get_status(), "Choose a Maildir folder.");
    let path = s.dir.path().join("archive");
    fill(&d, &[("local.name", "Old mail"), ("local.path", path.to_str().unwrap())]);
    d.global::<area::Form>().invoke_set_on("local.create".into(), true);
    d.invoke_add();
    s.wait(|| s.gui.frames.find::<area::SetupWindow>().is_none() && !s.gui.engine.applying.get());
    assert_eq!(disk(&s).account_label(&disk(&s).local[0].name), "Old mail");
    assert!(s.gui.frames.find::<area::SettingsWindow>().is_none());

    s.run("welcome-calendars");
    let d = s.window::<area::SetupWindow>();
    fill(&d, &[("caldav-only.name", "Home"), ("caldav-only.url", "https://dav.example.org/"), ("caldav-only.user", "me"), ("caldav-only.password", "secret")]);
    d.global::<area::Form>().invoke_pick("caldav-only.sources".into(), 0, true);
    d.invoke_add();
    s.settle();
    assert_eq!(disk(&s).dav[0].mail_accounts.as_deref(), Some(&["first".to_owned()][..]));

    let w = open(&s, "first");
    w.invoke_add();
    s.settle();
    let d = s.window::<area::SetupWindow>();
    s.click(&d, "IMAP");
    fill(&d, &[("email", "new@example.org"), ("name", "New"), ("password", "secret"), ("imap", "127.0.0.1"), ("smtp", "127.0.0.1")]);
    d.invoke_add();
    s.wait(|| s.gui.frames.find::<area::SetupWindow>().is_none() && !s.gui.engine.applying.get());
    let cfg = disk(&s);
    let acct = cfg.accounts.last().unwrap();
    assert_eq!((acct.identities[0].address.as_str(), acct.identities[0].name.as_deref()), ("new@example.org", Some("New")));
    assert_eq!(w.get_account(), acct.name.as_str());
    Ok(())
}

#[test]
fn a_backup_needs_its_passphrase_and_a_confirmation() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let file = s.dir.path().join("backup.backup");
    let queue = || crate::files::ANSWERS.with_borrow_mut(|a| a.push_back(vec![file.clone()]));
    queue();
    s.run("accounts-export");
    let d = s.window::<area::PassphraseWindow>();
    s.shot(&d, "export");
    d.invoke_accepted("short".into(), "short".into(), false);
    assert_eq!(d.get_error(), "Enter at least 8 characters");
    d.invoke_accepted("long enough".into(), "different".into(), false);
    assert_eq!(d.get_error(), "The passphrases do not match");
    d.invoke_accepted("long enough".into(), "long enough".into(), false);
    s.wait(|| file.is_file());
    s.settle();
    let import = |pass: &str| {
        queue();
        s.run("accounts-import");
        s.window::<area::PassphraseWindow>().invoke_accepted(pass.into(), "".into(), false);
        s.window::<MessageDialog>()
    };
    let d = import("wrong one");
    assert_eq!(d.get_heading(), "Could not open backup");
    s.click(&d, "Close");
    let d = import("long enough");
    s.shot(&d, "import");
    assert_eq!(d.get_heading(), "Replace settings with this backup?");
    s.click(&d, "Import and Restart");
    s.wait(|| !s.gui.engine.applying.get());
    assert!(s.gui.paths.config_file.with_extension("toml.bak").is_file());
    Ok(())
}

/// Own process, since the open vault is global.
#[test]
fn accounts_are_restored_while_mail_runs() -> anyhow::Result<()> {
    use thurn_auth::secrets;
    if !crate::testing::alone("settings::accounts::tests::accounts_are_restored_while_mail_runs", &[]) { return Ok(()); }
    let s = Session::new(1)?;
    let g = &s.gui;
    secrets::open_vault(&g.paths, secrets::MasterPassword::new("temporary vault".into()), true)?;
    let file = g.paths.data_dir.join("file-sharing.json");
    std::fs::write(&file, r#"{"storage":[{"name":"Saved files","enabled":true,"id":"d65c3a95-d61f-40b3-ab78-2a9c035fd849","bucket":"offline","access_key":"example","endpoint":"https://unused.invalid"}],"rules":{}}"#)?;
    let backup = s.dir.path().join("export.backup");
    thurn_app::accounts::export(&g.paths, &backup, "temporary password")?;
    let snapshot = thurn_app::accounts::prepare_import(&backup, "temporary password")?;
    std::fs::remove_file(&file)?;
    assert!(g.engine.available());
    g.restore_accounts(snapshot);
    assert!(g.engine.applying.get());
    s.wait(|| !g.engine.applying.get());
    assert_eq!(Accounts::load(&g.paths)?.storage[0].name, "Saved files");
    assert!(g.paths.config_file.with_extension("toml.bak").is_file());
    // Backup has no secret key, so the question comes before the restart.
    let d = s.window::<MessageDialog>();
    assert_eq!(d.get_heading(), "Accounts imported. Some credentials need attention.");
    assert!(!g.quitting.get());
    Ok(())
}

#[test]
fn signing_out_and_changing_the_sign_in_ask_first() -> anyhow::Result<()> {
    let s = Session::seeded(KINDS, |_, _| Ok(()))?;
    let w = open(&s, "work");
    auth::sign_out(&s.gui, disk(&s).account("work")?.clone(), false);
    s.settle();
    let d = s.window::<MessageDialog>();
    s.shot(&d, "sign-out");
    assert_eq!(d.get_heading(), "Sign out of work?");
    s.click(&d, "Sign Out");
    s.wait(|| !s.gui.engine.applying.get());
    assert!(s.gui.frames.find::<area::SignInWindow>().is_none());

    w.invoke_select("fast".into());
    s.settle();
    w.global::<area::Account>().invoke_change_auth();
    let d = s.window::<area::AuthWindow>();
    s.shot(&d, "change-auth");
    assert_eq!(d.get_methods().iter().collect::<Vec<_>>(), ["Sign in with Fastmail", "API token"]);
    let f = d.global::<area::Form>();
    f.invoke_set_index("method".into(), 1);
    edited(&s, &f);
    assert_eq!(d.get_caption(), "API token");
    d.invoke_save();
    assert!(!d.get_message().is_empty());
    f.invoke_set_text("credential".into(), "fmu1-secret".into());
    d.invoke_save();
    s.wait(|| s.gui.frames.find::<area::AuthWindow>().is_none() && !s.gui.engine.applying.get());
    assert!(matches!(disk(&s).account("fast")?.auth, Auth::Token { .. }));
    assert!(!std::fs::read_to_string(&s.gui.paths.config_file)?.contains("fmu1-secret"));
    Ok(())
}

#[test]
fn a_running_check_can_be_stopped() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    // Takes the connection and never answers.
    let server = std::net::TcpListener::bind("127.0.0.1:0")?;
    s.run("welcome-account");
    let d = s.window::<area::SetupWindow>();
    s.click(&d, "JMAP");
    let f = d.global::<area::Form>();
    for (key, text) in [("email", "me@example.org"), ("password", "secret"), ("jmap_url", &*format!("https://{}", server.local_addr()?))] {
        f.invoke_set_text(key.into(), text.into());
    }
    f.invoke_set_on("contacts.on".into(), false);
    f.invoke_set_on("calendars.native".into(), true);
    edited(&s, &f);
    d.invoke_add();
    s.settle();
    s.shot(&d, "setup-checking");
    assert_eq!((d.get_stop().as_str(), d.get_status().as_str(), d.get_busy()), ("Stop Check", "Checking JMAP calendar access…", true));
    s.click(&d, "Stop Check");
    s.wait(|| !d.get_busy());
    assert!(d.get_stop().is_empty());
    s.shot(&d, "setup-stopped");
    assert_eq!(disk(&s).accounts.len(), 2);
    Ok(())
}

#[test]
fn service_account_picker_and_common_sharing_parameters() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let storage = thurn_mail::sharing::Settings { name: "Shared storage".into(), enabled: true,
        bucket: "bucket".into(), access_key: "offline".into(), ..Default::default() };
    Accounts::save(&s.gui.paths, storage.clone(), "offline")?;
    let w = open(&s, &format!("{STORAGE_PREFIX}{}", storage.id));
    s.click(&w, "Shared Files");
    let f = w.global::<area::Form>();
    assert_eq!(f.invoke_picks(0, "storage.accounts".into()).row_count(), 3);
    assert!(f.invoke_picks(0, "storage.accounts".into()).row_data(0).unwrap().on);
    f.invoke_pick("storage.accounts".into(), 1, true);
    let picks = f.invoke_picks(0, "storage.accounts".into());
    assert!(!picks.row_data(0).unwrap().on && picks.row_data(1).unwrap().on);
    f.invoke_pick("storage.accounts".into(), 2, true);
    assert!(!f.invoke_picks(0, "storage.accounts".into()).row_data(0).unwrap().on);
    f.invoke_pick("storage.accounts".into(), 0, true);
    let picks = f.invoke_picks(0, "storage.accounts".into());
    assert!(picks.row_data(0).unwrap().on && !picks.row_data(1).unwrap().on && !picks.row_data(2).unwrap().on);
    f.invoke_pick("storage.accounts".into(), 1, true);
    choose(&s, &w, "storage.mode", 2);
    choose(&s, &w, "storage.threshold", 42);
    choose(&s, &w, "storage.days", 3);
    put(&s, &w, "storage.secret", "offline");
    assert_eq!(save(&s, &w), "Storage settings saved.");
    let accounts = Accounts::load(&s.gui.paths)?;
    let chosen = accounts.sending("first", None)?.unwrap();
    assert_eq!((chosen.threshold_mb, chosen.days), (42, 3));
    assert!(accounts.sending("second", None)?.is_none());
    s.shot(&w, "storage-common-sharing");
    s.click(&w, "Available to");
    s.shot(&w, "storage-account-picker");
    Ok(())
}

#[test]
fn advanced_exports_profile_settings_offline_and_previews_the_same_file() -> anyhow::Result<()> {
    let s = Session::seeded("[account.sync]\nbodies = '14d'\npoll_interval = '5m'\n", |_, _| Ok(()))?;
    let storage = thurn_mail::sharing::Settings {
        name: "Read only".into(), enabled: true, read_only: true,
        bucket: "offline".into(), access_key: "fixture".into(), ..Default::default()
    };
    Accounts::save(&s.gui.paths, storage.clone(), "fixture")?;
    let w = open(&s, &format!("{STORAGE_PREFIX}{}", storage.id));
    set_tab(&s.gui, "Sync & Backup");
    s.click(&w, "Advanced…");
    s.shot(&w, "local-backup");
    let file = s.dir.path().join("local.backup");
    let queue = || crate::files::ANSWERS.with_borrow_mut(|a| a.push_back(vec![file.clone()]));
    queue();
    s.click(&w, "Export Backup to File…");
    let d = s.window::<area::PassphraseWindow>();
    assert!(d.get_exporting() && !d.get_allow_storage_keys());
    d.invoke_accepted("backup passphrase".into(), "backup passphrase".into(), true);
    s.wait(|| !w.get_busy());
    assert!(!w.get_status_error(), "{}", w.get_status());
    assert!(w.get_status().contains("Encrypted account backup saved"));
    let bytes = thurn_auth::secrets::open_backup("backup passphrase", &std::fs::read(&file)?)?;
    let bundle: serde_json::Value = serde_json::from_slice(&bytes)?;
    assert_eq!(bundle["storage_keys"], serde_json::json!({}));
    let cfg = thurn_app::config::edit::validate_text(bundle["config"].as_str().unwrap())?;
    assert_eq!(cfg.accounts.len(), 2);
    assert_eq!(cfg.account("second")?.sync, disk(&s).account("second")?.sync);
    assert!(cfg.plain_passwords().is_empty());
    queue();
    s.click(&w, "Import Backup from File…");
    let options = s.window::<area::PassphraseWindow>();
    assert!(!options.get_recover_device());
    s.shot(&options, "restore-options");
    options.invoke_accepted("backup passphrase".into(), "".into(), false);
    let preview = s.window::<MessageDialog>();
    assert!(preview.get_detail().contains("Set up another device"));
    assert!(preview.get_detail().contains("download limits"));
    assert!(preview.get_detail().contains("Backup from"));
    s.shot(&preview, "setup-preview");
    assert!(preview.get_detail().contains("File storage connections, credentials and sharing rules remain unchanged."));
    s.click(&preview, "Cancel");
    queue();
    s.click(&w, "Import Backup from File…");
    let options = s.window::<area::PassphraseWindow>();
    s.click(&options, "Recover this device");
    assert!(options.get_recover_device());
    options.invoke_accepted("backup passphrase".into(), "".into(), false);
    let recovery = s.window::<MessageDialog>();
    assert!(recovery.get_detail().contains("Recover this device"));
    assert!(recovery.get_detail().contains("File storage connections, credentials and sharing rules remain unchanged."));
    s.click(&recovery, "Cancel");
    assert!(!s.gui.paths.config_file.with_extension("toml.bak").exists());
    Ok(())
}

#[test]
fn storage_backup_keeps_local_export_when_upload_fails_and_reviews_preserving_storage() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let storage = thurn_mail::sharing::Settings { name: "Backups".into(), enabled: true,
        bucket: "offline".into(), access_key: "fixture".into(), ..Default::default() };
    Accounts::save(&s.gui.paths, storage.clone(), "fixture")?;
    let w = open(&s, &format!("{STORAGE_PREFIX}{}", storage.id));
    set_tab(&s.gui, "Sync & Backup");
    let file = s.dir.path().join("manual-settings.backup");
    crate::files::ANSWERS.with_borrow_mut(|a| a.push_back(vec![file.clone()]));
    s.click(&w, "Back Up Now…");
    let name = s.window::<area::BackupWindow>();
    name.set_name("../invalid".into());
    name.invoke_action("send".into());
    assert!(!name.get_error().is_empty());
    name.set_name("test-setup".into());
    name.invoke_action("send".into());
    let d = s.window::<area::PassphraseWindow>();
    // Test secrets are thread-local, so the transfer worker has no storage key.
    d.invoke_accepted("fixture-passphrase".into(), "fixture-passphrase".into(), false);
    s.wait(|| !w.get_busy() && w.get_status_error());
    assert!(w.get_status().contains("Local backup saved") && w.get_status().contains("Upload failed"));
    assert!(file.is_file());
    assert!(!std::fs::read_to_string(&file).unwrap_or_default().contains("[[account]]"));
    crate::files::ANSWERS.with_borrow_mut(|a| a.push_back(vec![file]));
    s.click(&w, "Advanced…");
    s.click(&w, "Import Backup from File…");
    s.window::<area::PassphraseWindow>().invoke_accepted("fixture-passphrase".into(), "".into(), false);
    let d = s.window::<MessageDialog>();
    assert!(d.get_detail().contains("File storage connections, credentials and sharing rules remain unchanged."));
    s.click(&d, "Cancel");
    assert_eq!(Accounts::load(&s.gui.paths)?.find(&storage.id)?.bucket, "offline");
    Ok(())
}

#[test]
fn google_clear_local_data_requires_confirmation_and_keeps_account_when_cancelled() -> anyhow::Result<()> {
    let s = Session::seeded(KINDS, |_, _| Ok(()))?;
    let w = open(&s, "google");
    s.click(&w, "Sign Out and Delete Local Data…");
    let d = s.window::<MessageDialog>();
    assert!(d.get_detail().contains("configured but will be disabled"));
    assert!(d.get_detail().contains("Google data, other accounts, shared files and local archives are unchanged"));
    s.click(&d, "Cancel");
    assert!(disk(&s).account("google")?.enabled);
    Ok(())
}

#[test]
fn private_sync_requires_explicit_enrollment_and_matching_passphrases() -> anyhow::Result<()> {
    let s = Session::new(0)?;
    let storage = thurn_mail::sharing::Settings {
        name: "Sync test".into(), enabled: true, tasks_database: true,
        bucket: "fixture".into(), access_key: "fixture".into(), ..Default::default()
    };
    Accounts::save(&s.gui.paths, storage.clone(), "fixture")?;
    let window = open(&s, &format!("{STORAGE_PREFIX}{}", storage.id));
    set_tab(&s.gui, "Sync & Backup");
    s.click(&window, "Enable Private Sync");
    let dialog = s.window::<area::PassphraseWindow>();
    assert!(dialog.get_private_sync() && !dialog.get_sync_mail());
    assert!(!dialog.get_sync_annotations() && !dialog.get_sync_calendar());
    assert!(!dialog.get_sync_automatic() && !dialog.get_sync_account_backup());
    s.click(&dialog, "Back up changed sync data");
    assert!(dialog.get_sync_automatic() && !dialog.get_sync_account_backup());
    assert!(!dialog.get_sync_contacts() && !dialog.get_sync_local_tasks());
    s.click(&dialog, "Calendar visibility");
    assert!(dialog.get_sync_visibility());
    dialog.invoke_accepted("short".into(), "short".into(), false);
    assert!(dialog.get_error().contains("12"));
    dialog.invoke_accepted("fixture passphrase".into(), "different".into(), true);
    assert!(dialog.get_error().contains("do not match"));
    s.click(&dialog, "Cancel");
    assert!(thurn_app::private_sync::selection(&s.db)?.is_none());
    Ok(())
}

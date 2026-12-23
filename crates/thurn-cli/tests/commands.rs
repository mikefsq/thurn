//! Run the public executable with an isolated, account-free profile.
use std::process::{Command, Stdio};

fn profile(dir: &tempfile::TempDir) -> std::path::PathBuf {
    // Windows temp directories can inherit broad access. Let Thurn create
    // the profile with its private ACL before any fixture files are written.
    let home = dir.path().join("profile");
    #[cfg(windows)]
    invoke(&home, &["paths"], 0);
    #[cfg(not(windows))]
    std::fs::create_dir(&home).unwrap();
    home
}

fn invoke(home: &std::path::Path, args: &[&str], expected: i32) -> String {
    let result = Command::new(env!("CARGO_BIN_EXE_thurn-cli"))
        .env("THURN_HOME", home)
        .env("THURN_KEYRING", "0")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert_eq!(result.status.code(), Some(expected), "{args:?}: {stderr}");
    format!("{stderr}{}", String::from_utf8_lossy(&result.stdout))
}

#[test]
fn usage_and_runtime_exit_codes() {
    let dir = tempfile::tempdir().unwrap();
    let home = profile(&dir);
    let run = |args: &[&str], expected| invoke(&home, args, expected);
    for command in [
        "version",
        "--version",
        "-V",
        "help",
        "--help",
        "-h",
        "paths",
    ] {
        run(&[command], 0);
    }
    assert!(!home.join("config.toml").exists());
    assert!(run(&["account", "list"], 0).contains("No accounts"));
    let message = run(&["folder"], 2);
    assert!(message.contains("thurn-cli folder") && !message.contains("thurn-cli calendar"));
    let help = run(&["help", "folder"], 0);
    assert!(help.contains("thurn-cli folder") && !help.contains("thurn-cli calendar"));
    for (args, reason) in [
        (
            "calendar delete TITLE --on 2026-12-14 --following 2026-12-14",
            "choose either --on or --following",
        ),
        ("calendar busy", "--calendar NAME (asks its server)"),
        ("calendar busy --calendar Work", "--as ADDRESS (yours)"),
        (
            "calendar busy --calendar Work --as me --day bad",
            "--day 2026-12-10",
        ),
        ("calendar answer TITLE accept --on bad", "--on 2026-12-14"),
        (
            "calendar invite TITLE",
            "--from ADDRESS (one of your identities)",
        ),
        ("calendar move TITLE", "--to CALENDAR"),
    ] {
        let message = run(&args.split_whitespace().collect::<Vec<_>>(), 2);
        assert!(
            message.find(reason).unwrap() < message.find("thurn-cli calendar").unwrap(),
            "{message}"
        );
    }
    for args in [
        "contacts list --bogus",
        "account add-local",
        "account sign-out",
        "account typo",
        "db typo",
        "calendar answer",
        "calendar show",
        "invite apply",
        "calendar nonsense",
        "contacts import",
        "calendar auto-apply --bogus",
        "calendar cancel",
        "calendar activity bad",
    ] {
        run(&args.split_whitespace().collect::<Vec<_>>(), 2);
    }
    for args in [
        "calendar",
        "calendar list",
        "contacts list",
        "search q",
        "folder list",
        "show id",
        "doctor",
    ] {
        assert!(
            run(&args.split_whitespace().collect::<Vec<_>>(), 1).contains("Missing configuration")
        );
    }
    assert!(!home.join("config.toml").exists());
    // Windows validates both the profile and data ACLs during discovery.
    #[cfg(windows)]
    assert!(home.join("data").read_dir().unwrap().next().is_none());
    #[cfg(not(windows))]
    assert!(!home.join("data").exists());
    run(&["contacts", "new-local", "Book"], 0);
    assert!(run(&["compose"], 1).contains("Add a mail account"));
    for args in [
        "folder new --bogus",
        "folder rename a x y --in p",
        "folder subscriptions a b",
        "forward id --attach",
        "reply",
        "sync --ones",
        "check --message a --rescan b",
        "key export a b",
        "key fetch --smime a",
        "auth --paste",
        "import f --typo",
        "rules --account a try",
        "attachments id --save 1 --open 2",
        "complete a b",
        "contacts show a --row",
        "calendar add",
        "show id --page --html",
        "redirect id",
        "export f g",
        "invites --unknown",
        "paths extra",
        "version extra",
    ] {
        run(&args.split_whitespace().collect::<Vec<_>>(), 2);
    }
    run(&["calendar", "new-local", "Test"], 0);
    run(
        &[
            "calendar",
            "add",
            "Meeting",
            "tomorrow 2:15 P.M.",
            "--calendar=Test",
        ],
        0,
    );
    run(&["calendar", "show", "Meeting", "--calendar", "test"], 0);
    run(
        &[
            "contacts",
            "add",
            "Ann Lee",
            "ann@example.test",
            "--book",
            "Book",
        ],
        0,
    );
    run(&["contacts", "show", "Ann Lee", "--raw"], 0);
    run(&["contacts", "show", "--raw", "Ann Lee"], 0);
    let mail = home.join("Maildir");
    run(
        &[
            "account",
            "add-local",
            "Disk",
            mail.to_str().unwrap(),
            "--create",
        ],
        0,
    );
    run(&["doctor"], 0);
    run(&["account", "test", "Disk"], 0);
    std::fs::rename(&mail, home.join("Offline")).unwrap();
    assert!(run(&["doctor"], 1).contains("check(s) failed"));
}

#[test]
fn partial_dav_failures_preserve_successes_and_exit_one() {
    use std::io::{BufRead, BufReader, Read, Write};
    use thurn_base::Paths;
    use thurn_store::store::Store;
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", server.local_addr().unwrap());
    let dir = tempfile::tempdir().unwrap();
    let home = profile(&dir);
    let paths = Paths {
        config_file: home.join("config.toml"),
        data_dir: home.join("data"),
    };
    std::fs::write(
        &paths.config_file,
        format!(
            r#"
        [[dav]]
        name = "people"
        kind = "carddav"
        user = "test"
        password = "fixture"
        url = "{base}/"
        [[dav]]
        name = "offline"
        kind = "caldav"
        user = "test"
        password = "fixture"
        url = "http://127.0.0.1:0/"
    "#
        ),
    )
    .unwrap();
    let book = Store::open(&paths)
        .unwrap()
        .upsert_book("people", &format!("{base}/contacts/"), "People")
        .unwrap();
    std::fs::write(
        home.join("in.vcf"),
        ["bad", "good"]
            .map(|id| format!("BEGIN:VCARD\r\nVERSION:3.0\r\nUID:{id}\r\nFN:{id}\r\nEND:VCARD\r\n"))
            .concat(),
    )
    .unwrap();
    let mock = std::thread::spawn(move || {
        for peer in server.incoming().take(5) {
            let mut peer = peer.unwrap();
            let mut reader = BufReader::new(&peer);
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            let mut len = 0;
            for line in reader.by_ref().lines() {
                let line = line.unwrap();
                if line.is_empty() {
                    break;
                }
                if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length: ") {
                    len = n.parse().unwrap();
                }
            }
            reader.read_exact(&mut vec![0; len]).unwrap();
            let (status, body) = if request.starts_with("PUT /contacts/bad.vcf ") {
                ("400 Bad Request", "")
            } else if request.starts_with("PUT /contacts/good.vcf ") {
                ("201 Created", "")
            } else {
                assert!(request.starts_with("PROPFIND "), "{request}");
                (
                    "207 Multi-Status",
                    r#"<multistatus xmlns="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
                <response><href>/</href><propstat><prop>
                <current-user-principal><href>/</href></current-user-principal>
                <c:calendar-home-set><href>/</href></c:calendar-home-set>
                <resourcetype><c:calendar/></resourcetype><displayname>Events</displayname>
                </prop><status>HTTP/1.1 200 OK</status></propstat></response></multistatus>"#,
                )
            };
            write!(peer, "HTTP/1.1 {status}\r\nConnection: close\r\nETag: \"a\"\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        }
    });
    let result = invoke(
        &home,
        &["contacts", "import", home.join("in.vcf").to_str().unwrap()],
        1,
    );
    assert!(result.contains("1 of 2 cards failed to import"), "{result}");
    let cards = Store::open(&paths).unwrap().cards(Some(book)).unwrap();
    assert_eq!(cards.len(), 1);
    assert!(cards[0].url.ends_with("/good.vcf"));
    let result = invoke(&home, &["dav", "calendars"], 1);
    assert!(
        result.contains("1 of 2 servers failed") && result.contains("Events [people]"),
        "{result}"
    );
    mock.join().unwrap();
}

#[test]
fn task_done_requires_one_title_within_the_selected_list() {
    let dir = tempfile::tempdir().unwrap();
    let home = profile(&dir);
    let run = |args: &[&str], code| invoke(&home, args, code);
    for name in ["Work", "Home"] {
        run(&["calendar", "new-task-list", name], 0);
        run(&["calendar", "task-add", "Same", "--calendar", name], 0);
    }
    assert!(run(&["calendar", "task-done", "same"], 1).contains("Multiple tasks"));
    assert_eq!(run(&["calendar", "tasks"], 0).matches("[ ] Same").count(), 2);
    run(&["calendar", "task-done", "Same", "--calendar", "Work"], 0);
    let tasks = run(&["calendar", "tasks", "--all"], 0);
    assert!(tasks.contains("[x] Same [Work]") && tasks.contains("[ ] Same [Home]"));
    run(&["calendar", "task-add", "same", "--calendar", "Work"], 0);
    assert!(run(&["calendar", "task-done", "Same", "--undo", "--calendar", "Work"], 1).contains("Multiple tasks"));
    assert!(run(&["calendar", "tasks", "--all"], 0).contains("[x] Same [Work]"));
}

#[test]
fn calendar_import_accepts_vcalendar_1() {
    let dir = tempfile::tempdir().unwrap();
    let home = profile(&dir);
    let run = |args: &[&str], code| invoke(&home, args, code);
    run(&["calendar", "new-local", "Work"], 0);
    let file = home.join("legacy.vcs");
    std::fs::write(&file, "BEGIN:VCALENDAR\r\nVERSION:1.0\r\nBEGIN:VEVENT\r\nUID:example\r\nDTSTART:20261215T090000Z\r\nDTEND:20261215T100000Z\r\nRRULE:D1 #4\r\nSUMMARY:Daily meeting\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n").unwrap();
    let result = run(&["calendar", "import", file.to_str().unwrap(), "--calendar", "Work"], 0);
    assert!(result.contains("imported 1 items into Work"), "{result}");
    let text = run(&["calendar", "export", "Work"], 0);
    assert!(text.contains("FREQ=DAILY") && text.contains("COUNT=4") && !text.contains("D1 #4"), "{text}");
}

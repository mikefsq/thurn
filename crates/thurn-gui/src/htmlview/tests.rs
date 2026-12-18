use super::*;
use std::net::TcpListener;
use std::time::{Duration, Instant};
use thurn_render::browser::{self, CLEAN_POLICY, PRINT_POLICY, VIEWER_POLICY};

// Deliberately bypass the sanitizer. A policy regression must be observable
// even if the sanitizer would normally strip every one of these references.
const PAYLOAD: &str = r#"
    <base href="http://remote.example/">
    <link rel="stylesheet" href="http://remote.example/sheet">
    <style>@import url(http://remote.example/import);
    @font-face {font-family:probe;src:url(http://remote.example/font)}
    body {font-family:probe}</style>
    <p style="background-image:url(http://remote.example/style)">probe</p>
    <img src="relative"><img src="http://remote.example/img">
    <img srcset="http://remote.example/srcset 1x">
    <picture><source srcset="http://remote.example/source"><img src="http://remote.example/fallback"></picture>
    <iframe src="http://remote.example/frame"></iframe>
    <object data="http://remote.example/object"></object><embed src="http://remote.example/embed">
    <video poster="http://remote.example/poster"></video>
    <svg><image href="http://remote.example/svg" width="10" height="10"/></svg>
    <script src="http://remote.example/script"></script>
    <meta http-equiv="refresh" content="0;url=http://remote.example/refresh">"#;

fn probe(listener: &TcpListener, policy: &str, body: &str) -> anyhow::Result<bool> {
    let (settings, session) = locked_parts();
    let view = web_view(&settings, &session, false);
    let window = gtk::Window::builder().child(&view).build();
    window.present();
    let finished = Rc::new(Cell::new(None));
    let done = finished.clone();
    view.connect_load_changed(move |_, event| {
        if event == webkit6::LoadEvent::Finished {
            done.set(Some(Instant::now()));
        }
    });
    let page = if policy.is_empty() {
        body.to_owned()
    } else {
        format!(r#"<meta http-equiv="Content-Security-Policy" content="{policy}">{body}"#)
    };
    let start = Instant::now();
    view.load_html(&page, Some("about:blank"));
    let mut connected = false;
    glib::MainContext::default().block_on(async {
        loop {
            match listener.accept() {
                Ok(_) => connected = true,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => (),
                Err(e) => return Err(e),
            }
            if policy.is_empty() {
                if connected || start.elapsed() >= Duration::from_secs(5) {
                    break;
                }
            } else if finished
                .get()
                .is_some_and(|t| t.elapsed() >= Duration::from_secs(2))
            {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(15),
                "WebKit load timed out"
            );
            glib::timeout_future(Duration::from_millis(10)).await;
        }
        Ok(())
    })?;
    if !policy.is_empty() && body == PAYLOAD {
        let text = glib::MainContext::default().block_on(view.evaluate_javascript_future(
            "document.querySelector('p').textContent",
            None,
            None,
        ))?;
        assert_eq!(text.to_str(), "probe", "the unsanitized fixture must load");
    }
    window.close();
    // Keep dispatching through teardown. Attribute late connections to
    // this page and drain the listener before starting the next policy.
    drop(view);
    drop(session);
    let mut quiet = Instant::now();
    while quiet.elapsed() < Duration::from_millis(300) {
        glib::MainContext::default().block_on(glib::timeout_future(Duration::from_millis(10)));
        match listener.accept() {
            Ok(_) => {
                connected = true;
                quiet = Instant::now();
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => (),
            Err(e) => return Err(e.into()),
        }
        anyhow::ensure!(start.elapsed() < Duration::from_secs(20), "proxy did not go quiet");
    }
    Ok(connected)
}

#[test]
#[ignore = "requires an isolated GTK display and exclusive use of the WebKit proxy port"]
fn content_policy_blocks_remote_requests() -> anyhow::Result<()> {
    gtk::init()?;
    let _shutdown = Shutdown;
    let listener = TcpListener::bind("127.0.0.1:9")?;
    listener.set_nonblocking(true)?;
    for (policy, page) in [
        (VIEWER_POLICY, browser::for_viewer("", &[])),
        (VIEWER_POLICY, browser::sanitize("", "", &[])),
        (CLEAN_POLICY, browser::for_clean("", &[], "")),
        (PRINT_POLICY, browser::print_document("")),
    ] {
        assert!(page.contains(&format!(
            r#"<meta http-equiv="Content-Security-Policy" content="{policy}">"#
        )));
    }
    for policy in [VIEWER_POLICY, CLEAN_POLICY, PRINT_POLICY] {
        assert!(
            !probe(&listener, policy, PAYLOAD)?,
            "request escaped {policy}"
        );
    }
    // Connection hints are outside the resource policy. Record TCP activity
    // separately. A silent proxy cannot establish whether a DNS lookup ran.
    for rel in ["preconnect", "dns-prefetch"] {
        let link = format!(r#"<link rel="{rel}" href="http://{rel}.example/">"#);
        let connected = probe(&listener, VIEWER_POLICY, &link)?;
        println!("{rel} connected to proxy: {connected}");
        let raw = format!("Content-Type: text/html\r\n\r\n{link}<p>probe</p>");
        assert!(!browser::print_page(raw.as_bytes()).contains(".example"));
        assert!(!browser::sanitize(&link, "", &[]).contains(".example"));
        assert!(!browser::for_viewer(&link, &[]).contains(".example"));
        assert!(!browser::for_clean(&link, &[], "").contains(".example"));
    }
    assert!(
        probe(&listener, "", PAYLOAD)?,
        "control load missed the proxy"
    );
    Ok(())
}

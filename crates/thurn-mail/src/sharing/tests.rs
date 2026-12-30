use super::{*, testing::*};
use crate::{compose::parse_addrs, send::outbox::saved_source};
use tokio::{
    io::AsyncReadExt,
    net::TcpListener,
};

#[test]
fn signature_and_origin_binding() -> Result<()> {
    let (_dir, paths, _, mut s, _) = fixture()?;
    assert!(Accounts::load(&paths)?.sending("a", None)?.is_none());
    assert!(
        s.remote().signed_get(
            "synthetic",
            "/bucket/thurn/files/0123456789abcdef0123456789abcdef",
            "20261219T131415Z",
            604800
        )
        .ends_with(
            "X-Amz-Signature=373f9684f5ab35d0219e39e2d184aa6a71cfd35155565ce29efd87b7125ceaff"
        )
    );
    crate::secrets::fail_next_write();
    assert!(Accounts::save(&paths, s.clone(), "synthetic").is_err());
    assert!(!Settings::file(&paths).exists());
    Accounts::save(&paths, s.clone(), "synthetic")?;
    assert!(!fs::read_to_string(Settings::file(&paths))?.contains("synthetic"));
    let mut changed = s.clone();
    for bad in [
        "http://host.example",
        "https://host.example/b",
        "https://user@host.example",
        "https://host.example/?",
        "https://host.example/path/..",
        "https://other.invalid",
    ] {
        changed.endpoint = bad.into();
        assert!(Accounts::save(&paths, changed.clone(), "").is_err());
    }
    s.days = 8;
    assert!(Accounts::save(&paths, s.clone(), "").is_err());
    Accounts::remove(&paths, &s.id)?;
    assert!(crate::secrets::lookup("sharing", &s.key(&paths))?.is_none());
    Ok(())
}


fn sent_link(paths: &Paths, raw: &[u8]) -> Link {
    let msg = mail_parser::MessageParser::default().parse(raw).unwrap();
    let mut sent = links(&msg.body_text(0).unwrap(), paths, true);
    assert_eq!(sent.len(), 1);
    sent.remove(0)
}

#[tokio::test]
async fn correcting_a_bucket_reuses_the_saved_key_only_on_save_or_test() -> Result<()> {
    let (_dir, paths, _, mut s, _) = fixture()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    s.endpoint = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(mock(listener, Default::default()));
    s.bucket = "missing-bucket".into();
    Accounts::save(&paths, s.clone(), "synthetic")?;
    let original = s.clone();
    let before = fs::read(Settings::file(&paths))?;
    let error = s.check(&paths, "")?.test().await.unwrap_err().to_string();
    assert!(error.contains("404") && error.contains("bucket name"));
    assert!(!error.contains("expiry") && !error.contains(&s.endpoint));
    s.bucket = "bucket".into();
    let test = s.check(&paths, "")?;
    assert_eq!(test.remote.secret.as_str(), "synthetic");
    test.test().await?;
    assert_eq!(fs::read(Settings::file(&paths))?, before);
    assert!(s.open(&paths).is_err());
    crate::secrets::fail_next_write();
    assert!(Accounts::save(&paths, s.clone(), "").is_err());
    assert_eq!(fs::read(Settings::file(&paths))?, before);
    assert_eq!(original.secret(&paths)?.as_str(), "synthetic");
    Accounts::save(&paths, s.clone(), "")?;
    Storage::connect(&paths, &s.id)?.test().await?;
    assert_eq!(s.secret(&paths)?.as_str(), "synthetic");
    assert!(original.secret(&paths).is_err());
    assert!(!fs::read_to_string(Settings::file(&paths))?.contains("synthetic"));
    server.abort();
    Ok(())
}

#[test]
fn blank_storage_key_is_scoped_to_the_saved_account_and_signing_settings() -> Result<()> {
    let (_dir, paths, _, mut s, _) = fixture()?;
    assert!(Accounts::save(&paths, s.clone(), "").is_err());
    Accounts::save(&paths, s.clone(), "first")?;
    let mut changed = s.clone();
    changed.prefix = "folder".into();
    Accounts::save(&paths, changed.clone(), "")?;
    assert_eq!(changed.secret(&paths)?.as_str(), "first");
    assert!(s.secret(&paths).is_err());
    s = changed;
    for field in ["endpoint", "region", "access", "account"] {
        let mut edited = s.clone();
        match field {
            "endpoint" => edited.endpoint = "https://example.invalid".into(),
            "region" => edited.region = "eu-west-1".into(),
            "access" => edited.access_key = "OTHER".into(),
            _ => edited.id = uuid::Uuid::new_v4().to_string(),
        }
        assert!(edited.check(&paths, "").is_err());
        assert!(Accounts::save(&paths, edited, "").is_err());
    }
    assert_eq!(s.secret(&paths)?.as_str(), "first");
    s.access_key = "OTHER".into();
    Accounts::save(&paths, s.clone(), "replacement")?;
    assert_eq!(s.secret(&paths)?.as_str(), "replacement");
    Ok(())
}

#[tokio::test]
async fn private_upload_reuse_and_explicit_renewal() -> Result<()> {
    let (_dir, paths, cfg, mut s, mut d) = fixture()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    s.endpoint = format!("http://{}", listener.local_addr()?);
    Accounts::save(&paths, s.clone(), "synthetic")?;
    Accounts::set_rule(&paths, "a", automatic(&s))?;
    let bucket = std::sync::Arc::new(std::sync::Mutex::new(Bucket::default()));
    let server = tokio::spawn(mock(listener, bucket.clone()));
    let mut storage = Storage::connect(&paths, &s.id)?;
    let file = paths.data_dir.join("Résumé & budget.xlsx");
    let alias = paths.data_dir.join("other.xlsx");
    fs::write(&file, BYTES)?;
    let (private, uploaded) = storage.upload_private(&paths, &file).await?;
    assert!(uploaded);
    assert_eq!(private.state(), State::Private);
    assert!(private.uploaded.is_some());
    assert!(storage.copy_link(&private).await.is_err());
    assert!(storage.rotate(&private, None).await.is_err());
    fs::write(&alias, vec![0; BYTES.len()])?;
    assert!(
        storage
            .matching(&Pending::snapshot(&paths, &s, &alias)?)
            .await?
            .is_none()
    );
    fs::write(&alias, BYTES)?;
    assert_eq!(
        storage.upload_private(&paths, &alias).await?,
        (private.clone(), false)
    );
    let (renamed, notices) = Pending::prepare(&paths, &s, &[alias]).await?;
    assert_eq!(renamed[0].name(), private.name);
    assert_eq!(notices.len(), 1);
    d.shared = vec![Pending::stored(&paths, &s, &private)?];
    let first = build(&paths, &d).await?;
    let link = sent_link(&paths, &first.message);
    assert_eq!(link.id, private.id);
    let active = storage.current(&link.id).await?;
    assert_eq!(active.uploaded, private.uploaded);
    assert_eq!(active.state(), State::Active);
    assert_eq!(
        storage.upload_private(&paths, &file).await?,
        (active.clone(), false)
    );

    // Even a different default lifetime must not change the existing URL.
    s.days = 2;
    Accounts::set_rule(
        &paths,
        "a",
        Rule {
            days: 2,
            ..automatic(&s)
        },
    )?;
    d.to = parse_addrs("another@example.org");
    d.shared = vec![Pending::snapshot(&paths, &s, &file)?];
    let second = sent_link(&paths, &build(&paths, &d).await?.message);
    assert_eq!(link.url(), second.url());
    assert_eq!(link.expiry, second.expiry);
    let (mut fwd, references) = Draft::forward_sent(&cfg, "a", &first.sent_copy, &paths)?;
    let mut forwarded = prepare_forward(&paths, "a", references).await?.0;
    fwd.shared = vec![forwarded.remove(0).include_forward(&paths, "a").await?];
    assert!(fwd.shared[0].has_link());
    fwd.to = parse_addrs("third@example.org");
    assert_eq!(
        link.url(),
        sent_link(&paths, &build(&paths, &fwd).await?.message).url()
    );
    let (files, notices) = Pending::prepare(&paths, &s, std::slice::from_ref(&file)).await?;
    assert!(notices.is_empty() && files[0].is_remote() && files[0].active());
    assert!(files[0].same_file(&d.shared[0]));
    assert_eq!(storage.current(&link.id).await?, active);
    assert_eq!(bucket.lock().unwrap().copies, 1);

    d.shared = files;
    d.shared[0].set_renew(true);
    d.send_at = Some(100);
    let raw = d.build_unchecked()?.sent_copy;
    preserve(&d, &raw)?;
    let mut scheduled = Draft::reopen_scheduled(&cfg, "a", &raw)?;
    restore(&paths, &mut scheduled, &saved_source("a", &raw))?;
    assert!(scheduled.shared[0].renew());
    let next = sent_link(&paths, &build(&paths, &scheduled).await?.message);
    assert_eq!(link.id, next.id);
    assert_ne!(link.url(), next.url());
    assert!(next.url().contains("X-Amz-Expires=172800"));
    assert_eq!(reqwest::get(link.url()).await?.status(), 404);
    assert_eq!(reqwest::get(next.url()).await?.status(), 200);
    // A separately rotated URL cannot be detected without contacting storage.
    assert_eq!(sent_link(&paths, &build(&paths, &fwd).await?.message).url(), link.url());
    assert_eq!(bucket.lock().unwrap().copies, 2);
    storage
        .rotate(&storage.current(&link.id).await?, None)
        .await?;
    d.shared = vec![Pending::snapshot(&paths, &s, &file)?];
    assert!(build(&paths, &d).await.is_err());
    let (_, notices) = Pending::prepare(&paths, &s, &[file]).await?;
    assert_eq!(notices.len(), 1);
    assert_eq!(bucket.lock().unwrap().uploads, 1);
    server.abort();
    Ok(())
}

#[tokio::test]
async fn include_freezes_the_card_and_send_needs_no_storage_connection() -> Result<()> {
    for checksum in [true, false] {
        let (_dir, paths, cfg, mut s, mut d) = fixture()?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        s.endpoint = format!("http://{}", listener.local_addr()?);
        s.include_sha256 = checksum;
        Accounts::save(&paths, s.clone(), "synthetic")?;
        Accounts::set_rule(&paths, "a", automatic(&s))?;
        let bucket = Arc::new(std::sync::Mutex::new(Bucket::default()));
        let server = tokio::spawn(mock(listener, bucket.clone()));
        let file = paths.data_dir.join("Résumé & budget.xlsx");
        let data = vec![42; 6_025_728];
        fs::write(&file, &data)?;
        let mut storage = Storage::connect(&paths, &s.id)?;
        let progress = Upload::default();
        let (private, _) = storage.upload_private_with_progress(&paths, &file, &progress).await?;
        assert_eq!(progress.bytes_sent(), data.len() as u64);
        let (active, mut p) = storage.include(&paths, &private, Some(file.clone())).await?;
        let url = storage.copy_link(&active).await?;
        let (_, same) = storage.include(&paths, &active, None).await?;
        assert_eq!(same.info.card.as_ref().unwrap().url, url);
        assert_eq!(bucket.lock().unwrap().copies, 1);
        assert!(p.place_inline());
        let block = p.draft_block();
        assert!(block.starts_with("Shared file: Résumé & budget.xlsx (5.7 MiB)\nDownload available until: "));
        assert_eq!(block.lines().nth(2), Some("Download File"));
        assert_eq!(block.lines().count(), if checksum { 4 } else { 3 });
        assert!(!format!("{p:?}").contains("X-Amz-"));
        d.body = format!("Before\n{block}\nAfter");
        d.html = Some(format!("<div>Before</div>{}<div>After</div>", p.draft_html()));
        d.shared = vec![p];
        d.send_at = Some(100);
        let raw = d.build_unchecked()?.sent_copy;
        assert!(!String::from_utf8_lossy(&raw).contains("X-Amz-"));
        preserve(&d, &raw)?;
        let mut reopened = Draft::reopen_scheduled(&cfg, "a", &raw)?;
        restore(&paths, &mut reopened, &saved_source("a", &raw))?;
        assert_eq!(reopened.shared[0].draft_block(), block);
        server.abort();
        let _ = server.await;
        fs::remove_file(file)?;
        s.include_sha256 = !checksum;
        Accounts::save(&paths, s.clone(), "synthetic")?;
        assert!(reopened.shared[0].download_url(&paths, "a")? == url);
        let sent = build(&paths, &reopened).await?;
        let msg = mail_parser::MessageParser::default().parse(&sent.message).unwrap();
        let plain = msg.body_text(0).unwrap().replace("\r\n", "\n");
        let html = msg.body_html(0).unwrap();
        assert!(plain.contains(&block.replace("Download File", &format!("Download File: {url}"))));
        assert!(html.contains("Résumé &amp; budget.xlsx (5.7 MiB)") && html.contains(">Download File</a>"));
        assert!(html.contains(&escape(&url)) && html.contains("background:#2f6fde"));
        for body in [&plain[..], &html[..], &block[..]] {
            assert_eq!(body.contains("SHA-256: "), checksum);
            assert_eq!(body.contains(&sha_hex(&data)), checksum);
        }
        reopened.shared[0].info.expires = 1;
        assert!(reopened.shared[0].download_url(&paths, "a").is_err());
        let error = build(&paths, &reopened).await.err().unwrap();
        assert_eq!(error.to_string(), "Link expired. Create a new link in Share File.");
    }
    Ok(())
}

#[tokio::test]
async fn sent_share_has_both_mime_parts_in_plain_and_rich_mode() -> Result<()> {
    let (_dir, paths, _, s, mut d) = fixture()?;
    Accounts::save(&paths, s.clone(), "synthetic")?;
    Accounts::set_rule(&paths, "a", automatic(&s))?;
    let file = paths.data_dir.join("qhyccd.dll");
    fs::File::create(&file)?.set_len(6_025_728)?;
    let snapshot = Pending::snapshot(&paths, &s, &file)?;
    let object = Object::uploaded(&s, &snapshot, Some(s.days))?;
    let url = s.open(&paths)?.link(&object)?;
    let mut pending = Pending::stored(&paths, &s, &object)?;
    let hash = pending.info.sha256.clone();
    pending.info.card = Some(Card {
        url: url.clone(),
        date: "Dec 31, 2026".into(),
        include_sha256: true,
    });
    pending.place_inline();
    d.body = format!("A < B & C\n\n{}\nAfter", pending.draft_block());
    let rich = format!("<div>A &lt; B &amp; C</div><div><br></div>{}<div><b>After</b></div>", pending.draft_html());
    d.shared.push(pending);
    let expected_text = format!("Shared file: qhyccd.dll (5.7 MiB)\nDownload available until: Dec 31, 2026\nDownload File: {url}\nSHA-256: {hash}");
    let expected_html = format!(r#"<div style="margin:12px 0;padding:12px 16px;max-width:480px;border:1px solid #d0d7de;border-radius:6px;background:#f6f8fa;font-family:sans-serif;font-size:14px;line-height:1.5;color:#222">
  <div style="font-weight:600">Shared file: qhyccd.dll (5.7 MiB)</div>
  <div style="color:#555">Download available until: Dec 31, 2026</div>
  <div style="margin:8px 0"><a href="{}" style="display:inline-block;padding:6px 14px;border-radius:4px;background:#2f6fde;color:#ffffff;text-decoration:none;font-weight:600">Download File</a></div>
  <div style="font-size:12px;color:#666;overflow-wrap:anywhere">SHA-256: {hash}</div>
</div>"#, escape(&url));
    for html in [None, Some(rich)] {
        d.html = html;
        let after = if d.html.is_some() { "<b>After</b>" } else { "After" };
        let built = build(&paths, &d).await?;
        for raw in [&built.message, &built.sent_copy] {
            // Inspect actual MIME parts, without synthesizing one from the other.
            let bodies = thurn_render::bodies(raw);
            let plain = bodies.text.unwrap().replace("\r\n", "\n");
            let html = bodies.html.unwrap().replace("\r\n", "\n");
            assert_eq!(plain.trim_end(), format!("A < B & C\n\n{expected_text}\nAfter"));
            assert_eq!(html.trim_end(), format!("<div>A &lt; B &amp; C</div><div><br></div>{expected_html}<div>{after}</div>"));
        }
    }
    Ok(())
}

#[tokio::test]
async fn cancellation_interrupts_a_stalled_storage_request() -> Result<()> {
    let (_dir, paths, _, mut s, _) = fixture()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    s.endpoint = format!("http://{}", listener.local_addr()?);
    Accounts::save(&paths, s.clone(), "synthetic")?;
    let file = paths.data_dir.join("upload.txt");
    fs::write(&file, BYTES)?;
    let mut storage = Storage::connect(&paths, &s.id)?;
    let upload = Upload::default();
    let cancel = async {
        let (_stalled, _) = listener.accept().await.unwrap();
        upload.cancel();
    };
    let run = storage.upload_private_with_progress(&paths, &file, &upload);
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(run, cancel)
    }).await?;
    assert_eq!(result.unwrap_err().to_string(), "Upload cancelled");
    assert_eq!(upload.bytes_sent(), 0);
    Ok(())
}

#[tokio::test]
async fn legacy_scheduled_upload_and_verified_save() -> Result<()> {
    let (_dir, paths, cfg, mut s, mut d) = fixture()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    s.endpoint = format!("http://{}", listener.local_addr()?);
    Accounts::save(&paths, s.clone(), "synthetic")?;
    Accounts::set_rule(&paths, "a", automatic(&s))?;
    let file = paths.data_dir.join("Résumé & budget.xlsx");
    fs::write(&file, BYTES)?;
    d.shared.push(Pending::snapshot(&paths, &s, &file)?);
    fs::remove_file(&file)?;
    assert!(d.shared[0].place_inline());
    let block = d.shared[0].draft_block();
    d.body = format!("Please review.\n{block}\nThanks!\n");
    d.html = Some(format!(
        "<html><body><div>Please review.</div>{}<div><b>Thanks!</b></div></body></html>",
        d.shared[0].draft_html()
    ));
    d.check()?;
    let mut broken = d.clone();
    broken.body.push_str(&block);
    assert!(broken.check().is_err());
    broken = d.clone();
    broken.html = Some("<div>Removed</div>".into());
    assert!(broken.check().is_err());
    d.send_at = Some(100);
    assert!(d.build().is_err());
    d.security.encrypt = true;
    assert!(d.check().is_err());
    d.security.encrypt = false;
    let raw = d.build_unchecked()?.sent_copy;
    preserve(&d, &raw)?;
    drop(d);
    let source = saved_source("a", &raw);
    let mut reopened = Draft::reopen_scheduled(&cfg, "a", &raw)?;
    assert!(reopened.check().is_err());
    let other = saved_source("a", b"changed");
    restore(&paths, &mut reopened, &other)?;
    assert!(reopened.shared.is_empty());
    restore(&paths, &mut reopened, &source)?;
    assert_eq!(reopened.shared.len(), 1);
    assert!(reopened.body.contains(&block) && !reopened.body.contains("X-Amz-"));
    assert!(reopened.html.as_ref().unwrap().contains(&reopened.shared[0].draft_html()));
    reopened.check()?;
    let bucket = std::sync::Arc::new(std::sync::Mutex::new(Bucket {
        fail_upload: true,
        ..Default::default()
    }));
    let server = tokio::spawn(mock(listener, bucket.clone()));
    let error = build(&paths, &reopened).await.err().unwrap();
    let error = format!("{error:#}");
    assert!(
        error.contains("403") && !error.contains("synthetic") && !error.contains("secret error")
    );
    let built = build(&paths, &reopened).await?;
    for raw in [&built.message, &built.sent_copy] {
        let msg = mail_parser::MessageParser::default().parse(raw).unwrap();
        assert_eq!(msg.attachments().len(), 0);
        for body in [msg.body_text(0).unwrap(), msg.body_html(0).unwrap()] {
            let url = body.find("X-Amz-Signature=").unwrap();
            assert!(
                body.find("Please review.").unwrap() < url && url < body.find("Thanks!").unwrap()
            );
            assert!(!body.contains("Download Link"));
            assert_eq!(body.matches("Shared file:").count(), 1);
            assert!(
                body.contains(&sha_hex(BYTES))
                    && body.contains("X-Amz-Signature=")
                    && !body.contains("synthetic")
            );
        }
    }
    let msg = mail_parser::MessageParser::default()
        .parse(&built.message)
        .unwrap();
    let text = msg.body_text(0).unwrap();
    let original_url = text.lines().find(|line| line.contains("X-Amz-Signature=")).unwrap();
    let uploads = bucket.lock().unwrap().uploads;
    s.include_sha256 = false;
    Accounts::save(&paths, s.clone(), "synthetic")?;
    assert!(!Accounts::load(&paths)?.find(&s.id)?.include_sha256);
    for inline in [true, false] {
        let mut draft = reopened.clone();
        if !inline {
            draft.shared[0].info.inline = false;
            draft.body = draft.body.replace(&block, "");
            let placed = draft.shared[0].draft_html();
            draft.html = draft.html.map(|html| html.replace(&placed, ""));
        }
        let without = build(&paths, &draft).await?;
        for raw in [&without.message, &without.sent_copy] {
            let msg = mail_parser::MessageParser::default().parse(raw).unwrap();
            let plain = msg.body_text(0).unwrap();
            assert!(plain.lines().any(|line| line == original_url));
            // Without an advertised digest, this is an ordinary download link;
            // never expose an unchecked download as a verified shared file.
            assert!(links(&plain, &paths, false).is_empty());
            for body in [plain, msg.body_html(0).unwrap()] {
                assert!(!body.contains("SHA-256:") && !body.contains(&sha_hex(BYTES)));
                assert!(body.contains("Shared file:") && body.contains("Download available until:"));
                assert!(body.contains("X-Amz-Signature="));
                assert!(!body.contains("Download Link") && !body.contains("<small"));
            }
        }
    }
    assert_eq!(bucket.lock().unwrap().uploads, uploads);
    s.include_sha256 = true;
    Accounts::save(&paths, s.clone(), "synthetic")?;
    // A rounded display size is informational. Verify the response directly,
    // without relying on an inventory match or parsing the displayed units.
    let mut incoming = links(&text.replace("0.0 MiB", "15 bytes"), &paths, false);
    assert_eq!(incoming.len(), 1);
    let dest = paths.data_dir.join("download");
    incoming.remove(0).save(&paths, &cfg, &dest).await?;
    assert_eq!(fs::read(&dest)?, BYTES);
    let copy = tempfile::tempdir()?;
    let second = Paths {
        data_dir: copy.path().to_owned(),
        config_file: copy.path().join("config.toml"),
    };
    s.id = uuid::Uuid::new_v4().to_string();
    Accounts::save(&second, s.clone(), "synthetic")?;
    Accounts::set_rule(&second, "a", automatic(&s))?;
    let link = links(&text, &second, true).remove(0);
    assert_eq!(link.storage(), Some(s.id.as_str()));
    bucket.lock().unwrap().tamper = true;
    assert!(
        link.save(&second, &cfg, &dest)
            .await
            .unwrap_err()
            .to_string()
            .contains("SHA-256")
    );
    assert_eq!(fs::read(&dest)?, BYTES);
    let unknown = text.replace(&s.endpoint, "https://untrusted.example");
    assert!(links(&unknown, &second, false).is_empty());
    let unconfigured = links(&unknown, &second, true).remove(0);
    assert!(!unconfigured.downloadable());
    assert!(unconfigured.resolve(&second).await.is_err());
    assert!(
        !split_forward(&unknown, &second)
            .unwrap()
            .0
            .contains("X-Amz-")
    );
    assert!(links(&text.replace("budget.xlsx", "../budget.xlsx"), &paths, true).is_empty());
    bucket.lock().unwrap().tamper = false;
    let (storage, obj) = link.resolve(&second).await?;
    assert_eq!(storage.copy_link(&obj).await?, link.url());
    assert_eq!(
        storage.inventory().await?.as_slice(),
        std::slice::from_ref(&obj)
    );
    bucket.lock().unwrap().fail_copy = true;
    assert!(storage.rotate(&obj, None).await.is_err());
    assert_eq!(storage.current(&obj.id).await?, obj);
    let private = storage.rotate(&obj, None).await?;
    assert_eq!(private.state(), State::Revoked);
    assert!(storage.copy_link(&private).await.is_err());
    assert!(storage.renew(&obj, 2).await.is_err());
    assert_eq!(reqwest::get(link.url()).await?.status(), 404);
    link.save(&second, &cfg, &dest).await?;
    let (mut fwd, references) = Draft::forward_sent(&cfg, "a", &built.sent_copy, &second)?;
    assert!(!fwd.body.contains("X-Amz-") && fwd.body.contains("Please review."));
    let rich = &fwd.rich_quote.as_ref().unwrap().html;
    assert!(rich.contains("<b>Thanks!</b>") && !rich.contains("X-Amz-"));
    assert!(
        forward_html(
            msg.body_html(0).unwrap().replace("font-weight:600", "font-weight:700"),
            &references
        )
        .is_none()
    );
    assert_eq!(references.len(), 1);
    let (files, summary) = prepare_forward(&second, "a", references).await?;
    assert!(summary.contains("Revoked"));
    fwd.shared = files;
    fwd.to = parse_addrs("another@example.org");
    let forwarded = build(&second, &fwd).await?;
    let msg = mail_parser::MessageParser::default()
        .parse(&forwarded.message)
        .unwrap();
    let new = links(&msg.body_text(0).unwrap(), &second, true).remove(0);
    assert_eq!(link.id, new.id);
    assert_ne!(link.url(), new.url());
    assert!(build(&second, &fwd).await.is_err());
    let active = storage.current(&obj.id).await?;
    assert_eq!(active.state(), State::Active);
    let renewed = storage.renew(&active, 2).await?;
    assert!(renewed.contains("X-Amz-Expires=172800"));
    assert_eq!(reqwest::get(new.url()).await?.status(), 404);
    assert_eq!(bucket.lock().unwrap().uploads, 1);
    assert_eq!(bucket.lock().unwrap().copies, 3);
    let last = storage.current(&obj.id).await?;
    assert!(link.status(&last).contains("Replaced"));
    // Age the provider metadata, without sleeping or changing the machine clock.
    {
        let mut b = bucket.lock().unwrap();
        let (meta, _) = b.data.get_mut(&storage.remote.path(&last.key)).unwrap();
        *meta = meta
            .replace(
                &format!("thurn-shared: {}", last.shared),
                "thurn-shared: 100",
            )
            .replace(
                &format!("thurn-expires: {}", last.expires),
                "thurn-expires: 86500",
            );
    }
    let expired = storage.current(&obj.id).await?;
    assert_eq!(expired.state(), State::Expired);
    assert!(storage.delete(&last).await.is_err());
    assert!(storage.copy_link(&expired).await.is_err());
    fwd.shared = vec![Pending::stored(&second, &s, &expired)?];
    let sent_again = build(&second, &fwd).await?;
    let url = sent_link(&second, &sent_again.message).url().to_owned();
    assert_ne!(url, renewed);
    let last = storage.current(&obj.id).await?;
    assert_eq!(last.state(), State::Active);
    assert_eq!(bucket.lock().unwrap().uploads, 1);
    // A second object left by an interrupted copy must block rotation until reviewed.
    let extra = format!("/bucket/thurn/files/{}/{}", obj.id, "9".repeat(32));
    {
        let mut b = bucket.lock().unwrap();
        let copy = b.data[&storage.remote.path(&last.key)].clone();
        b.data.insert(extra.clone(), copy);
    }
    assert!(storage.renew(&last, 3).await.is_err());
    assert_eq!(storage.inventory().await?.len(), 2);
    bucket.lock().unwrap().data.remove(&extra);
    s.read_only = true;
    Accounts::save(&second, s.clone(), "")?;
    let ro = Storage::connect(&second, &s.id)?;
    assert!(ro.delete(&last).await.is_err());
    assert!(ro.renew(&last, 1).await.is_err());
    ro.save(&last, &second, &cfg, &dest).await?;
    assert!(!Accounts::load(&second)?.rule("a").enabled());
    storage.delete(&last).await?;
    assert!(storage.inventory().await?.is_empty());
    assert!(link.resolve(&second).await.is_err());
    server.abort();
    forget(&paths, &source);
    assert!(!reopened.shared[0].path().exists());
    Ok(())
}

#[test]
fn recipient_needs_no_storage_account_and_never_resigns_inbox_mail() -> Result<()> {
    let (_dir, paths, _, mut s, _) = fixture()?;
    let path = "/bucket/thurn/files/0123456789abcdef0123456789abcdef";
    for endpoint in [
        "https://s3.eu-west-1.amazonaws.com",
        "https://s3.us-west-004.backblazeb2.com",
        "https://storage.googleapis.com",
        "https://s3.private.example",
    ] {
        s.endpoint = endpoint.into();
        let url = s.remote().signed_get("example", path, "20261219T131415Z", 86400);
        let body = format!(
            "Shared file: report.pdf (1 bytes)\r\nDownload until tomorrow\r\n{url}\r\nSHA-256: {}",
            sha_hex(b"x")
        );
        let links_for = |sent| links(&body, &paths, sent);
        assert_eq!(
            links_for(false).len(),
            usize::from(!endpoint.ends_with(".example"))
        );
        Accounts::save(&paths, s.clone(), "local")?;
        assert!(links_for(false)[0].storage().is_none());
        assert!(links_for(true)[0].storage().is_some());
        assert!(links(&body.replace("https://", "https://foo@"), &paths, true).is_empty());
        assert!(
            links(
                &body.replace("/thurn/files/", "/thurn/files/../"),
                &paths,
                true
            )
            .is_empty()
        );
        assert!(links(&body.replace("SHA-256: ", "SHA-256: x"), &paths, true).is_empty());
    }
    Ok(())
}

#[test]
fn sender_rules_follow_ids_and_never_fall_back_to_another_bucket() -> Result<()> {
    let (_dir, paths, _, s, _) = fixture()?;
    let mut other = s.clone();
    other.id = uuid::Uuid::new_v4().to_string();
    other.prefix = "company/monthly".into();
    other.name = "Work".into();
    Accounts::save(&paths, s.clone(), "personal key")?;
    Accounts::save(&paths, other.clone(), "work key")?;
    let mut rule = Rule {
        days: 2,
        threshold_mb: 5,
        mode: Mode::Ask,
        ..automatic(&other)
    };
    Accounts::set_rule(&paths, "a", rule.clone())?;
    let a = Accounts::load(&paths)?;
    assert!(a.sending("b", None)?.is_none());
    assert!(a.sending("a", Some(&s.id)).is_err());
    let selected = a
        .sending(&crate::config::account_id("a").to_string(), None)?
        .unwrap();
    assert_eq!(selected.days, 2);
    assert_eq!(selected.threshold_mb, 5);
    assert_eq!(selected.namespace(), "company/monthly/thurn/files/");
    rule.allow_switch = true;
    Accounts::set_rule(&paths, "a", rule)?;
    assert_eq!(
        Accounts::load(&paths)?
            .sending("a", Some(&s.id))?
            .unwrap()
            .days,
        2
    );
    other.name = "New name".into();
    Accounts::save(&paths, other.clone(), "")?;
    assert_eq!(
        Accounts::load(&paths)?.sending("a", None)?.unwrap().name,
        "New name"
    );
    Accounts::remove(&paths, &other.id)?;
    let a = Accounts::load(&paths)?;
    assert!(a.sending("a", None)?.is_none());
    assert!(a.sending("a", Some(&s.id))?.is_none());
    assert!(s.secret(&paths).is_ok());
    assert!(other.secret(&paths).is_err());
    fs::write(Settings::file(&paths), b"{\"storage\":42}")?;
    assert!(Accounts::load(&paths).is_err());
    Ok(())
}

#[tokio::test]
async fn lost_upload_response_and_editor_restart_reuse_one_object() -> Result<()> {
    use crate::send::EditorCopy;
    let (_dir, paths, cfg, mut s, mut d) = fixture()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    s.endpoint = format!("http://{}", listener.local_addr()?);
    Accounts::save(&paths, s.clone(), "synthetic")?;
    Accounts::set_rule(&paths, "a", automatic(&s))?;
    let bucket = Arc::new(std::sync::Mutex::new(Bucket {
        lose_ack: true,
        ..Default::default()
    }));
    let server = tokio::spawn(mock(listener, bucket.clone()));
    let file = paths.data_dir.join("Résumé & budget.xlsx");
    fs::write(&file, BYTES)?;
    d.shared.push(Pending::snapshot(&paths, &s, &file)?);
    fs::remove_file(file)?;
    let mut copy = EditorCopy::default();
    copy.save(&paths, d.clone(), Default::default())?;
    assert!(build(&paths, &d).await.is_err());
    assert_eq!(bucket.lock().unwrap().uploads, 1);
    drop((d, copy));
    let mut copy = EditorCopy::pending(&paths)?.pop().unwrap();
    let (d, _) = copy.open(&paths, &cfg)?;
    assert_eq!(d.shared.len(), 1);
    assert_eq!(fs::read(d.shared[0].path())?, BYTES);
    let sent = build(&paths, &d).await?;
    let link = sent_link(&paths, &sent.message);
    assert_eq!(reqwest::get(link.url()).await?.bytes().await?, BYTES);
    assert_eq!(bucket.lock().unwrap().uploads, 1);
    copy.clear(&paths)?;
    assert!(EditorCopy::pending(&paths)?.is_empty());
    server.abort();
    Ok(())
}

#[test]
fn discard_after_account_removal_cleans_only_that_editors_files() -> Result<()> {
    use crate::send::EditorCopy;
    let (_dir, paths, mut cfg, storage, mut draft) = fixture()?;
    let file = paths.data_dir.join("example.pdf");
    fs::write(&file, BYTES)?;
    draft.shared.push(Pending::snapshot(&paths, &storage, &file)?);
    for _ in 0..2 {
        EditorCopy::default().save(&paths, draft.clone(), Default::default())?;
    }
    drop(draft);
    let mut copies = EditorCopy::pending(&paths)?;
    let mut removed = copies.pop().unwrap();
    let account = cfg.accounts.pop().unwrap();
    assert!(removed.open(&paths, &cfg).is_err());
    removed.clear(&paths)?;
    assert_eq!(fs::read_dir(staging(&paths))?.count(), 1);
    cfg.accounts.push(account);
    let mut other = copies.pop().unwrap();
    let (still_open, _) = other.open(&paths, &cfg)?;
    assert_eq!(fs::read(still_open.shared[0].path())?, BYTES);
    other.clear(&paths)?;
    assert_eq!(fs::read_dir(staging(&paths))?.count(), 0);
    assert_eq!(fs::read(file)?, BYTES);
    Ok(())
}

type Fields = std::collections::BTreeMap<String, String>;

/// In-memory bucket. `fail` names operation that errors, or "verify" / "kept" for silent faults.
#[derive(Default)]
pub(crate) struct Fake {
    pub data: std::sync::Mutex<std::collections::BTreeMap<String, (Fields, Vec<u8>)>>,
    pub calls: std::sync::Mutex<Vec<String>>,
    pub fail: &'static str,
}
impl Fake {
    fn call(&self, op: &str, key: &str) -> Result<()> {
        self.calls.lock().unwrap().push(format!("{op} {key}"));
        ensure!(self.fail != op, "fake {op} failed");
        Ok(())
    }
    fn store(&self, key: &str, fields: Fields, bytes: Vec<u8>) {
        let mut fields = fields;
        fields.insert("content-length".into(), bytes.len().to_string());
        fields.insert("etag".into(), "\"tag\"".into());
        self.data
            .lock()
            .unwrap()
            .insert(key.into(), (fields, bytes));
    }
    fn read(&self, key: &str) -> Result<(Fields, Vec<u8>)> {
        let data = self.data.lock().unwrap();
        data.get(key).cloned().context("fake object missing")
    }
}
fn owned(fields: std::collections::BTreeMap<&'static str, String>) -> Fields {
    fields.into_iter().map(|(k, v)| (k.into(), v)).collect()
}
impl ObjectStore for Fake {
    // Size hint ignored, so share rules must compare size themselves.
    async fn list(
        &self,
        prefix: &str,
        _size: Option<u64>,
        _probe: bool,
    ) -> Result<std::collections::BTreeSet<String>> {
        self.call("list", prefix)?;
        Ok(self.data.lock().unwrap().keys().cloned().collect())
    }
    async fn head(&self, key: &str) -> Result<Fields> {
        self.call("head", key)?;
        Ok(self.read(key)?.0)
    }
    async fn missing(&self, key: &str) -> Result<bool> {
        self.call("missing", key)?;
        Ok(!self.data.lock().unwrap().contains_key(key))
    }
    async fn get(
        &self,
        key: &str,
    ) -> Result<(
        Option<u64>,
        impl futures::Stream<Item = Result<bytes::Bytes>> + Send,
    )> {
        self.call("get", key)?;
        let bytes = self.read(key)?.1;
        Ok((
            Some(bytes.len() as u64),
            futures::stream::iter([Ok(bytes.into())]),
        ))
    }
    async fn put(
        &mut self,
        key: &str,
        mut file: tokio::fs::File,
        _size: u64,
        _sha256: &str,
        fields: std::collections::BTreeMap<&'static str, String>,
        _sent: Option<Arc<std::sync::atomic::AtomicU64>>,
    ) -> Result<()> {
        self.call("put", key)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).await?;
        self.store(key, owned(fields), bytes);
        Ok(())
    }
    async fn copy(
        &self,
        from: &str,
        etag: &str,
        to: &str,
        fields: std::collections::BTreeMap<&'static str, String>,
    ) -> Result<()> {
        self.call("copy", to)?;
        let (old, bytes) = self.read(from)?;
        ensure!(old["etag"] == etag, "fake source changed");
        let mut fields = owned(fields);
        if self.fail == "verify" {
            fields.insert("x-amz-meta-thurn-sha256".into(), "0".repeat(64));
        }
        self.store(to, fields, bytes);
        Ok(())
    }
    async fn delete(&self, key: &str) -> Result<()> {
        self.call("delete", key)?;
        if self.fail != "kept" {
            self.data.lock().unwrap().remove(key);
        }
        Ok(())
    }
    fn signed_get(&self, key: &str, date: &str, seconds: u32) -> String {
        format!("fake:{key}?{date}&{seconds}")
    }
}

/// One private upload in fake bucket, call log cleared.
async fn stored(paths: &Paths, s: Settings) -> Result<(Storage<Fake>, Object)> {
    let file = paths.data_dir.join("report.pdf");
    fs::write(&file, BYTES)?;
    let mut storage = Storage {
        s,
        remote: Fake::default(),
        profile: DEFAULT_PROFILE.into(),
    };
    let (obj, uploaded) = storage.upload_private(paths, &file).await?;
    assert!(uploaded);
    storage.remote.calls.lock().unwrap().clear();
    Ok((storage, obj))
}

#[tokio::test]
async fn failed_copy_or_verification_never_deletes_the_original() -> Result<()> {
    for (fail, reason) in [
        ("copy", "fake copy failed"),
        ("verify", "Copy verification failed. Original retained."),
    ] {
        let (_dir, paths, _, s, _) = fixture()?;
        let (mut storage, old) = stored(&paths, s).await?;
        storage.remote.fail = fail;
        let error = storage.renew(&old, 2).await.unwrap_err();
        assert_eq!(error.to_string(), reason);
        assert_eq!(storage.remote.read(&old.key)?.1, BYTES);
        let calls = storage.remote.calls.lock().unwrap();
        assert!(calls.iter().any(|c| c.starts_with("copy ")));
        assert!(!calls.iter().any(|c| c.starts_with("delete ")));
    }
    Ok(())
}

#[tokio::test]
async fn unconfirmed_removal_after_copy_reports_both_and_gives_no_link() -> Result<()> {
    for (fail, cause) in [
        ("delete", "fake delete failed"),
        ("kept", "Could not confirm removal. Check storage."),
    ] {
        let (_dir, paths, _, s, _) = fixture()?;
        let (mut storage, old) = stored(&paths, s).await?;
        storage.remote.fail = fail;
        let error = storage.renew(&old, 2).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "Copy created but prior link removal was not confirmed. Refresh before retrying."
        );
        assert_eq!(error.root_cause().to_string(), cause);
        // Interrupted copy stays discoverable and blocks next rotation.
        assert_eq!(storage.inventory().await?.len(), 2);
        let again = storage.renew(&old, 2).await.unwrap_err().to_string();
        assert!(again.starts_with("Multiple copies found."), "{again}");
    }
    Ok(())
}

#[tokio::test]
async fn read_only_storage_refuses_changes_without_any_request() -> Result<()> {
    let (_dir, paths, _, s, _) = fixture()?;
    let (mut storage, obj) = stored(&paths, s).await?;
    storage.s.read_only = true;
    let file = paths.data_dir.join("report.pdf");
    for error in [
        storage.delete(&obj).await.unwrap_err(),
        storage.renew(&obj, 2).await.unwrap_err(),
        storage.upload_private(&paths, &file).await.unwrap_err(),
    ] {
        assert_eq!(error.to_string(), "Storage account is read-only");
    }
    assert!(storage.remote.calls.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn matching_needs_both_hash_and_size() -> Result<()> {
    let (_dir, paths, _, s, _) = fixture()?;
    let (storage, obj) = stored(&paths, s).await?;
    let p = Pending::snapshot(&paths, &storage.s, &paths.data_dir.join("report.pdf"))?;
    assert_eq!(storage.matching(&p).await?, Some(obj.clone()));
    let (fields, _) = storage.remote.read(&obj.key)?;
    storage
        .remote
        .store(&obj.key, fields.clone(), b"short".to_vec());
    assert_eq!(storage.matching(&p).await?, None);
    let mut other = fields;
    other.insert("x-amz-meta-thurn-sha256".into(), sha_hex(b"other"));
    storage.remote.store(&obj.key, other, BYTES.to_vec());
    assert_eq!(storage.matching(&p).await?, None);
    Ok(())
}

#[cfg(unix)]
#[test]
fn inherited_descriptor_does_not_extend_sharing_lock() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let paths = Paths { config_file: dir.path().join("config.toml"), data_dir: dir.path().into() };
    let lock = Accounts::lock(&paths)?;
    let _inherited = lock.0.try_clone()?;
    assert!(Accounts::lock(&paths).is_err());
    drop(lock);
    Accounts::lock(&paths)?;
    Ok(())
}

#[test]
fn checksum_display_defaults_on_for_existing_storage() -> Result<()> {
    let old: Settings = serde_json::from_str(r#"{"read_only":false}"#)?;
    assert!(old.include_sha256);
    let without = Settings { include_sha256: false, ..old };
    let saved: Settings = serde_json::from_str(&serde_json::to_string(&without)?)?;
    assert!(!saved.include_sha256);
    Ok(())
}

#[test]
fn application_storage_preferences_default_off_and_round_trip() -> Result<()> {
    let old: Settings = serde_json::from_str(r#"{"enabled":true}"#)?;
    assert!(!old.tasks_database);
    let chosen = Settings { tasks_database: true, ..old };
    let saved: Settings = serde_json::from_str(&serde_json::to_string(&chosen)?)?;
    assert!(saved.tasks_database);
    Ok(())
}

#[test]
fn service_policy_applies_to_all_or_selected_accounts_and_overrides_are_scoped() -> Result<()> {
    let (_dir, paths, _, mut s, _) = fixture()?;
    s.sharing = Some(StoragePolicy { mode: Mode::Automatic, ..Default::default() });
    s.threshold_mb = 42;
    s.days = 3;
    Accounts::save(&paths, s.clone(), "synthetic")?;
    let a = Accounts::load(&paths)?;
    for mail in ["a", "new-account-added-later"] {
        let selected = a.sending(mail, None)?.unwrap();
        assert_eq!((selected.threshold_mb, selected.days), (42, 3));
        assert_eq!(a.rule(mail).mode, Mode::Automatic);
    }
    s.sharing.as_mut().unwrap().all_accounts = false;
    s.sharing.as_mut().unwrap().accounts = vec![crate::config::account_id("a").to_string()];
    Accounts::save(&paths, s.clone(), "synthetic")?;
    let mut second = Settings { name: "Other".into(), bucket: "other".into(),
        sharing: Some(StoragePolicy { mode: Mode::Manual, all_accounts: false,
            accounts: vec![crate::config::account_id("b").to_string()] }), ..s.clone() };
    second.id = uuid::Uuid::new_v4().to_string();
    Accounts::save(&paths, second.clone(), "synthetic")?;
    let a = Accounts::load(&paths)?;
    assert_eq!(a.sending("a", None)?.unwrap().id, s.id);
    assert_eq!(a.sending("b", None)?.unwrap().id, second.id);
    assert!(a.sending("a", Some(&second.id)).is_err());
    assert!(a.sending("b", Some(&s.id)).is_err());
    assert!(a.sending("unselected", None)?.is_none());
    second.sharing.as_mut().unwrap().all_accounts = true;
    Accounts::save(&paths, second.clone(), "synthetic")?;
    let a = Accounts::load(&paths)?;
    assert!(a.rule("a").allow_switch);
    assert_eq!(a.sending("a", Some(&second.id))?.unwrap().id, second.id);
    second.read_only = true;
    Accounts::save(&paths, second.clone(), "synthetic")?;
    assert!(Accounts::load(&paths)?.sending("a", Some(&second.id)).is_err());
    s.sharing.as_mut().unwrap().accounts.clear();
    Accounts::save(&paths, s.clone(), "synthetic")?;
    assert!(Accounts::load(&paths)?.sending("a", None)?.is_none());
    Ok(())
}

#[tokio::test]
async fn settings_backups_are_private_bounded_and_preserve_local_files_on_failure() -> Result<()> {
    let (_dir, paths, _, mut s, _) = fixture()?;
    s.prefix = "work".into();
    let mut storage = Storage { s, remote: Fake::default(), profile: DEFAULT_PROFILE.into() };
    let input = paths.data_dir.join("sent.backup");
    let output = paths.data_dir.join("fetched.backup");
    fs::write(&input, b"encrypted-backup")?;
    storage.send_settings_backup(&input, "test_20261224T120000000000000Z.backup").await?;
    let key = "work/thurn/application/profiles/Default/test_20261224T120000000000000Z.backup";
    assert_eq!(storage.remote.read(key)?.1, b"encrypted-backup");
    assert_eq!(storage.remote.data.lock().unwrap().len(), 1);
    storage.s.read_only = true;
    assert!(storage.send_settings_backup(&input, "test_20261224T120000000000000Z.backup").await.is_err());
    storage.fetch_settings_backup(&output, "test_20261224T120000000000000Z.backup").await?;
    assert_eq!(fs::read(&output)?, b"encrypted-backup");
    storage.remote.fail = "get";
    assert!(storage.fetch_settings_backup(&output, "test_20261224T120000000000000Z.backup").await.is_err());
    assert_eq!(fs::read(&output)?, b"encrypted-backup");
    storage.remote.fail = "";
    storage.remote.store(key, Fields::new(), vec![0; 16 * 1024 * 1024 + 1]);
    assert!(storage.fetch_settings_backup(&output, "test_20261224T120000000000000Z.backup").await.is_err());
    assert_eq!(fs::read(&output)?, b"encrypted-backup");
    storage.remote.store(key, Fields::new(), b"manual".to_vec());
    storage.fetch_settings_backup(&output, "test_20261224T120000000000000Z.backup").await?;
    assert_eq!(fs::read(&output)?, b"manual");
    Ok(())
}

#[tokio::test]
async fn named_settings_backups_coexist_list_and_delete_only_the_selected_backup() -> Result<()> {
    let (_dir, paths, _, s, _) = fixture()?;
    let mut storage = Storage { s, remote: Fake::default(), profile: DEFAULT_PROFILE.into() };
    let input = paths.data_dir.join("local.backup");
    fs::write(&input, b"encrypted")?;
    let first = settings_backup_filename("home-pc", "2026-12-24T12:00:00Z".parse()?)?;
    let second = settings_backup_filename("work", "2026-12-24T13:00:00Z".parse()?)?;
    assert_eq!(first, "home-pc_20261224T120000000000000Z.backup");
    storage.send_settings_backup(&input, &first).await?;
    storage.send_settings_backup(&input, &second).await?;
    assert!(storage.send_settings_backup(&input, &first).await.is_err());
    storage.remote.store("thurn/application/profiles/Default/settings.backup", Fields::new(), b"legacy".to_vec());
    storage.remote.store("thurn/files/keep.backup", Fields::new(), b"shared".to_vec());
    storage.remote.store("thurn/application/profiles/Default/subdir/ignore.backup", Fields::new(), vec![]);
    assert_eq!(storage.list_settings_backups().await?, vec![second.clone(), first.clone(), "settings.backup".into()]);
    storage.delete_settings_backup(&first).await?;
    assert_eq!(storage.list_settings_backups().await?, vec![second.clone(), "settings.backup".into()]);
    assert!(storage.remote.read("thurn/files/keep.backup").is_ok());
    let output = paths.data_dir.join("fetched.backup");
    storage.fetch_settings_backup(&output, "settings.backup").await?;
    assert_eq!(fs::read(&output)?, b"legacy");
    storage.s.read_only = true;
    assert!(storage.delete_settings_backup(&second).await.is_err());
    storage.s.read_only = false;
    for invalid in ["../settings.backup", "subdir/a.backup", "/a.backup", "wrong.txt"] {
        assert!(storage.fetch_settings_backup(&output, invalid).await.is_err());
        assert!(storage.delete_settings_backup(invalid).await.is_err());
    }
    assert!(settings_backup_filename("../outside", jiff::Timestamp::now()).is_err());
    assert!(settings_backup_filename("", jiff::Timestamp::now()).is_err());
    Ok(())
}

#[tokio::test]
async fn private_changes_are_bounded_isolated_and_addressed_by_ciphertext() -> Result<()> {
    let (_dir, paths, _, s, _) = fixture()?;
    let mut storage = Storage { s, remote: Fake::default(), profile: DEFAULT_PROFILE.into() };
    let id = storage.put_change(&paths, "tasks", b"encrypted").await?;
    assert_eq!(storage.list_changes("tasks").await?, std::slice::from_ref(&id));
    assert!(storage.list_changes("mail").await?.is_empty());
    assert!(storage.list_settings_backups().await?.is_empty());
    assert_eq!(storage.get_change("tasks", &id).await?, b"encrypted");
    assert!(storage.get_change("tasks", "../bad").await.is_err());
    assert!(storage.list_changes("../files").await.is_err());
    storage.s.read_only = true;
    assert!(storage.put_change(&paths, "tasks", b"new").await.is_err());
    Ok(())
}

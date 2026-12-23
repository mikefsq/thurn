use super::*;
use crate::{compose::parse_addrs, config::Config, send::outbox::saved_source};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};
fn fixture() -> Result<(tempfile::TempDir, Paths, Config, Settings, Draft)> {
    let dir = tempfile::tempdir()?;
    let paths = Paths {
        data_dir: dir.path().to_owned(),
        config_file: dir.path().join("config.toml"),
    };
    let cfg: Config = toml::from_str(
        r#"[[account]]
name="a"
[[account.identity]]
address="sender@example.org"
[account.imap]
host="unused.invalid"
user="a"
[account.auth]
method="password"
password="unused"
"#,
    )?;
    let mut d = Draft::new(&cfg, "a")?;
    d.to = parse_addrs("friend@example.org");
    d.body = "Please review.".into();
    d.html = Some("<html><body>Please review.</body></html>".into());
    let s = Settings {
        enabled: true,
        name: "Storage".into(),
        bucket: "bucket".into(),
        access_key: "EXAMPLE".into(),
        ..Settings::default()
    };
    Ok((dir, paths, cfg, s, d))
}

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

const BYTES: &[u8] = b"attachment data";

fn automatic(s: &Settings) -> Rule {
    Rule {
        storage: s.id.clone(),
        mode: Mode::Automatic,
        ..Rule::off()
    }
}

#[derive(Default)]
struct Bucket {
    data: std::collections::BTreeMap<String, (String, Vec<u8>)>,
    fail_upload: bool,
    lose_ack: bool,
    fail_copy: bool,
    uploads: usize,
    copies: usize,
    tamper: bool,
}
impl Bucket {
    fn serve(&mut self, headers: &str, bytes: Vec<u8>) -> (&'static str, String, Vec<u8>) {
        let mut req = headers.split_whitespace();
        let method = req.next().unwrap();
        let url = Url::parse(&format!("http://mock{}", req.next().unwrap())).unwrap();
        let path = url.path().to_owned();
        let header = |key: &str| headers.lines().find_map(|h| h.strip_prefix(key));
        let missing = ("404 Not Found", String::new(), vec![]);
        let ok = ("200 OK", String::new(), vec![]);
        if method != "GET" || url.query_pairs().any(|(k, _)| k == "list-type") {
            assert!(headers.contains("authorization: AWS4-HMAC-SHA256 Credential=EXAMPLE/"));
        }
        if method == "GET" && path == "/bucket" {
            let pairs = url
                .query_pairs()
                .collect::<std::collections::BTreeMap<_, _>>();
            let prefix = format!("/bucket/{}", pairs["prefix"]);
            let mut xml = "<ListBucketResult><Contents><Key>unrelated</Key></Contents>".to_owned();
            if !pairs.contains_key("continuation-token") {
                xml.push_str("<IsTruncated>true</IsTruncated><NextContinuationToken>x+y</NextContinuationToken>");
            } else {
                assert_eq!(pairs["continuation-token"], "x+y");
                for key in self.data.keys().filter(|k| k.starts_with(&prefix)) {
                    xml += &format!(
                        "<Contents><Key>{}</Key><Size>{}</Size></Contents>",
                        &key[8..],
                        self.data[key].1.len()
                    );
                }
            }
            xml += "</ListBucketResult>";
            return ("200 OK", String::new(), xml.into_bytes());
        }
        if method == "PUT" {
            assert!(headers.contains("filename*=UTF-8''R%C3%A9sum%C3%A9%20%26%20budget.xlsx"));
            let meta = headers
                .lines()
                .filter(|l| l.starts_with("x-amz-meta-"))
                .map(|l| format!("{l}\r\n"))
                .collect();
            if let Some(src) = header("x-amz-copy-source: ") {
                assert!(bytes.is_empty());
                assert_eq!(header("x-amz-copy-source-if-match: "), Some("\"tag\""));
                if std::mem::take(&mut self.fail_copy) {
                    return ("200 OK", String::new(), b"<Error/>".to_vec());
                }
                self.copies += 1;
                let data = self.data[src].1.clone();
                self.data.insert(path, (meta, data));
                return ("200 OK", String::new(), b"<CopyObjectResult/>".to_vec());
            }
            if std::mem::take(&mut self.fail_upload) {
                return ("403 Forbidden", String::new(), b"secret error".to_vec());
            }
            assert!(headers.contains(&format!("x-amz-content-sha256: {}", sha_hex(&bytes))));
            assert_eq!(bytes, BYTES);
            self.uploads += 1;
            self.data.insert(path, (meta, bytes));
            if std::mem::take(&mut self.lose_ack) {
                return ("", String::new(), vec![]);
            }
            return ok;
        }
        if method == "DELETE" {
            self.data.remove(&path);
            return ("204 No Content", String::new(), vec![]);
        }
        let Some((meta, bytes)) = self.data.get(&path) else {
            return missing;
        };
        let mut bytes = bytes.clone();
        if method == "GET" && self.tamper {
            bytes[0] ^= 1;
        }
        ("200 OK", meta.clone(), bytes)
    }
}
async fn mock(
    listener: TcpListener,
    bucket: std::sync::Arc<std::sync::Mutex<Bucket>>,
) -> Result<()> {
    loop {
        let (sock, _) = listener.accept().await?;
        let mut r = BufReader::new(sock);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert_ne!(r.read_line(&mut headers).await?, 0)
        }
        let mut bytes = vec![
            0;
            headers
                .lines()
                .find_map(|s| s.strip_prefix("content-length: "))
                .unwrap_or("0")
                .parse()?
        ];
        r.read_exact(&mut bytes).await?;
        let (status, meta, body) = bucket.lock().unwrap().serve(&headers, bytes);
        if status.is_empty() {
            continue;
        }
        r.get_mut().write_all(format!("HTTP/1.1 {status}\r\nConnection: close\r\nETag: \"tag\"\r\n{meta}Content-Length: {}\r\n\r\n",body.len()).as_bytes()).await?;
        if !headers.starts_with("HEAD ") {
            r.get_mut().write_all(&body).await?;
        }
    }
}

fn sent_link(paths: &Paths, raw: &[u8]) -> Link {
    let msg = mail_parser::MessageParser::default().parse(raw).unwrap();
    let mut sent = links(&msg.body_text(0).unwrap(), paths, true);
    assert_eq!(sent.len(), 1);
    sent.remove(0)
}

#[tokio::test]
async fn doctor_only_lists_storage_and_skips_unconfigured_smtp() -> Result<()> {
    let (_dir, paths, cfg, mut s, _) = fixture()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    s.endpoint = format!("http://{}", listener.local_addr()?);
    let bucket = std::sync::Arc::new(std::sync::Mutex::new(Bucket::default()));
    let server = tokio::spawn(mock(listener, bucket.clone()));
    Accounts::save(&paths, s.clone(), "synthetic")?;
    let plan = crate::accounts::full_doctor_plan(&cfg, &paths);
    assert_eq!(plan.len(), 3);
    assert!(plan[1].skipped());
    let step = &plan[2];
    assert_eq!(step.storage().unwrap().id, s.id);
    let result = step.run(&paths).await.result.unwrap();
    assert!(result.contains("listing succeeded") && result.contains("not tested"));
    assert_eq!(bucket.lock().unwrap().uploads, 0);
    server.abort();
    Ok(())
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
    fwd.shared = prepare_forward(&paths, "a", references).await?.0;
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
    assert!(build(&paths, &fwd).await.is_err());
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
async fn scheduled_upload_and_verified_save() -> Result<()> {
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
        "<html><body><div>Please review.</div><div>{}</div><div><b>Thanks!</b></div></body></html>",
        escape(&block)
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
    assert!(reopened.html.as_ref().unwrap().contains(&escape(&block)));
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
        assert_eq!(msg.attachment_count(), 0);
        for body in [msg.body_text(0).unwrap(), msg.body_html(0).unwrap()] {
            let url = body.find("X-Amz-Signature=").unwrap();
            assert!(
                body.find("Please review.").unwrap() < url && url < body.find("Thanks!").unwrap()
            );
            assert!(!body.contains("Link added on send"));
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
    let mut incoming = links(&text, &paths, false);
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
            msg.body_html(0).unwrap().replace("<strong>", "<b>"),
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

#[test]
fn account_and_rule_save_together() -> Result<()> {
    let (_dir, paths, _, mut s, _) = fixture()?;
    let config = r#"[[account]]
name="a"
[[account.identity]]
address="a@example.org"
[account.imap]
host="unused.invalid"
user="a"
[account.auth]
method="password"
"#;
    fs::write(&paths.config_file, config)?;
    Accounts::save(&paths, s.clone(), "fixture")?;
    let change = RuleChange {
        previous: Rule::off(),
        rule: automatic(&s),
        target: s.target(),
    };
    let update = |port| {
        crate::accounts::update_settings(
            &paths,
            "a",
            &[(vec!["imap", "port"], crate::accounts::Value::Int(port))],
            Some(&change),
            &[],
        )
    };
    assert!(update(100000).is_err());
    assert_eq!(Accounts::load(&paths)?.rule("a"), Rule::off());
    crate::secrets::set("password", "a", "old")?;
    crate::secrets::fail_next_write();
    let failed = crate::accounts::update_settings(
        &paths,
        "a",
        &[],
        Some(&change),
        &[("password", "new".to_owned())],
    );
    assert!(failed.is_err());
    assert_eq!(
        crate::secrets::lookup("password", "a")?.as_deref(),
        Some("old")
    );
    assert_eq!(Accounts::load(&paths)?.rule("a"), Rule::off());
    assert_eq!(fs::read_to_string(&paths.config_file)?, config);
    update(993)?;
    assert_eq!(Accounts::load(&paths)?.rule("a"), change.rule);
    assert!(update(123).is_err());
    s.prefix = "new".into();
    Accounts::save(&paths, s, "")?;
    assert!(update(123).is_err());
    assert_eq!(Accounts::load(&paths)?.rule("a"), Rule::off());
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

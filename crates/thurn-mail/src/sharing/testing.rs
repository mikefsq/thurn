//! A scripted storage server and one account for tests here and in the crates above.
use super::*;
use crate::{compose::parse_addrs, config::Config};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};

pub const BYTES: &[u8] = b"attachment data";

pub fn fixture() -> Result<(tempfile::TempDir, Paths, Config, Settings, Draft)> {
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

pub fn automatic(s: &Settings) -> Rule {
    Rule {
        storage: s.id.clone(),
        mode: Mode::Automatic,
        ..Rule::off()
    }
}
#[derive(Default)]
pub struct Bucket {
    pub data: std::collections::BTreeMap<String, (String, Vec<u8>)>,
    pub fail_upload: bool,
    pub lose_ack: bool,
    pub fail_copy: bool,
    pub uploads: usize,
    pub listings: usize,
    pub conditional: usize,
    pub hints: usize,
    pub deletes: usize,
    pub copies: usize,
    pub tamper: bool,
}
impl Bucket {
    fn serve(&mut self, headers: &str, bytes: Vec<u8>) -> (&'static str, String, Vec<u8>) {
        let mut req = headers.split_whitespace();
        let method = req.next().unwrap();
        let url = Url::parse(&format!("http://mock{}", req.next().unwrap())).unwrap();
        let path = url.path().replace("%20", " ");
        let header = |key: &str| headers.lines().find_map(|h| h.strip_prefix(key));
        let missing = ("404 Not Found", String::new(), vec![]);
        let ok = ("200 OK", String::new(), vec![]);
        if method != "GET" || url.query_pairs().any(|(k, _)| k == "list-type") {
            assert!(headers.contains("authorization: AWS4-HMAC-SHA256 Credential=EXAMPLE/"));
        }
        if method == "GET" && path == "/bucket" {
            self.listings+=1;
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
        if method=="HEAD" && path.ends_with("/manifests/pulse") && let Some((_,body))=self.data.get(&path) {
            let etag=format!("\"{}\"",sha_hex(body));
            if header("if-none-match: ")==Some(&etag){
                self.conditional+=1;
                return ("304 Not Modified",String::new(),vec![]);
            }
            return ("200 OK",format!("ETag: {etag}\r\n"),vec![]);
        }
        if method == "PUT" && path.ends_with("/profile.v1") {
            assert_eq!(header("if-none-match: "), Some("*"));
            if self.data.contains_key(&path) { return ("412 Precondition Failed", String::new(), vec![]); }
            if std::mem::take(&mut self.fail_upload) { return ("403 Forbidden", String::new(), vec![]); }
            self.data.insert(path, (String::new(), bytes));
            return ok;
        }
        if method=="PUT" && (path.contains("/sync/v1/manifests/")||path.contains("/thurn/application/backups/")||path.ends_with(".backup")) {
            self.hints+=1;
            self.data.insert(path,(String::new(),bytes));
            return ok;
        }
        if method == "PUT" && path.contains("/sync/v1/") {
            assert!(!headers.contains("x-amz-meta-thurn-"));
            assert!(path.ends_with(&sha_hex(&bytes)));
            if std::mem::take(&mut self.fail_upload) { return ("403 Forbidden", String::new(), vec![]); }
            self.uploads += 1;
            self.data.insert(path, (String::new(), bytes));
            if std::mem::take(&mut self.lose_ack) { return ("", String::new(), vec![]); }
            return ok;
        }
        if method == "PUT" {
            use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
            let name = URL_SAFE_NO_PAD.decode(header("x-amz-meta-thurn-name: ").unwrap()).unwrap();
            let name = std::str::from_utf8(&name).unwrap();
            assert!(headers.contains(&format!("filename*=UTF-8''{}", s3::encode(name))));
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
            assert!(headers.contains(&format!("x-amz-meta-thurn-sha256: {}", sha_hex(&bytes))));
            self.uploads += 1;
            self.data.insert(path, (meta, bytes));
            if std::mem::take(&mut self.lose_ack) {
                return ("", String::new(), vec![]);
            }
            return ok;
        }
        if method == "DELETE" {
            self.deletes+=1;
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
pub async fn mock(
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
        let etag=if meta.contains("ETag:") {""} else {"ETag: \"tag\"\r\n"};
        r.get_mut().write_all(format!("HTTP/1.1 {status}\r\nConnection: close\r\n{etag}{meta}Content-Length: {}\r\n\r\n",body.len()).as_bytes()).await?;
        if !headers.starts_with("HEAD ") {
            r.get_mut().write_all(&body).await?;
        }
    }
}

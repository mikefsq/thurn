//! Logging, with the tests that need rendering and sign-in.
pub use thurn_base::logging::*;

#[cfg(test)]
mod tests {

    #[test]
    fn html_parser_keeps_message_content_out_of_logs() -> anyhow::Result<()> {
        // Install the process-wide logger only in an isolated test process.
        if std::env::var_os("THURN_HTML_LOG_CHILD").is_none() {
            for level in ["debug", "trace"] {
                let status = std::process::Command::new(std::env::current_exe()?)
                    .args(["--exact", "logging::tests::html_parser_keeps_message_content_out_of_logs"])
                    .env("THURN_HTML_LOG_CHILD", "1").env("THURN_LOG", level).status()?;
                assert!(status.success(), "{level}");
            }
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let path = super::init(&crate::Paths { config_file: root.path().join("config.toml"), data_dir: root.path().join("data") })?;
        for redact in [true, false] {
            super::configure(&crate::config::LogPrefs { level: None, redact: Some(redact) });
            let page = thurn_render::html_to_text(r#"<p title="PrivateAttribute">PrivateBody</p>"#, 80);
            assert!(page.plain_text().contains("PrivateBody"));
            log::warn!(target: "html5ever::tree_builder", "foster parenting not implemented");
            log::warn!(target: "html5ever::tree_builder", "other parser warning");
            log::debug!("finished rendering test message");
        }
        log::logger().flush();
        let text = std::fs::read_to_string(path)?;
        assert_eq!(text.matches("finished rendering test message").count(), 2);
        assert_eq!(text.matches("foster parenting not implemented").count(), 1);
        assert_eq!(text.matches("other parser warning").count(), 2);
        assert!(!text.contains("PrivateBody") && !text.contains("PrivateAttribute"));
        Ok(())
    }

    #[test]
    fn xoauth2_sign_in_logs_no_credentials() -> anyhow::Result<()> {
        use std::{fs, io::{BufRead, Write}, process::Command};
        use base64::Engine;
        use crate::{Paths, config::Config, imap};
        // Process-global logger. Keep unrelated tests and their output out of the sample.
        if std::env::var_os("THURN_TRACE_CHILD").is_none() {
            let status = Command::new(std::env::current_exe()?)
                .args(["--exact", "logging::tests::xoauth2_sign_in_logs_no_credentials"])
                .env("THURN_TRACE_CHILD", "1").env("THURN_LOG", "trace").status()?;
            assert!(status.success());
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let paths = Paths { config_file: root.path().join("config.toml"), data_dir: root.path().join("data") };
        let access = "SyntheticToken-593281-must-not-appear";
        let password = "SyntheticPassword-806721";
        let refresh = "SyntheticRefresh-175924";
        let encoded = base64::engine::general_purpose::STANDARD.encode(format!("user=test@example.org\x01auth=Bearer {access}\x01\x01"));
        crate::platform::permissions::private_dir().recursive(true).create(paths.tokens())?;
        let token = serde_json::json!({"access_token":access,"refresh_token":refresh,"expires_at":4102444800i64});
        crate::platform::filesystem::replace_private(&paths.tokens().join("test.json"), crate::oauth::encode_token(token.to_string().as_bytes())?.as_ref())?;
        let path = super::init(&paths)?;
        super::configure(&crate::config::LogPrefs { level: None, redact: Some(false) });
        for (oauth, auth) in [(true, "method='oauth2',provider='google',client_id='test'".to_owned()),
            (false, format!("method='password',password='{password}'")),
            (false, format!("method='oauth2',provider='google',client_id='test',mail_password=true,password='{password}'"))] {
            crate::platform::filesystem::replace_private(&paths.config_file, format!("[[account]]\nname='test'\nidentity=[{{address='test@example.org'}}]\nimap={{host='imap.gmail.com',user='test@example.org'}}\nauth={{{auth}}}\n").as_bytes())?;
            let cfg = Config::load(&paths.config_file)?;
            let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
            let addr = listener.local_addr()?;
            let expected = encoded.clone();
            let server = std::thread::spawn(move || {
                let (mut sock, _) = listener.accept().unwrap();
                sock.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
                let mut lines = std::io::BufReader::new(sock.try_clone().unwrap()).lines();
                let request = lines.next().unwrap().unwrap();
                if oauth {
                    assert!(request.contains("AUTHENTICATE XOAUTH2"));
                    write!(sock, "+ \r\n").unwrap();
                    assert!(lines.next().unwrap().unwrap() == expected);
                } else {
                    assert!(request.contains("LOGIN") && request.contains(password));
                }
                write!(sock, "{} OK authenticated\r\n", request.split_whitespace().next().unwrap()).unwrap();
                let caps = lines.next().unwrap().unwrap();
                write!(sock, "* CAPABILITY IMAP4rev1\r\n{} OK capabilities\r\n", caps.split_whitespace().next().unwrap()).unwrap();
            });
            crate::send::block_on(async {
                let stream: Box<dyn imap::Io> = Box::new(tokio::net::TcpStream::connect(addr).await?);
                imap::authenticate(&cfg.accounts[0], imap::credentials(&cfg.accounts[0], &paths).await?, async_imap::Client::new(stream)).await?;
                anyhow::Ok(())
            })?;
            server.join().unwrap();
        }
        log::logger().flush();
        let text = fs::read_to_string(&path)?;
        assert!(text.contains("sign-in succeeded (XOAUTH2)") && text.contains("sign-in succeeded (password)"));
        for credential in [access, password, refresh, &encoded] {
            assert!(!credential.as_bytes().windows(9).any(|part| text.as_bytes().windows(9).any(|s| s == part)));
        }
        if let Some(dir) = std::env::var_os("THURN_EVIDENCE_DIR") {
            fs::create_dir_all(&dir)?;
            crate::platform::filesystem::replace_private(&std::path::Path::new(&dir).join("casa-6.5.1.log"), text.as_bytes())?;
        }
        Ok(())
    }
}

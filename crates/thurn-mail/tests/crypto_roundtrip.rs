use thurn_mail::crypto::{self, Protocol, Security, SigState};

#[test]
#[ignore = "requires a disposable GNUPGHOME from scripts/test_gnupg.sh"]
fn sign_verify_encrypt_decrypt() -> anyhow::Result<()> {
    assert!(std::env::var_os("GNUPGHOME").is_some());
    let raw = b"From: Test User <test@example.com>\r\nTo: test@example.com\r\nSubject: Fixture\r\nMIME-Version: 1.0\r\nContent-Type: text/plain\r\n\r\nfixture text\r\n";
    for protocol in [Protocol::Pgp, Protocol::Smime] {
        for encrypt in [false, true] {
            let sec = Security {
                protocol,
                sign: true,
                encrypt,
                auto: false,
                key: None,
            };
            let (sealed, _, _) = crypto::seal(&sec, "test@example.com", &[], false, raw, raw)?;
            let opened = crypto::open_quiet(&sealed);
            let report = opened.report;
            assert_eq!(report.encrypted, encrypt.then_some(protocol), "{report:?}");
            assert!(
                report
                    .signatures
                    .iter()
                    .any(|s| s.protocol == protocol && s.state == SigState::Good),
                "{report:?}"
            );
            if encrypt {
                assert!(String::from_utf8_lossy(&opened.display.unwrap()).contains("fixture text"));
            }
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires a disposable GNUPGHOME from scripts/test_gnupg.sh"]
fn compressed_bomb_is_not_expanded() -> anyhow::Result<()> {
    assert!(std::env::var_os("GNUPGHOME").is_some());
    // 80 MiB of zeros compresses to a few kilobytes inside the OpenPGP message.
    let mut ctx = gpgme::Context::from_protocol(gpgme::Protocol::OpenPgp)?;
    ctx.set_armor(true);
    let key = ctx.locate_key("test@example.com")?;
    let mut cipher = Vec::new();
    ctx.encrypt(Some(&key), vec![0u8; 80 << 20], &mut cipher)?;
    assert!(cipher.len() < 1 << 20, "{} bytes", cipher.len());
    let mut raw = b"From: Test User <test@example.com>\r\nTo: test@example.com\r\nSubject: Bomb\r\nMIME-Version: 1.0\r\n\
        Content-Type: multipart/encrypted; protocol=\"application/pgp-encrypted\"; boundary=\"b\"\r\n\r\n\
        --b\r\nContent-Type: application/pgp-encrypted\r\n\r\nVersion: 1\r\n\r\n\
        --b\r\nContent-Type: application/octet-stream\r\n\r\n".to_vec();
    raw.extend_from_slice(&cipher);
    raw.extend_from_slice(b"\r\n--b--\r\n");
    let opened = crypto::open_quiet(&raw);
    assert!(opened.display.is_none());
    let error = opened.report.decrypt_error.unwrap_or_default();
    assert!(error.contains("was not opened"), "{error}");
    Ok(())
}

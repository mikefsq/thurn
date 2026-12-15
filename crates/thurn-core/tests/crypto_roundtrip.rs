use thurn_core::crypto::{self, Protocol, Security, SigState};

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

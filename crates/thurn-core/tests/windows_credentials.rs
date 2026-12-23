#![cfg(windows)]
use thurn_core::secrets;

#[test]
#[ignore = "requires a disposable Windows profile and explicit keyring access"]
fn credential_round_trip() -> anyhow::Result<()> {
    secrets::use_desktop_store();
    assert!(std::env::var_os("THURN_HOME").is_some() && secrets::enabled());
    let key = format!("Work 日本語 {}", uuid::Uuid::new_v4());
    struct Remove(String);
    impl Drop for Remove {
        fn drop(&mut self) {
            for kind in ["password", "dav", "client_secret"] {
                let _ = secrets::delete(kind, &self.0);
            }
        }
    }
    let _cleanup = Remove(key.clone());
    let other = key.to_lowercase();
    let _other_cleanup = Remove(other.clone());
    assert!(secrets::available());
    secrets::set("password", &other, "separate")?;
    secrets::set("password", &key, "first")?;
    secrets::set("client_secret", &key, "registration")?;
    assert_eq!(secrets::get("client_secret", &key).as_deref(), Some("registration"));
    secrets::set("dav", &key, "independent")?;
    secrets::set("password", &key, "updated ü")?;
    assert_eq!(secrets::get("password", &key).as_deref(), Some("updated ü"));
    assert!(secrets::set("password", &key, &"x".repeat(2_561)).is_err());
    assert_eq!(secrets::get("password", &key).as_deref(), Some("updated ü"));
    secrets::delete("password", &key)?;
    assert_eq!(
        secrets::get("password", &other).as_deref(),
        Some("separate")
    );
    assert!(!secrets::contains("password", &key));
    assert_eq!(secrets::get("dav", &key).as_deref(), Some("independent"));
    Ok(())
}

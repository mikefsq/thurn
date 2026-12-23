#[path = "../build/oauth.rs"]
mod oauth;

#[test]
fn optional_local_credentials_and_explicit_overrides() {
    assert!(oauth::values(None, |_| None).unwrap().is_empty());
    let config = r#"[env]
THURN_GOOGLE_CLIENT_ID = "local-id"
THURN_GOOGLE_CLIENT_SECRET = { value = "local-secret" }
UNRELATED_VARIABLE = "not exported"
"#;
    let values = oauth::values(Some(config), |name| match name {
        "THURN_GOOGLE_CLIENT_ID" => Some("ci-id".into()),
        "THURN_MICROSOFT_CLIENT_ID" => Some(String::new()),
        _ => None,
    }).unwrap();
    assert_eq!(values, vec![
        ("THURN_MICROSOFT_CLIENT_ID", String::new()),
        ("THURN_GOOGLE_CLIENT_ID", "ci-id".into()),
        ("THURN_GOOGLE_CLIENT_SECRET", "local-secret".into()),
    ]);
    let values = oauth::values(None, |name| (name == "THURN_GOOGLE_CLIENT_ID").then(|| "ci-only".into())).unwrap();
    assert_eq!(values, vec![("THURN_GOOGLE_CLIENT_ID", "ci-only".into())]);
}

#[test]
fn invalid_configuration_never_discloses_values_or_injects_build_directives() {
    for config in [
        "[env]\nTHURN_GOOGLE_CLIENT_SECRET = \"private-value",
        "[env]\nTHURN_GOOGLE_CLIENT_SECRET = [\"private-value\"]",
        "[env]\nTHURN_GOOGLE_CLIENT_SECRET = \"private-value\\ncargo:rustc-cfg=bad\"",
    ] {
        let error = oauth::values(Some(config), |_| None).unwrap_err();
        assert!(!error.contains("private-value"));
        assert!(!error.contains("cargo:rustc-cfg"));
    }
}

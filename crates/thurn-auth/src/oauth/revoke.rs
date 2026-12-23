//! Revoke refresh tokens only at fixed provider endpoints. Never surface response
//! bodies, request data or transport diagnostics from this operation.
use super::{Provider, Token, oauth_client};
use anyhow::Result;
use std::io::Read;

pub fn notice(provider: Provider) -> &'static str {
    match provider {
        Provider::Google => "Revoking Google access signs you out of Thurn on other devices using the same Google account and app registration.",
        Provider::Fastmail => "Thurn will ask Fastmail to revoke this sign-in.",
        Provider::Microsoft => "Thurn will remove local tokens. Microsoft permissions stay in place.",
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! { pub static URL: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) }; }

pub(crate) fn all(tokens: &[Token], provider: Option<Provider>) -> Option<&'static str> {
    let mut seen = std::collections::HashSet::new();
    let mut warning = None;
    for token in tokens {
        if seen.insert(&token.refresh_token) { warning = grant(token, provider).or(warning); }
    }
    warning
}

pub(crate) fn grant(token: &Token, fallback: Option<Provider>) -> Option<&'static str> {
    let provider = token.provider.or_else(|| token.client_id.as_ref().map(|_| Provider::Fastmail)).or(fallback)?;
    let (url, warning) = match provider {
        Provider::Microsoft => return None,
        Provider::Google => ("https://oauth2.googleapis.com/revoke",
            "Could not revoke Google access. Remove Thurn at myaccount.google.com/connections."),
        Provider::Fastmail => ("https://api.fastmail.com/oauth/revoke",
            "Could not revoke Fastmail access. Check connected apps in Fastmail settings."),
    };
    if token.refresh_token.is_empty() { return None; }
    #[cfg(any(test, feature = "test-support"))]
    let url = if crate::secrets::isolated() { debug_assert!(url.starts_with("https://")); URL.with_borrow(Clone::clone)? } else { url.to_owned() };
    let send = || -> Result<bool> {
        let mut form = form_urlencoded::Serializer::new(String::new());
        form.append_pair("token", &token.refresh_token);
        if let Some(id) = &token.client_id { form.append_pair("client_id", id); }
        let response = oauth_client()?.post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(form.finish()).send()?;
        Ok(response.status() == 200 || (response.status() == 400
            && serde_json::from_reader::<_, serde_json::Value>(response.take(64 * 1024))?["error"] == "invalid_token"))
    };
    if send().unwrap_or(false) { return None; }
    log::warn!("{warning}");
    Some(warning)
}

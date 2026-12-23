//! Microsoft Graph address. Tests in a marked profile can replace it.
use anyhow::Result;

pub(crate) const BASE: &str = "https://graph.microsoft.com/v1.0";

pub(crate) struct Fixture {
    pub(crate) base: String,
    pub(crate) token: String,
}

// Resolve the pair once. A malformed override must never fall back to real credentials.
pub(crate) static ENDPOINT: std::sync::LazyLock<Result<Option<Fixture>, &'static str>> = std::sync::LazyLock::new(|| {
    let endpoint = resolve(std::env::var_os("THURN_GRAPH_URL"), std::env::var_os("THURN_GRAPH_TOKEN"),
        std::env::var_os("THURN_HOME").map(std::path::PathBuf::from).as_deref())?;
    if endpoint.is_some() { log::warn!("Graph fixture mode active"); }
    Ok(endpoint)
});

pub(crate) fn resolve(url: Option<std::ffi::OsString>, token: Option<std::ffi::OsString>, home: Option<&std::path::Path>)
    -> Result<Option<Fixture>, &'static str>
{
    if url.is_none() && token.is_none() { return Ok(None); }
    if !home.is_some_and(|h| !h.as_os_str().is_empty() && h.join(".thurn-fixture-profile").is_file()) {
        return Err("Graph tests require a marked THURN_HOME");
    }
    let base = url.and_then(|s| s.into_string().ok()).ok_or("Missing Graph fixture URL")?;
    let token = token.and_then(|s| s.into_string().ok()).filter(|t| !t.trim().is_empty()).ok_or("Missing Graph fixture token")?;
    let url = reqwest::Url::parse(&base).map_err(|_| "Invalid Graph fixture URL")?;
    if !url.host_str().is_some_and(thurn_dav::loopback_host) || thurn_dav::require_https(&url).is_err()
        || url.query().is_some() || url.fragment().is_some() {
        return Err("Graph fixtures require a loopback HTTP or HTTPS URL without credentials");
    }
    Ok(Some(Fixture { base: url.as_str().trim_end_matches('/').into(), token }))
}

pub(crate) fn fixture_token() -> Result<Option<String>> {
    Ok(ENDPOINT.as_ref().map_err(|e| anyhow::anyhow!(*e))?.as_ref().map(|f| f.token.clone()))
}

pub fn base() -> String {
    match &*ENDPOINT {
        Ok(Some(f)) => f.base.clone(),
        _ => BASE.into(),
    }
}

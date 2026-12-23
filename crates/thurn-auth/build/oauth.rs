pub const NAMES: [&str; 5] = [
    "THURN_MICROSOFT_CLIENT_ID",
    "THURN_GOOGLE_CLIENT_ID",
    "THURN_GOOGLE_CLIENT_SECRET",
    "THURN_FASTMAIL_CLIENT_METADATA_URL",
    "THURN_FASTMAIL_CLIENT_METADATA",
];

/// Explicit build environment (including cargo --config) wins over local defaults.
/// Errors deliberately exclude TOML diagnostics, which can contain credentials.
pub fn values(local: Option<&str>, environment: impl Fn(&str) -> Option<String>) -> Result<Vec<(&'static str, String)>, String> {
    let config = local.map(|text| text.parse::<toml::Table>()).transpose()
        .map_err(|_| "Invalid TOML in .cargo/oauth.local.toml".to_owned())?.unwrap_or_default();
    let env = match config.get("env") {
        None => None,
        Some(value) => Some(value.as_table().ok_or("Expected an [env] table in .cargo/oauth.local.toml")?),
    };
    let mut out = vec![];
    for name in NAMES {
        let value = match environment(name) {
            Some(value) => Some(value),
            None => env.and_then(|env| env.get(name)).map(|value| {
                value.as_str().or_else(|| value.as_table()?.get("value")?.as_str())
                    .map(str::to_owned).ok_or_else(|| format!("Expected a string or {{ value = string }} for {name} in .cargo/oauth.local.toml"))
            }).transpose()?,
        };
        if let Some(value) = value {
            if value.contains(['\n', '\r', '\0']) { return Err(format!("{name} must be a single line without NUL characters")); }
            out.push((name, value));
        }
    }
    Ok(out)
}

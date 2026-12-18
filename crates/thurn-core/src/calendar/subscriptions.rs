use super::*;

pub(super) fn feed_url(url: &str) -> String {
    let u = url.trim();
    match u.split_once("://") {
        Some((s, rest)) if s.eq_ignore_ascii_case("webcal") || s.eq_ignore_ascii_case("webcals") => format!("https://{rest}"),
        Some(_) => u.to_string(),
        None => format!("https://{u}"),
    }
}

pub(crate) fn checked_feed_url(raw: &str) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(&feed_url(raw))?;
    thurn_dav::require_https(&url)?;
    Ok(url)
}

/// Refresh due feeds, or all feeds when forced. Remove unsubscribed feeds and return the changed
/// count.
pub async fn sync_subscriptions(cfg: &Config, paths: &Paths, force: bool) -> Result<usize> {
    let store = Store::open(paths)?;
    let known = store.calendars()?;
    let mut keep = vec![];
    let mut changed = 0;
    let mut errors = vec![];
    let now = Timestamp::now().as_second();
    for s in &cfg.subscriptions {
        let url = feed_url(&s.url);
        let id = store.upsert_calendar(SUBSCRIPTIONS, &url, &s.name, s.color.as_deref().unwrap_or(""), true, false)?;
        keep.push(id);
        // Subscription rows reuse ctag for the feed ETag and token for the last fetch time.
        let (etag, last) = known.iter().find(|k| k.id == id).map(|k| (k.ctag.clone(), k.token.parse::<i64>().unwrap_or(0))).unwrap_or_default();
        let every = s.refresh.as_deref().and_then(|r| crate::config::parse_duration(r).ok()).unwrap_or(std::time::Duration::from_secs(3600));
        if !force && now - last < every.as_secs() as i64 {
            continue;
        }
        let endpoint = match checked_feed_url(&s.url) {
            Ok(u) => u,
            Err(e) => {
                errors.push(format!("{}: {e}", s.name));
                continue;
            }
        };
        let http = thurn_dav::service_http(&endpoint)?
            .redirect(crate::secure_redirects())
            .timeout(std::time::Duration::from_secs(60))
            .user_agent(concat!("thurn/", env!("CARGO_PKG_VERSION")))
            .build()?;
        let mut req = http.get(endpoint);
        if !etag.is_empty() && !force {
            req = req.header("If-None-Match", &etag);
        }
        match req.send().await {
            Ok(r) if r.status() == reqwest::StatusCode::NOT_MODIFIED => store.set_calendar_state(id, &etag, &now.to_string())?,
            Ok(r) if r.status().is_success() => {
                let tag = r.headers().get("etag").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
                let body = match thurn_dav::read_limited(r, thurn_dav::MAX_RESPONSE).await {
                    Ok(body) => String::from_utf8_lossy(&body).into_owned(),
                    Err(e) => { errors.push(format!("{}: {e}", s.name)); continue; }
                };
                if ical::parse(&body).is_none() {
                    errors.push(format!("{}: not a calendar", s.name));
                    continue;
                }
                store.put_event(id, &url, &tag, &body)?;
                store.set_calendar_state(id, &tag, &now.to_string())?;
                changed += 1;
            }
            Ok(r) => errors.push(format!("{}: {}", s.name, r.status())),
            Err(e) => errors.push(format!("{}: {e}", s.name)),
        }
    }
    store.drop_calendars(SUBSCRIPTIONS, &keep)?;
    if !errors.is_empty() {
        bail!("{}", errors.join("; "));
    }
    Ok(changed)
}

/// The subscription a calendar comes from.
pub fn subscription<'a>(cfg: &'a Config, cal: &Calendar) -> Option<&'a Subscription> {
    cfg.subscriptions.iter().find(|s| feed_url(&s.url) == cal.url)
}

//! Which redirects a download may follow.

/// Follow HTTPS redirects for feeds and downloads. A local HTTP fixture
/// may redirect within its own origin, never to a different HTTP service.
pub fn secure_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let url = attempt.url();
        if attempt.previous().len() >= 10 {
            attempt.error("Too many redirects")
        } else if thurn_base::origins::require_https(url).is_ok()
            && (url.scheme() == "https" || attempt.previous().last().is_some_and(|p| p.origin() == url.origin()))
        {
            attempt.follow()
        } else {
            attempt.error("Refusing insecure redirect")
        }
    })
}

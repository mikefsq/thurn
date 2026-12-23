//! Quoted message with sender formatting.
use std::time::Duration;

/// Sender HTML after the isolated Clean pass. None after a rejection, a failure or 10 seconds.
#[cfg(feature = "blitz")]
pub(super) async fn clean(html: String) -> Option<String> {
    use futures_util::future::{Either, select};
    use std::pin::pin;
    let page = thurn_blitz::Input::quote(html);
    if !page.fits() { return None; }
    // A test binary has no worker, so a script names a built program.
    #[cfg(not(test))]
    let binary = std::env::current_exe().ok()?;
    #[cfg(test)]
    let binary = std::path::PathBuf::from(std::env::var_os("THURN_TEST_BLITZ_BIN")?);
    let (mut child, mut pipes) = thurn_blitz::Pipes::launch(&binary).ok()?;
    let work = pin!(thurn_app::jobs::work("quote", move || pipes.quote(page)));
    let html = match select(work, pin!(thurn_app::runtime::sleep(Duration::from_secs(10)))).await {
        Either::Left((Ok(Ok(html)), _)) => Some(html),
        _ => None,
    };
    let _ = child.kill();
    let _ = child.wait();
    html
}

#[cfg(not(feature = "blitz"))]
pub(super) async fn clean(_html: String) -> Option<String> { None }

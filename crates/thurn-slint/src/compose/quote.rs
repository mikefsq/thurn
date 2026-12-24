//! Quoted message with sender formatting.
use std::time::Duration;

/// Sender HTML after the isolated Clean pass. None after a rejection, a failure or 10 seconds.
#[cfg(feature = "blitz")]
pub(super) async fn clean(html: String) -> Option<String> {
    use futures_util::future::{Either, select};
    use std::pin::pin;
    let page = thurn_blitz::Input::quote(html);
    if !page.fits() { return None; }
    let worker = crate::Gui::current()?.compose.renderer.get()?;
    let job = worker.clone();
    let work = pin!(thurn_app::jobs::work("quote", move || thurn_app::profile::timed("quote_worker_roundtrip", || job.quote(page))));
    match select(work, pin!(thurn_app::runtime::sleep(Duration::from_secs(10)))).await {
        Either::Left((Ok(Ok(html)), _)) => Some(html),
        _ => { worker.stop(); None },
    }
}

#[cfg(not(feature = "blitz"))]
pub(super) async fn clean(_html: String) -> Option<String> { None }

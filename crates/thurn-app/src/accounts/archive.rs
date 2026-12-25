//! Keep an online account as a local archive after one last sync.
use super::*;
use crate::store::verify::{self, Request};

/// Sync the selected collections, then make the account local.
pub fn convert_archive(paths: &Paths, request: &Request) -> Result<String> {
    verify::convert_with_sync(paths, request, |acct, calendars, contacts| {
        crate::ensure_crypto();
        crate::send::block_on(async {
            if calendars {
                crate::calendar::sync_for_archive(acct, paths)
                    .await
                    .context("Final calendar sync failed. The online account was kept.")?;
            }
            if contacts {
                crate::addressbook::sync(acct, paths)
                    .await.and_then(crate::SyncOutcome::complete)
                    .context("Final contact sync failed. The online account was kept.")?;
            }
            Ok(())
        })
    })
}

/// The main window can report a conversion that failed before its commit.
/// After the commit, recovery must end before the engine starts.
pub fn finish_archive(paths: &Paths, requested: bool) -> anyhow::Result<Option<anyhow::Result<String>>> {
    if requested {
        let result = verify::Request::read(std::io::stdin().lock()).and_then(|request| convert_archive(paths, &request));
        if result.is_ok() { return Ok(Some(result)); }
        return Ok(verify::recover(paths)?.map(Ok).or(Some(result)));
    }
    Ok(verify::recover(paths)?.map(Ok))
}

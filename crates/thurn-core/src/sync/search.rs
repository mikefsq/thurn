//! Server-side search of text that is not on this device.
use crate::{Paths, config::Account, store::Store};
use anyhow::Result;

/// Ask the server to search message text (for bodies that aren't local).
/// Returns local message ids; their headers are always local.
pub async fn search(acct: &Account, paths: &Paths, words: &[String]) -> Result<Vec<i64>> {
    if words.is_empty() {
        return Ok(vec![]);
    }
    let store = Store::open(paths)?;
    let mut out = vec![];
    if acct.is_jmap() || acct.receives_graph() {
        let ids = if acct.receives_graph() { crate::graph_inbox::search(acct, paths, words).await? } else { crate::jmap::search_text(acct, paths, words).await? };
        for rid in ids {
            for (fid, uid) in store.rows_for_rid(&acct.name, &rid)? {
                out.extend(store.ids_for_uids(fid, &[uid])?);
            }
        }
    } else {
        let folders: Vec<(i64, String)> = store
            .folders()?
            .into_iter()
            .filter(|f| f.account == acct.name && f.selectable)
            .map(|f| (f.id, f.name))
            .collect();
        let mut link = super::Link::connect(acct, paths).await?;
        for (fid, name) in folders {
            let uids = link.search_text(&name, words).await?;
            out.extend(store.ids_for_uids(fid, &uids)?);
        }
    }
    Ok(out)
}

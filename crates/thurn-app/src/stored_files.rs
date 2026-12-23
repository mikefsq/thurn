//! Stored Files and storage accounts. Calls that reach storage block, so run them on a worker.
use crate::{Paths, send::block_on, sharing::{Accounts, Object, Settings, State, Storage}};
use anyhow::Result;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Op {
    Check,
    Copy,
    Hash,
    Renew,
    Revoke,
    Delete,
    Download,
}

/// The link after Copy and Renew. `days` counts only for Renew.
pub fn change(paths: &Paths, id: &str, obj: &Object, op: Op, days: u32) -> Result<Option<String>> {
    block_on(async move {
        let storage = Storage::connect(paths, id)?;
        match op {
            Op::Copy => Ok(Some(storage.copy_link(obj).await?)),
            Op::Renew => Ok(Some(storage.renew(obj, days).await?)),
            Op::Revoke => {
                storage.rotate(obj, None).await?;
                Ok(None)
            }
            Op::Delete => {
                storage.delete(obj).await?;
                Ok(None)
            }
            _ => unreachable!(),
        }
    })
}

/// Revoke or delete, stopping at the first error.
pub fn change_all(paths: &Paths, id: &str, targets: &[Object], op: Op) -> Result<()> {
    let total = targets.len();
    block_on(async move {
        let storage = Storage::connect(paths, id)?;
        for (i, obj) in targets.iter().enumerate() {
            let result = if op == Op::Delete {
                storage.delete(obj).await
            } else {
                storage.rotate(obj, None).await.map(|_| ())
            };
            result.map_err(|e| anyhow::anyhow!("Stopped after {i} of {total} files. {e:#}"))?;
        }
        Ok(())
    })
}

/// `target` is the location the user saw.
pub fn upload(paths: &Paths, id: &str, target: &str, files: &[std::path::PathBuf]) -> Result<String> {
    block_on(async move {
        let accounts = Accounts::load(paths)?;
        let account = accounts.find(id)?;
        anyhow::ensure!(account.target() == target, "Storage location changed. Reopen Stored Files.");
        let mut storage = account.open(paths)?;
        let (mut added, mut existing, mut active) = (0, 0, 0);
        for path in files {
            let (o, new) = storage.upload_private(paths, path).await?;
            if new { added += 1 } else { existing += 1 }
            if o.state() == State::Active { active += 1 }
        }
        Ok(format!("Uploaded {added} privately. {existing} already stored, including {active} with active links."))
    })
}

pub fn state_name(state: State) -> &'static str {
    match state {
        State::Private => "Unshared",
        State::Revoked => "Revoked",
        State::Expired => "Expired",
        State::Active => "Active",
    }
}

/// `filter` counts All files, Active, Expired, Revoked, Unshared. `query` is lowercase.
pub fn matches_filter(name: &str, state: State, query: &str, filter: u32) -> bool {
    (query.is_empty() || name.to_lowercase().contains(query))
        && match filter {
            1 => state == State::Active,
            2 => state == State::Expired,
            3 => state == State::Revoked,
            4 => state == State::Private,
            _ => true,
        }
}

pub fn count_text(shown: usize, total: usize) -> String {
    match (shown, total) {
        (_, 0) => "No stored files".to_string(),
        (1, 1) => "1 file".to_string(),
        (n, total) if n == total => format!("{total} files"),
        _ => format!("{shown} of {total} files"),
    }
}

/// Endpoint of Amazon S3, Backblaze B2 and Google Cloud Storage. "" for any other provider.
pub fn preset(provider: u32, region: &str) -> String {
    match provider {
        0 => format!("https://s3.{region}.amazonaws.com"),
        1 => format!("https://s3.{region}.backblazeb2.com"),
        2 => "https://storage.googleapis.com".to_owned(),
        _ => String::new(),
    }
}

pub fn provider_of(s: &Settings) -> u32 {
    (0..3).find(|&i| preset(i, &s.region) == s.endpoint.trim_end_matches('/')).unwrap_or(3)
}

pub fn first_region(provider: u32) -> &'static str {
    match provider {
        1 => "us-west-004",
        2 => "auto",
        _ => "us-east-1",
    }
}

/// Test the connection, or save the account. Returns its ID.
pub fn submit(paths: &Paths, storage: Settings, secret: &str, test: bool) -> Result<String> {
    if test {
        block_on(async { storage.check(paths, secret.trim())?.test().await })?;
    } else {
        Accounts::save(paths, storage.clone(), secret.trim())?;
    }
    Ok(storage.id)
}

/// `mode` counts Disabled, Ask before sharing, Automatic, Manual only.
pub fn rule_summary(mode: u32, storage: &str, megabytes: i32, days: i32) -> String {
    let mut text = match mode {
        1 => format!("Ask before sharing files of {megabytes} MB or more via {storage}."),
        2 => format!("Automatically share files of {megabytes} MB or more via {storage} when sending."),
        3 => format!("Use Share File in the composer to share via {storage}. Attach keeps files in the email."),
        _ => "Files are attached directly. Sharing is off for this account.".to_string(),
    };
    if mode != 0 {
        text.push_str(&format!(" New links last {days} {}. Reused links keep their original expiry.", if days == 1 { "day" } else { "days" }));
    }
    text
}

#[test]
fn inventory_filters_intersect() {
    for (i, state) in [
        State::Active,
        State::Expired,
        State::Revoked,
        State::Private,
    ]
    .into_iter()
    .enumerate()
    {
        assert!(matches_filter("Résumé.PDF", state, "", 0));
        for filter in 1..=4 {
            assert_eq!(
                matches_filter("Résumé.PDF", state, "résumé", filter),
                filter as usize == i + 1
            );
            assert!(!matches_filter("Résumé.PDF", state, "jpg", filter));
        }
    }
}

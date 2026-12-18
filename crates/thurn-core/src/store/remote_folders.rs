//! Move Maildir contents with their remote folder ID, including nested folders and name exchanges.
use super::{Store, maildir, maildir_lock};
use anyhow::{Context, Result, ensure};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

// Preserve the original key so recovery also works across upgrades.
const JOURNAL: &str = "jmap.mailbox_renames";
const PARTS: [&str; 3] = ["cur", "new", "tmp"];

#[derive(Serialize, Deserialize)]
struct Rename {
    id: i64,
    from: PathBuf,
    to: PathBuf,
    name: String,
}

#[derive(Serialize, Deserialize)]
struct Plan {
    staging: PathBuf,
    staged: bool,
    moves: Vec<Rename>,
}

impl Store {
    pub(crate) fn rename_remote_folders(&self, account: &str, names: &HashMap<&str, &str>) -> Result<()> {
        let _guard = maildir_lock();
        self.finish_remote_renames(account)?;
        self.transaction(|s| {
            let mut moves = Vec::new();
            for (id, old_name, remote) in s.remote_folders(account)? {
                let Some(&name) = names.get(remote.as_str()) else { continue };
                if name == old_name {
                    continue;
                }
                let from: String = s.db.query_row("SELECT dir FROM folders WHERE id = ?1", [id], |r| r.get(0))?;
                moves.push(Rename {
                    id,
                    from: from.into(),
                    to: s.folder_path(account, name, Some("/"))?,
                    name: name.into(),
                });
            }
            if moves.is_empty() {
                return Ok(());
            }

            let root = s.root(account);
            let sources: HashSet<_> = moves.iter().map(|m| &m.from).collect();
            let participants: HashSet<_> = moves.iter().map(|m| m.id).collect();
            // Probe planned paths on this volume before writing the journal.
            // This also catches two aliases when neither destination exists yet.
            let probe = if moves.len() > 1 {
                Some(crate::platform::permissions::temp_dir(&root, ".thurn-names-")?)
            } else { None };
            for m in &moves {
                s.check_folder_destination(account, &m.to, &participants)?;
                if let Some(probe) = &probe {
                    let path = probe.path().join(&m.to);
                    fs::create_dir_all(&path)?;
                    fs::File::create_new(path.join(".reserved"))
                        .context("Mailbox rename destinations conflict")?;
                }
                let occupant =
                    s.db.query_row(
                        "SELECT id FROM folders WHERE account = ?1 AND name = ?2",
                        params![account, m.name],
                        |r| r.get::<_, i64>(0),
                    )
                    .optional()?;
                ensure!(
                    occupant.is_none_or(|id| participants.contains(&id)),
                    "Folder name already in use: {}",
                    m.name
                );
                for part in PARTS {
                    let source = root.join(&m.from).join(part);
                    ensure!(source.is_dir(), "Missing Maildir component {}", source.display());
                }
                if !sources.contains(&m.to) {
                    for part in PARTS {
                        let dest = root.join(&m.to).join(part);
                        if dest.try_exists()? {
                            ensure!(
                                fs::read_dir(&dest)?.next().is_none(),
                                "Mailbox rename destination contains mail: {}",
                                dest.display()
                            );
                        }
                    }
                }
            }
            let staging =
                s.folder_path(account, "", None)?.with_file_name(format!(".thurn-jmap-{}", crate::compose::random_hex(12)?));
            ensure!(!root.join(&staging).try_exists()?, "Mailbox staging directory already exists");
            let plan = Plan {
                staging,
                staged: false,
                moves,
            };
            s.set_state(account, JOURNAL, Some(&serde_json::to_string(&plan)?))
        })?;
        self.finish_remote_renames(account)
    }

    pub(crate) fn resume_remote_renames(&self) -> Result<()> {
        let accounts = self
            .db
            .prepare("SELECT account FROM account_state WHERE key = ?1")?
            .query_map([JOURNAL], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        for account in accounts {
            let _guard = maildir_lock();
            self.finish_remote_renames(&account)?;
        }
        Ok(())
    }

    // Commit each directory location with its rename phase so an interrupted move can resume from
    // disk.
    pub(super) fn finish_remote_renames(&self, account: &str) -> Result<()> {
        while self.state(account, JOURNAL)?.is_some() {
            self.transaction(|s| {
                let Some(json) = s.state(account, JOURNAL)? else {
                    return Ok(());
                };
                let mut plan: Plan = serde_json::from_str(&json)?;
                let root = s.root(account);
                if plan.staged {
                    // Release every name within this transaction before assigning swapped names.
                    for m in &plan.moves {
                        s.db.execute(
                            "UPDATE folders SET name = ?2 WHERE id = ?1",
                            params![m.id, format!("\0{}", plan.staging.join(m.id.to_string()).display())],
                        )?;
                    }
                }
                for m in &plan.moves {
                    let stage = plan.staging.join(m.id.to_string());
                    let (from, to) = if plan.staged { (&stage, &m.to) } else { (&m.from, &stage) };
                    if m.from != m.to {
                        move_parts(&root.join(from), &root.join(to))?;
                    }
                    if !plan.staged {
                        s.db.execute(
                            "UPDATE folders SET dir = ?2 WHERE id = ?1",
                            params![m.id, if m.from == m.to { &m.from } else { &stage }.to_string_lossy()],
                        )?;
                    } else {
                        s.db.execute(
                            "UPDATE folders SET name = ?2, dir = ?3, scan_mtime = 0 WHERE id = ?1",
                            params![m.id, m.name, m.to.to_string_lossy()],
                        )?;
                    }
                }
                maildir::flush(&root)?;
                if plan.staged {
                    // Remove only empty containers. Children and files owned by other clients stay in place.
                    let mut old: Vec<_> = plan.moves.iter().map(|m| &m.from).collect();
                    old.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
                    for path in old {
                        let _ = fs::remove_dir(root.join(path));
                    }
                    for m in &plan.moves {
                        let _ = fs::remove_dir(root.join(&plan.staging).join(m.id.to_string()));
                    }
                    let _ = fs::remove_dir(root.join(&plan.staging));
                    s.set_state(account, JOURNAL, None)
                } else {
                    plan.staged = true;
                    s.set_state(account, JOURNAL, Some(&serde_json::to_string(&plan)?))
                }
            })?;
        }
        Ok(())
    }
}

fn move_parts(from: &Path, to: &Path) -> Result<()> {
    crate::platform::permissions::private_dir().recursive(true).create(to)?;
    for part in PARTS {
        let source = from.join(part);
        let dest = to.join(part);
        if source.try_exists()? {
            fs::rename(&source, &dest).with_context(|| format!("moving {} to {}", source.display(), dest.display()))?;
        } else {
            ensure!(dest.is_dir(), "Missing Maildir component {}", source.display());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::maildir_tests::fixture;

    #[test]
    fn colliding_destinations_leave_both_mailboxes_in_place() -> Result<()> {
        let (_dir, _ctx, store, inbox, archive, _) = fixture();
        store.set_folder_remote(inbox, "one")?;
        store.set_folder_remote(archive, "two")?;
        // Unix escapes "cur" to "cur_". Windows includes a digest in the escape.
        let mapped = maildir::folder_dir("a", "cur", None);
        let collision = format!("Work/{}", mapped.file_name().unwrap().to_string_lossy());
        let names = HashMap::from([("one", "Work/cur"), ("two", collision.as_str())]);
        assert!(store.rename_remote_folders("a", &names).is_err());
        assert!(store.state("a", JOURNAL)?.is_none());
        assert!(maildir::intact(&store.dir(inbox)?));
        assert!(maildir::intact(&store.dir(archive)?));
        Ok(())
    }

    #[test]
    fn reopening_resumes_an_interrupted_maildir_rename_in_either_phase() {
        for staged in [false, true] {
            let (_dir, ctx, store, _, fid, _) = fixture();
            let from = maildir::folder_dir("a", "Archive", Some("/"));
            let to = maildir::folder_dir("a", "Renamed", Some("/"));
            let staging = PathBuf::from("a/.test-rename");
            let stage = staging.join(fid.to_string());
            let root = store.root("a").to_owned();
            let plan = Plan {
                staging,
                staged,
                moves: vec![Rename {
                    id: fid,
                    from: from.clone(),
                    to: to.clone(),
                    name: "Renamed".into(),
                }],
            };
            fs::write(root.join(&from).join("cur/seen"), b"read").unwrap();
            fs::write(root.join(&from).join("new/unseen"), b"unread").unwrap();
            let (src, dst) = if staged {
                move_parts(&root.join(&from), &root.join(&stage)).unwrap();
                store
                    .db
                    .execute("UPDATE folders SET dir=?1 WHERE id=?2", params![stage.to_string_lossy(), fid])
                    .unwrap();
                (&stage, &to)
            } else {
                (&from, &stage)
            };
            store
                .set_state("a", JOURNAL, Some(&serde_json::to_string(&plan).unwrap()))
                .unwrap();
            fs::create_dir_all(root.join(dst)).unwrap();
            fs::rename(root.join(src).join("cur"), root.join(dst).join("cur")).unwrap();
            drop(store);
            let store = Store::open(&ctx.paths).unwrap();
            assert_eq!(store.folder_named("a", "Renamed").unwrap(), Some(fid));
            assert_eq!(fs::read(store.dir(fid).unwrap().join("cur/seen")).unwrap(), b"read");
            assert_eq!(fs::read(store.dir(fid).unwrap().join("new/unseen")).unwrap(), b"unread");
            assert!(store.state("a", JOURNAL).unwrap().is_none());
        }
    }
}

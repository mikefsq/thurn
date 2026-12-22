//! Owner-only Unix storage. Secure the boundaries immediately. Repair legacy
//! Maildir files once, without opening their contents or blocking the UI.
use super::{local, maintenance, rename, verify};
use crate::{
    Paths,
    platform::{filesystem, permissions},
};
use anyhow::{Context, Result, ensure};
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, openat, statat};
use std::{
    collections::HashMap,
    fs::{self, File},
    io,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Component, Path},
};

const DONE: &str = ".private-mail-v1";

fn owner(meta: &fs::Metadata) -> bool {
    meta.uid() == rustix::process::geteuid().as_raw()
}

// Never grant access that the owner did not already have.
pub(crate) fn restrict(file: &File, meta: &fs::Metadata) -> Result<bool> {
    ensure!(owner(meta), "Thurn storage belongs to another user");
    let mode = meta.mode() & if meta.is_dir() { 0o700 } else { 0o600 };
    if meta.mode() & 0o7777 == mode {
        return Ok(false);
    }
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    Ok(true)
}

pub(crate) fn directory(path: &Path) -> Result<Option<File>> {
    let file = match openat(
        rustix::fs::CWD,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(io::Error::from)
    {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result.with_context(|| format!("Open private directory {}", path.display()))?,
    };
    let meta = file.metadata()?;
    ensure!(meta.is_dir(), "Expected a directory at {}", path.display());
    restrict(&file, &meta).with_context(|| format!("Protect {}", path.display()))?;
    Ok(Some(file))
}

// THURN_HOME can point to a user-selected directory. Only the data
// subdirectory and known files belong to us in that case.
pub fn prepare(paths: &Paths) -> Result<()> {
    permissions::private_dir()
        .recursive(true)
        .create(&paths.data_dir)?;
    protect_index(paths)?;
    let log = paths.log();
    if paths.standard() {
        for parent in [paths.config_file.parent(), log.parent()]
            .into_iter()
            .flatten()
        {
            directory(parent)?;
        }
    }
    for path in [
        paths.mail(),
        paths.invites(),
        paths.tokens(),
        paths.credentials(),
        paths.data_dir.join("outbox"),
        paths.data_dir.join("bogofilter"),
        paths.data_dir.join("maildir-sync"),
        paths.data_dir.join("graph-mail-sync"),
        paths.data_dir.join("jmap-mail-sync"),
    ] {
        directory(&path)?;
    }
    let config = crate::accounts::config_target(&paths.config_file)?;
    let linked = config != paths.config_file;
    for path in [
        config.clone(),
        paths.config_file.with_extension("toml.bak"),
        log.with_file_name("log-key"),
        log.with_extension("log.1"),
        log,
        paths.data_dir.join("gui-state"),
        paths.data_dir.join("tui-state"),
    ] {
        match permissions::open_regular(&path) {
            Ok(file) => {
                let meta = file.metadata()?;
                if meta.nlink() == 0 {
                    continue;
                } // replaced concurrently
                ensure!(meta.nlink() == 1, "Multiple links to {}", path.display());
                if linked && path == config {
                    // Do not chmod an arbitrary external file through a link.
                    ensure!(owner(&meta) && meta.mode() & 0o7177 == 0,
                        "Linked config {} must belong to you and be private (mode 600 or 400)", path.display());
                } else {
                    restrict(&file, &meta)?;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("Protect {}", path.display())),
        }
    }
    Ok(())
}

pub(super) fn protect_index(paths: &Paths) -> Result<()> {
    directory(&paths.data_dir)?.context("Missing Thurn data directory")?;
    // Keep the parent private first. Opening and closing a second descriptor
    // for an active SQLite file can release this process's POSIX record locks.
    for name in [
        "thurn.db",
        "thurn.db-wal",
        "thurn.db-shm",
        "thurn.db-journal",
    ] {
        let path = paths.data_dir.join(name);
        let result = (|| -> io::Result<()> {
            let m = path.symlink_metadata()?;
            // Linux stat can see nlink 0 while SQLite deletes the WAL on its last close.
            // The file is gone, same as NotFound.
            if m.nlink() == 0 {
                log::warn!("{name} was deleted during the privacy check; skipped");
                return Ok(());
            }
            // Name the failed check and its values, so a failure shows its cause.
            let problem = if !m.is_file() {
                Some("not a regular file".to_string())
            } else if !owner(&m) {
                Some(format!("owner uid {}, expected {}", m.uid(), rustix::process::geteuid().as_raw()))
            } else if m.nlink() != 1 {
                Some(format!("{} links, expected 1", m.nlink()))
            } else {
                None
            };
            if let Some(problem) = problem {
                return Err(io::Error::other(format!(
                    "Expected an unshared database file owned by this user: {problem}"
                )));
            }
            if m.mode() & 0o177 != 0 {
                fs::set_permissions(&path, fs::Permissions::from_mode(m.mode() & 0o600))?;
            }
            Ok(())
        })();
        if let Err(e) = result
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(e).with_context(|| format!("Protect {name}"));
        }
    }
    Ok(())
}

pub(super) fn protect_account(path: &Path) -> Result<()> {
    directory(path)?;
    Ok(())
}

fn child(dir: &File, name: &std::ffi::OsStr) -> Result<Option<File>> {
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW;
    let file = match openat(dir, name, flags, Mode::empty()) {
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        fd => File::from(fd?),
    };
    restrict(&file, &file.metadata()?)?;
    Ok(Some(file))
}

#[derive(Default)]
struct Repair {
    changed: usize,
    // Messages may be deduplicated across accounts. Only chmod if ALL names
    // of this inode have been seen inside distinct managed message directories.
    links: HashMap<(u64, u64), u64>,
}

impl Repair {
    fn files(&mut self, dir: &File) -> Result<()> {
        for entry in Dir::read_from(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            // Never open a device, FIFO, socket or symlink found in a Maildir.
            let stat = match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
                Err(rustix::io::Errno::NOENT) => continue,
                result => result?,
            };
            if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
                || stat.st_mode & 0o177 == 0
            {
                continue;
            }
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
            let file = match openat(dir, name, flags, Mode::empty()) {
                Err(rustix::io::Errno::NOENT | rustix::io::Errno::LOOP) => continue,
                fd => File::from(fd?),
            };
            let meta = file.metadata()?;
            if !meta.is_file() || !owner(&meta) || meta.mode() & 0o177 == 0 {
                continue;
            }
            if meta.nlink() > 1 {
                let id = (meta.dev(), meta.ino());
                let seen = self.links.entry(id).or_default();
                *seen += 1;
                if *seen != meta.nlink() {
                    continue;
                }
                self.links.remove(&id);
            }
            self.changed += usize::from(restrict(&file, &meta)?);
        }
        Ok(())
    }
}

/// Recheck the database and the managed folders known to its index. Never walk
/// a user-selected parent, detached cache, or local archive.
pub fn repair(paths: &Paths) -> Result<usize> {
    prepare(paths)?;
    let guard = verify::profile_lock(paths)?;
    guard
        .try_lock_shared()
        .context("Archive conversion or removal in progress")?;
    let mut repair = Repair::default();
    let mut seen = std::collections::HashSet::new();
    let folders = {
        let _location = rename::location_lock(paths, false)?;
        let store = maintenance::open(paths, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let (accounts, archives) = paths.mail_locations()?;
        let mut folders = Vec::new();
        let mut query = store
            .db
            .prepare("SELECT DISTINCT dir FROM folders WHERE account=?1 AND selectable=1")?;
        for (key, path) in accounts {
            let parent = store
                .state(&key, "mail_root")?
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| paths.mail());
            ensure!(
                path.parent() == Some(parent.as_path()),
                "Finish moving mail before repairing permissions"
            );
            local::protect_archives(&path, &archives)?;
            let leaf = path.file_name().context("Missing account directory name")?;
            for relative in query.query_map([&key], |row| row.get::<_, String>(0))? {
                let relative = relative?;
                let suffix = Path::new(&relative)
                    .strip_prefix(leaf)
                    .context("Unexpected account directory in index")?;
                ensure!(
                    suffix
                        .components()
                        .all(|c| matches!(c, Component::Normal(_))),
                    "Invalid folder in index"
                );
                folders.push((path.clone(), suffix.to_owned()));
            }
        }
        folders
    };
    'folder: for (path, suffix) in folders {
        let Some(mut dir) = directory(&path)? else {
            continue;
        };
        for name in suffix.iter() {
            let Some(next) = child(&dir, name)? else {
                continue 'folder;
            };
            dir = next;
        }
        for part in ["cur", "new", "tmp"] {
            if let Some(messages) = child(&dir, part.as_ref())? {
                let meta = messages.metadata()?;
                if seen.insert((meta.dev(), meta.ino())) {
                    repair.files(&messages)?;
                }
            }
        }
    }
    if let Some(dir) = directory(&paths.invites())? {
        repair.files(&dir)?;
    }
    filesystem::replace_private(&paths.data_dir.join(DONE), b"1")?;
    Ok(repair.changed)
}

pub fn upgrade_in_background(paths: &Paths) {
    if paths.data_dir.join(DONE).is_file() {
        return;
    }
    let paths = paths.clone();
    std::thread::spawn(move || {
        if let Err(e) = repair(&paths) {
            log::warn!("Mail permission upgrade incomplete, will retry next launch: {e:#}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{maildir, store::Store};
    use std::os::unix::fs::symlink;

    fn mode(path: &Path) -> u32 {
        path.metadata().unwrap().mode() & 0o777
    }

    fn public(path: &Path) -> io::Result<()> {
        fs::set_permissions(
            path,
            fs::Permissions::from_mode(if path.is_dir() { 0o755 } else { 0o644 }),
        )
    }

    fn profile(dir: &Path) -> Paths {
        Paths {
            config_file: dir.join("config.toml"),
            data_dir: dir.join("data"),
        }
    }

    #[test]
    fn private_index_and_sidecars_on_creation_and_upgrade() -> Result<()> {
        let home = tempfile::tempdir()?;
        let paths = profile(home.path());
        let store = Store::open(&paths)?;
        let files = [
            paths.db(),
            paths.db().with_extension("db-wal"),
            paths.db().with_extension("db-shm"),
        ];
        for path in &files {
            assert_eq!(mode(path), 0o600);
            public(path)?;
        }
        public(&paths.data_dir)?;
        let _other = Store::open(&paths)?;
        assert_eq!(mode(&paths.data_dir), 0o700);
        for path in &files {
            assert_eq!(mode(path), 0o600);
        }
        store.upsert_folder("work", "INBOX", None, None, true)?;
        Ok(())
    }

    #[test]
    fn repair_managed_mail_only_and_keep_archive_links_unchanged() -> Result<()> {
        let home = tempfile::tempdir()?;
        let paths = profile(home.path());
        let parent = home.path().join("shared");
        let archive = parent.join("archive");
        maildir::create(&archive)?;
        let external = archive.join("cur/original");
        fs::write(&external, "external")?;
        fs::write(
            &paths.config_file,
            format!(
                r#"
[[account]]
name="work"
mail_dir='{}'
[[local]]
name="local"
path='{}'
"#,
                parent.display(),
                archive.display()
            ),
        )?;
        let store = Store::open(&paths)?;
        let id = store.upsert_folder("work", "clients/a", Some("/"), None, true)?;
        let dir = store.dir(id)?;
        let msg = dir.join("new/message");
        fs::write(&msg, "mail")?;
        fs::hard_link(&msg, dir.join("cur/other"))?;
        fs::hard_link(&external, dir.join("cur/shared"))?;
        symlink(&external, dir.join("cur/link"))?;
        let invite = paths.invites().join("message.ics");
        fs::create_dir_all(paths.invites())?;
        fs::write(&invite, "event")?;
        for p in [
            &parent,
            &archive,
            &external,
            &msg,
            &dir,
            &dir.join("new"),
            &invite,
            &paths.config_file,
        ] {
            public(p)?;
        }
        let mtime = msg.metadata()?.modified()?;
        assert_eq!(repair(&paths)?, 2);
        assert_eq!(repair(&paths)?, 0);
        for p in [&msg, &invite, &paths.config_file] {
            assert_eq!(mode(p), 0o600);
        }
        for p in [
            dir.clone(),
            dir.join("new"),
            parent.join("work"),
            parent.join("work/clients"),
            paths.invites(),
        ] {
            assert_eq!(mode(&p), 0o700);
        }
        assert_eq!(msg.metadata()?.modified()?, mtime);
        assert_eq!(fs::read(&msg)?, b"mail");
        assert_eq!(mode(&parent), 0o755);
        assert_eq!(mode(&archive), 0o755);
        assert_eq!(mode(&external), 0o644);
        let copied = maildir::deliver(
            &dir,
            &maildir::Entry::parse("cur", "copy"),
            b"external",
            Some(&external),
        )?;
        assert_eq!(mode(&copied), 0o600);
        assert_ne!(copied.metadata()?.ino(), external.metadata()?.ino());
        Ok(())
    }

    #[test]
    fn linked_config_is_checked_without_changing_external_permissions() -> Result<()> {
        let home = tempfile::tempdir()?;
        let paths = profile(home.path());
        let external = home.path().join("external");
        fs::write(&external, "# settings")?;
        public(&external)?;
        symlink("external", &paths.config_file)?;
        assert!(prepare(&paths).is_err());
        assert_eq!(mode(&external), 0o644);
        fs::set_permissions(&external, fs::Permissions::from_mode(0o600))?;
        prepare(&paths)?;
        assert!(paths.config_file.is_symlink());
        fs::hard_link(&external, home.path().join("second"))?;
        assert!(prepare(&paths).is_err());
        Ok(())
    }

    #[test]
    fn never_follow_index_or_folder_links() -> Result<()> {
        let home = tempfile::tempdir()?;
        let paths = profile(home.path());
        let external = home.path().join("external");
        fs::create_dir(&external)?;
        public(&external)?;
        fs::write(&paths.config_file, "[[account]]\nname='work'\n")?;
        fs::create_dir(&paths.data_dir)?;
        symlink(&external, paths.db())?;
        assert!(Store::open(&paths).is_err());
        fs::remove_file(paths.db())?;
        let store = Store::open(&paths)?;
        let id = store.upsert_folder("work", "INBOX", None, None, true)?;
        let new = store.dir(id)?.join("new");
        fs::remove_dir(&new)?;
        symlink(&external, new)?;
        assert!(repair(&paths).is_err());
        assert!(!paths.data_dir.join(DONE).exists());
        assert_eq!(mode(&external), 0o755);
        Ok(())
    }
}

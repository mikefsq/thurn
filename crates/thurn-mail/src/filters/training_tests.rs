use crate::{Paths, store::{*, test_util::*}};
use anyhow::Result;
use std::path::PathBuf;

#[cfg(unix)]
#[test]
#[ignore = "subprocess for spam training tests"]
fn train_in_child() -> Result<()> {
    let dir = PathBuf::from(std::env::var_os("THURN_TRAIN_TEST").unwrap());
    let s = Store::open(&Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() })?;
    assert!(!crate::filters::Filters::stub(&dir).mark_spam_verdict(&s, 1, true)?);
    Ok(())
}

#[cfg(unix)]
fn training_processes(crash: bool) -> Result<()> {
    let (mut s, dir) = temp_store(if crash { "trainer-crash" } else { "trainers" });
    let f = s.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
    add(&mut s, f, 1, &msg(1, "train"), SEEN);
    drop(s);
    let exe = dir.join("stub");
    crate::write_script(&exe, r#"#!/bin/sh
echo "$3" >> "$0.calls"
sleep 0.3
"#)?;
    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    cmd.args(["--ignored", "--exact", "filters::training_tests::train_in_child"]).env("THURN_TRAIN_TEST", &dir);
    if crash {
        assert_eq!(cmd.env("THURN_TEST_CRASH_AT","spam-trained").status()?.code(), Some(86));
    } else {
        let mut first = cmd.spawn()?;
        let mut second = cmd.spawn()?;
        assert!(first.wait()?.success());
        assert!(second.wait()?.success());
    }
    let s = Store::open(&Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() })?;
    assert_eq!(s.filtered(1)?.unwrap().0.as_deref(), Some("S"));
    assert!(s.to_train(0, 10)?.is_empty());
    assert_eq!(std::fs::read_to_string(dir.join("stub.calls"))?, "-s\n");
    let claims = s.test_db().execute("UPDATE spam_training SET claimed=unixepoch()-3601 WHERE owner IS NOT NULL", [])?;
    assert_eq!(claims, usize::from(crash));
    if crash {
        assert_eq!(s.to_train(0, 10)?, [(1, true, None)]);
        assert!(!crate::filters::Filters::stub(&dir).train_message(&s, 1, true)?);
        assert_eq!(std::fs::read_to_string(dir.join("stub.calls"))?, "-s\n-s\n");
        assert!(s.to_train(0, 10)?.is_empty());
    }
    drop(s);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn two_processes_one_message() -> Result<()> { training_processes(false) }

#[cfg(unix)]
#[test]
fn failure_after_training_before_ack() -> Result<()> { training_processes(true) }

#[cfg(unix)]
#[test]
fn training_releases_writer() -> Result<()> {
    let (mut s, dir) = temp_store("training-lock");
    let f = s.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
    add(&mut s, f, 1, &msg(1, "train"), SEEN);
    let id = s.ids_for_uids(f, &[1])?[0];
    let exe = dir.join("stub");
    crate::write_script(&exe, r#"#!/bin/sh
cd "$(dirname "$0")"
echo "$@" >> calls
sleep 0.35
"#)?;
    let other = Store::open(&Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() })?;
    let log = dir.join("calls");
    let filters = crate::filters::Filters::stub(&dir);
    let worker = std::thread::spawn(move || -> Result<()> {
        other.test_db().busy_timeout(std::time::Duration::ZERO)?;
        for _ in 0..200 {
            if log.exists() {
                other.test_db().execute_batch("BEGIN IMMEDIATE; COMMIT")?;
                filters.mark_spam_verdict(&other, id, true)?;
                return other.record_spam_verdict(id, false);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        anyhow::bail!("trainer never started")
    });
    let start = std::time::Instant::now();
    crate::filters::Filters::stub(&dir).mark_spam_verdict(&s, id, true)?;
    eprintln!("mark_spam_verdict took {:?}",start.elapsed());
    worker.join().unwrap()?;
    assert_eq!(std::fs::read_to_string(dir.join("calls"))?.lines().count(), 1);
    assert_eq!(s.to_train(0, 10)?, [(id, false, Some(true))]);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn training_failure_retains_verdict_and_backs_off() -> Result<()> {
    let (mut s, dir) = temp_store("training-failure");
    let f = s.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
    add(&mut s, f, 1, &msg(1, "spam"), SEEN);
    let id = s.ids_for_uids(f, &[1])?[0];
    let filters = crate::filters::Filters::stub(&dir);
    assert!(filters.mark_spam_verdict(&s, id, true)?);
    assert_eq!(s.filtered(id)?.unwrap().0.as_deref(), Some("S"));
    assert!(s.to_train(0, 10)?.is_empty());
    s.test_db().execute("UPDATE spam_training SET retry_at=0,claimed=unixepoch()-3601", [])?;
    assert_eq!(s.to_train(0, 10)?, [(id,true,None)]);
    crate::write_script(&dir.join("stub"), "#!/bin/sh\nexit 0\n")?;
    assert!(!filters.train_message(&s, id, true)?);
    s.record_spam_verdict(id,false)?;
    assert_eq!(s.to_train(0,10)?, [(id,false,Some(true))]);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn correcting_spam_clears_the_verdict_and_preserves_virus_findings() {
    let (mut s, dir) = temp_store("not-spam");
    let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
    let cfg = crate::config::Config::load_for_setup(&paths.config_file).unwrap();
    let filters = crate::filters::Filters::detect(&cfg, &paths);
    let folder = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
    add(&mut s, folder, 1, &msg(1, "correct me"), SEEN);
    let id = s.ids_for_uids(folder, &[1]).unwrap()[0];
    s.save_filtered(id, Some(("S", 1.0)), Some("fixture")).unwrap();
    filters.mark_spam_verdict(&s, id, false).unwrap();
    filters.mark_spam_verdict(&s, id, false).unwrap();
    assert_eq!(s.filtered(id).unwrap(), Some((Some("H".into()), None, Some("fixture".into()))));
    assert!(s.search("is:spam", None, 10).unwrap().is_empty());
    filters.mark_spam_verdict(&s, id, true).unwrap();
    let junk = s.upsert_folder("a", "Spam", Some("/"), Some("junk"), true).unwrap();
    add(&mut s, junk, 2, &msg(1, "correct me"), SEEN);
    let copy = s.ids_for_uids(junk, &[2]).unwrap()[0];
    s.save_filtered(copy, Some(("H", 0.0)), None).unwrap();
    assert_eq!(s.filtered(copy).unwrap().unwrap().0.as_deref(), Some("S"));
    let pending = s.to_train(i64::MAX, 10).unwrap();
    if filters.can_train() {
        assert!(pending.is_empty());
    } else {
        assert!(pending.iter().any(|&(msg, spam, _)| msg == copy && spam));
    }
    filters.mark_spam_verdict(&s, copy, false).unwrap();
    s.save_filtered(id, Some(("S", 1.0)), None).unwrap();
    assert!(s.search("is:spam", None, 10).unwrap().is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

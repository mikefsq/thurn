//! Opt-in, isolated memory and latency observations, never timing gates.
use super::*;
use std::time::Instant;

fn paths() -> Result<Paths> {
    let root = std::path::PathBuf::from(std::env::var("THURN_MEMORY_FIXTURE")?);
    anyhow::ensure!(root.is_absolute());
    Ok(Paths {
        config_file: root.join("config.toml"),
        data_dir: root.join("data"),
    })
}

#[test]
#[ignore = "seeds an isolated 350,000-message memory fixture"]
fn fixture() -> Result<()> {
    let paths = paths()?;
    let root = paths.config_file.parent().unwrap();
    std::fs::create_dir_all(root)?;
    anyhow::ensure!(root.read_dir()?.next().is_none(), "fixture must be empty");
    std::fs::write(&paths.config_file, "")?;
    let store = Store::open(&paths)?;
    let inbox = store.upsert_folder("fixture", "Inbox", None, Some("inbox"), true)?;
    let sent = store.upsert_folder("fixture", "Sent", None, Some("sent"), true)?;
    for (folder, count) in [(inbox, 300_000u32), (sent, 50_000u32)] {
        for start in (1..=count).step_by(5000) {
            let headers: Vec<_> = (start..=(start + 4999).min(count)).map(|uid| {
                let i = uid % 25_000;
                let email = if i % 10 == 0 { format!("Person{i:05}@Example.org") } else { format!("person{i:05}@example.org") };
                let raw = format!("From: Contact {i:05} <{email}>\r\nTo: Recipient {i:05} <recipient{i:05}@example.org>\r\n\r\n");
                let mut h = crate::store::parse_header(uid, raw.as_bytes(), Some(1700000000 + uid as i64), 700, 0);
                h.subject = format!("Report {uid}");
                h
            }).collect();
            store.insert_headers(folder, &headers)?;
        }
    }
    std::fs::write(root.join("memory-fixture"), "synthetic-v1")?;
    Ok(())
}

fn live_bytes() -> usize {
    // GNU allocator statistics: called only by this explicitly selected test.
    let m = unsafe { libc::mallinfo2() };
    m.uordblks + m.hblkhd
}

fn status(db: &rusqlite::Connection, op: i32) -> i32 {
    let (mut current, mut high) = (0, 0);
    // Handle stays owned by this connection; no concurrent access.
    let rc =
        unsafe { rusqlite::ffi::sqlite3_db_status(db.handle(), op, &mut current, &mut high, 0) };
    assert_eq!(rc, rusqlite::ffi::SQLITE_OK);
    current
}

#[test]
#[ignore = "measures synthetic history memory and resumed SQLite queries"]
fn retained_history_and_sqlite() -> Result<()> {
    let paths = paths()?;
    anyhow::ensure!(
        std::fs::read_to_string(paths.config_file.with_file_name("memory-fixture"))?
            == "synthetic-v1"
    );
    let store = Store::open(&paths)?;
    store.memory_test_connection().release_memory()?;
    let before = live_bytes();
    let start = Instant::now();
    let book = Book::default();
    book.refresh(&store, &paths)?;
    let refresh_ms = start.elapsed().as_secs_f64() * 1000.;
    store.memory_test_connection().release_memory()?;
    let retained = live_bytes().saturating_sub(before);
    let count: i64 = store.memory_test_connection().query_row(
        "SELECT count(*) FROM contact_people",
        [],
        |r| r.get(0),
    )?;
    let start = Instant::now();
    for _ in 0..100 {
        std::hint::black_box(book.query("recipient001", 8)?);
    }
    let complete_ms = start.elapsed().as_secs_f64() * 10.;
    let start = Instant::now();
    for _ in 0..1000 {
        std::hint::black_box(store.sender_history(
            Some("Recipient 00100"),
            "recipient00100@example.org",
            None,
        )?);
    }
    let check_us = start.elapsed().as_secs_f64() * 1000.;
    eprintln!(
        "history contacts={count} retained_bytes={retained} initial_ms={refresh_ms:.3} completion_ms={complete_ms:.3} sender_check_us={check_us:.1}"
    );
    for (label, query) in [("broad_prefix", "example"), ("old_recipient", "recipient24999")] {
        let start = Instant::now();
        for _ in 0..100 { std::hint::black_box(book.query(query, 8)?); }
        eprintln!("{label} ms={:.3}",start.elapsed().as_secs_f64()*10.);
    }
    let start=Instant::now();
    for _ in 0..20 { std::hint::black_box(store.collected_contacts("",1001)?); }
    eprintln!("collected_page ms={:.3}",start.elapsed().as_secs_f64()*50.);
    let start=Instant::now();
    for _ in 0..100 { book.refresh(&store,&paths)?; }
    eprintln!("unchanged_refresh ms={:.3}",start.elapsed().as_secs_f64()*10.);
    // Several persistent sync connections, using real index queries. Keep the
    // prepared statements and cache limits identical across release/warm cases.
    let connections: Vec<_> = (0..6).map(|_| Store::open(&paths)).collect::<Result<_>>()?;
    let query = |s: &Store| -> Result<u64> {
        let mut q = s
            .memory_test_connection()
            .prepare_cached("SELECT uid FROM messages WHERE folder_id=1 ORDER BY uid")?;
        let mut rows = q.query([])?;
        let mut sum = 0;
        while let Some(r) = rows.next()? {
            sum += r.get::<_, i64>(0)? as u64;
        }
        Ok(sum)
    };
    let expected = 300_000u64 * 300_001 / 2;
    for s in &connections {
        assert_eq!(query(s)?, expected);
    }
    let cache = || {
        connections
            .iter()
            .map(|s| {
                status(
                    &s.memory_test_connection(),
                    rusqlite::ffi::SQLITE_DBSTATUS_CACHE_USED,
                ) as u64
            })
            .sum::<u64>()
    };
    let stmts = || {
        connections
            .iter()
            .map(|s| {
                status(
                    &s.memory_test_connection(),
                    rusqlite::ffi::SQLITE_DBSTATUS_STMT_USED,
                ) as u64
            })
            .sum::<u64>()
    };
    let warm = cache();
    let prepared = stmts();
    for s in &connections {
        s.memory_test_connection().release_memory()?;
    }
    let released = cache();
    assert_eq!(
        prepared,
        stmts(),
        "prepared statements survive cache release"
    );
    let mut samples = [Vec::new(), Vec::new()];
    for pass in 0..12 {
        // Alternate order to avoid giving either case a systematic advantage.
        for trim in if pass % 2 == 0 {
            [false, true]
        } else {
            [true, false]
        } {
            for s in &connections {
                assert_eq!(query(s)?, expected);
                if trim {
                    s.memory_test_connection().release_memory()?;
                }
                let start = Instant::now();
                assert_eq!(query(s)?, expected);
                samples[trim as usize].push(start.elapsed().as_secs_f64() * 1000.);
            }
        }
    }
    for (kind, times) in samples.iter_mut().enumerate() {
        times.sort_by(f64::total_cmp);
        eprintln!(
            "sqlite released={} samples={} median_ms={:.3} p95_ms={:.3}",
            kind == 1,
            times.len(),
            times[times.len() / 2],
            times[(times.len() * 95 / 100).min(times.len() - 1)]
        );
    }
    eprintln!(
        "sqlite connections=6 warm_cache_bytes={warm} released_cache_bytes={released} prepared_bytes={prepared}"
    );
    Ok(())
}

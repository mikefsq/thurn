use crate::terminal::{print, println};
use anyhow::Result;
use std::io::{self, Write};
use thurn_core::{
    store::maintenance::{self, Report},
};

fn mib(bytes: i64) -> f64 {
    bytes as f64 / 1_048_576.0
}

fn show(report: &Report) {
    println!(
        "Database size {:.2} MiB, reusable space {:.2} MiB",
        mib(report.space.bytes),
        mib(report.space.reusable)
    );
    let auth = &report.credentials;
    if auth.keyring_unavailable {
        println!("The keyring could not be checked. Unlock it and retry.");
    }
    if auth.files_unavailable {
        println!("Some token files could not be checked. Check permissions and retry.");
    }
    println!("Orphaned saved sign-ins: {}", auth.len());
    for name in &auth.shared {
        println!("  {} kept because ownership is shared or uncertain", thurn_core::terminal_text(name, false));
    }
    for name in auth.files() {
        println!("  Token file {name}");
    }
    for (kind, name) in auth.items() {
        println!("  Keyring {kind} — {name}");
    }
    if report.orphans.is_empty() {
        println!("No orphaned accounts eligible for cleanup.");
        return;
    }
    println!(
        "Orphaned accounts eligible for cleanup: {} ({} indexed messages)",
        report.orphans.len(),
        report.orphans.iter().map(|a| a.messages).sum::<i64>()
    );
    for a in &report.orphans {
        println!(
            "  {} — folders {}, messages {}, pending uploads {}, outbox entries {}",
            a.account, a.folders, a.messages, a.pending, a.outbox
        );
        println!(
            "    address books {}, cards {}, calendars {}, events and tasks {}",
            a.books, a.cards, a.calendars, a.events
        );
    }
}

pub fn run(profile: crate::Profile, args: &[String]) -> Result<()> {
    let [command] = args else {
        return Err(crate::usage("db"))
    };
    match command.as_str() {
        "check" => {
            let paths = &profile.open()?;
            println!("Checking {}", paths.db().display());
            let report = maintenance::check(paths)?;
            println!("SQLite integrity and foreign key checks passed.");
            show(&report);
        }
        "clean" => {
            let paths = &profile.open()?;
            println!("Database: {}", paths.db().display());
            let (removed, credentials) = maintenance::clean(paths, |report| {
                show(report);
                if report.orphans.is_empty() && report.credentials.is_empty() {
                    return Ok(false);
                }
                if !report.orphans.is_empty() {
                    println!(
                        "This permanently deletes all SQLite records for the listed accounts, including cached contacts, calendars and sync history."
                    );
                }
                if !report.credentials.is_empty() {
                    println!("This deletes the listed token files and keyring entries.");
                }
                println!("Maildir files and server data stay untouched.");
                print!("Type yes to confirm deletion: ");
                io::stdout().flush()?;
                let mut line = String::new();
                io::stdin().read_line(&mut line)?;
                Ok(line.trim().eq_ignore_ascii_case("yes"))
            })?;
            if credentials > 0 {
                println!("Deleted saved sign-ins: {credentials}");
            } else if removed == 0 {
                println!("No records deleted.");
            }
            if removed > 0 {
                println!(
                    "Removed SQLite records for {removed} orphaned {}.",
                    if removed == 1 { "account" } else { "accounts" }
                );
                println!("Run thurn-cli db vacuum to return unused space to disk.");
            }
        }
        "permissions" => {
            #[cfg(unix)]
            {
                let paths = &profile.open()?;
                let count = thurn_core::store::privacy::repair(paths)?;
                println!("Protected private storage. Updated {count} message and invitation files.");
            }
            #[cfg(windows)]
            anyhow::bail!("Windows uses access control lists for Thurn storage.");
        }
        "vacuum" => {
            let paths = &profile.open()?;
            println!("Compacting {}", paths.db().display());
            let (before, after) = maintenance::vacuum(paths)?;
            println!(
                "Database size before {:.2} MiB, after {:.2} MiB",
                mib(before.bytes),
                mib(after.bytes)
            );
        }
        _ => return Err(crate::usage("db")),
    }
    Ok(())
}

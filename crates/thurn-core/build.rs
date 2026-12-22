//! Record Git and build metadata for About and --version. Source archives can set THURN_GIT_HASH,
//! THURN_GIT_TAG, THURN_GIT_BRANCH and THURN_BUILD_DATE.

use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).env("TZ", "UTC").current_dir(env!("CARGO_MANIFEST_DIR")).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|s| !s.is_empty())
}

fn main() {
    let given = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let hash = given("THURN_GIT_HASH").or_else(|| git(&["rev-parse", "--short=12", "HEAD"])).unwrap_or_else(|| "unknown".into());
    let tag = given("THURN_GIT_TAG").or_else(|| git(&["describe", "--tags", "--abbrev=0"])).unwrap_or_else(|| "none".into());
    let branch = given("THURN_GIT_BRANCH").or_else(|| git(&["rev-parse", "--abbrev-ref", "HEAD"])).unwrap_or_else(|| "unknown".into());
    // Commit time, like packaging/version.sh. Build time or dirty check need .git/index watch,
    // and that recompile thurn-core plus every binary on each edit.
    let date = given("THURN_BUILD_DATE")
        .or_else(|| git(&["log", "-1", "--date=format-local:%Y-%m-%d %H:%M UTC", "--format=%cd"]));
    println!("cargo:rustc-env=THURN_GIT_HASH={hash}");
    println!("cargo:rustc-env=THURN_GIT_TAG={tag}");
    println!("cargo:rustc-env=THURN_GIT_BRANCH={branch}");
    println!("cargo:rustc-env=THURN_BUILD_DATE={}", date.unwrap_or_else(|| "unknown".into()));
    // Refresh version information when Git refs or build overrides change.
    // Watch only existing paths: Cargo reruns this script on every build for a
    // missing path (shallow CI checkouts have no packed-refs), and that
    // recompiles thurn-core and every dependent crate each time.
    if let Some(dir) = git(&["rev-parse", "--absolute-git-dir"]) {
        let mut watch = vec!["HEAD".to_string(), "refs/tags".into(), "packed-refs".into()];
        watch.extend(git(&["symbolic-ref", "-q", "HEAD"]));
        for f in watch {
            let path = std::path::Path::new(&dir).join(f);
            if path.exists() {
                println!("cargo:rerun-if-changed={}", path.display());
            }
        }
    }
    for k in ["THURN_GIT_HASH", "THURN_GIT_TAG", "THURN_GIT_BRANCH", "THURN_BUILD_DATE"] {
        println!("cargo:rerun-if-env-changed={k}");
    }
}

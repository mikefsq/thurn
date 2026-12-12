//! Record Git and build metadata for About and --version. Source archives can set THURN_GIT_HASH,
//! THURN_GIT_TAG, THURN_GIT_BRANCH and THURN_BUILD_DATE.

use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).current_dir(env!("CARGO_MANIFEST_DIR")).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|s| !s.is_empty())
}

fn main() {
    let given = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let hash = given("THURN_GIT_HASH").or_else(|| git(&["rev-parse", "--short=12", "HEAD"])).unwrap_or_else(|| "unknown".into());
    let dirty = given("THURN_GIT_HASH").is_none() && git(&["status", "--porcelain", "--untracked-files=no"]).is_some();
    let tag = given("THURN_GIT_TAG").or_else(|| git(&["describe", "--tags", "--abbrev=0"])).unwrap_or_else(|| "none".into());
    let branch = given("THURN_GIT_BRANCH").or_else(|| git(&["rev-parse", "--abbrev-ref", "HEAD"])).unwrap_or_else(|| "unknown".into());
    let date = given("THURN_BUILD_DATE").or_else(|| {
        let out = Command::new("date").args(["-u", "+%Y-%m-%d %H:%M UTC"]).output().ok()?;
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    });
    println!("cargo:rustc-env=THURN_GIT_HASH={hash}{}", if dirty { "+changes" } else { "" });
    println!("cargo:rustc-env=THURN_GIT_TAG={tag}");
    println!("cargo:rustc-env=THURN_GIT_BRANCH={branch}");
    println!("cargo:rustc-env=THURN_BUILD_DATE={}", date.unwrap_or_else(|| "unknown".into()));
    // Refresh version information when Git refs or build overrides change.
    if let Some(dir) = git(&["rev-parse", "--absolute-git-dir"]) {
        for f in ["HEAD", "index", "refs/tags", "packed-refs"] {
            println!("cargo:rerun-if-changed={dir}/{f}");
        }
        if let Some(r) = git(&["symbolic-ref", "-q", "HEAD"]) {
            println!("cargo:rerun-if-changed={dir}/{r}");
        }
    }
    for k in ["THURN_GIT_HASH", "THURN_GIT_TAG", "THURN_GIT_BRANCH", "THURN_BUILD_DATE"] {
        println!("cargo:rerun-if-env-changed={k}");
    }
}

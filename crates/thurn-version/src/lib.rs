//! Build metadata: version, Git revision, nearest tag, branch, and build date.
//! Revision has +changes only when packaging pass THURN_GIT_HASH with it.

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const HASH: &str = env!("THURN_GIT_HASH");
pub const TAG: &str = env!("THURN_GIT_TAG");
pub const BRANCH: &str = env!("THURN_GIT_BRANCH");
pub const DATE: &str = env!("THURN_BUILD_DATE");

pub fn version(program: &str) -> String {
    format!("{program} {VERSION}\n  commit  {HASH}\n  tag     {TAG}\n  branch  {BRANCH}\n  built   {DATE}")
}

pub fn describe() -> String {
    format!("{VERSION} ({HASH}, tag {TAG}, branch {BRANCH}, built {DATE})")
}

//! Start an isolated worker with a replaceable document and reusable fonts. Do not inherit credentials, proxy
//! settings or the mail profile. Apply OS limits before reading any input.
use std::{path::Path, process::Command};

#[cfg(not(any(windows, target_os = "macos")))]
pub(super) fn command(binary: &Path) -> Command {
    let mut cmd = Command::new("/usr/bin/bwrap");
    cmd.env_clear().args([
        "--unshare-all",
        "--die-with-parent",
        "--new-session",
        "--cap-drop",
        "ALL",
        "--ro-bind",
        "/usr",
        "/usr",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--tmpfs",
        "/tmp",
        "--chdir",
        "/tmp",
        "--setenv",
        "HOME",
        "/tmp",
        "--setenv",
        "LANG",
        "C.UTF-8",
    ]);
    for path in ["/lib", "/lib64", "/etc/fonts", "/etc/ld.so.cache", "/var/cache/fontconfig"] {
        cmd.args(["--ro-bind-try", path, path]);
    }
    cmd.arg("--ro-bind").arg(binary).args(["/renderer", "/renderer"]);
    cmd
}

#[cfg(not(any(windows, target_os = "macos")))]
pub(super) fn restrict() -> std::io::Result<()> {
    let limit = libc::rlimit { rlim_cur: 1536 << 20, rlim_max: 1536 << 20 };
    // SAFETY: a valid initialized rlimit, affecting only this helper.
    if unsafe { libc::setrlimit(libc::RLIMIT_AS, &limit) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub(super) fn command(binary: &Path) -> Command {
    let mut cmd = Command::new(binary);
    cmd.env_clear().current_dir("/");
    cmd
}

#[cfg(target_os = "macos")]
pub(super) fn restrict() -> std::io::Result<()> {
    // Apply after dyld has loaded the app's bundled libraries. Only system
    // fonts and resources are needed. No network, writes or new processes.
    #[link(name = "sandbox")]
    unsafe extern "C" {
        fn sandbox_init(profile: *const libc::c_char, flags: u64, error: *mut *mut libc::c_char) -> libc::c_int;
    }
    let profile = cr#"(version 1)
        (deny default)
        (allow sysctl-read)
        (allow file-read-metadata)
        (allow file-read* file-map-executable
            (subpath "/System") (subpath "/usr/lib") (subpath "/Library/Fonts")
            (subpath "/private/var/db/timezone") (literal "/dev/urandom"))
        (allow mach-lookup (global-name "com.apple.FontObjectsServer")
            (global-name "com.apple.FontRegistry") (global-name "com.apple.fonts"))"#;
    // SAFETY: a static NUL-terminated profile, no diagnostic buffer requested.
    if unsafe { sandbox_init(profile.as_ptr(), 0, std::ptr::null_mut()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
pub(super) fn command(binary: &Path) -> Command {
    use std::os::windows::process::CommandExt;
    let mut cmd = Command::new(binary);
    cmd.env_clear().creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    // Support DLLs next to the installed executable and native MSYS2 builds.
    for name in ["SystemRoot", "PATH", "WINDIR"] {
        if let Some(value) = std::env::var_os(name) {
            cmd.env(name, value);
        }
    }
    if let Some(dir) = binary.parent() {
        cmd.current_dir(dir);
    }
    cmd
}

#[cfg(windows)]
pub(super) fn restrict() -> std::io::Result<()> {
    use std::{
        mem::size_of_val,
        ptr::{null, null_mut},
    };
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        Security::*,
        System::{JobObjects::*, SystemServices::SE_GROUP_INTEGRITY, Threading::*},
    };
    // A nested job limits committed memory and prevents child processes.
    // Low integrity prevents writes back to normal user files. Network and
    // file URL loading are excluded by the same in-memory provider as on Unix.
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_ACTIVE_PROCESS | JOB_OBJECT_LIMIT_PROCESS_MEMORY;
    limits.BasicLimitInformation.ActiveProcessLimit = 1;
    limits.ProcessMemoryLimit = 1536 << 20;
    // SAFETY: The structures live through each call, the SID buffer is DWORD
    // aligned and sized for any SID, and only owned handles are closed.
    unsafe {
        let job = CreateJobObjectW(null(), null());
        if job.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let process = GetCurrentProcess();
        let assigned = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        ) != 0
            && AssignProcessToJobObject(job, process) != 0;
        // The job stays in effect until its last process exits.
        CloseHandle(job);
        if !assigned {
            return Err(std::io::Error::other("Cannot isolate renderer job"));
        }
        let mut sid = [0u32; SECURITY_MAX_SID_SIZE as usize / 4];
        let mut len = size_of_val(&sid) as u32;
        let mut token = null_mut();
        if CreateWellKnownSid(WinLowLabelSid, null_mut(), sid.as_mut_ptr().cast(), &mut len) == 0
            || OpenProcessToken(process, TOKEN_ADJUST_DEFAULT | TOKEN_QUERY, &mut token) == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        let label = TOKEN_MANDATORY_LABEL {
            Label: SID_AND_ATTRIBUTES { Sid: sid.as_mut_ptr().cast(), Attributes: SE_GROUP_INTEGRITY as u32 },
        };
        let ok = SetTokenInformation(
            token,
            TokenIntegrityLevel,
            (&raw const label).cast(),
            size_of_val(&label) as u32 + len,
        );
        CloseHandle(token);
        if ok == 0 {
            return Err(std::io::Error::other("Cannot lower renderer integrity"));
        }
    }
    Ok(())
}

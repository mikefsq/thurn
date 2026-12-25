//! Windows desktop: one running copy, alerts, network and text size.
use super::{APP_ID, Event, post};
use std::{fs::File, io::{Read, Write}, os::windows::io::FromRawHandle, ptr::null, time::Duration};
use thurn_base::platform::windows::wide;
use windows_sys::Win32::{
    Foundation::{ERROR_ACCESS_DENIED, ERROR_PIPE_CONNECTED, ERROR_SUCCESS, GetLastError, HANDLE, INVALID_HANDLE_VALUE},
    NetworkManagement::IpHelper::NotifyNetworkConnectivityHintChange,
    Networking::WinSock::{NL_NETWORK_CONNECTIVITY_HINT, NetworkConnectivityLevelHintConstrainedInternetAccess, NetworkConnectivityLevelHintNone},
    Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_INBOUND},
    System::{
        Pipes::{ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT},
        Registry::{HKEY, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_DWORD, RegGetValueW, RegSetKeyValueW},
        RemoteDesktop::ProcessIdToSessionId,
        Threading::GetCurrentProcessId,
    },
    UI::{HiDpi::GetDpiForSystem, WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow, GetSystemMetrics, SM_CXSCREEN}},
};

/// More than any command line can hold.
const LIMIT: u64 = 1 << 20;

fn pipe(name: &[u16], first: bool) -> HANDLE {
    let open = PIPE_ACCESS_INBOUND | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 };
    // SAFETY: name ends with 0. Default security lets only this user write.
    unsafe { CreateNamedPipeW(name.as_ptr(), open, PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS, 8, 0, 4096, 0, null()) }
}

/// False when a running copy took the arguments.
pub fn claim(args: &[String]) -> anyhow::Result<bool> {
    let mut session = 0;
    // SAFETY: session outlives the call.
    unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) };
    let name = format!(r"\\.\pipe\{}-{session}", super::instance_name());
    let wide_name = wide(name.as_ref())?;
    let first = pipe(&wide_name, true);
    if first != INVALID_HANDLE_VALUE {
        let first = first as isize;
        std::thread::spawn(move || listen(&wide_name, first as HANDLE));
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() != Some(ERROR_ACCESS_DENIED as i32) { return Err(error.into()); }
    // SAFETY: no pointers. The running copy may then come to the front.
    unsafe { AllowSetForegroundWindow(ASFW_ANY) };
    // The pipe is busy or absent for a moment between two callers.
    let mut tries = 0;
    let mut to = loop {
        match std::fs::OpenOptions::new().write(true).open(&name) {
            Ok(to) => break to,
            Err(_) if tries < 50 => { tries += 1; std::thread::sleep(Duration::from_millis(50)); }
            Err(e) => return Err(e.into()),
        }
    };
    to.write_all(args.join("\0").as_bytes())?;
    Ok(false)
}

fn listen(name: &[u16], first: HANDLE) {
    let mut handle = first;
    while handle != INVALID_HANDLE_VALUE {
        // SAFETY: handle is an open pipe that this thread owns.
        let connected = unsafe { ConnectNamedPipe(handle, std::ptr::null_mut()) != 0 || GetLastError() == ERROR_PIPE_CONNECTED };
        // Next instance first, so the name never becomes free.
        let next = pipe(name, false);
        // SAFETY: File becomes the only owner and closes the handle.
        let from = unsafe { File::from_raw_handle(handle) };
        let mut text = String::new();
        if connected && from.take(LIMIT).read_to_string(&mut text).is_ok() {
            post(Event::Launch(text.split('\0').filter(|a| !a.is_empty()).map(str::to_owned).collect()));
        }
        handle = next;
    }
    log::error!("cannot listen for other starts: {}", std::io::Error::last_os_error());
}

pub fn watch() {
    #[allow(non_upper_case_globals)]
    unsafe extern "system" fn changed(_: *const core::ffi::c_void, hint: NL_NETWORK_CONNECTIVITY_HINT) {
        post(Event::Online(!matches!(hint.ConnectivityLevel,
            NetworkConnectivityLevelHintNone | NetworkConnectivityLevelHintConstrainedInternetAccess)));
    }
    let mut handle: HANDLE = std::ptr::null_mut();
    // SAFETY: the callback is static. The watch lasts as long as the process.
    let error = unsafe { NotifyNetworkConnectivityHintChange(Some(changed), null(), true, &mut handle) };
    if error != ERROR_SUCCESS { log::warn!("network watch: error {error}"); }
    // shortcut: text size is read once at start, watch the key when users change it live.
    post(Event::TextSize(12. * text_scale() as f32 / 100.));
}

fn text_scale() -> u32 {
    let (mut value, mut size) = (100u32, 4u32);
    // SAFETY: value and size outlive the call, names end with 0.
    let error = unsafe { RegGetValueW(HKEY_CURRENT_USER, windows_sys::core::w!(r"Software\Microsoft\Accessibility"), windows_sys::core::w!("TextScaleFactor"),
        RRF_RT_REG_DWORD, std::ptr::null_mut(), (&raw mut value).cast(), &mut size) };
    if error == ERROR_SUCCESS { value.clamp(100, 225) } else { 100 }
}

/// Logical width of the main screen.
pub fn screen_width() -> i32 {
    // SAFETY: no pointers.
    unsafe { GetSystemMetrics(SM_CXSCREEN) * 96 / GetDpiForSystem().max(96) as i32 }
}

/// Windows shows alerts only for a known app ID.
fn register_alerts() -> bool {
    let set = |key: HKEY, path: &str, name: &str, value: &str| -> std::io::Result<bool> {
        let (path, name, value) = (wide(path.as_ref())?, wide(name.as_ref())?, wide(value.as_ref())?);
        // SAFETY: all strings end with 0 and outlive the call.
        Ok(unsafe { RegSetKeyValueW(key, path.as_ptr(), name.as_ptr(), REG_SZ, value.as_ptr().cast(), (value.len() * 2) as u32) } == ERROR_SUCCESS)
    };
    set(HKEY_CURRENT_USER, &format!(r"Software\Classes\AppUserModelId\{APP_ID}"), "DisplayName", "Thurn").unwrap_or(false)
}

pub fn notify(title: &str, body: &str, target: Option<i64>) {
    static READY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !READY.get_or_init(register_alerts) { return; }
    let toast = tauri_winrt_notification::Toast::new(APP_ID).title(title).text1(body).on_activated(move |_| {
        if let Some(target) = target { post(Event::Open(target)); }
        Ok(())
    });
    if let Err(e) = toast.show() { log::warn!("notification not shown: {e}"); }
}

/// Owner of a dialog. Windows keeps the dialog above it.
pub fn set_parent(window: isize, owner: isize) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GWLP_HWNDPARENT, SetWindowLongPtrW};
    // SAFETY: both handles belong to open windows of this thread.
    unsafe { SetWindowLongPtrW(window as _, GWLP_HWNDPARENT, owner) };
}

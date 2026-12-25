//! Linux desktop over D-Bus: one running copy, alerts, badge, network, sleep, text size and calendar service.
use super::{APP_ID, Event, post};
use futures_util::{StreamExt, future::{Either, select}};
use std::{collections::HashMap, path::{Path, PathBuf}, sync::{Mutex, OnceLock, atomic::{AtomicI64, Ordering}}, time::Duration};
use zbus::{Connection, Proxy, fdo::{DBusProxy, RequestNameFlags}, zvariant::{OwnedValue, Value}};

mod activation;
pub use activation::{Activation, activate};
mod window_parent;
pub use window_parent::set_parent;

const PATH: &str = "/dev/thurn/Mail";
const APPLICATION: &str = "dev.thurn.Application1";
const CALENDAR_PATH: &str = "/dev/thurn/Mail/Calendar";
const CALENDAR: &str = "dev.thurn.Calendar1";
const NOTIFICATIONS: &str = "org.freedesktop.Notifications";
const LAUNCHER: &str = "com.canonical.Unity";
const NETWORK: &str = "org.freedesktop.NetworkManager";

static SESSION: OnceLock<Connection> = OnceLock::new();
/// Key and target of each alert on screen, by server ID.
type Alerts = HashMap<u32, (String, Option<i64>)>;
static ALERTS: Mutex<Option<Alerts>> = Mutex::new(None);
static UNREAD: AtomicI64 = AtomicI64::new(0);

struct Application;

#[zbus::interface(name = "dev.thurn.Application1")]
impl Application {
    fn launch(&self, args: Vec<String>, token: String) {
        if !token.is_empty() { post(Event::Token(token)); }
        post(Event::Launch(args));
    }
}

/// False when a running copy took the arguments.
pub fn claim(args: &[String]) -> anyhow::Result<bool> {
    let bus = match zbus::blocking::connection::Builder::session().and_then(|b| b.serve_at(PATH, Application)?.build()) {
        Ok(bus) => bus,
        // Without a session bus each start runs alone.
        Err(e) => { log::warn!("no session bus: {e}"); return Ok(true); }
    };
    match bus.request_name_with_flags(super::instance_name(), RequestNameFlags::DoNotQueue.into()) {
        Ok(_) => { let _ = SESSION.set(bus.inner().clone()); Ok(true) }
        Err(zbus::Error::NameTaken) => {
            let token = ["XDG_ACTIVATION_TOKEN", "DESKTOP_STARTUP_ID"].iter().find_map(|k| std::env::var(k).ok()).unwrap_or_default();
            bus.call_method(Some(super::instance_name()), PATH, Some(APPLICATION), "Launch", &(args, token))?;
            Ok(false)
        }
        Err(e) => Err(e.into()),
    }
}

/// Each watcher ends alone when its service is missing.
pub fn watch() {
    let watch = |name: &'static str, task: std::pin::Pin<Box<dyn Future<Output = zbus::Result<()>>>>| {
        thurn_app::runtime::spawn(async move { if let Err(e) = task.await { log::info!("{name} watch ended: {e}"); } });
    };
    watch("text size", Box::pin(text_size()));
    watch("sleep", Box::pin(sleep()));
    watch("network", Box::pin(async { if let Err(e) = network().await { log::info!("NetworkManager: {e}"); poll_routes(); } Ok(()) }));
    if let Some(bus) = SESSION.get() {
        watch("alert", Box::pin(alerts(bus)));
        watch("badge", Box::pin(launcher(bus)));
    }
}

async fn has_owner(bus: &Connection, name: &'static str) -> zbus::Result<bool> {
    Ok(DBusProxy::new(bus).await?.name_has_owner(name.try_into()?).await?)
}

async fn network() -> zbus::Result<()> {
    let bus = Connection::system().await?;
    if !has_owner(&bus, NETWORK).await? { return Err(zbus::Error::Failure("not running".into())); }
    let manager = Proxy::new(&bus, NETWORK, "/org/freedesktop/NetworkManager", NETWORK).await?;
    let mut state = manager.receive_property_changed::<u32>("State").await;
    let mut connectivity = manager.receive_property_changed::<u32>("Connectivity").await;
    loop {
        post(Event::Online(online(manager.get_property("State").await?, manager.get_property("Connectivity").await?)));
        let ended = match select(state.next(), connectivity.next()).await {
            Either::Left((change, _)) => change.is_none(),
            Either::Right((change, _)) => change.is_none(),
        };
        if ended { return Ok(()); }
    }
}

/// NMState 10 to 40 has no link. NMConnectivity 1 is none, 2 a login page.
fn online(state: u32, connectivity: u32) -> bool {
    !(10..=40).contains(&state) && !matches!(connectivity, 1 | 2)
}

/// shortcut: without NetworkManager a default route counts as online, checked every 5 s. Use netlink if that is too slow.
fn poll_routes() {
    std::thread::spawn(|| {
        let mut last = None;
        loop {
            let read = |name| std::fs::read_to_string(Path::new("/proc/net").join(name));
            let now = match (read("route"), read("ipv6_route")) {
                (Err(_), Err(_)) => true,
                (v4, v6) => default_route(&v4.unwrap_or_default(), &v6.unwrap_or_default()),
            };
            if last.replace(now) != Some(now) { post(Event::Online(now)); }
            std::thread::sleep(Duration::from_secs(5));
        }
    });
}

fn default_route(v4: &str, v6: &str) -> bool {
    let up = |flags: Option<&&str>| flags.and_then(|f| u32::from_str_radix(f, 16).ok()).is_some_and(|f| f & 0x201 == 1);
    v4.lines().map(|l| l.split_whitespace().collect::<Vec<_>>()).any(|l| l.get(1) == Some(&"00000000") && up(l.get(3)))
        || v6.lines().map(|l| l.split_whitespace().collect::<Vec<_>>())
            .any(|l| l.first().is_some_and(|d| d.bytes().all(|b| b == b'0')) && l.get(1) == Some(&"00") && l.last() != Some(&"lo") && up(l.get(8)))
}

async fn sleep() -> zbus::Result<()> {
    let bus = Connection::system().await?;
    let login = Proxy::new(&bus, "org.freedesktop.login1", "/org/freedesktop/login1", "org.freedesktop.login1.Manager").await?;
    let mut signals = login.receive_signal("PrepareForSleep").await?;
    while let Some(signal) = signals.next().await {
        post(Event::Sleeping(signal.body().deserialize()?));
    }
    Ok(())
}

const GNOME: &str = "org.gnome.desktop.interface";
const KDE: &str = "org.kde.kdeglobals.General";

async fn text_size() -> zbus::Result<()> {
    let bus = Connection::session().await?;
    let settings = Proxy::new(&bus, "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop", "org.freedesktop.portal.Settings").await?;
    let mut changes = settings.receive_signal("SettingChanged").await?;
    loop {
        let all: HashMap<String, HashMap<String, OwnedValue>> = settings.call("ReadAll", &(vec![GNOME, KDE],)).await?;
        let text = |space: &str, key: &str| all.get(space)?.get(key)?.downcast_ref::<&str>().ok().map(str::to_owned);
        let scale = all.get(GNOME).and_then(|s| s.get("text-scaling-factor")).and_then(|v| v.downcast_ref::<f64>().ok());
        if let Some(points) = font_points(text(KDE, "font").as_deref(), text(GNOME, "font-name").as_deref(), scale) {
            post(Event::TextSize(points * 96. / 72.));
        }
        loop {
            let Some(change) = changes.next().await else { return Ok(()) };
            let body = change.body();
            let (space, _, _): (String, String, Value<'_>) = body.deserialize()?;
            if space == GNOME || space == KDE { break; }
        }
    }
}

/// KDE writes "Noto Sans,10,-1,…", GNOME "Cantarell 11" and a separate scale.
fn font_points(kde: Option<&str>, gnome: Option<&str>, scale: Option<f64>) -> Option<f32> {
    let kde = kde.and_then(|f| f.split(',').nth(1)?.trim().parse::<f32>().ok());
    let gnome = || Some(gnome?.split_whitespace().next_back()?.parse::<f32>().ok()? * scale.unwrap_or(1.) as f32);
    kde.or_else(gnome).filter(|p| (4. ..=72.).contains(p))
}

pub fn notify(key: String, title: String, body: String, target: Option<i64>) {
    let Some(bus) = SESSION.get() else { return };
    thurn_app::runtime::spawn(async move {
        let old = ALERTS.lock().unwrap().iter().flatten().find(|(_, a)| a.0 == key).map_or(0, |(id, _)| *id);
        let actions: &[&str] = if target.is_some() { &["default", "Open"] } else { &[] };
        let hints = HashMap::from([("desktop-entry", Value::from(APP_ID))]);
        let sent = async {
            let reply = bus.call_method(Some(NOTIFICATIONS), "/org/freedesktop/Notifications", Some(NOTIFICATIONS), "Notify",
                &("Thurn", old, APP_ID, title, body, actions, hints, -1i32)).await?;
            reply.body().deserialize::<u32>()
        };
        match sent.await {
            Ok(id) => { ALERTS.lock().unwrap().get_or_insert_default().insert(id, (key, target)); }
            Err(e) => log::warn!("notification not shown: {e}"),
        }
    });
}

async fn alerts(bus: &Connection) -> zbus::Result<()> {
    let server: Proxy<'_> = zbus::proxy::Builder::new(bus).destination(NOTIFICATIONS)?.path("/org/freedesktop/Notifications")?
        .interface(NOTIFICATIONS)?.cache_properties(zbus::proxy::CacheProperties::No).build().await?;
    let mut signals = server.receive_all_signals().await?;
    while let Some(signal) = signals.next().await {
        let header = signal.header();
        match header.member().map(|m| m.as_str()) {
            Some("ActivationToken") => {
                let (id, token): (u32, String) = signal.body().deserialize()?;
                if ALERTS.lock().unwrap().as_ref().is_some_and(|a| a.contains_key(&id)) { post(Event::Token(token)); }
            }
            Some("ActionInvoked") => {
                let (id, _): (u32, String) = signal.body().deserialize()?;
                let target = ALERTS.lock().unwrap().as_ref().and_then(|a| a.get(&id)?.1);
                if let Some(target) = target { post(Event::Open(target)); }
            }
            Some("NotificationClosed") => {
                let (id, _): (u32, u32) = signal.body().deserialize()?;
                if let Some(alerts) = ALERTS.lock().unwrap().as_mut() { alerts.remove(&id); }
            }
            _ => {}
        }
    }
    Ok(())
}

pub fn badge(count: i64) {
    UNREAD.store(count, Ordering::Relaxed);
    let Some(bus) = SESSION.get() else { return };
    thurn_app::runtime::spawn(async move { if let Err(e) = send_badge(bus).await { log::debug!("unread badge not sent: {e}"); } });
}

/// Only the launcher gets the count, not the whole bus.
async fn send_badge(bus: &Connection) -> zbus::Result<()> {
    if !has_owner(bus, LAUNCHER).await? { return Ok(()); }
    let count = UNREAD.load(Ordering::Relaxed);
    let props = HashMap::from([("count", Value::from(count)), ("count-visible", Value::from(count > 0))]);
    bus.emit_signal(Some(LAUNCHER), PATH, "com.canonical.Unity.LauncherEntry", "Update",
        &(format!("application://{APP_ID}.desktop"), props)).await
}

/// Plasma can start after Thurn, so send the count again.
async fn launcher(bus: &Connection) -> zbus::Result<()> {
    let names = DBusProxy::new(bus).await?;
    let mut changes = names.receive_name_owner_changed_with_args(&[(0, LAUNCHER)]).await?;
    while let Some(change) = changes.next().await {
        if change.args()?.new_owner().is_some() { send_badge(bus).await?; }
    }
    Ok(())
}

/// Read-only calendar rows for desktop shells, such as Plasma's clock.
struct Calendar { paths: thurn_base::Paths }

impl Calendar {
    async fn ask<T: Send + 'static>(&self, read: impl FnOnce(&thurn_base::Paths, &thurn_app::config::Config) -> anyhow::Result<Vec<T>> + Send + 'static)
        -> zbus::fdo::Result<Vec<T>>
    {
        let paths = self.paths.clone();
        let answer = thurn_app::jobs::work("calendar-service", move || {
            read(&paths, &thurn_app::config::Config::load_for_setup(&paths.config_file)?).map_err(|e| anyhow::anyhow!("{e}"))
        });
        match answer.await {
            Ok(Ok(rows)) => Ok(rows),
            Ok(Err(e)) => Err(zbus::fdo::Error::Failed(e.to_string())),
            Err(_) => Err(zbus::fdo::Error::Failed("Calendar lookup failed".into())),
        }
    }
}

#[zbus::interface(name = "dev.thurn.Calendar1")]
impl Calendar {
    #[zbus(out_args("calendars"))]
    async fn list_calendars(&self) -> zbus::fdo::Result<Vec<(String, String, String, String, bool, bool)>> {
        self.ask(thurn_app::events::feed::entries).await
    }

    #[zbus(out_args("rows"))]
    async fn get_events(&self, first_day: String, last_day: String, follow_thurn: bool, calendars: Vec<String>)
        -> zbus::fdo::Result<Vec<(String, String, String, i64, i64, bool, String, String, u32)>>
    {
        use thurn_app::events::feed::{self, Choice};
        let (Ok(first), Ok(last)) = (first_day.parse(), last_day.parse()) else {
            return Err(zbus::fdo::Error::InvalidArgs("Expected two dates (YYYY-MM-DD)".into()));
        };
        let choice = if follow_thurn { Choice::Thurn } else { Choice::Only(calendars.into_iter().collect()) };
        self.ask(move |paths, cfg| feed::rows(paths, cfg, first, last, &choice)).await
    }

    #[zbus(signal)]
    async fn changed(emitter: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;
}

pub fn serve_calendar(paths: &thurn_base::Paths) {
    let Some(bus) = SESSION.get() else { return };
    let paths = paths.clone();
    thurn_app::runtime::spawn(async move {
        if let Err(e) = bus.object_server().at(CALENDAR_PATH, Calendar { paths }).await { log::warn!("Calendar service unavailable: {e}"); }
    });
}

/// Tell listeners to ask again.
pub fn calendar_changed() {
    let Some(bus) = SESSION.get() else { return };
    thurn_app::runtime::spawn(async move {
        if let Err(e) = bus.emit_signal(None::<&str>, CALENDAR_PATH, CALENDAR, "Changed", &()).await { log::debug!("Calendar change signal not sent: {e}"); }
    });
}

fn user_dir(variable: &str, fallback: &str) -> PathBuf {
    std::env::var_os(variable).map(PathBuf::from).filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(fallback))
}

fn desktop_exec(path: &Path) -> std::io::Result<String> {
    let name = path.to_str().filter(|s| !s.chars().any(char::is_control))
        .ok_or_else(|| std::io::Error::other("Invalid desktop executable path"))?;
    let mut quoted = String::from("\"");
    for c in name.chars() {
        match c {
            '\\' | '"' | '`' | '$' => quoted.push('\\'),
            '%' => quoted.push('%'),
            _ => {}
        }
        quoted.push(c);
    }
    quoted.push('"');
    Ok(quoted.replace('\\', "\\\\"))
}

pub fn autostart(enabled: bool) -> anyhow::Result<()> {
    let dir = user_dir("XDG_CONFIG_HOME", ".config").join("autostart");
    let path = dir.join(format!("{APP_ID}-background.desktop"));
    if enabled {
        let exec = desktop_exec(&std::env::current_exe()?)?;
        std::fs::create_dir_all(dir)?;
        let entry = format!("[Desktop Entry]\nType=Application\nName=Thurn\nIcon={APP_ID}\nExec={exec} --autostart\n");
        thurn_base::platform::filesystem::replace_private(&path, entry.as_bytes())?;
    } else if let Err(e) = std::fs::remove_file(path) && e.kind() != std::io::ErrorKind::NotFound {
        return Err(e.into());
    }
    Ok(())
}

const DESKTOP: &str = include_str!("../../../../packaging/dev.thurn.Mail.desktop");

/// `--register`: icon and desktop entry of this user, so the desktop offers Thurn for mail links and files.
pub fn register() -> std::io::Result<()> {
    let data = user_dir("XDG_DATA_HOME", ".local/share");
    let theme = data.join("icons/hicolor");
    let icons = theme.join("scalable/apps");
    std::fs::create_dir_all(&icons)?;
    let icon = icons.join(format!("{APP_ID}.svg"));
    std::fs::write(&icon, include_bytes!("../../../../packaging/dev.thurn.Mail.svg"))?;
    if theme.join("icon-theme.cache").is_file() {
        let _ = std::process::Command::new("gtk-update-icon-cache").args(["-f", "-t"]).arg(&theme).status();
    }
    let dir = data.join("applications");
    std::fs::create_dir_all(&dir)?;
    let file = dir.join(format!("{APP_ID}.desktop"));
    std::fs::write(&file, desktop_entry(&std::env::current_exe()?)?)?;
    println!("Installed {}", icon.display());
    let _ = std::process::Command::new("update-desktop-database").arg(&dir).status();
    println!("Installed {}", file.display());
    println!("To use Thurn for mail links, choose it as your default email application.");
    println!("For contact files: xdg-mime default {APP_ID}.desktop text/vcard");
    println!("For calendar files: xdg-mime default {APP_ID}.desktop text/calendar");
    println!("For mail: xdg-mime default {APP_ID}.desktop x-scheme-handler/mailto message/rfc822");
    Ok(())
}

fn desktop_entry(exe: &Path) -> std::io::Result<String> {
    Ok(DESKTOP.replace("Exec=thurn ", &format!("Exec={} ", desktop_exec(exe)?)))
}

/// Print dialog of the desktop portal.
pub async fn print(path: &Path) -> anyhow::Result<()> {
    let bus = SESSION.get().ok_or_else(|| anyhow::anyhow!("no session bus"))?;
    let portal = Proxy::new(bus, "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop", "org.freedesktop.portal.Print").await?;
    let file = zbus::zvariant::Fd::from(std::os::fd::OwnedFd::from(std::fs::File::open(path)?));
    portal.call_method("Print", &("", "Thurn", file, HashMap::<&str, Value<'_>>::new())).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_entry_starts_this_binary_with_known_actions() {
        assert_eq!(desktop_exec(Path::new("/a b/100%/thurn")).unwrap(), "\"/a b/100%%/thurn\"");
        assert!(desktop_exec(Path::new("/bad\npath")).is_err());
        let entry = desktop_entry(Path::new("/x/thurn")).unwrap();
        assert!(entry.contains("Icon=dev.thurn.Mail\n") && entry.contains("StartupWMClass=dev.thurn.Mail\n"));
        let args: Vec<_> = entry.lines().filter_map(|l| l.strip_prefix("Exec=\"/x/thurn\" ")).collect();
        assert!(args.len() > 5);
        for arg in args { assert!(arg == "%U" || super::super::Action::parse(arg).is_some(), "{arg}"); }
    }

    #[test]
    fn network_state_and_routes() {
        assert!(online(70, 4) && online(0, 0) && !online(20, 1) && !online(70, 2));
        let v4 = "Iface\tDestination\tGateway\tFlags\nwlan0\t00000000\t0101A8C0\t0003\n";
        let zero = "0".repeat(32);
        assert!(default_route(v4, "") && !default_route("Iface\tDestination\tGateway\tFlags\n", ""));
        assert!(!default_route("", &format!("{zero} 00 {zero} 00 {zero} ffffffff 1 0 00200200 lo")));
        assert!(default_route("", &format!("{zero} 00 {zero} 00 fe80{} 400 1 0 00000003 eth0", "0".repeat(28))));
    }

    #[test]
    fn font_sizes_follow_the_desktop() {
        assert_eq!(font_points(Some("Noto Sans,10,-1,5,50,0"), Some("Sans 11"), None), Some(10.));
        assert_eq!(font_points(None, Some("Cantarell Bold 12"), Some(1.5)), Some(18.));
        assert_eq!(font_points(None, Some("Cantarell"), None), None);
    }
}

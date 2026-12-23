//! Read-only calendar service for desktop shells, such as Plasma's clock.
//!
//! `GetEvents` returns one row for each local day an event or task deadline
//! falls on, so a client can show the rows without interpreting iCalendar.
//! `ListCalendars` names the calendars and task lists a client can offer.
//! `Changed` is emitted when the calendar cache or the ticked calendars may have changed.
use super::*;
use jiff::civil::Date;
use thurn_app::events::feed::{self, Choice};

pub(crate) const PATH: &str = "/dev/thurn/Mail/Calendar";
const INTERFACE: &str = "dev.thurn.Calendar1";
const XML: &str = r#"<node>
  <interface name="dev.thurn.Calendar1">
    <method name="ListCalendars">
      <arg name="calendars" type="a(ssssbb)" direction="out"/>
    </method>
    <method name="GetEvents">
      <arg name="first_day" type="s" direction="in"/>
      <arg name="last_day" type="s" direction="in"/>
      <arg name="follow_thurn" type="b" direction="in"/>
      <arg name="calendars" type="as" direction="in"/>
      <arg name="rows" type="a(sssxxbssu)" direction="out"/>
    </method>
    <signal name="Changed"/>
  </interface>
</node>"#;

enum Request {
    List,
    Events { first: Date, last: Date, choice: Choice },
}

fn request(method: &str, params: &glib::Variant) -> Option<Request> {
    if method == "ListCalendars" {
        return Some(Request::List);
    }
    let (first, last, follow, ids) = params.get::<(String, String, bool, Vec<String>)>()?;
    let choice = if follow { Choice::Thurn } else { Choice::Only(ids.into_iter().collect()) };
    Some(Request::Events { first: first.parse().ok()?, last: last.parse().ok()?, choice })
}

/// Export the service on the application's own bus name.
pub(crate) fn register(gui: &Rc<Gui>) {
    let Some(app) = gui.window.application() else { return };
    // Demo windows and independent test profiles must not answer for the user's calendar.
    if app.flags().contains(gio::ApplicationFlags::NON_UNIQUE) {
        return;
    }
    let Some(bus) = app.dbus_connection() else { return };
    let interface = gio::DBusNodeInfo::for_xml(XML)
        .ok()
        .and_then(|node| node.lookup_interface(INTERFACE));
    let Some(interface) = interface else { return };
    let weak = gui.weak.clone();
    let result = bus
        .register_object(PATH, &interface)
        .method_call(move |_, _, _, _, method, params, reply| {
            let Some(g) = weak.upgrade() else {
                return reply.return_dbus_error("org.freedesktop.DBus.Error.Failed", "Thurn is closing");
            };
            let Some(request) = request(method, &params) else {
                return reply.return_dbus_error("org.freedesktop.DBus.Error.InvalidArgs", "Expected two dates (YYYY-MM-DD)");
            };
            let (paths, cfg) = (g.paths.clone(), g.cfg());
            glib::spawn_future_local(async move {
                let answer = gio::spawn_blocking(move || match request {
                    Request::List => feed::entries(&paths, &cfg).map(|list| (list,).to_variant()),
                    Request::Events { first, last, choice } => feed::rows(&paths, &cfg, first, last, &choice).map(|rows| (rows,).to_variant()),
                });
                match answer.await {
                    Ok(Ok(value)) => reply.return_value(Some(&value)),
                    Ok(Err(e)) => reply.return_dbus_error("org.freedesktop.DBus.Error.Failed", &e.to_string()),
                    Err(_) => reply.return_dbus_error("org.freedesktop.DBus.Error.Failed", "Calendar lookup failed"),
                }
            });
        })
        .build();
    if let Err(e) = result {
        log::warn!("Calendar service unavailable: {e}");
    }
}

/// Tell listeners to ask again. Emitting with no listeners costs one message.
pub(crate) fn changed(gui: &Gui) {
    let bus = gui.window.application().filter(|app| !app.flags().contains(gio::ApplicationFlags::NON_UNIQUE))
        .and_then(|app| app.dbus_connection());
    if let Some(bus) = bus
        && let Err(e) = bus.emit_signal(None::<&str>, PATH, INTERFACE, "Changed", None)
    {
        log::debug!("Calendar change signal not sent: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_interface_parses() {
        let node = gio::DBusNodeInfo::for_xml(XML).unwrap();
        let interface = node.lookup_interface(INTERFACE).unwrap();
        assert!(interface.lookup_method("GetEvents").is_some());
        assert!(interface.lookup_method("ListCalendars").is_some());
        assert!(interface.lookup_signal("Changed").is_some());
        let row: feed::Row = Default::default();
        assert_eq!(vec![row].to_variant().type_().as_str(), "a(sssxxbssu)");
        let entry: feed::Entry = Default::default();
        assert_eq!(vec![entry].to_variant().type_().as_str(), "a(ssssbb)");
        assert!(matches!(request("ListCalendars", &().to_variant()), Some(Request::List)));
        let ask = |first: &str, follow: bool| request("GetEvents", &(first, "2027-03-31", follow, vec!["events/x"]).to_variant());
        assert!(matches!(ask("2027-03-01", true), Some(Request::Events { choice: Choice::Thurn, .. })));
        assert!(matches!(ask("2027-03-01", false), Some(Request::Events { choice: Choice::Only(ids), .. }) if ids.contains("events/x")));
        assert!(ask("soon", true).is_none());
    }
}

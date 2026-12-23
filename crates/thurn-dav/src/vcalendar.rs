//! Convert legacy vCalendar 1.0 files before preview and import.
use anyhow::{Result, anyhow, ensure};
use std::borrow::Cow;
use std::ffi::{CStr, CString, c_char, c_ulong, c_void};
use std::sync::Mutex;

#[link(name = "icalvcal")]
unsafe extern "C" {
    fn Parse_MIME(input: *const c_char, len: c_ulong) -> *mut c_void;
    fn nextVObjectInList(object: *mut c_void) -> *mut c_void;
    fn cleanVObjects(objects: *mut c_void);
    fn icalvcal_convert(object: *mut c_void) -> *mut c_void;
}

#[link(name = "ical")]
unsafe extern "C" {
    fn icalcomponent_as_ical_string_r(component: *mut c_void) -> *mut c_char;
    fn icalcomponent_free(component: *mut c_void);
    fn icalmemory_free_buffer(buffer: *mut c_void);
}

/// Parse_MIME uses global state.
static PARSER: Mutex<()> = Mutex::new(());

/// Calendar text without a byte order mark, converted if it is vCalendar 1.0.
pub fn upgrade(text: &str) -> Result<Cow<'_, str>> {
    let text = text.trim_start_matches('\u{feff}');
    if !crate::ical::parse(text).is_some_and(|root| root.name == "VCALENDAR" && root.text("VERSION").trim() == "1.0") {
        return Ok(text.into());
    }
    let converted = convert(text)?;
    ensure!(crate::ical::parse(&converted).is_some(), "Cannot read the converted events.");
    Ok(converted.into())
}

fn convert(text: &str) -> Result<String> {
    let input = CString::new(text)?;
    let len = input.as_bytes().len().try_into()?;
    let _guard = PARSER.lock().unwrap();
    // SAFETY: PARSER serializes all use of the parser's global state. input stays
    // alive throughout parsing. The converted component owns its data, and the
    // serialized buffer is freed with libical's allocator.
    unsafe {
        let objects = Parse_MIME(input.as_ptr(), len);
        ensure!(!objects.is_null(), "Invalid vCalendar 1.0 file");
        let single = nextVObjectInList(objects).is_null();
        let component = if single {
            icalvcal_convert(objects)
        } else {
            std::ptr::null_mut()
        };
        cleanVObjects(objects);
        ensure!(single, "Expected one VCALENDAR in the file");
        ensure!(
            !component.is_null(),
            "Cannot convert this vCalendar 1.0 file"
        );
        let raw = icalcomponent_as_ical_string_r(component);
        icalcomponent_free(component);
        ensure!(!raw.is_null(), "Cannot serialize the converted calendar");
        let result = CStr::from_ptr(raw).to_str().map(str::to_owned);
        icalmemory_free_buffer(raw.cast());
        result.map_err(|_| anyhow!("Converted calendar text is not valid UTF-8"))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn converts_vcalendar_recurrence_before_import() {
        let input = "\u{feff}BEGIN:VCALENDAR\r\nVERSION:1.0\r\nBEGIN:VEVENT\r\nUID:example\r\nDTSTART:20261215T090000Z\r\nDTEND:20261215T100000Z\r\nRRULE:D1 #4\r\nSUMMARY:Daily meeting\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let text = super::upgrade(input).unwrap();
        let calendar = crate::ical::parse(&text).unwrap();
        let event = calendar.children_named("VEVENT").next().unwrap();
        assert_eq!(event.text("SUMMARY"), "Daily meeting");
        assert_eq!(event.text("DTSTART"), "20261215T090000Z");
        let rule = event.text("RRULE");
        assert!(
            rule.contains("FREQ=DAILY") && rule.contains("COUNT=4"),
            "{rule}"
        );
        assert_eq!(super::upgrade(&text).unwrap(), text);
    }
}

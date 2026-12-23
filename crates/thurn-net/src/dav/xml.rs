//! Parse WebDAV multistatus responses (RFC 4918). Read resource URLs, status codes, and
//! properties by XML local name.

use anyhow::{Context, Result, ensure};
use quick_xml::escape::resolve_xml_entity;
use quick_xml::events::{BytesRef, Event};
use quick_xml::name::{Namespace, ResolveResult};
use quick_xml::{NsReader, Reader, XmlVersion};
use std::collections::HashMap;

/// Properties and status for one resource in a multistatus response.
#[derive(Debug, Default, Clone)]
pub struct Response {
    pub href: String,
    /// A resource-level 404 in a sync response marks a deletion.
    pub status: Option<u16>,
    /// Text of successful properties keyed by XML local name.
    pub props: HashMap<String, String>,
    /// Unavailable properties keyed by name and the server's status code.
    pub failed_props: HashMap<String, u16>,
    /// Nested hrefs grouped by property, including principal and home-set URLs.
    pub hrefs: HashMap<String, Vec<String>>,
    /// Child element names from DAV resourcetype.
    pub types: Vec<String>,
    /// Supported iCalendar components, such as VEVENT and VTODO.
    pub components: Vec<String>,
    /// Privileges the server grants the current user on this resource.
    pub privileges: Vec<String>,
}

// quick-xml emits references separately from text. Only expand XML's built-in
// entities and character references, never entities declared by the server.
fn append_reference(text: &mut String, reference: BytesRef<'_>) -> Result<()> {
    if let Some(ch) = reference.resolve_char_ref()? {
        text.push(ch);
    } else {
        text.push_str(resolve_xml_entity(&reference.decode()?).context("Unknown DAV XML entity")?);
    }
    Ok(())
}

/// Resource responses and the token for the next incremental sync.
pub fn multistatus(body: &str) -> Result<(Vec<Response>, Option<String>)> {
    let mut reader = NsReader::from_str(body);
    reader.config_mut().expand_empty_elements = true;
    let mut responses = Vec::new();
    let mut token = None;
    let mut path = Vec::<String>::new();
    let mut response = Response::default();
    let mut properties = Response::default();
    let mut prop_status = None;
    let mut has_propstat = false;
    let mut has_prop = false;
    let mut text = String::new();
    let mut root_seen = false;
    loop {
        let (ns, event) = reader.read_resolved_event().context("Invalid DAV XML")?;
        match event {
            Event::Start(e) => {
                let name = std::str::from_utf8(e.local_name().as_ref())?.to_owned();
                if path.is_empty() {
                    ensure!(
                        !root_seen && name == "multistatus" && ns == ResolveResult::Bound(Namespace(b"DAV:")),
                        "Expected DAV multistatus"
                    );
                    root_seen = true;
                }
                let parent = path.last().map(String::as_str);
                if matches!(
                    name.as_str(),
                    "response" | "propstat" | "status" | "href" | "prop" | "collection" | "resourcetype" | "owner" | "current-user-privilege-set" | "privilege" | "getetag" | "sync-token"
                ) {
                    ensure!(ns == ResolveResult::Bound(Namespace(b"DAV:")), "Invalid namespace for DAV {name}");
                }
                match name.as_str() {
                    "response" => ensure!(parent == Some("multistatus"), "Misplaced DAV response"),
                    "propstat" => ensure!(parent == Some("response"), "Misplaced DAV propstat"),
                    "status" => ensure!(matches!(parent, Some("response" | "propstat")), "Misplaced DAV status"),
                    "error" if parent == Some("multistatus") => anyhow::bail!("DAV listing contains an error"),
                    "calendar" | "calendar-data" | "supported-calendar-component-set" | "calendar-home-set" | "addressbook" | "address-data" | "addressbook-home-set" => {
                        let uri: &[u8] = if name.starts_with("address") {
                            b"urn:ietf:params:xml:ns:carddav"
                        } else {
                            b"urn:ietf:params:xml:ns:caldav"
                        };
                        ensure!(ns == ResolveResult::Bound(Namespace(uri)), "Invalid namespace for {name}");
                    }
                    _ => {}
                }
                match (parent, name.as_str()) {
                    (Some("multistatus"), "response") => {
                        response = Response::default();
                        has_propstat = false;
                    }
                    (Some("response"), "propstat") => {
                        properties = Response::default();
                        has_prop = false;
                        prop_status = None;
                    }
                    (Some("propstat"), "prop") => {
                        ensure!(!has_prop, "Duplicate DAV property block");
                        has_prop = true;
                    }
                    (Some("resourcetype"), _) => properties.types.push(name.clone()),
                    (Some("privilege"), _) if ns == ResolveResult::Bound(Namespace(b"DAV:"))
                        && path.iter().rev().nth(1).is_some_and(|p| p == "current-user-privilege-set") =>
                        properties.privileges.push(name.clone()),
                    (_, "comp") => {
                        for attr in e.attributes() {
                            let attr = attr?;
                            if attr.key.local_name().as_ref() == b"name" {
                                properties
                                    .components
                                    .push(attr.decoded_and_normalized_value(XmlVersion::Implicit1_0, reader.decoder())?.into_owned());
                            }
                        }
                    }
                    _ => {}
                }
                path.push(name);
                text.clear();
            }
            Event::Text(t) => {
                let value = t.decode()?;
                ensure!(!path.is_empty() || value.trim().is_empty(), "Text outside DAV multistatus");
                text.push_str(&value);
            }
            Event::GeneralRef(reference) => {
                ensure!(!path.is_empty(), "Reference outside DAV multistatus");
                append_reference(&mut text, reference)?;
            }
            Event::CData(t) => {
                ensure!(!path.is_empty(), "CDATA outside DAV multistatus");
                text.push_str(std::str::from_utf8(&t)?);
            }
            Event::End(_) => {
                let name = path.pop().context("Unexpected DAV closing tag")?;
                let parent = path.last().map(String::as_str);
                let value = text.trim();
                match (parent, name.as_str()) {
                    (Some("response"), "href") => {
                        ensure!(!value.is_empty() && response.href.is_empty(), "Invalid DAV response href");
                        response.href = value.into();
                    }
                    (Some(prop), "href") => {
                        ensure!(!value.is_empty(), "Empty href in DAV {prop}");
                        properties.hrefs.entry(prop.into()).or_default().push(value.into());
                    }
                    (Some("response"), "status") => {
                        ensure!(response.status.is_none(), "Duplicate DAV response status");
                        response.status = Some(status_code(value).context("Invalid DAV response status")?);
                    }
                    (Some("propstat"), "status") => {
                        ensure!(prop_status.is_none(), "Duplicate DAV property status");
                        prop_status = Some(status_code(value).context("Invalid DAV property status")?);
                    }
                    (Some("response"), "propstat") => {
                        ensure!(has_prop, "Missing DAV property block");
                        let status = prop_status.context("Missing DAV property status")?;
                        if (200..300).contains(&status) {
                            response.props.extend(properties.props.drain());
                            for (k, v) in properties.hrefs.drain() {
                                response.hrefs.entry(k).or_default().extend(v);
                            }
                            response.types.append(&mut properties.types);
                            response.components.append(&mut properties.components);
                            response.privileges.append(&mut properties.privileges);
                        } else {
                            response.failed_props.extend(properties.props.drain().map(|(k, _)| (k, status)));
                        }
                        has_propstat = true;
                    }
                    (Some("multistatus"), "response") => {
                        ensure!(
                            !response.href.is_empty() && (has_propstat != response.status.is_some()),
                            "Incomplete DAV response"
                        );
                        responses.push(std::mem::take(&mut response));
                    }
                    (Some("multistatus"), "sync-token") => {
                        ensure!(token.is_none() && !value.is_empty(), "Invalid DAV sync token");
                        token = Some(value.into());
                    }
                    (Some("prop"), _) => {
                        properties.props.insert(name, value.into());
                    }
                    _ => {}
                }
                text.clear();
            }
            Event::Eof => break,
            _ => {}
        }
    }
    ensure!(root_seen && path.is_empty(), "Incomplete DAV multistatus");
    Ok((responses, token))
}

/// Pair each recipient href with its free/busy calendar data. A failed lookup yields empty data.
pub fn schedule_response(body: &str) -> Vec<(String, String)> {
    let mut r = Reader::from_str(body);
    let mut out = vec![];
    let (mut who, mut data, mut text) = (String::new(), String::new(), String::new());
    let mut path: Vec<String> = vec![];
    loop {
        match r.read_event() {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.local_name().as_ref()).to_string();
                if name == "response" {
                    (who, data) = (String::new(), String::new());
                }
                path.push(name);
                text.clear();
            }
            Ok(Event::Text(t)) => text.push_str(&String::from_utf8_lossy(&t)),
            Ok(Event::GeneralRef(reference)) => {
                if append_reference(&mut text, reference).is_err() {
                    break;
                }
            }
            Ok(Event::CData(t)) => text.push_str(&String::from_utf8_lossy(&t)),
            Ok(Event::End(_)) => {
                let name = path.pop().unwrap_or_default();
                match name.as_str() {
                    "href" if path.last().is_some_and(|p| p == "recipient") => who = text.trim().to_string(),
                    "calendar-data" => data = text.trim().to_string(),
                    "response" => out.push((std::mem::take(&mut who), std::mem::take(&mut data))),
                    _ => {}
                }
                text.clear();
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    out
}

fn status_code(s: &str) -> Option<u16> {
    let mut parts = s.split_whitespace();
    parts.next()?.strip_prefix("HTTP/")?;
    let code = parts.next()?.parse().ok()?;
    (100..600).contains(&code).then_some(code)
}

pub fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_multistatus() {
        let body = r#"<?xml version="1.0"?>
<d:multistatus xmlns:d="DAV:" xmlns:card="urn:ietf:params:xml:ns:carddav" xmlns:cs="http://calendarserver.org/ns/">
 <d:response><d:href>/test/contacts/</d:href>
  <d:propstat><d:prop><d:displayname>Contacts</d:displayname><d:resourcetype><d:collection/><card:addressbook/></d:resourcetype><cs:getctag>"7"</cs:getctag></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat>
  <d:propstat><d:prop><d:sync-token/></d:prop><d:status>HTTP/1.1 404 Not Found</d:status></d:propstat>
 </d:response>
 <d:response><d:href>/test/</d:href><d:propstat><d:prop><d:current-user-principal><d:href>/principals/test/</d:href></d:current-user-principal></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>
 <d:response><d:href>/test/contacts/gone.vcf</d:href><d:status>HTTP/1.1 404 Not Found</d:status></d:response>
 <d:sync-token>http://x/sync/3</d:sync-token>
</d:multistatus>"#;
        let (r, token) = multistatus(body).unwrap();
        assert_eq!(r.len(), 3);
        assert_eq!(r[0].props.get("displayname").map(String::as_str), Some("Contacts"));
        assert!(r[0].types.contains(&"addressbook".to_string()));
        assert!(!r[0].props.contains_key("sync-token"), "404 propstat ignored");
        assert_eq!(
            r[1].hrefs.get("current-user-principal").unwrap(),
            &vec!["/principals/test/".to_string()]
        );
        assert_eq!(r[2].status, Some(404));
        assert_eq!(token.as_deref(), Some("http://x/sync/3"));
    }

    #[test]
    fn reads_references_once_in_dav_urls_and_properties() {
        let body = r#"<multistatus xmlns="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"
            xmlns:a="urn:ietf:params:xml:ns:carddav">
            <response><href>/item?a=1&amp;b=2</href><propstat><prop>
                <c:calendar-data>SUMMARY:A &amp; B &#x2014; &quot;Plan&quot;&#13;&#10;END:VCALENDAR</c:calendar-data>
                <a:address-data>FN:O&apos;Brien &lt;R&amp;D&gt; <![CDATA[&amp;]]></a:address-data>
                <c:supported-calendar-component-set><c:comp name="V&#69;VENT"/></c:supported-calendar-component-set>
            </prop><status>HTTP/1.1 200 OK</status></propstat></response>
            <sync-token>a&amp;amp;b</sync-token>
        </multistatus>"#;
        let (rows, token) = multistatus(body).unwrap();
        assert_eq!(rows[0].href, "/item?a=1&b=2");
        assert_eq!(rows[0].props["calendar-data"], "SUMMARY:A & B — \"Plan\"\r\nEND:VCALENDAR");
        assert_eq!(rows[0].props["address-data"], "FN:O'Brien <R&D> &amp;");
        assert_eq!(rows[0].components, ["VEVENT"]);
        assert_eq!(token.as_deref(), Some("a&amp;b"));
    }

    #[test]
    fn rejects_invalid_references() {
        for reference in ["&unknown;", "&#0;", "&#x110000;", "&amp"] {
            let body = format!("<multistatus xmlns='DAV:'><sync-token>{reference}</sync-token></multistatus>");
            assert!(multistatus(&body).is_err(), "{reference}");
        }
    }

    #[test]
    fn rejects_incomplete_or_malformed_listings() {
        let opening = r#"<d:multistatus xmlns:d="DAV:">"#;
        let response = "<d:response><d:href>/gone</d:href><d:status>HTTP/1.1 404 Gone</d:status></d:response>";
        assert!(multistatus(&format!("{opening}{response}")).is_err());
        assert!(multistatus(&format!("{opening}{response}<d:response/></d:multistatus>")).is_err());
        assert!(multistatus("<multistatus xmlns='wrong'/>").is_err());
        assert!(
            multistatus("<multistatus xmlns='DAV:'><response><href>/a</href><propstat><prop/></propstat></response></multistatus>")
                .is_err()
        );
        assert!(multistatus("<multistatus xmlns='DAV:'/>").unwrap().0.is_empty());
    }

    #[test]
    fn proxy_for() {
        let body = r#"<d:multistatus xmlns:d="DAV:" xmlns:cs="http://calendarserver.org/ns/"><d:response><d:href>/principals/me/</d:href><d:propstat><d:prop><cs:calendar-proxy-read-for><d:href>/principals/alice/</d:href></cs:calendar-proxy-read-for><cs:calendar-proxy-write-for><d:href>/principals/bob/</d:href><d:href>/principals/carol/</d:href></cs:calendar-proxy-write-for></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>"#;
        let (r, _) = multistatus(body).unwrap();
        assert_eq!(r[0].hrefs["calendar-proxy-read-for"], vec!["/principals/alice/"]);
        assert_eq!(
            r[0].hrefs["calendar-proxy-write-for"],
            vec!["/principals/bob/", "/principals/carol/"]
        );
    }

    #[test]
    fn privileges() {
        let body = r#"<d:multistatus xmlns:d="DAV:"><d:response><d:href>/c/shared/</d:href><d:propstat><d:prop><d:current-user-privilege-set><d:privilege><d:read/></d:privilege><d:privilege><d:read-current-user-privilege-set/></d:privilege></d:current-user-privilege-set></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response></d:multistatus>"#;
        let (r, _) = multistatus(body).unwrap();
        assert_eq!(r[0].privileges, vec!["read", "read-current-user-privilege-set"]);
    }

    #[test]
    fn free_busy_preserves_spaces_around_references() {
        let body = "<schedule-response><response><recipient><href>mailto:a&amp;b@example.org</href></recipient>\
                    <calendar-data>SUMMARY:A &amp; B &#43; C</calendar-data></response></schedule-response>";
        assert_eq!(schedule_response(body), [("mailto:a&b@example.org".into(), "SUMMARY:A & B + C".into())]);
    }

    #[test]
    fn free_busy_reply() {
        let body = "<C:schedule-response xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\"><C:response><C:recipient><D:href>mailto:bob@example.com</D:href></C:recipient><C:request-status>2.0;Success</C:request-status><C:calendar-data>BEGIN:VCALENDAR\r\nBEGIN:VFREEBUSY\r\nFREEBUSY;FBTYPE=BUSY:20261210T100000Z/PT1H\r\nEND:VFREEBUSY\r\nEND:VCALENDAR\r\n</C:calendar-data></C:response><C:response><C:recipient><D:href>mailto:x@else.example</D:href></C:recipient><C:request-status>3.7;Invalid calendar user</C:request-status></C:response></C:schedule-response>";
        let r = schedule_response(body);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].0, "mailto:bob@example.com");
        assert!(r[0].1.contains("FBTYPE=BUSY"));
        assert!(r[1].1.is_empty());
    }
}

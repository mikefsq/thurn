//! Checked replies. async-imap streams stop at tagged line and drop its status:
//! refused SEARCH, LIST or FETCH looks like empty result. Read through tagged line here.
use super::Conn;
use anyhow::{Context, Result, bail};
use async_imap::imap_proto::{AttributeValue, BodyStructure, MailboxDatum, MessageSection, NameAttribute, Response, SectionPath, Status};
use async_imap::types::Flag;
use std::collections::HashSet;

/// One reply line. async-imap keeps its reply type private, so hold it unnamed.
pub(super) trait Reply: Send + Sync {
    fn parsed(&self) -> &Response<'_>;
}

struct Held<D>(D, for<'a> fn(&'a D) -> &'a Response<'a>);

impl<D: Send + Sync> Reply for Held<D> {
    fn parsed(&self) -> &Response<'_> { (self.1)(&self.0) }
}

/// Send `cmd`, give each reply before tagged line to `each`, return tagged line.
/// Error on tagged NO or BAD, on BYE, on stream end before tagged line.
pub(super) async fn run(conn: &mut Conn, cmd: &str, mut each: impl FnMut(Box<dyn Reply>)) -> Result<Box<dyn Reply>> {
    let tag = conn.run_command(cmd).await?;
    loop {
        let data = conn.read_response().await?.context("IMAP connection closed")?;
        let done = match data.parsed() {
            Response::Done { tag: got, status, outcome } if got == &tag => {
                match status {
                    Status::Ok => true,
                    Status::No => bail!(async_imap::error::Error::No(format!("{outcome:?}"))),
                    Status::Bad => bail!(async_imap::error::Error::Bad(format!("{outcome:?}"))),
                    _ => bail!("IMAP command failed: {status:?} {outcome:?}"),
                }
            }
            Response::Data { status: Status::Bye, .. } => bail!("IMAP server closed the session"),
            _ => false,
        };
        let data: Box<dyn Reply> = Box::new(Held(data, |d| d.parsed()));
        if done { return Ok(data); }
        each(data);
    }
}

/// Only tagged refusal. Connection still usable after it.
pub fn refused(e: &anyhow::Error) -> bool {
    use async_imap::error::Error;
    matches!(e.downcast_ref::<Error>(), Some(Error::No(_) | Error::Bad(_)))
}

pub async fn uid_search(conn: &mut Conn, query: &str) -> Result<HashSet<u32>> {
    let mut ids = HashSet::new();
    run(conn, &format!("UID SEARCH {query}"), |d| {
        if let Response::MailboxData(MailboxDatum::Search(found)) = d.parsed() { ids.extend(found); }
    }).await?;
    Ok(ids)
}

/// One LIST or LSUB line.
pub struct Name(Box<dyn Reply>);

impl Name {
    fn parts(&self) -> Option<(&[NameAttribute<'_>], Option<&str>, &str)> {
        match self.0.parsed() {
            Response::MailboxData(MailboxDatum::List(d)) => Some((&d.name_attributes[..], d.delimiter.as_deref(), d.name.as_ref())),
            _ => None,
        }
    }
    pub fn attributes(&self) -> &[NameAttribute<'_>] { self.parts().map_or(&[], |p| p.0) }
    pub fn delimiter(&self) -> Option<&str> { self.parts()?.1 }
    pub fn name(&self) -> &str { self.parts().map_or("", |p| p.2) }
}

async fn names(conn: &mut Conn, cmd: &str) -> Result<Vec<Name>> {
    let mut out = Vec::new();
    run(conn, cmd, |d| {
        if matches!(d.parsed(), Response::MailboxData(MailboxDatum::List(_))) { out.push(Name(d)); }
    }).await?;
    Ok(out)
}

/// Every folder.
pub async fn list(conn: &mut Conn) -> Result<Vec<Name>> { names(conn, "LIST \"\" \"*\"").await }

/// Subscribed folders.
pub async fn lsub(conn: &mut Conn) -> Result<Vec<Name>> { names(conn, "LSUB \"\" \"*\"").await }

/// One FETCH line. Same accessors as async-imap `Fetch`.
pub struct Fetch {
    response: Box<dyn Reply>,
    pub uid: Option<u32>,
    pub size: Option<u32>,
}

impl Fetch {
    fn attrs(&self) -> &[AttributeValue<'_>] {
        match self.response.parsed() {
            Response::Fetch(_, attrs) => attrs,
            _ => &[],
        }
    }

    pub fn flags(&self) -> impl Iterator<Item = Flag<'_>> {
        self.attrs().iter().filter_map(|a| match a {
            AttributeValue::Flags(raw) => Some(raw.iter().map(|s| Flag::from(s.as_ref()))),
            _ => None,
        }).flatten()
    }

    pub fn header(&self) -> Option<&[u8]> {
        self.attrs().iter().find_map(|a| match a {
            AttributeValue::BodySection { section: Some(SectionPath::Full(MessageSection::Header)), data: Some(d), .. }
            | AttributeValue::Rfc822Header(Some(d)) => Some(d.as_ref()),
            _ => None,
        })
    }

    pub fn body(&self) -> Option<&[u8]> {
        self.attrs().iter().find_map(|a| match a {
            AttributeValue::BodySection { section: None, data: Some(d), .. } | AttributeValue::Rfc822(Some(d)) => Some(d.as_ref()),
            _ => None,
        })
    }

    pub fn text(&self) -> Option<&[u8]> {
        self.attrs().iter().find_map(|a| match a {
            AttributeValue::BodySection { section: Some(SectionPath::Full(MessageSection::Text)), data: Some(d), .. }
            | AttributeValue::Rfc822Text(Some(d)) => Some(d.as_ref()),
            _ => None,
        })
    }

    pub fn section(&self, path: &SectionPath) -> Option<&[u8]> {
        self.attrs().iter().find_map(|a| match a {
            AttributeValue::BodySection { section: Some(sp), data: Some(d), .. } if sp == path => Some(d.as_ref()),
            _ => None,
        })
    }

    pub fn bodystructure(&self) -> Option<&BodyStructure<'_>> {
        self.attrs().iter().find_map(|a| match a {
            AttributeValue::BodyStructure(b) => Some(b),
            _ => None,
        })
    }

    /// INTERNALDATE in Unix seconds.
    pub fn internal_date(&self) -> Option<i64> {
        self.attrs().iter().find_map(|a| match a {
            AttributeValue::InternalDate(s) => internal_date(s),
            _ => None,
        })
    }
}

// Day can be space padded: " 7-Jul-1996 02:44:25 -0700".
fn internal_date(s: &str) -> Option<i64> {
    let t = jiff::fmt::strtime::parse("%d-%b-%Y %H:%M:%S %z", s.trim()).ok()?;
    Some(t.to_timestamp().ok()?.as_second())
}

/// Give each FETCH line to `each` as it arrives, so caller can drop oversized data early.
pub async fn uid_fetch(conn: &mut Conn, set: &str, query: &str, mut each: impl FnMut(Fetch)) -> Result<()> {
    run(conn, &format!("UID FETCH {set} {query}"), |response| {
        let Response::Fetch(_, attrs) = response.parsed() else { return };
        let (mut uid, mut size) = (None, None);
        for a in attrs {
            match a {
                AttributeValue::Uid(n) => uid = Some(*n),
                AttributeValue::Rfc822Size(n) => size = Some(*n),
                _ => {}
            }
        }
        each(Fetch { response, uid, size });
    }).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    /// Server answers each command with `reply(cmd)`: data lines, then tagged status. None closes.
    async fn conn(mut reply: impl FnMut(&str) -> Option<&'static str> + Send + 'static) -> Result<Conn> {
        let (client, server) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let mut server = BufReader::new(server);
            loop {
                let mut line = String::new();
                if server.read_line(&mut line).await.unwrap_or(0) == 0 { break; }
                let (tag, cmd) = line.trim_end().split_once(' ').unwrap();
                let text = if cmd.starts_with("LOGIN ") { "OK login" } else {
                    let Some(text) = reply(cmd) else { break };
                    text
                };
                let (data, status) = text.rsplit_once("\r\n").map_or(("", text), |(a, b)| (&text[..a.len() + 2], b));
                server.get_mut().write_all(format!("{data}{tag} {status}\r\n").as_bytes()).await.unwrap();
            }
        });
        let client = async_imap::Client::new(Box::new(client) as Box<dyn crate::imap::Io>);
        Ok(client.login("u", "p").await.map_err(|(e, _)| e)?)
    }

    async fn fetched(c: &mut Conn) -> Result<Vec<Fetch>> {
        let mut out = vec![];
        uid_fetch(c, "1:*", "(UID FLAGS)", |f| out.push(f)).await?;
        Ok(out)
    }

    #[tokio::test]
    async fn accepted_replies_are_read() -> Result<()> {
        let mut c = conn(|cmd| Some(match cmd {
            "UID SEARCH ALL" => "* SEARCH 3 5\r\n* SEARCH 9\r\nOK done",
            "LIST \"\" \"*\"" => "* LIST (\\HasNoChildren \\Sent) \".\" \"INBOX.Sent\"\r\n* LIST (\\Noselect) NIL top\r\nOK done",
            "LSUB \"\" \"*\"" => "* LSUB () \".\" INBOX\r\nOK done",
            _ => "* 1 FETCH (UID 4 FLAGS (\\Seen $a) RFC822.SIZE 12 INTERNALDATE \" 7-Jul-1996 02:44:25 -0700\")\r\n* 2 EXISTS\r\nOK done",
        })).await?;
        assert_eq!(uid_search(&mut c, "ALL").await?, HashSet::from([3, 5, 9]));
        let all = list(&mut c).await?;
        assert_eq!(all.iter().map(|n| (n.name(), n.delimiter())).collect::<Vec<_>>(), [("INBOX.Sent", Some(".")), ("top", None)]);
        assert!(all[0].attributes().contains(&NameAttribute::Sent) && all[1].attributes().contains(&NameAttribute::NoSelect));
        assert_eq!(lsub(&mut c).await?[0].name(), "INBOX");
        let f = fetched(&mut c).await?;
        assert_eq!((f.len(), f[0].uid, f[0].size, f[0].flags().count()), (1, Some(4), Some(12), 2));
        assert_eq!(f[0].internal_date(), Some(836_732_665));
        Ok(())
    }

    #[tokio::test]
    async fn refusal_and_early_close_are_errors_never_empty_results() -> Result<()> {
        for status in ["NO refused", "BAD unknown"] {
            // Partial data before refusal must not count either.
            let mut c = conn(move |cmd| Some(match (cmd.starts_with("UID SEARCH"), status) {
                (true, "NO refused") => "* SEARCH 3\r\nNO refused",
                (_, s) => s,
            })).await?;
            let e = uid_search(&mut c, "ALL").await.unwrap_err();
            assert!(refused(&e), "{e:#}");
            assert!(refused(&list(&mut c).await.err().unwrap()));
            assert!(refused(&lsub(&mut c).await.err().unwrap()));
            assert!(refused(&fetched(&mut c).await.err().unwrap()));
        }
        let mut c = conn(|_| None).await?;
        let e = uid_search(&mut c, "ALL").await.unwrap_err();
        assert!(!refused(&e) && format!("{e:#}").contains("closed"), "{e:#}");
        Ok(())
    }

    #[test]
    fn internal_dates() {
        assert_eq!(internal_date("17-Jul-1996 02:44:25 -0700"), Some(837_596_665));
        assert_eq!(internal_date(" 7-Jul-1996 02:44:25 -0700"), Some(836_732_665));
        assert_eq!(internal_date("soon"), None);
    }
}

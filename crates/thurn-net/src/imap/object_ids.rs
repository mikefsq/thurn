//! RFC 8474 metadata. async-imap's high-level SELECT and FETCH results omit
//! these attributes, so consume the parsed responses through the matching tag.
use super::{Conn, uid_set};
use anyhow::{Context, Result, ensure};
use async_imap::imap_proto::{AttributeValue, MailboxDatum, Response, ResponseCode, Status};

#[derive(Default)]
pub struct Selection {
    pub exists: u32,
    pub uid_next: Option<u32>,
    pub uid_validity: Option<u32>,
    pub highest_modseq: Option<u64>,
    pub mailbox_id: Option<String>,
}

pub struct MessageIds {
    pub uid: u32,
    pub email: String,
    pub thread: Option<String>,
}

async fn command(conn: &mut Conn, cmd: &str, mut visit: impl FnMut(&Response<'_>)) -> Result<Option<(u32, u32, u32)>> {
    let tag = conn.run_command(cmd).await?;
    loop {
        let data = conn
            .read_response()
            .await?
            .context("IMAP connection closed")?;
        match data.parsed() {
            Response::Done {
                tag: got,
                status,
                outcome,
            } if got == &tag => {
                if *status == Status::No {
                    anyhow::bail!(async_imap::error::Error::No(format!("{outcome:?}")));
                }
                if *status == Status::Bad {
                    anyhow::bail!(async_imap::error::Error::Bad(format!("{outcome:?}")));
                }
                ensure!(*status == Status::Ok, "IMAP command failed: {status:?} {outcome:?}");
                use async_imap::imap_proto::rfc4315::UidSetMember::*;
                let one = |items: &[_]| match items {
                    [Uid(n)] => Some(*n),
                    [UidRange(r)] if r.start() == r.end() => Some(*r.start()),
                    _ => None,
                };
                return Ok(match &outcome.code {
                    Some(ResponseCode::CopyUid(epoch, src, dest)) => one(src).zip(one(dest)).map(|(a,b)| (*epoch,a,b)),
                    _ => None,
                });
            }
            Response::Data {
                status: Status::Bye,
                ..
            } => anyhow::bail!("IMAP server closed the session"),
            resp => visit(resp),
        }
    }
}

// Only a tagged refusal permits falling back on this connection.
fn refused(e: &anyhow::Error) -> bool {
    use async_imap::error::Error;
    matches!(e.downcast_ref::<Error>(), Some(Error::No(_) | Error::Bad(_)))
}

pub async fn enable_qresync(conn: &mut Conn) -> Result<bool> {
    let mut enabled = false;
    let result = command(conn, "ENABLE QRESYNC", |r| {
        if let Response::Capabilities(caps) = r {
            enabled |= caps.iter().any(|c| matches!(c, async_imap::imap_proto::Capability::Atom(s) if s.eq_ignore_ascii_case("QRESYNC")));
        }
    }).await;
    match result {
        Err(e) if refused(&e) => Ok(false),
        result => result.map(|_| enabled),
    }
}

#[derive(Default)]
pub struct Changes {
    pub flags: Vec<(u32, Vec<String>)>,
    pub vanished: Vec<std::ops::RangeInclusive<u32>>,
}

/// RFC 7162. Keep UID ranges compressed, including when the server no
/// longer remembers individual expunges and sends a very large range.
pub async fn changes(conn: &mut Conn, since: u64) -> Result<Option<Changes>> {
    let mut changes = Changes::default();
    let mut valid = true;
    let cmd = format!("UID FETCH 1:* (UID FLAGS) (CHANGEDSINCE {since} VANISHED)");
    let result = command(conn, &cmd, |r| match r {
        Response::Vanished { uids, .. } => changes.vanished.extend(uids.iter().cloned()),
        Response::Expunge(_) => valid = false,
        Response::Fetch(_, attrs) => {
            let mut uid = None;
            let mut flags = None;
            for a in attrs {
                match a {
                    AttributeValue::Uid(n) => uid = Some(*n),
                    AttributeValue::Flags(f) => flags = Some(f.iter().map(ToString::to_string).collect()),
                    _ => {}
                }
            }
            match uid.zip(flags) {
                Some(row) => changes.flags.push(row),
                None => valid = false,
            }
        }
        _ => {}
    }).await;
    match result {
        Err(e) if refused(&e) => Ok(None),
        result => result.map(|_| valid.then_some(changes)),
    }
}

pub async fn has_uid(conn: &mut Conn, uid: u32) -> Result<bool> {
    let mut found = false;
    command(conn, &format!("UID FETCH {uid} (UID)"), |r| {
        if let Response::Fetch(_, attrs) = r {
            found |= attrs.iter().any(|a| matches!(a, AttributeValue::Uid(n) if *n == uid));
        }
    }).await?;
    Ok(found)
}

/// Accept only the tagged mapping for the single source UID we actually copied.
pub async fn copy_uid(conn: &mut Conn, uid: u32, to: &str) -> Result<(u32, u32)> {
    ensure!(!to.contains(['\r', '\n', '\0']), "Invalid mailbox name");
    let quoted = to.replace('\\', "\\\\").replace('"', "\\\"");
    let (epoch, source, dest) = command(conn, &format!("UID COPY {uid} \"{quoted}\""), |_| {}).await?
        .context("Missing COPYUID")?;
    ensure!(source == uid && epoch > 0 && dest > 0, "Invalid COPYUID");
    Ok((epoch, dest))
}

pub async fn select(conn: &mut Conn, name: &str, condstore: bool) -> Result<Selection> {
    ensure!(!name.contains(['\r', '\n', '\0']), "Invalid mailbox name");
    let quoted = name.replace('\\', "\\\\").replace('"', "\\\"");
    let opts = if condstore { " (CONDSTORE)" } else { "" };
    let mut selected = Selection::default();
    command(conn, &format!("SELECT \"{quoted}\"{opts}"), |r| match r {
        Response::MailboxData(MailboxDatum::Exists(n)) => selected.exists = *n,
        Response::Data {
            status: Status::Ok,
            outcome,
        } => match &outcome.code {
            Some(ResponseCode::UidNext(n)) => selected.uid_next = Some(*n),
            Some(ResponseCode::UidValidity(n)) => selected.uid_validity = Some(*n),
            Some(ResponseCode::HighestModSeq(n)) => selected.highest_modseq = Some(*n),
            None => {
                // imap-proto returns unrecognised response codes in the information string.
                if let Some((code, rest)) = outcome
                    .information
                    .as_deref()
                    .and_then(|s| s.split_once(" ("))
                    && code.eq_ignore_ascii_case("[MAILBOXID")
                    && let Some((id, _)) = rest.split_once(")]")
                    && (1..=255).contains(&id.len())
                    && id.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
                {
                    selected.mailbox_id = Some(id.to_owned());
                }
            }
            _ => {}
        },
        _ => {}
    })
    .await?;
    Ok(selected)
}

pub async fn fetch(conn: &mut Conn, uids: &[u32]) -> Result<Vec<MessageIds>> {
    let mut ids = Vec::new();
    command(
        conn,
        &format!("UID FETCH {} (UID EMAILID THREADID)", uid_set(uids)),
        |r| {
            let Response::Fetch(_, attrs) = r else { return };
            let (mut uid, mut email, mut thread) = (None, None, None);
            for attr in attrs {
                match attr {
                    AttributeValue::Uid(n) => uid = Some(*n),
                    AttributeValue::EmailId(id) => email = Some(id.to_string()),
                    AttributeValue::ThreadId(id) => thread = id.as_deref().map(str::to_owned),
                    _ => {}
                }
            }
            if let (Some(uid), Some(email)) = (uid, email)
                && uids.binary_search(&uid).is_ok()
            {
                ids.push(MessageIds { uid, email, thread });
            }
        },
    )
    .await?;
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn selection_and_fetch_keep_opaque_ids_and_accept_nil_threads() -> Result<()> {
        let (client, server) = tokio::io::duplex(4096);
        let server = tokio::spawn(async move {
            let mut server = BufReader::new(server);
            for (expected, reply, completion) in [
                ("LOGIN", "", "OK login"),
                (
                    "SELECT \"a\\\"b\" (CONDSTORE)",
                    "* 3 EXISTS\r\n* OK [UIDVALIDITY 54] epoch\r\n* OK [HIGHESTMODSEQ 78] highest\r\n* OK [MAILBOXID (bOx)] stable\r\n",
                    "OK selected",
                ),
                (
                    "UID FETCH 4:5 (UID EMAILID THREADID)",
                    "* 1 FETCH (UID 4 EMAILID (aB) THREADID NIL)\r\n* 2 FETCH (THREADID (T9) UID 5 EMAILID (Ab))\r\n* 3 FETCH (UID 6 FLAGS ())\r\n",
                    "OK done",
                ),
                (
                    "UID FETCH 4 (UID EMAILID THREADID)",
                    "* 1 FETCH (UID 4 EMAILID (partial) THREADID NIL)\r\n",
                    "NO rejected",
                ),
            ] {
                let mut line = String::new();
                server.read_line(&mut line).await.unwrap();
                let (tag, cmd) = line.trim_end().split_once(' ').unwrap();
                if expected == "LOGIN" {
                    assert!(cmd.starts_with("LOGIN "));
                } else {
                    assert_eq!(cmd, expected);
                }
                server
                    .get_mut()
                    .write_all(format!("{reply}{tag} {completion}\r\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        let client = async_imap::Client::new(Box::new(client) as Box<dyn crate::imap::Io>);
        let mut conn = client.login("u", "p").await.map_err(|(e, _)| e)?;
        let mb = select(&mut conn, "a\"b", true).await?;
        assert_eq!(
            (
                mb.mailbox_id.as_deref(),
                mb.uid_validity,
                mb.highest_modseq,
                mb.exists
            ),
            (Some("bOx"), Some(54), Some(78), 3)
        );
        let ids = fetch(&mut conn, &[4, 5]).await?;
        assert_eq!(
            ids.iter()
                .map(|i| (i.uid, i.email.as_str(), i.thread.as_deref()))
                .collect::<Vec<_>>(),
            [(4, "aB", None), (5, "Ab", Some("T9"))]
        );
        assert!(fetch(&mut conn, &[4]).await.is_err());
        server.await?;
        Ok(())
    }
}

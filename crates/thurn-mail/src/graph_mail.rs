//! Submit the original MIME bytes through Graph sendMail so signatures and encryption survive
//! transport.

use crate::Paths;
use crate::compose::Built;
use crate::config::Account;
use crate::graph::client::{Graph, base};
use anyhow::{Result, bail};
use base64::Engine;
use mail_parser::MessageParser;

/// Graph takes at most 4 MB per request; the message goes base64-encoded.
const SEND_LIMIT: usize = 3 * 1024 * 1024 - 64 * 1024;

pub fn too_big(built: &Built) -> bool {
    built.message.len() > SEND_LIMIT
}

/// Graph derives recipients from message headers. Restore Bcc for submission and reject redirects
/// whose headers disagree with the envelope. Exchange strips Bcc on delivery.
fn mime_for_graph(built: &Built) -> Result<Vec<u8>> {
    let lower = |s: &str| s.trim().to_ascii_lowercase();
    let m = MessageParser::default().parse_headers(&built.message[..]).ok_or_else(|| anyhow::anyhow!("the built message can't be read back"))?;
    let mut named: Vec<String> = vec![];
    for a in [m.to(), m.cc()].into_iter().flatten() {
        named.extend(a.mailboxes().filter_map(|x| x.address()).map(lower));
    }
    let going: Vec<String> = built.recipients.iter().map(|r| lower(r)).collect();
    if let Some(stray) = named.iter().find(|n| !going.contains(n)) {
        bail!("Microsoft Graph would also send this to {stray} (it sends to the To and Cc headers): redirected messages can only go out through SMTP");
    }
    let mut bcc: Vec<&String> = going.iter().filter(|r| !named.contains(r)).collect();
    bcc.dedup();
    if bcc.is_empty() {
        return Ok(built.message.clone());
    }
    let nl = if built.message.windows(2).any(|w| w == b"\r\n") { "\r\n" } else { "\n" };
    let list = bcc.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(&format!(",{nl} "));
    let mut out = format!("Bcc: {list}{nl}").into_bytes();
    out.extend_from_slice(&built.message);
    Ok(out)
}

/// Send through Graph. Exchange files the copy in Sent Items.
pub async fn send(acct: &Account, paths: &Paths, built: &Built) -> Result<()> {
    // Everything before the request leaves the message unsent.
    let prepared = async {
        if too_big(built) {
            bail!(
                "this message is {:.1} MB; Microsoft Graph sends at most about 3 MB (set up [account.smtp] for bigger messages)",
                built.message.len() as f64 / 1048576.0
            );
        }
        let mime = mime_for_graph(built)?;
        let token = crate::oauth::graph_send_token(acct, paths).await?;
        Ok((mime, Graph::for_account(acct, token)?))
    };
    let (mime, g) = prepared.await.map_err(|e| e.context(crate::send::NotSent))?;
    let body = base64::engine::general_purpose::STANDARD.encode(&mime).into_bytes();
    let url = format!("{}/me/sendMail", base());
    g.call_raw(crate::graph::client::Operation::Post, &url, Some(("text/plain", body)), None)
        .await
        .map_err(|e| e.context(format!("sending through Microsoft Graph for {}", acct.name)))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn built(msg: &str, rcpt: &[&str]) -> Built {
        Built {
            message_id: "x@y".into(),
            message: msg.as_bytes().to_vec(),
            sent_copy: vec![],
            envelope_from: "me@x.example".into(),
            recipients: rcpt.iter().map(|s| s.to_string()).collect(),
            security_note: None,
        }
    }

    #[test]
    fn bcc_goes_back_in_and_redirects_are_refused() {
        let msg = "From: me@x.example\r\nTo: A <a@x.example>\r\nCc: b@x.example\r\nSubject: hi\r\n\r\nbody\r\n";
        assert_eq!(mime_for_graph(&built(msg, &["a@x.example", "B@x.example"])).unwrap(), msg.as_bytes());
        // Restore Bcc for Graph's header-based recipient selection.
        let out = String::from_utf8(mime_for_graph(&built(msg, &["a@x.example", "b@x.example", "hidden@y.example"])).unwrap()).unwrap();
        assert!(out.starts_with("Bcc: hidden@y.example\r\nFrom:"), "{out}");
        // Redirect headers can name people outside the delivery envelope.
        let e = mime_for_graph(&built(msg, &["new@z.example"])).unwrap_err();
        assert!(format!("{e}").contains("a@x.example"), "{e}");
    }
}

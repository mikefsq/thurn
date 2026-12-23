use super::*;
pub(super) const REQ: &str = "BEGIN:VCALENDAR\r\nMETHOD:REQUEST\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:inv1\r\nSEQUENCE:0\r\nSUMMARY:Board meeting\r\nDTSTART:20261210T220000Z\r\nDTEND:20261210T230000Z\r\nORGANIZER;CN=Alice:mailto:alice@example.com\r\nATTENDEE;CN=Me;RSVP=TRUE;PARTSTAT=NEEDS-ACTION:mailto:me@gmail.example\r\nATTENDEE;PARTSTAT=ACCEPTED:mailto:bob@example.com\r\nBEGIN:VALARM\r\nTRIGGER:-PT10M\r\nACTION:DISPLAY\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

/// Two accounts on a server whose Authentication-Results we believe, and
/// an empty store.
pub(super) fn two_accounts(tag: &str) -> (Config, Paths, Store) {
    let cfg: Config = toml::from_str(
        r#"
            [[account]]
            name = "a"
            trusted_auth = "test.example"
            [[account.identity]]
            address = "me@a.example"
            [account.imap]
            host = "h"
            user = "u"
            [account.auth]
            method = "password"
            password = "p"
            [account.cal]

            [[account]]
            name = "b"
            trusted_auth = "test.example"
            [[account.identity]]
            address = "me@b.example"
            [account.imap]
            host = "h"
            user = "u"
            [account.auth]
            method = "password"
            password = "p"
            [account.cal]

            [[dav]]
            name = "standalone"
            kind = "caldav"
            url = "https://dav.example/"
            user = "me@a.example"
            "#,
    )
    .unwrap();
    let dir = std::env::temp_dir().join(format!("thurn-invite-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir };
    let store = Store::open(&paths).unwrap();
    (cfg, paths, store)
}

/// A message with these calendar parts; `vouched`: the server's DMARC pass for the sender.
pub(super) fn invitation_mail(id: &str, from: &str, vouched: bool, parts: &[&str]) -> Vec<u8> {
    let domain = from.rsplit_once('@').unwrap().1.trim_end_matches('>');
    let auth = if vouched { format!("Authentication-Results: mx.test.example; dmarc=pass header.from={domain}\r\n") } else { String::new() };
    let mut m = format!("{auth}From: {from}\r\nTo: me@a.example\r\nSubject: Invitation\r\nMessage-ID: <{id}>\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nCome.\r\n");
    for part in parts {
        m += &format!("--b\r\nContent-Type: text/calendar; method=REQUEST\r\n\r\n{part}\r\n");
    }
    (m + "--b--\r\n").into_bytes()
}

/// Stores a message in a folder of an account, as a sync would.
pub(super) fn receive(store: &mut Store, account: &str, folder: &str, role: Option<&str>, uid: u32, raw: &[u8]) -> i64 {
    let f = store.upsert_folder(account, folder, Some("/"), role, true).unwrap();
    store.insert_headers(f, &[crate::store::parse_header(uid, raw, Some(1), raw.len() as u32, 0)]).unwrap();
    store.store_body(f, uid, raw).unwrap();
    f
}

/// The files queued from a message of an account, by part: (name, bytes).
pub(super) fn queued(paths: &Paths, store: &Store, account: &str, id: &str) -> Vec<(String, Vec<u8>)> {
    let mut out: Vec<(usize, String, Vec<u8>)> = std::fs::read_dir(paths.invites())
        .unwrap()
        .flatten()
        .filter_map(|f| {
            let name = f.file_name().to_string_lossy().to_string();
            let src = store.invite_source(&name).unwrap()?;
            (src.account == account && src.message_id == id).then(|| (src.part, name, std::fs::read(f.path()).unwrap()))
        })
        .collect();
    out.sort();
    out.into_iter().map(|(_, name, bytes)| (name, bytes)).collect()
}

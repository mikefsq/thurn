use super::*;

/// A connection that remembers which folder is selected.
pub(crate) struct Link {
    pub(super) c: Connected,
    pub(super) selected: Option<String>,
    pub(super) epoch: Option<u32>,
    pub(super) object_mailbox: Option<(u32, String)>,
    pub(super) acct: Account,
    pub(super) paths: Paths,
}

impl Link {
    pub(super) async fn open(ctx: &Ctx) -> Result<Self> {
        let mut link = Self::connect(&ctx.acct, &ctx.paths).await?;
        link.enable_changes().await?;
        Ok(link)
    }

    async fn enable_changes(&mut self) -> Result<()> {
        if self.c.qresync {
            self.c.qresync = imap::object_ids::enable_qresync(&mut self.c.session).await?;
            log::info!(account = self.acct.name.as_str(); "IMAP QRESYNC enabled={}", self.c.qresync);
        }
        Ok(())
    }

    /// The IMAP session itself (subscriptions).
    pub(crate) fn session(&mut self) -> &mut crate::imap::Conn {
        &mut self.c.session
    }

    pub(crate) async fn connect(acct: &Account, paths: &Paths) -> Result<Self> {
        let server = acct.server();
        log::info!(account = acct.name.as_str(); "connecting to {server}");
        let c = imap::connect(acct, paths).await.with_context(|| format!("connecting to {server}"))?;
        log::info!(account = acct.name.as_str(); "connected (CONDSTORE {})", if c.condstore { "yes" } else { "no" });
        Ok(Self { c, selected: None, epoch: None, object_mailbox: None, acct: acct.clone(), paths: paths.clone() })
    }

    /// Reconnect and reselect the folder after a parse error leaves the IMAP session state
    /// unknown.
    pub(super) async fn reconnect(&mut self) -> Result<()> {
        let folder = self.selected.take();
        let epoch = self.epoch.take();
        log::info!(account = self.acct.name.as_str(); "reconnecting");
        self.c = imap::connect(&self.acct, &self.paths).await.context("reconnecting")?;
        self.enable_changes().await?;
        if let Some(f) = folder {
            self.select(&f).await?;
            anyhow::ensure!(self.epoch == epoch && epoch.is_some(), "Mailbox changed during reconnect");
        }
        Ok(())
    }

    /// BODYSTRUCTUREs for a batch; UIDs whose structure can't be read (after
    /// narrowing down in pieces) are returned separately.
    pub(super) async fn fetch_structures(&mut self, batch: &[u32]) -> Result<(Vec<(u32, crate::partial::Node)>, Vec<u32>)> {
        let read = |f: Vec<Fetch>| -> Vec<(u32, crate::partial::Node)> {
            f.iter().filter_map(|f| Some((f.uid?, to_node(f.bodystructure()?)))).collect()
        };
        let first = match self.uid_fetch(&uid_set(batch), "(UID BODYSTRUCTURE)").await {
            Ok(f) => return Ok((read(f), vec![])),
            Err(e) if network::interrupted(&e) => return Err(e),
            Err(e) => e,
        };
        log::warn!(account = self.acct.name.as_str(), imap_error = brief(&first);
            "Structure of {} messages failed, narrowing down", batch.len());
        let (mut ok, mut bad) = (vec![], vec![]);
        for piece in batch.chunks(HEADER_RETRY_CHUNK) {
            self.reconnect().await?;
            match self.uid_fetch(&uid_set(piece), "(UID BODYSTRUCTURE)").await {
                Ok(f) => ok.extend(read(f)),
                Err(e) if network::interrupted(&e) => return Err(e),
                Err(_) => {
                    // Fall back to a full download only for the individual messages that fail to
                    // parse.
                    self.reconnect().await?;
                    for &uid in piece {
                        match self.uid_fetch(&uid.to_string(), "(UID BODYSTRUCTURE)").await {
                            Ok(f) => ok.extend(read(f)),
                            Err(e) if network::interrupted(&e) => return Err(e),
                            Err(e) => {
                                log::warn!(account = self.acct.name.as_str(), imap_error = brief(&e);
                                    "UID {uid}: structure unreadable, downloading it whole");
                                bad.push(uid);
                                self.reconnect().await?;
                            }
                        }
                    }
                }
            }
        }
        Ok((ok, bad))
    }

    /// Retry failed header batches in smaller groups, then omit BODYSTRUCTURE if the response
    /// remains unreadable.
    pub(super) async fn fetch_headers(&mut self, name: &str, chunk: &[u32]) -> Result<Vec<Fetch>> {
        let first = match self.uid_fetch(&uid_set(chunk), HEADER_QUERY).await {
            Ok(f) => return Ok(f),
            Err(e) if network::interrupted(&e) => return Err(e),
            Err(e) => e,
        };
        log::warn!(
            account = self.acct.name.as_str(), folder = name, imap_error = brief(&first); "Headers of UIDs {}-{} failed, retrying in pieces",
            chunk[0],
            chunk[chunk.len() - 1]
        );
        let mut out = vec![];
        for piece in chunk.chunks(HEADER_RETRY_CHUNK) {
            self.reconnect().await?;
            match self.uid_fetch(&uid_set(piece), HEADER_QUERY).await {
                Ok(f) => out.extend(f),
                Err(e) if network::interrupted(&e) => return Err(e),
                Err(e) => {
                    log::warn!(
                        account = self.acct.name.as_str(), folder = name, imap_error = brief(&e); "UIDs {}-{} failed again, fetching them without their structure",
                        piece[0],
                        piece[piece.len() - 1]
                    );
                    self.reconnect().await?;
                    out.extend(self.uid_fetch(&uid_set(piece), HEADER_QUERY_PLAIN).await.with_context(|| {
                        format!("fetching headers of UIDs {}-{}", piece[0], piece[piece.len() - 1])
                    })?);
                }
            }
        }
        Ok(out)
    }

    pub(super) async fn select(&mut self, name: &str) -> Result<imap::object_ids::Selection> {
        self.selected = None;
        self.epoch = None;
        self.object_mailbox = None;
        let mb = if self.c.objectid {
            imap::object_ids::select(&mut self.c.session, name, self.c.condstore).await
                .with_context(|| format!("selecting {name}"))?
        } else {
            let m = if self.c.condstore {
                self.c.session.select_condstore(name).await
            } else {
                self.c.session.select(name).await
            }.with_context(|| format!("selecting {name}"))?;
            imap::object_ids::Selection {
                exists: m.exists, uid_next: m.uid_next, uid_validity: m.uid_validity, highest_modseq: m.highest_modseq, mailbox_id: None,
            }
        };
        self.object_mailbox = mb.uid_validity.zip(mb.mailbox_id.clone());
        self.epoch = mb.uid_validity;
        self.selected = Some(name.to_string());
        Ok(mb)
    }

    pub(super) async fn ensure_selected(&mut self, name: &str) -> Result<()> {
        if self.selected.as_deref() != Some(name) {
            self.select(name).await?;
        }
        Ok(())
    }

    pub(super) async fn check_epoch(&mut self, folder: &str, epoch: u32) -> Result<()> {
        self.ensure_selected(folder).await?;
        if epoch == 0 || self.epoch != Some(epoch) {
            self.selected = None;
            self.epoch = None;
            anyhow::bail!(FolderChanged(folder.to_owned()));
        }
        Ok(())
    }

    /// UIDs in a folder whose text contains all the words (server-side).
    pub(crate) async fn search_text(&mut self, folder: &str, words: &[String]) -> Result<Vec<u32>> {
        self.ensure_selected(folder).await?;
        let terms: Vec<String> = words.iter().map(|w| format!("TEXT \"{}\"", w.replace(['\\', '"'], ""))).collect();
        let found = imap::replies::uid_search(&mut self.c.session, &format!("CHARSET UTF-8 {}", terms.join(" "))).await?;
        Ok(found.into_iter().collect())
    }

    /// The whole message, exactly as the server has it.
    pub(crate) async fn fetch_full(&mut self, folder: &str, uid: u32) -> Result<Vec<u8>> {
        self.ensure_selected(folder).await?;
        let fetches = self.uid_fetch(&uid.to_string(), "(UID BODY.PEEK[])").await?;
        Ok(fetches.iter().filter(|f| f.uid == Some(uid)).find_map(|f| f.body()).context("message is gone on the server")?.to_vec())
    }

    pub(super) async fn uid_fetch(&mut self, set: &str, query: &str) -> Result<Vec<Fetch>> {
        let mut out = Vec::new();
        imap::replies::uid_fetch(&mut self.c.session, set, query, |f| out.push(f)).await?;
        Ok(out)
    }

    /// Fetch message content, keeping at most `limit` bytes. The server chose the sizes that
    /// planned the batch, so a server that sends far more is refused. The rest of its reply is
    /// still read, and discarded, so the connection stays usable.
    pub(super) async fn uid_fetch_limited(&mut self, set: &str, query: &str, limit: u64) -> Result<Vec<Fetch>> {
        let (mut out, mut total) = (Vec::new(), 0u64);
        imap::replies::uid_fetch(&mut self.c.session, set, query, |f| {
            total += [f.header(), f.body(), f.text()].into_iter().flatten().map(|b| b.len() as u64).sum::<u64>();
            if total <= limit { out.push(f); }
        }).await?;
        anyhow::ensure!(total <= limit, "The IMAP server sent {} MiB for messages it listed as {} MiB", total >> 20, limit >> 20);
        Ok(out)
    }

    // The streaming uid_store/uid_expunge adapters discard tagged NO and BAD.
    // A drained stream therefore cannot acknowledge an edit.
    pub(super) async fn store_op(&mut self, set: &str, op: &str, flags: &str) -> Result<()> {
        self.c.session.run_command_and_check_ok(format!("UID STORE {set} {op}FLAGS.SILENT ({flags})")).await?;
        Ok(())
    }

}

#[derive(Debug)]
pub(super) struct FolderChanged(pub(super) String);
impl std::fmt::Display for FolderChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} changed on the server. Sync it before trying again.", self.0)
    }
}
impl std::error::Error for FolderChanged {}

impl IndexedRemote for Link {
    async fn connect(acct: &Account, paths: &Paths) -> Result<Self> { Self::connect(acct, paths).await }
}

/// A folder name as IMAP wants it (modified UTF-7, RFC 3501 5.1.3).
fn imap_utf7(name: &str) -> String {
    use base64::Engine;
    let mut out = String::new();
    let mut wide: Vec<u16> = vec![];
    let flush = |wide: &mut Vec<u16>, out: &mut String| {
        if !wide.is_empty() {
            let bytes: Vec<u8> = wide.iter().flat_map(|u| u.to_be_bytes()).collect();
            let b = base64::engine::general_purpose::STANDARD_NO_PAD.encode(bytes).replace('/', ",");
            out.push('&');
            out.push_str(&b);
            out.push('-');
            wide.clear();
        }
    };
    for c in name.chars() {
        if (' '..='~').contains(&c) {
            flush(&mut wide, &mut out);
            if c == '&' {
                out.push_str("&-");
            } else {
                out.push(c);
            }
        } else {
            wide.extend(c.encode_utf16(&mut [0; 2]).iter());
        }
    }
    flush(&mut wide, &mut out);
    out
}

fn imap_folder_path(full: &str, name: &str) -> Result<String> {
    let parent = full.strip_suffix(name).context("folder path does not end with the new name")?;
    Ok(format!("{parent}{}", imap_utf7(name)))
}

impl Remote for Link {
    async fn matches_uidvalidity(&mut self, folder: &str, epoch: u32) -> Result<bool> {
        Ok(self.select(folder).await?.uid_validity == Some(epoch))
    }

    async fn fetch_message(&mut self, t: &CapturedTarget) -> Result<Vec<u8>> {
        self.check_epoch(&t.name, t.epoch()?).await?;
        self.fetch_full(&t.name, t.uid).await
    }

    async fn edit(&mut self, store: &mut Store, targets: &[CapturedTarget], delta: &EditDelta) -> Result<()> {
        let Some(first) = targets.first() else { return Ok(()) };
        anyhow::ensure!(targets.iter().all(|t| t.folder == first.folder && t.identity == first.identity), "Mixed IMAP generations");
        self.check_epoch(&first.name, first.epoch()?).await?;
        let set = uid_set(&targets.iter().map(|t| t.uid).collect::<Vec<_>>());
        for (op, adding) in [("+", true), ("-", false)] {
            let applied = match delta {
                EditDelta::Flags(add, rem) => {
                    let bits = if adding { *add } else { *rem };
                    if bits == 0 { continue; }
                    self.store_op(&set, op, &flag_names(bits)).await?;
                    if adding { EditDelta::Flags(bits, 0) } else { EditDelta::Flags(0, bits) }
                }
                EditDelta::Keywords(add, rem) => {
                    let keys: Vec<_> = (if adding { add } else { rem }).iter()
                        .filter(|k| self.acct.validate_keyword(k).is_ok()).cloned().collect();
                    if keys.is_empty() { continue; }
                    self.store_op(&set, op, &keys.join(" ")).await?;
                    if adding { EditDelta::Keywords(keys, vec![]) } else { EditDelta::Keywords(vec![], keys) }
                }
            };
            store.ack(targets, &applied)?;
        }
        Ok(())
    }

    async fn move_msg(&mut self, t: &CapturedTarget, to: &str, explicit: bool) -> Result<()> {
        self.move_to(t, to, explicit).await
    }

    async fn delete_msg(&mut self, t: &CapturedTarget) -> Result<()> {
        self.expunge_uid(t).await
    }

    async fn append(&mut self, folder: &str, raw: &[u8], flags: u8, date: i64) -> Result<()> {
        let date = append_date(date);
        let flags = format!("({})", flag_names(flags));
        Ok(self.c.session.append(folder, Some(&flags), date.as_deref(), raw).await?)
    }

    async fn delete_msgs(&mut self, targets: &[CapturedTarget]) -> Result<()> {
        let Some(first) = targets.first() else { return Ok(()) };
        self.check_epoch(&first.name, first.epoch()?).await?;
        let uids: Vec<_> = targets.iter().map(|t| t.uid).collect();
        for chunk in uids.chunks(500) {
            let set = uid_set(chunk);
            self.store_op(&set, "+", &flag_names(store::DELETED)).await?;
            if self.c.uidplus {
                self.c.session.run_command_and_check_ok(format!("UID EXPUNGE {set}")).await?;
            }
        }
        if !self.c.uidplus {
            // EXPUNGE includes messages marked deleted by other clients.
            self.c.session.run_command_and_check_ok("EXPUNGE").await?;
        }
        Ok(())
    }

    async fn create_folder(&mut self, _parent: Option<&str>, name: &str, full: &str) -> Result<()> {
        let wire_name = imap_folder_path(full, name)?;
        self.c.session.create(&wire_name).await?;
        let _ = self.c.session.subscribe(&wire_name).await;
        Ok(())
    }

    async fn rename_folder(&mut self, folder: &str, name: &str, full: &str) -> Result<()> {
        let wire_name = imap_folder_path(full, name)?;
        if self.selected.as_deref() == Some(folder) && !folder.eq_ignore_ascii_case("INBOX") {
            // CLOSE expunges mail other clients marked \Deleted. Leave folder by SELECT.
            self.select("INBOX").await?;
        }
        self.c.session.rename(folder, &wire_name).await?;
        let _ = self.c.session.unsubscribe(folder).await;
        let _ = self.c.session.subscribe(&wire_name).await;
        Ok(())
    }

    async fn delete_folder(&mut self, folder: &str) -> Result<()> {
        if self.selected.as_deref() == Some(folder) {
            self.c.session.close().await?;
            self.selected = None;
            self.epoch = None;
        }
        self.c.session.delete(folder).await?;
        let _ = self.c.session.unsubscribe(folder).await;
        Ok(())
    }
}

pub(super) fn flag_names(flags: u8) -> String {
    [(store::SEEN, "\\Seen"), (store::ANSWERED, "\\Answered"), (store::FLAGGED, "\\Flagged"), (store::DELETED, "\\Deleted"), (store::DRAFT, "\\Draft"), (store::FORWARDED, "$Forwarded")]
        .iter()
        .filter(|(f, _)| flags & f != 0)
        .map(|(_, n)| *n)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parser input may contain entire messages. Keep only a private reference.
pub(crate) fn brief(e: &anyhow::Error) -> String {
    let full = format!("{e:#}");
    let Some((_, input)) = full.split_once("input: [") else { return full };
    format!("Unreadable IMAP response [reference {}]", crate::logging::request_ref(input))
}

// IMAP dates on the wire use English month names. Keep timestamps in Unix
// seconds everywhere outside the protocol adapter.
fn append_date(ts: i64) -> Option<String> {
    if ts <= 0 { return None; }
    let t = jiff::Timestamp::from_second(ts).ok()?;
    Some(format!("\"{}\"", t.strftime("%d-%b-%Y %H:%M:%S +0000")))
}

#[test]
fn unreadable_responses_keep_only_a_reference() {
    let parser = brief(&anyhow::anyhow!("input: [65, 66, 67]"));
    assert!(parser.contains("reference") && !parser.contains("ABC") && !parser.contains("65, 66"));
}

#[test]
fn imap_dates_use_utc_seconds() {
    let ts = "2026-03-01T00:30:00+05:30".parse::<jiff::Timestamp>().unwrap().as_second();
    assert_eq!(imap_date(ts), "28-Feb-2026");
    assert_eq!(append_date(ts).as_deref(), Some("\"28-Feb-2026 19:00:00 +0000\""));
    assert_eq!(append_date(0), None);
    assert_eq!(append_date(i64::MAX), None);
}

pub(super) fn imap_date(ts: i64) -> String {
    jiff::Timestamp::from_second(ts).unwrap_or_default().strftime("%d-%b-%Y").to_string()
}

#[cfg(test)]
mod utf7_tests {
    #[test]
    fn nested_names_preserve_the_listed_parent() {
        assert_eq!(super::imap_folder_path("Entw&APw-rfe/Neu & Alt", "Neu & Alt").unwrap(), "Entw&APw-rfe/Neu &- Alt");
    }

    #[test]
    fn modified_utf7() {
        assert_eq!(super::imap_utf7("Sent & Old"), "Sent &- Old");
        assert_eq!(super::imap_utf7("Entwürfe"), "Entw&APw-rfe");
        assert_eq!(super::imap_utf7("台北"), "&U,BTFw-");
    }
}

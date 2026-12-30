use super::*;

impl Invite {
    /// Called by the reader worker, never for an external file.
    pub fn check_message(&mut self, cfg: &Config, store: &Store, row: i64) {
        self.checked = Some(self.verify_selected(cfg, store, row).map(|source| (row, source)).map_err(|e| e.to_string()));
    }

    /// The server-confirmed sender of the message this invitation came from.
    pub fn verified_sender(&self) -> Option<&str> {
        self.evidence().ok().map(|(_, source)| source.sender.as_str())
    }

    pub(super) fn verify_selected(&self, cfg: &Config, store: &Store, row: i64) -> Result<Source, SourceError> {
        let src = self.part.as_ref().ok_or("Missing complete invitation or Message-ID")?;
        if src.account != self.receiving_account || store.account_of(row).map_err(retry)?.as_ref() != Some(&src.account) {
            return Err("The receiving account changed".into());
        }
        verify_message(cfg, store, src, Some((row, self)))
    }

    pub(super) fn evidence(&self) -> Result<&(i64, Source)> {
        self.checked.as_ref().context("Open the original message in the receiving account")?
            .as_ref().map_err(|reason| anyhow::anyhow!("{reason}"))
    }

    pub fn check_change(&self, cfg: &Config, object: &Object) -> Result<()> {
        let (_, source) = self.evidence()?;
        agreement(cfg, object, self, source)?;
        match self.method.as_str() {
            "REPLY" => { reply_update(object, self, &source.sender)?; }
            "CANCEL" => anyhow::ensure!(current_revision(self, object, false)?, "This cancellation is older than the stored event"),
            "COUNTER" => {}
            _ => bail!("Expected a cancellation, reply or proposed time"),
        }
        Ok(())
    }
}

/// Receiving account and server-authenticated sender of a verified invitation.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Source {
    pub(super) account: String,
    /// Lower case.
    pub(super) sender: String,
}

#[derive(Debug, PartialEq)]
pub(super) enum SourceError { Manual(String), Retry(String) }

impl From<String> for SourceError {
    fn from(reason: String) -> Self { Self::Manual(reason) }
}
impl From<&str> for SourceError {
    fn from(reason: &str) -> Self { Self::Manual(reason.into()) }
}

pub(super) fn retry(e: anyhow::Error) -> SourceError { SourceError::Retry(format!("{e:#}")) }

/// Verify the exact queued bytes against the recorded digest and original MIME part in the
/// receiving account. Require an authenticated sender and exclude Junk, Trash, Sent and Drafts.
pub(super) fn verify_source(cfg: &Config, store: &Store, file: &str, queued: &[u8]) -> std::result::Result<Source, SourceError> {
    let src = store.invite_source(file).map_err(retry)?.ok_or("it was queued before sources were recorded")?;
    if crate::store::digest(queued) != src.sha256 {
        return Err("the queued file is not what was recorded for it".into());
    }
    verify_message(cfg, store, &src, None)
}

fn verify_message(cfg: &Config, store: &Store, src: &InviteSource, mut selected: Option<(i64, &Invite)>) -> Result<Source, SourceError> {
    let acct = cfg.account(&src.account).map_err(|_| format!("its account {:?} is gone", src.account))?;
    let trust = crate::checks::trust_for(acct);
    let found = store.messages_with_id(&src.account, &src.message_id).map_err(retry)?;
    if found.is_empty() {
        return Err("its message is no longer in the account".into());
    }
    let mut sender: Option<String> = None;
    for (id, role) in found {
        if let Some(role @ ("junk" | "trash" | "sent" | "drafts")) = role.as_deref() {
            return Err(format!("its message is in the {role} folder").into());
        }
        // A missing local body cannot establish the invitation's provenance.
        let Some(raw) = store.load_body(id).map_err(retry)? else { continue };
        let mime = crate::attachments::PreviewMime::for_index(&raw);
        let msg = mail_parser::MessageParser::default().parse(mime.raw()).ok_or("its message can't be read")?;
        let part = msg.root().parts().nth(src.part).ok_or("its message doesn't have the recorded part")?;
        if crate::store::digest(&thurn_render::mime::contents(&part)) != src.sha256 {
            return Err("the calendar part of its message is not what was recorded".into());
        }
        if let Some((_, inv)) = selected.filter(|(row, _)| *row == id) {
            let Some(InvitationPreview::Complete(original)) = parsed_calendar_part(&msg, &src.account, false) else {
                return Err("The original invitation is incomplete".into());
            };
            if original.part.as_ref() != Some(src) || original.ical != inv.ical || original.method != inv.method || original.uid != inv.uid {
                return Err("The invitation changed".into());
            }
            selected = None;
        }
        let from = crate::checks::verified_sender(&msg, &trust).ok_or("the account's server didn't confirm who sent its message")?;
        match &sender {
            Some(s) if *s != from => return Err("messages with its Message-ID come from different senders".into()),
            _ => sender = Some(from),
        }
    }
    if selected.is_some() { return Err("The selected message is no longer available".into()); }
    Ok(Source { account: src.account.clone(), sender: sender.ok_or_else(|| SourceError::Retry("Its message is not downloaded".into()))? })
}

pub(super) fn agreement(cfg: &Config, o: &Object, inv: &Invite, source: &Source) -> Result<()> {
    let organizer = organizer_of(o);
    let saved = o.ical.children_named("VEVENT").filter(|e| e.text("UID") == inv.uid);
    anyhow::ensure!(!organizer.is_empty() && saved.chain(inv.ical.children_named("VEVENT")).all(|e| {
        let mut organizers = e.all("ORGANIZER").map(Person::of);
        organizers.next().is_some_and(|p| p.email.eq_ignore_ascii_case(&organizer)) && organizers.next().is_none()
    }), "The organizer differs from the saved invitation");
    let mine = cfg.mail_accounts().any(|a| a.is_me(&organizer));
    let one_attendee = |e: &Component| e.all("ATTENDEE").map(Person::of).filter(|p| p.email.eq_ignore_ascii_case(&source.sender)).count() == 1;
    if inv.method == "REPLY" {
        anyhow::ensure!(mine && inv.ical.children_named("VEVENT").all(one_attendee),
            "The verified sender must be an attendee replying to your event");
    } else if inv.method == "COUNTER" {
        anyhow::ensure!(mine && inv.ical.children_named("VEVENT").all(one_attendee)
            && o.ical.children_named("VEVENT").any(|e| e.text("UID") == inv.uid && one_attendee(e)),
            "The verified sender must be an attendee of your event proposing a new time");
    } else {
        anyhow::ensure!(!mine && source.sender.eq_ignore_ascii_case(&organizer), "Sender not confirmed as the organizer ({organizer})");
    }
    Ok(())
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self { Self::Manual(reason) | Self::Retry(reason) => f.write_str(reason) }
    }
}

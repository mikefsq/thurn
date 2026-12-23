//! Create drafts for new messages, replies, and forwards. Select a sending identity,
//! support plain-text editing in `$EDITOR`, and build MIME messages.

use crate::crypto::Security;
use crate::config::{Config, Format};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use anyhow::{Context, Result, bail};
use mail_builder::MessageBuilder;
use mail_builder::headers::Header as _;
use mail_builder::headers::address::Address as MbAddress;
use mail_builder::headers::date::Date;
use mail_parser::{MessageParser, MimeHeaders};
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq)]
pub struct Addr {
    pub name: Option<String>,
    pub email: String,
}

impl std::fmt::Display for Addr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.name {
            Some(n) if !n.is_empty() => {
                let needs_quotes = n.contains(|c: char| ",;:<>@\"()[]\\".contains(c));
                if needs_quotes {
                    write!(f, "\"{}\" <{}>", n.replace('\\', "\\\\").replace('"', "\\\""), self.email)
                } else {
                    write!(f, "{n} <{}>", self.email)
                }
            }
            _ => f.write_str(&self.email),
        }
    }
}

/// Attachments retained from the source message during forwarding.
#[derive(Clone, Debug)]
pub struct Carried {
    pub name: String,
    pub content_type: String,
    pub data: Vec<u8>,
}

/// Stored message retained by the composer when switching reply modes.
#[derive(Clone, Debug)]
pub struct OriginalMessage {
    pub account: String,
    pub folder_role: Option<String>,
    pub raw: Vec<u8>,
}

/// A sent action belongs to the source account even if another identity sends it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SentAction { Reply = 1, Forward = 2 }

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct MessageOrigin {
    pub account: String,
    pub message_id: String,
    pub action: SentAction,
}

impl MessageOrigin {
    fn from_message(account: &str, raw: &[u8], action: SentAction) -> Option<Self> {
        let msg = MessageParser::default().parse_headers(raw)?;
        Some(Self { account: account.into(), message_id: msg.message_id()?.to_owned(), action })
    }
}

/// Editor input only. Never serialize sender HTML directly into an outgoing message.
#[derive(Clone, Debug)]
pub struct RichQuote {
    pub plain: String,
    pub html: String,
}

fn inline_images<'a>(msg: &'a mail_parser::Message<'a>, html: &str) -> Vec<(&'a str, &'a mail_parser::MessagePart<'a>)> {
    if !html.contains("cid:") { return Vec::new(); }
    let clean = thurn_render::browser::for_editor(html);
    msg.parts.iter().filter_map(|part| {
        let id = part.content_id()?.trim_matches(['<', '>']);
        let ct = part.content_type()?;
        if !ct.ctype().eq_ignore_ascii_case("image") || id.is_empty()
            || part.content_disposition().is_some_and(|d| d.is_attachment())
            || !clean.contains(&format!("src=\"cid:{}\"", thurn_render::browser::escape(id))) {
            return None;
        }
        Some((id, part))
    }).collect()
}

fn original_format(msg: &mail_parser::Message) -> Format {
    if msg.html_body.iter().any(|&i| msg.parts.get(i as usize).is_some_and(|p| matches!(p.body, mail_parser::PartType::Html(_)))) {
        Format::Rich
    } else {
        Format::Plain
    }
}

/// Identity of a stored draft across index rebuilds.
#[derive(Clone, Debug)]
pub struct DraftSource {
    pub account: String,
    pub message_id: Option<String>,
    pub digest: String,
}

#[derive(Clone, Debug)]
pub struct Draft {
    pub account: String,
    pub from: Addr,
    pub to: Vec<Addr>,
    pub cc: Vec<Addr>,
    pub bcc: Vec<Addr>,
    pub subject: String,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub body: String,
    pub attachments: Vec<PathBuf>,
    /// Attachment paths recorded in a saved draft. The header is not authenticated (anyone who
    /// can write the Drafts folder can add one), so these files are never read: the user attaches
    /// each again or removes it before sending.
    pub unresolved: Vec<PathBuf>,
    pub shared: Vec<crate::sharing::Pending>,
    pub carried: Vec<Carried>,
    /// Local source row to mark Answered after sending.
    pub answers: Option<i64>,
    pub origin: Option<MessageOrigin>,
    /// Signing and encryption choices exposed in the editor's Security field.
    pub security: Security,
    /// The message or saved draft supplied a security policy of its own.
    pub message_security: bool,
    /// Rich text: the HTML version (sent with `body` as the plain-text
    /// alternative). None: plain text only.
    pub html: Option<String>,
    /// Set only for a new reply or forward, including selection-only replies.
    pub original_format: Option<Format>,
    /// Zero-based initial insertion line. Rich mode removes quote prefixes, so byte offsets differ.
    pub reply_line: usize,
    pub rich_quote: Option<Box<RichQuote>>,
    /// Replace the source draft after saving or sending its edited copy.
    pub replaces: Option<DraftSource>,
    /// Store scheduled Unix time in draft-only X-Thurn-Send-At.
    pub send_at: Option<i64>,
    /// Replies to these instead of From.
    pub reply_to: Vec<Addr>,
    pub priority: Priority,
    /// Pictures in the rich text (`name` is the Content-ID the HTML uses as cid:).
    pub inline: Vec<Carried>,
    /// Draft-only X-Thurn-Compose-Id identifies one composition across edits, retries and
    /// reopening. Failed sends replace only the recovery copy with that ID.
    pub compose_id: String,
    /// Current sending preference. Never taken from a message or saved in a draft.
    pub(crate) user_agent: bool,
}

/// X-Priority / Importance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[repr(i8)]
pub enum Priority {
    Low = -1,
    #[default]
    Normal = 0,
    High = 1,
}

impl Priority {
    pub fn of(raw: &[u8]) -> Self {
        let Some(m) = MessageParser::default().parse_headers(raw) else { return Self::Normal };
        Self::from_message(&m)
    }

    pub(crate) fn from_message(m: &mail_parser::Message<'_>) -> Self {
        Self::from_fields(m.header_raw("X-Priority"), m.header_raw("Importance"), m.header_raw("Priority"))
    }

    pub(crate) fn from_fields(x: Option<&str>, importance: Option<&str>, priority: Option<&str>) -> Self {
        let x = x.and_then(|v| v.trim_start().chars().next());
        let level = importance.or(priority).unwrap_or_default().trim();
        if matches!(x, Some('1' | '2')) || level.eq_ignore_ascii_case("high") || level.eq_ignore_ascii_case("urgent") {
            Self::High
        } else if matches!(x, Some('4' | '5')) || level.eq_ignore_ascii_case("low") || level.eq_ignore_ascii_case("non-urgent") {
            Self::Low
        } else {
            Self::Normal
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::High => "high",
            Self::Low => "low",
        }
    }
}

/// Format a scheduled send time in the local time zone.
pub fn fmt_send_at(t: i64) -> String {
    crate::format_local(t, "%Y-%m-%d %H:%M")
}

/// Read a send-later time: empty (send now), "2026-12-03 08:00" (local),
/// or "+30m", "+2h", "+1d" from now.
fn parse_send_at(v: &str, now: jiff::Timestamp) -> Result<Option<i64>> {
    let v = v.trim();
    if v.is_empty() {
        return Ok(None);
    }
    let at = if let Some(rel) = v.strip_prefix('+') {
        let (n, unit) = crate::config::number_unit(rel).context("Send-At: use +30m, +2h or +1d")?;
        let n = i64::try_from(n).context("Send-At: out of range")?;
        let secs = match unit {
            "m" => 60,
            "h" => 3600,
            "d" => 86_400,
            _ => bail!("Send-At: {v:?}: like +30m, +2h or +1d"),
        };
        let delta = n.checked_mul(secs).context("Send-At: out of range")?;
        now.checked_add(jiff::SignedDuration::from_secs(delta)).context("Send-At: out of range")?.as_second()
    } else {
        let t = jiff::civil::DateTime::strptime("%Y-%m-%d %H:%M", v).with_context(|| format!("Send-At: {v:?}: like 2026-12-03 08:00"))?;
        crate::calendar::Tz::LOCAL.strict(t).with_context(|| format!("Send-At: {v:?}: no such local time"))?.as_second()
    };
    if at <= now.as_second() {
        bail!("Send-At: {v} has already passed");
    }
    Ok(Some(at))
}

const SEND_AT_HEADER: &str = "X-Thurn-Send-At";
const SECURITY_HEADER: &str = "X-Thurn-Security";
const COMPOSE_ID_HEADER: &str = "X-Thurn-Compose-Id";
/// One per attachment whose file was gone when the draft was saved
/// (percent-encoded path). Reopening restores it, still missing.
const MISSING_HEADER: &str = "X-Thurn-Missing-Attachment";
/// Draft-only headers: never sent, forwarded or redirected.
const ORIGIN_HEADER: &str = "X-Thurn-Message-Origin";
const PRIVATE_HEADERS: [&str; 5] = [SEND_AT_HEADER, SECURITY_HEADER, COMPOSE_ID_HEADER, MISSING_HEADER, ORIGIN_HEADER];

use crate::platform::filesystem::{decode_path, encode_path};

fn new_compose_id() -> Result<String> {
    random_hex(12)
}

const DRAFT_REVIEW_NOTICE: &str = "Needs review. Check signing and encryption before scheduling this draft again.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DraftSchedule {
    Scheduled(i64),
    NeedsReview,
    Submitting,
    Accepted,
    Uncertain,
}

impl DraftSchedule {
    pub fn notice(self) -> Option<&'static str> {
        match self {
            Self::Scheduled(_) => None,
            Self::NeedsReview => Some(DRAFT_REVIEW_NOTICE),
            Self::Submitting => Some("Submission in progress. Editing is unavailable."),
            Self::Accepted => Some("Sent. Draft cleanup is pending."),
            Self::Uncertain => Some("Delivery is uncertain. Check Sent and the outgoing server before sending another copy."),
        }
    }
}

pub fn draft_schedule(raw: &[u8]) -> Option<DraftSchedule> {
    let msg = MessageParser::default().parse_headers(raw)?;
    let at = msg.header_raw(SEND_AT_HEADER)?.trim().parse().ok()?;
    if msg.header_raw(SECURITY_HEADER).is_some_and(|s| !s.trim().is_empty()) {
        Some(DraftSchedule::Scheduled(at))
    } else {
        Some(DraftSchedule::NeedsReview)
    }
}

/// Scheduled delivery time for drafts eligible for automatic submission.
fn send_at_of(raw: &[u8]) -> Option<i64> {
    match draft_schedule(raw)? {
        DraftSchedule::Scheduled(at) => Some(at),
        _ => None,
    }
}

#[derive(Debug)]
pub struct Built {
    pub message_id: String,
    /// What recipients get: no Bcc header.
    pub message: Vec<u8>,
    /// Keep Bcc recipients in the sender's copy.
    pub sent_copy: Vec<u8>,
    pub envelope_from: String,
    pub recipients: Vec<String>,
    /// User-visible summary of the protection actually applied.
    pub security_note: Option<String>,
}

/// Select the signature by From address and prepend the standard signature separator.
pub fn signature_block(cfg: &Config, account: &str, from: &str) -> String {
    cfg.account(account)
        .ok()
        .and_then(|a| a.identity(from))
        .and_then(|i| cfg.signature_for(i))
        .map(|(s, _)| format!("-- \n{}", s.trim_end()))
        .unwrap_or_default()
}

/// Replace the old identity's signature or add it after the reply area.
fn swap_signature(body: &str, old: &str, new: &str, below: bool) -> String {
    if !old.is_empty() && body.contains(old) {
        return body.replacen(old, new, 1);
    }
    if new.is_empty() {
        return body.into();
    }
    if below {
        return format!("{body}\n\n{new}\n");
    }
    with_signature(new, body.trim_start_matches('\n'))
}

/// Leave space for new text above the signature and place quoted or forwarded content below it.
fn with_signature(sig: &str, rest: &str) -> String {
    match (sig.is_empty(), rest.is_empty()) {
        (true, true) => String::new(),
        (true, false) => format!("\n\n{rest}"),
        (false, true) => format!("\n\n{sig}\n"),
        (false, false) => format!("\n\n{sig}\n\n{rest}"),
    }
}

/// The attachments of a message, to carry into a new one (not signatures).
fn carried_of(msg: &mail_parser::Message, inline: &[(&str, &mail_parser::MessagePart)]) -> Vec<Carried> {
    msg.attachments()
        .filter(|a| !inline.iter().any(|(_, part)| std::ptr::eq(*a, *part)))
        .map(|a| Carried {
            name: a.attachment_name().unwrap_or("attachment").to_string(),
            content_type: a
                .content_type()
                .map(|c| format!("{}/{}", c.ctype(), c.subtype().unwrap_or("octet-stream")))
                .unwrap_or_else(|| "application/octet-stream".into()),
            data: a.contents().to_vec(),
        })
        .filter(|c| {
            let t = c.content_type.to_ascii_lowercase();
            !["application/pgp-signature", "application/pkcs7-signature", "application/x-pkcs7-signature", "application/pgp-encrypted"].contains(&t.as_str())
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ReplyKind {
    Sender,
    All,
    /// Address a list reply using List-Post.
    List,
}

/// What a mailing list's headers offer (RFC 2369).
#[derive(Debug, Default, PartialEq)]
pub struct ListInfo {
    /// Where posts go (List-Post mailto:).
    pub post: Option<String>,
    /// List-Unsubscribe: mailto: and https: addresses, as given.
    pub unsubscribe: Vec<String>,
    /// List identifier for display.
    pub id: Option<String>,
}

/// The <…> entries of a List-* header.
fn angle_list(v: &str) -> Vec<String> {
    v.split('<').skip(1).filter_map(|p| p.split_once('>').map(|(u, _)| u.trim().to_string())).filter(|u| !u.is_empty()).collect()
}

/// The mailing list a message came through, if any.
pub fn list_info(raw: &[u8]) -> Option<ListInfo> {
    let msg = MessageParser::default().parse_headers(raw)?;
    let get = |h: &str| msg.header_raw(h).map(|v| v.replace(['\r', '\n'], " "));
    let post = get("List-Post")
        .and_then(|v| angle_list(&v).into_iter().find_map(|u| Mailto::parse(&u).map(|m| m.to)));
    let unsubscribe: Vec<String> = get("List-Unsubscribe")
        .map(|v| angle_list(&v).into_iter().filter(|u| u.starts_with("mailto:") || u.starts_with("https://") || u.starts_with("http://")).collect())
        .unwrap_or_default();
    let id = get("List-Id").map(|v| v.trim().to_string());
    (post.is_some() || !unsubscribe.is_empty() || id.is_some()).then_some(ListInfo { post, unsubscribe, id })
}

#[derive(Default)]
pub struct Mailto {
    pub to: String,
    pub cc: Vec<Addr>,
    pub subject: String,
    pub body: String,
}

impl Mailto {
    pub fn parse(uri: &str) -> Option<Self> {
        let (scheme, rest) = uri.split_once(':')?;
        if !scheme.eq_ignore_ascii_case("mailto") { return None; }
        let (addr, query) = rest.split_once('?').unwrap_or((rest, ""));
        // Split before decoding so escaped delimiters stay in their field.
        let decode = |s: &str| String::from_utf8_lossy(&thurn_render::links::percent_decode(s)).into_owned();
        let mut link = Self { to: single_line(&decode(addr)), ..Self::default() };
        for pair in query.split('&') {
            let Some((key, value)) = pair.split_once('=') else { continue };
            match key.to_ascii_lowercase().as_str() {
                "cc" => link.cc.extend(parse_addrs(&single_line(&decode(value)))),
                "subject" => link.subject = single_line(&decode(value)),
                "body" => link.body = decode(value),
                _ => {}
            }
        }
        Some(link)
    }
}

/// A mailto: link as (address, subject, body).
pub fn parse_mailto(uri: &str) -> Option<(String, String, String)> {
    Mailto::parse(uri).map(|m| (m.to, m.subject, m.body))
}

fn addr_from(a: &mail_parser::Addr) -> Option<Addr> {
    let email = a.address()?.trim().to_string();
    if !email.contains('@') || email.chars().any(char::is_control) {
        return None;
    }
    Some(Addr { name: a.name().map(|n| single_line(n.trim())).filter(|n| !n.is_empty()), email })
}

fn single_line(value: &str) -> String {
    value.replace(char::is_control, " ")
}

fn mailboxes(addresses: &[Addr]) -> MbAddress<'static> {
    MbAddress::new_list(addresses.iter().map(|a| MbAddress::new_address(a.name.clone(), a.email.clone())).collect())
}

fn addrs(a: Option<&mail_parser::Address>) -> Vec<Addr> {
    a.map(|a| a.iter().filter_map(addr_from).collect()).unwrap_or_default()
}

/// Accept both bare mailboxes and display-name addresses.
pub fn parse_addrs(s: &str) -> Vec<Addr> {
    if s.trim().is_empty() {
        return vec![];
    }
    let raw = format!("To: {}\r\n\r\n", s.trim());
    MessageParser::default().parse_headers(raw.as_bytes()).map(|m| addrs(m.to())).unwrap_or_default()
}

fn same(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
}

/// Addresses a message was delivered to, most specific first: To, Cc, then
/// the delivery headers servers add (aliases and Bcc show up only there).
pub(crate) fn delivered_to(msg: &mail_parser::Message) -> Vec<String> {
    let mut out: Vec<String> = addrs(msg.to()).into_iter().chain(addrs(msg.cc())).map(|a| a.email).collect();
    for name in ["Delivered-To", "X-Original-To", "Envelope-To"] {
        for h in msg.headers().iter().filter(|h| h.name().eq_ignore_ascii_case(name)) {
            if let Some(t) = h.value().as_text() {
                let t = t.trim().trim_start_matches('<').trim_end_matches('>');
                if t.contains('@') {
                    out.push(t.to_string());
                }
            }
        }
    }
    out
}

/// The account and From address to answer mail sent to `delivered`: the
/// message's own account first, then any account (forwarded mail), then the
/// message account's default identity. Patterns keep the exact alias.
pub fn choose_identity(cfg: &Config, msg_account: &str, delivered: &[String]) -> Result<(String, Addr)> {
    let home = cfg.account(msg_account)?;
    home.require_mail()?;
    let ordered = std::iter::once(home).chain(cfg.mail_accounts().filter(|a| a.name != msg_account));
    for acct in ordered {
        for d in delivered {
            if let Some(id) = acct.identities.iter().find(|id| id.matches(d)) {
                return Ok((acct.name.clone(), Addr { name: id.name.clone(), email: d.trim().to_string() }));
            }
        }
    }
    let id = &home.identities[0];
    Ok((home.name.clone(), Addr { name: id.name.clone(), email: id.address.clone() }))
}

/// Every concrete identity of every account (patterns only as the address in use).
pub fn sender_identities(cfg: &Config, draft: &Draft) -> Vec<(String, Addr)> {
    let mut v: Vec<(String, Addr)> = vec![];
    for a in cfg.mail_accounts() {
        for id in &a.identities {
            if !id.address.contains('*') {
                v.push((a.name.clone(), Addr { name: id.name.clone(), email: id.address.clone() }));
            }
        }
    }
    if !v.iter().any(|(acct, a)| acct == &draft.account && a.email.eq_ignore_ascii_case(&draft.from.email)) {
        v.insert(0, (draft.account.clone(), draft.from.clone()));
    }
    v
}

/// Combine identity defaults with the protection and protocol of the original message.
fn answer_security(cfg: &Config, account: &str, from: &str, original: &crate::crypto::Report) -> Security {
    let id = cfg.account(account).ok().and_then(|a| a.identity(from));
    let mut sec = id.map(|i| i.security()).unwrap_or_default();
    let used = original.encrypted.or_else(|| original.signatures.first().map(|s| s.protocol));
    if let Some(p) = used {
        sec.protocol = p;
        sec.key = id.and_then(|i| i.key_for(p));
        sec.sign |= !original.signatures.is_empty();
        if original.encrypted.is_some() {
            sec.encrypt = true;
            sec.auto = false;
        }
    }
    sec
}

fn is_me(cfg: &Config, email: &str) -> bool {
    cfg.accounts.iter().any(|a| a.is_me(email))
}

fn dedupe(list: Vec<Addr>, also_skip: &[Addr]) -> Vec<Addr> {
    let mut out: Vec<Addr> = Vec::new();
    for a in list {
        if !out.iter().chain(also_skip).any(|b| same(&a.email, &b.email)) {
            out.push(a);
        }
    }
    out
}

/// "Re: x" without piling up prefixes (Re:, RE:, AW:, SV:, Antw: / Fwd:, FW:, WG:).
/// A reply to a forward keeps the Fwd: ("Re: Fwd: report").
fn prefixed(prefix: &str, subject: &str) -> String {
    let strip: &[&str] = if prefix == "Re" { &["re:", "aw:", "sv:", "antw:"] } else { &["fwd:", "fw:", "wg:"] };
    let mut s = subject.trim();
    while let Some(p) = strip.iter().find(|p| s.to_ascii_lowercase().starts_with(*p)) {
        s = s[p.len()..].trim_start();
    }
    format!("{prefix}: {}", single_line(s))
}

fn quote(text: &str) -> String {
    text.lines().map(|l| if l.starts_with('>') { format!(">{l}") } else { format!("> {l}") }).collect::<Vec<_>>().join("\n")
}

fn fmt_date(msg: &mail_parser::Message) -> String {
    msg.date()
        .and_then(|d| jiff::Timestamp::from_second(d.to_timestamp()).ok())
        .map(|d| d.to_zoned(jiff::tz::TimeZone::system()).strftime("%a, %Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "an unknown date".into())
}

/// Shared by ordinary mail and invitations before signing or encryption.
pub(crate) fn message_builder(from: &Addr, user_agent: bool) -> MessageBuilder<'static> {
    let m = MessageBuilder::new().from(MbAddress::new_address(from.name.clone(), from.email.clone()));
    if user_agent {
        m.header("User-Agent", mail_builder::headers::raw::Raw::new("Thurn"))
    } else {
        m
    }
}

impl Draft {
    /// Switch identity with its signature and signing key.
    pub fn set_sender(&mut self, cfg: &Config, account: String, from: Addr) {
        let old = signature_block(cfg, &self.account, &self.from.email);
        let new = signature_block(cfg, &account, &from.email);
        if old != new {
            self.body = swap_signature(&self.body, &old, &new, self.reply_line != 0);
        }
        (self.account, self.from) = (account, from);
        let email = self.from.email.clone();
        self.apply_sender_security(cfg, &email);
    }

    /// Take the identity's policy. Keep one chosen for this message, with the identity's key.
    pub fn apply_sender_security(&mut self, cfg: &Config, from: &str) {
        let id = cfg.account(&self.account).ok().and_then(|a| a.identity(from));
        if self.message_security {
            self.security.key = id.and_then(|i| i.key_for(self.security.protocol));
        } else {
            self.security = id.map(|i| i.security()).unwrap_or_default();
        }
    }

    pub fn new(cfg: &Config, account: &str) -> Result<Self> {
        let acct = cfg.account(account)?;
        acct.require_mail()?;
        let id = &acct.identities[0];
        Ok(Self {
            account: acct.name.clone(),
            from: Addr { name: id.name.clone(), email: id.address.clone() },
            to: vec![],
            cc: vec![],
            bcc: vec![],
            subject: String::new(),
            in_reply_to: None,
            references: vec![],
            body: with_signature(&signature_block(cfg, &acct.name, &id.address), ""),
            attachments: vec![],
            unresolved: vec![],
            shared: vec![],
            carried: vec![],
            answers: None,
            origin: None,
            security: id.security(),
            message_security: false,
            html: None,
            original_format: None,
            reply_line: 0,
            rich_quote: None,
            replaces: None,
            send_at: None,
            reply_to: vec![],
            priority: Priority::Normal,
            inline: vec![],
            user_agent: cfg.compose.user_agent(),
            compose_id: new_compose_id()?,
        })
    }

    pub fn reply(cfg: &Config, msg_account: &str, folder_role: Option<&str>, raw: &[u8], kind: ReplyKind) -> Result<Self> {
        Self::reply_quoting(cfg, msg_account, folder_role, raw, kind, None)
    }

    /// A reply; `selection`: only this text of the original is quoted.
    pub fn reply_quoting(cfg: &Config, msg_account: &str, folder_role: Option<&str>, raw: &[u8], kind: ReplyKind, selection: Option<&str>) -> Result<Self> {
        let opened = crate::crypto::open(raw);
        let msg = MessageParser::default().parse(opened.display.as_deref().unwrap_or(raw)).context("cannot parse the original message")?;
        let sender = addrs(msg.from());
        let home = cfg.account(msg_account)?;
        let own = sender.first()
            .filter(|_| folder_role == Some("sent"))
            .and_then(|a| home.identity(&a.email).map(|id| (a, id)));
        let (account, from) = match own {
            Some((address, id)) => (home.name.clone(), Addr { name: id.name.clone(), email: address.email.clone() }),
            None => choose_identity(cfg, msg_account, &delivered_to(&msg))?,
        };
        let security = answer_security(cfg, &account, &from.email, &opened.report);
        let reply_to = addrs(msg.reply_to());
        let mut to = if reply_to.is_empty() { sender.clone() } else { reply_to };
        if kind == ReplyKind::List {
            let list = list_info(opened.display.as_deref().unwrap_or(raw)).and_then(|l| l.post).context("this message didn't come through a mailing list (no List-Post)")?;
            to = parse_addrs(&list);
        }
        // Answering your own sent message: reply to its recipients instead.
        if own.is_some() && kind != ReplyKind::List && to.iter().all(|a| is_me(cfg, &a.email)) {
            to = addrs(msg.to());
        }
        let mut cc = Vec::new();
        if kind == ReplyKind::All {
            cc = addrs(msg.to()).into_iter().chain(addrs(msg.cc())).filter(|a| !is_me(cfg, &a.email)).collect();
        }
        let to = dedupe(to, &[]);
        let cc = dedupe(cc, &to);
        let mut security = security;
        security.resolve(&to.iter().chain(&cc).map(|a| a.email.clone()).collect::<Vec<_>>());

        let mut references: Vec<String> = msg.references().as_text_list().map(|l| l.iter().map(|s| s.to_string()).collect()).unwrap_or_default();
        if references.is_empty()
            && let Some(irt) = msg.in_reply_to().as_text()
        {
            references.push(irt.to_string());
        }
        let in_reply_to = msg.message_id().map(str::to_string);
        if let Some(id) = &in_reply_to {
            references.push(id.clone());
        }

        let who = sender.first().map(|a| a.name.clone().unwrap_or_else(|| a.email.clone())).unwrap_or_else(|| "someone".into());
        // Quote the selection when present, otherwise use the readable message body.
        let selection = selection.map(str::trim).filter(|s| !s.is_empty());
        let (plain, html) = match selection {
            Some(sel) => (quote(sel), None),
            None => {
                let bodies = thurn_render::parsed_bodies(&msg).for_display();
                (quote(thurn_render::quotable_body(&bodies).plain_text().trim_end()), bodies.html)
            }
        };
        let quoted = format!("On {}, {who} wrote:\n{plain}\n", fmt_date(&msg));
        let sig = signature_block(cfg, &account, &from.email);
        let (body, reply_line) = if selection.is_some() && cfg.compose.reply_below_selection {
            let line = quoted.lines().count() + 1;
            (format!("{quoted}\n{}", with_signature(&sig, "")), line)
        } else {
            (with_signature(&sig, &quoted), 0)
        };

        Ok(Self {
            account,
            from,
            to,
            cc,
            bcc: vec![],
            subject: prefixed("Re", msg.subject().unwrap_or("")),
            in_reply_to,
            references,
            body,
            attachments: vec![],
            unresolved: vec![],
            shared: vec![],
            carried: vec![],
            answers: None,
            origin: MessageOrigin::from_message(msg_account, raw, SentAction::Reply),
            security,
            message_security: opened.report.encrypted.is_some() || !opened.report.signatures.is_empty(),
            html: None,
            original_format: Some(original_format(&msg)),
            reply_line,
            rich_quote: html.map(|html| Box::new(RichQuote { plain, html })),
            replaces: None,
            send_at: None,
            reply_to: vec![],
            priority: Priority::Normal,
            inline: vec![],
            user_agent: cfg.compose.user_agent(),
            compose_id: new_compose_id()?,
        })
    }

    /// Inline forward: the original text below a separator, its attachments carried along.
    pub fn forward(cfg: &Config, msg_account: &str, raw: &[u8]) -> Result<Self> {
        Self::forward_inner(cfg, msg_account, raw, None).map(|v|v.0)
    }

    /// Only use this for messages from the sender's Sent folder. The caller
    /// confirms replacement before adding any of the returned files.
    pub fn forward_sent(cfg: &Config, msg_account: &str, raw: &[u8], paths: &crate::Paths) -> Result<(Self, Vec<crate::sharing::Link>)> {
        Self::forward_inner(cfg, msg_account, raw, Some(paths))
    }

    fn forward_inner(cfg: &Config, msg_account: &str, raw: &[u8], paths: Option<&crate::Paths>) -> Result<(Self,Vec<crate::sharing::Link>)> {
        let opened = crate::crypto::open(raw);
        let msg = MessageParser::default().parse(opened.display.as_deref().unwrap_or(raw)).context("cannot parse the original message")?;
        let (account, from) = choose_identity(cfg, msg_account, &delivered_to(&msg))?;
        let security = answer_security(cfg, &account, &from.email, &opened.report);
        let list = |v: Vec<Addr>| v.iter().map(Addr::to_string).collect::<Vec<_>>().join(", ");
        let mut head = format!(
            "\n\n---------- Forwarded message ----------\nFrom: {}\nDate: {}\nSubject: {}\nTo: {}\n",
            list(addrs(msg.from())),
            fmt_date(&msg),
            msg.subject().unwrap_or(""),
            list(addrs(msg.to()))
        );
        let cc = list(addrs(msg.cc()));
        if !cc.is_empty() {
            head.push_str(&format!("Cc: {cc}\n"));
        }
        let bodies = thurn_render::parsed_bodies(&msg);
        // Never offer the unsplit HTML as an alternate route to the old share links.
        let split = paths.and_then(|paths| crate::sharing::split_forward(bodies.text.as_deref()?, paths));
        let (original, links, html) = match split {
            Some((text, links)) => {
                let html = bodies.html.and_then(|h| crate::sharing::forward_html(h, &links));
                (text, links, html)
            }
            None => {
                let bodies = bodies.for_display();
                (thurn_render::quotable_body(&bodies).plain_text(), Vec::new(), bodies.html)
            }
        };
        // The Clean quote uses image descriptions. Do not reattach the
        // original embedded pictures as separate files.
        let carried = carried_of(&msg, &inline_images(&msg, html.as_deref().unwrap_or_default()));
        let rich_quote = html.map(|html| Box::new(RichQuote { plain: original.trim_end().to_owned(), html }));
        let sig = signature_block(cfg, &account, &from.email);
        Ok((Self {
            account,
            from,
            to: vec![],
            cc: vec![],
            bcc: vec![],
            subject: prefixed("Fwd", msg.subject().unwrap_or("")),
            in_reply_to: None,
            references: vec![],
            body: with_signature(&sig, &format!("{}\n\n{}\n", head.trim_start(), original.trim_end())),
            attachments: vec![],
            unresolved: vec![],
            shared: vec![],
            carried,
            answers: None,
            origin: MessageOrigin::from_message(msg_account, raw, SentAction::Forward),
            security,
            message_security: opened.report.encrypted.is_some() || !opened.report.signatures.is_empty(),
            html: None,
            original_format: Some(original_format(&msg)),
            reply_line: 0,
            rich_quote,
            replaces: None,
            send_at: None,
            reply_to: vec![],
            priority: Priority::Normal,
            inline: vec![],
            user_agent: cfg.compose.user_agent(),
            compose_id: new_compose_id()?,
        }, links))
    }

    /// Forward the message as an attachment, omitting private delivery headers.
    pub fn forward_attached(cfg: &Config, msg_account: &str, raw: &[u8]) -> Result<Self> {
        let msg = MessageParser::default().parse(raw).context("cannot parse the original message")?;
        let (account, from) = choose_identity(cfg, msg_account, &delivered_to(&msg))?;
        let id = cfg.account(&account).ok().and_then(|a| a.identity(&from.email));
        let subject = msg.subject().unwrap_or("").to_string();
        let file: String = subject.chars().map(|c| if c.is_alphanumeric() || " -_.,()".contains(c) { c } else { '_' }).take(60).collect();
        let file = if file.trim().is_empty() { "message".to_string() } else { file.trim().to_string() };
        Ok(Self {
            body: with_signature(&signature_block(cfg, &account, &from.email), ""),
            account,
            from,
            to: vec![],
            cc: vec![],
            bcc: vec![],
            subject: prefixed("Fwd", &subject),
            in_reply_to: None,
            references: vec![],
            attachments: vec![],
            unresolved: vec![],
            shared: vec![],
            carried: vec![Carried { name: format!("{file}.eml"), content_type: "message/rfc822".into(), data: outgoing_copy(&msg, raw) }],
            answers: None,
            origin: MessageOrigin::from_message(msg_account, raw, SentAction::Forward),
            security: id.map(|i| i.security()).unwrap_or_default(),
            message_security: false,
            html: None,
            original_format: Some(original_format(&msg)),
            reply_line: 0,
            rich_quote: None,
            replaces: None,
            send_at: None,
            reply_to: vec![],
            priority: Priority::Normal,
            inline: vec![],
            user_agent: cfg.compose.user_agent(),
            compose_id: new_compose_id()?,
        })
    }

    /// Reuse content and recipients for a new composition. Reopening a saved draft also preserves
    /// its reply target.
    pub fn edit_as_new(cfg: &Config, msg_account: &str, raw: &[u8], is_draft: bool) -> Result<Self> {
        Self::edit_copy(cfg, msg_account, raw, is_draft, false)
    }

    pub(crate) fn recover_editor(cfg: &Config, account: &str, raw: &[u8]) -> Result<Self> {
        Self::edit_copy(cfg, account, raw, true, true)
    }

    fn edit_copy(cfg: &Config, msg_account: &str, raw: &[u8], is_draft: bool, recovering: bool) -> Result<Self> {
        let opened = crate::crypto::open(raw);
        let shown = opened.display.as_deref().unwrap_or(raw);
        let msg = MessageParser::default().parse(shown).context("cannot parse the message")?;
        if is_draft {
            let protected = opened.report.encrypted.is_some()
                || msg.is_content_type("multipart", "encrypted")
                || msg.is_content_type("application", "pkcs7-mime")
                || msg.is_content_type("application", "x-pkcs7-mime");
            if opened.report.partial || opened.report.decrypt_error.is_some() || (protected && opened.display.is_none()) {
                bail!("Cannot open the protected draft. Download the full message and check your decryption key.");
            }
        }
        // Keep the original From when it belongs to a configured identity.
        let mine = addrs(msg.from()).into_iter().find(|a| is_me(cfg, &a.email));
        if recovering {
            let original = cfg.account(msg_account)?;
            anyhow::ensure!(mine.as_ref().is_some_and(|a| original.is_me(&a.email)),
                "Restore the original sending address before recovering this message.");
        }
        let (account, from) = match mine {
            Some(a) => {
                let acct = cfg.mail_accounts().find(|x| x.name == msg_account && x.is_me(&a.email)).or_else(|| cfg.mail_accounts().find(|x| x.is_me(&a.email)));
                (acct.map(|x| x.name.clone()).unwrap_or_else(|| msg_account.to_string()), a)
            }
            None => choose_identity(cfg, msg_account, &delivered_to(&msg))?,
        };
        let id = cfg.account(&account).ok().and_then(|a| a.identity(&from.email));
        let bodies = thurn_render::bodies(shown);
        let body = bodies.text.unwrap_or_else(|| thurn_render::quotable_text(shown));
        // Preserve CID images when reopening an HTML draft.
        let html = bodies.html;
        let pictures = inline_images(&msg, html.as_deref().unwrap_or_default());
        let inline = pictures.iter().filter_map(|&(id, part)| Some(Carried {
            name: id.to_owned(),
            content_type: format!("image/{}", part.content_type()?.subtype()?),
            data: part.contents().to_vec(),
        })).collect();
        let send_at = if is_draft { send_at_of(raw) } else { None };
        let (in_reply_to, references) = if is_draft {
            (
                msg.in_reply_to().as_text().map(str::to_string),
                msg.references().as_text_list().map(|l| l.iter().map(|s| s.to_string()).collect()).unwrap_or_default(),
            )
        } else {
            (None, vec![])
        };
        let mut draft = Self {
            account,
            from,
            to: addrs(msg.to()),
            cc: addrs(msg.cc()),
            bcc: addrs(msg.bcc()),
            subject: single_line(msg.subject().unwrap_or("")),
            in_reply_to,
            references,
            body: body.replace("\r\n", "\n"),
            attachments: vec![],
            unresolved: vec![],
            shared: vec![],
            // Keep inline images separate from ordinary attachments.
            carried: carried_of(&msg, &pictures),
            answers: None,
            origin: if is_draft { msg.header_raw(ORIGIN_HEADER).and_then(|v| URL_SAFE_NO_PAD.decode(v.trim()).ok()).and_then(|v| serde_json::from_slice(&v).ok()) } else { None },
            security: id.map(|i| i.security()).unwrap_or_default(),
            message_security: false,
            html,
            original_format: None,
            reply_line: 0,
            rich_quote: None,
            replaces: None,
            send_at,
            reply_to: addrs(msg.reply_to()).into_iter().filter(|_| is_draft).collect(),
            priority: if is_draft { Priority::of(shown) } else { Priority::Normal },
            inline,
            user_agent: cfg.compose.user_agent(),
            compose_id: msg
                .header_raw(COMPOSE_ID_HEADER)
                .map(str::trim)
                .filter(|v| is_draft && !v.is_empty())
                .map(str::to_string)
                .map_or_else(new_compose_id, Ok)?,
        };
        if is_draft {
            // Show the recorded paths as unresolved: the files are never read from here, so a
            // draft placed in the folder by someone else cannot attach local files.
            draft.unresolved = msg
                .headers()
                .iter()
                .filter(|h| h.name().eq_ignore_ascii_case(MISSING_HEADER))
                .filter_map(|h| shown.get(h.offset_start() as usize..h.offset_end() as usize))
                .map(|v| decode_path(&String::from_utf8_lossy(v)))
                .filter(|p| !p.as_os_str().is_empty())
                .collect();
            if let Some(value) = msg.header_raw(SECURITY_HEADER).map(str::trim).filter(|v| !v.is_empty()) {
                draft.security.parse(value)?;
                draft.message_security = true;
            } else if let Some(protocol) = opened.report.encrypted {
                draft.message_security = true;
                draft.security.protocol = protocol;
                draft.security.encrypt = true;
                draft.security.auto = false;
            }
            draft.security.key = id.and_then(|identity| identity.key_for(draft.security.protocol));
            let recipients = draft.recipients();
            draft.security.resolve(&recipients);
        }
        Ok(draft)
    }

    /// Recheck the stored policy on the exact bytes about to be submitted.
    pub(crate) fn reopen_scheduled(cfg: &Config, account: &str, raw: &[u8]) -> Result<Self> {
        anyhow::ensure!(send_at_of(raw).is_some(), "{DRAFT_REVIEW_NOTICE}");
        Self::edit_as_new(cfg, account, raw, true)
    }

    /// The draft as text for an editor: headers, blank line, body.
    pub fn to_text(&self) -> String {
        let list = |v: &[Addr]| v.iter().map(|a| single_line(&a.to_string())).collect::<Vec<_>>().join(", ");
        let mut t = format!(
            "From: {}\nTo: {}\nCc: {}\nBcc: {}\nSubject: {}\n",
            single_line(&self.from.to_string()),
            list(&self.to),
            list(&self.cc),
            list(&self.bcc),
            single_line(&self.subject)
        );
        t.push_str(&format!("Security: {}\n", self.security.header()));
        t.push_str(&format!("Send-At: {}\n", self.send_at.map(fmt_send_at).unwrap_or_default()));
        if !self.reply_to.is_empty() {
            t.push_str(&format!("Reply-To: {}\n", list(&self.reply_to)));
        }
        if self.priority != Priority::Normal {
            t.push_str(&format!("Priority: {}\n", self.priority.name()));
        }
        for a in &self.attachments {
            t.push_str(&format!("Attach: {}\n", single_line(&a.to_string_lossy())));
        }
        // Change Missing to Attach to attach the file again, or delete the line.
        for shared in &self.shared {
            t.push_str(&format!("Shared: {}\n", shared.name()));
        }
        for a in &self.unresolved {
            t.push_str(&format!("Missing: {}\n", single_line(&a.to_string_lossy())));
        }
        t.push('\n');
        t.push_str(&self.body);
        t
    }

    /// Read back what the user edited. Changing From to another identity
    /// (of any account) switches the account that sends it.
    pub fn apply_text(&mut self, cfg: &Config, text: &str) -> Result<()> {
        let (head, body) = text.split_once("\n\n").unwrap_or((text, ""));
        let (mut to, mut cc, mut bcc, mut attach) = (vec![], vec![], vec![], vec![]);
        let mut unresolved = vec![];
        let mut shared = vec![];
        let mut from = None;
        let mut subject = String::new();
        let mut security = self.security.clone();
        let mut named = None;
        for line in head.lines() {
            let Some((k, v)) = line.split_once(':') else {
                bail!("not a header line: {line:?} (keep a blank line between headers and text)");
            };
            let v = v.trim();
            match k.trim().to_ascii_lowercase().as_str() {
                "from" => from = parse_addrs(v).into_iter().next(),
                "to" => to.extend(parse_addrs(v)),
                "cc" => cc.extend(parse_addrs(v)),
                "bcc" => bcc.extend(parse_addrs(v)),
                "subject" => subject = v.to_string(),
                "security" => named = security.parse(v)?,
                "send-at" => self.send_at = parse_send_at(v, jiff::Timestamp::now())?,
                "reply-to" => self.reply_to = parse_addrs(v),
                "priority" => {
                    self.priority = match v.to_ascii_lowercase().as_str() {
                        "high" | "1" | "2" => Priority::High,
                        "low" | "4" | "5" => Priority::Low,
                        "" | "normal" | "3" => Priority::Normal,
                        other => bail!("Priority: {other:?} (high, normal or low)"),
                    }
                }
                "attach" if !v.is_empty() => attach.push(crate::expand_home(v)),
                "attach" => {}
                // Kept as a record only; Missing lines are never read as files.
                "missing" if !v.is_empty() => unresolved.push(PathBuf::from(v)),
                "missing" => {}
                "shared" => {
                    let i = self.shared.iter().enumerate().find(|(i, f)| f.name() == v && !shared.contains(i))
                        .context("Only existing shared files can be retained")?.0;
                    shared.push(i);
                }
                other => bail!("unknown header {other:?}"),
            }
        }
        let from = from.context("From is empty")?;
        let acct = cfg
            .mail_accounts()
            .find(|a| a.name == self.account && a.is_me(&from.email))
            .or_else(|| cfg.mail_accounts().find(|a| a.is_me(&from.email)))
            .with_context(|| format!("{} is not one of your identities", from.email))?;
        // An edited policy belongs to this message and survives a later sender change.
        self.message_security |= security.header() != self.security.header();
        // Re-select the signing key when the identity or protocol changes.
        let id = acct.identity(&from.email);
        if !from.email.eq_ignore_ascii_case(&self.from.email)
            && named.is_none()
            && let Some(id) = id
        {
            security.protocol = id.crypto;
        }
        security.key = id.and_then(|id| id.key_for(security.protocol));
        self.security = security;
        self.account = acct.name.clone();
        self.from = from;
        (self.to, self.cc, self.bcc, self.subject, self.attachments) = (to, cc, bcc, subject, attach);
        self.unresolved = unresolved;
        self.shared = shared.into_iter().map(|i| self.shared[i].clone()).collect();
        let recipients = self.recipients();
        self.security.resolve(&recipients);
        self.body = body.to_string();
        Ok(())
    }

    /// Every recipient address: To, Cc and Bcc.
    pub fn recipients(&self) -> Vec<String> {
        self.to.iter().chain(&self.cc).chain(&self.bcc).map(|a| a.email.clone()).collect()
    }

    /// Find attachment mentions in newly written text, excluding quotes and the signature.
    pub fn forgotten_attachment(&self) -> Option<String> {
        if !self.shared.is_empty() || !self.attachments.is_empty() || !self.carried.is_empty() {
            return None;
        }
        const WORDS: [&str; 16] = [
            "attached", "attachment", "attachments", "attaching", "enclosed", "enclosing", "see attached", "i attach",
            "anbei", "anhang", "angehängt", "ci-joint", "pièce jointe", "adjunto", "allegato", "bijlage",
        ];
        let own: String = self
            .body
            .lines()
            .take_while(|l| l.trim_end() != "--")
            .filter(|l| !(l.starts_with("On ") && l.trim_end().ends_with("wrote:")))
            .take_while(|l| !l.starts_with("---------- Forwarded message"))
            .filter(|l| !l.starts_with('>'))
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        let words: Vec<&str> = own.split(|c: char| !c.is_alphanumeric() && c != '-' && c != 'ä' && c != 'è').filter(|w| !w.is_empty()).collect();
        WORDS.iter().find(|w| {
            if w.contains(' ') { own.contains(*w) } else { words.contains(w) }
        }).map(|w| w.to_string())
    }

    pub fn check(&self) -> Result<()> {
        for file in &self.shared {
            file.check_placement(self)?;
        }
        anyhow::ensure!(self.shared.is_empty() || !self.security.encrypt, "Linked files are stored outside the encrypted email. Remove the links and attach the files directly.");
        if self.security.encrypt && self.security.protocol == crate::crypto::Protocol::Smime && !self.bcc.is_empty() {
            bail!("S/MIME encryption exposes blind recipients’ certificate identifiers. Send a separate message to each blind recipient.");
        }
        if self.to.is_empty() && self.cc.is_empty() && self.bcc.is_empty() {
            bail!("no recipients");
        }
        for a in &self.attachments {
            if !a.is_file() {
                bail!("attachment not found: {}. Attach it again or remove it before sending.", a.display());
            }
        }
        if let Some(a) = self.unresolved.first() {
            bail!("the saved draft lists {} as an attachment. Attach the file again or remove it before sending.", a.display());
        }
        crate::crypto::check_keys(&self.security, &self.from.email, &self.recipients())
    }

    /// Use a UTC Date and a Message-ID under the sender's domain to avoid exposing the local
    /// hostname.
    pub fn build(&self) -> Result<Built> {
        self.check()?;
        anyhow::ensure!(self.shared.is_empty(), "Shared files must be uploaded before sending");
        self.build_inner(true)
    }

    /// Drafts may lack recipients. Skip signing and encrypt only to the sender when requested.
    pub fn build_unchecked(&self) -> Result<Built> {
        self.build_inner(false)
    }

    fn build_inner(&self, sending: bool) -> Result<Built> {
        let domain = self.from.email.rsplit_once('@').map(|(_, d)| d).unwrap_or("localhost");
        let message_id = format!("{}@{domain}", random_hex(16)?);
        let make = self.mime_writer(sending, message_id.clone())?;
        let recipients: Vec<String> = self.to.iter().chain(&self.cc).chain(&self.bcc).map(|a| a.email.clone()).collect();
        let (mut message, mut sent_copy) = (make(false)?, make(true)?);
        let mut sec = self.security.clone();
        sec.sign &= sending;
        let mut security_note = None;
        if sec.sign || sec.encrypt {
            let to = if sending { recipients.as_slice() } else { &[] };
            let (m, s, note) = crate::crypto::seal(&sec, &self.from.email, to, !self.bcc.is_empty(), &message, &sent_copy)?;
            (message, sent_copy, security_note) = (m, s, Some(note));
        }
        Ok(Built { message, sent_copy, message_id, envelope_from: self.from.email.clone(), recipients, security_note })
    }

    // Editor recovery needs only the Bcc-inclusive copy. Its entire contents
    // (including headers) are protected together by the checkpoint writer.
    pub(crate) fn editor_mime(&self) -> Result<Vec<u8>> {
        self.mime_writer(false, format!("{}@localhost", random_hex(16)?))?(true)
    }

    fn mime_writer(&self, sending: bool, message_id: String) -> Result<impl Fn(bool) -> Result<Vec<u8>> + '_> {
        let now = jiff::Timestamp::now().as_second();
        // A saved draft records missing files instead of failing (sending
        // has checked that every file is there).
        let (present, missing): (Vec<&PathBuf>, Vec<&PathBuf>) = self.attachments.iter().partition(|p| sending || p.is_file());
        let files: Vec<(String, String, Vec<u8>)> = present
            .into_iter()
            .map(|p| {
                let data = std::fs::read(p).with_context(|| format!("reading {}", p.display()))?;
                let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "attachment".into());
                Ok((name.clone(), content_type_for(&name).to_string(), data))
            })
            .chain(self.carried.iter().map(|c| Ok((c.name.clone(), c.content_type.clone(), c.data.clone()))))
            .collect::<Result<_>>()?;

        Ok(move |with_bcc: bool| -> Result<Vec<u8>> {
            let mut m = message_builder(&self.from, sending && self.user_agent)
                .subject(self.subject.clone())
                .message_id(message_id.clone())
                .date(Date::new(now))
                .text_body(self.body.replace("\r\n", "\n"));
            if let Some(html) = &self.html {
                m = m.html_body(html.clone());
                for p in &self.inline {
                    m = m.inline(p.content_type.clone(), p.name.clone(), p.data.clone());
                }
            }
            if !self.to.is_empty() {
                m = m.to(mailboxes(&self.to));
            }
            if !self.cc.is_empty() {
                m = m.cc(mailboxes(&self.cc));
            }
            if with_bcc && !self.bcc.is_empty() {
                m = m.bcc(mailboxes(&self.bcc));
            }
            if let Some(irt) = &self.in_reply_to {
                m = m.in_reply_to(irt.clone());
            }
            if !self.reply_to.is_empty() {
                m = m.reply_to(mailboxes(&self.reply_to));
            }
            match self.priority {
                Priority::High => {
                    m = m.header("X-Priority", mail_builder::headers::raw::Raw::new("1 (Highest)"));
                    m = m.header("Importance", mail_builder::headers::raw::Raw::new("high"));
                }
                Priority::Low => {
                    m = m.header("X-Priority", mail_builder::headers::raw::Raw::new("5 (Lowest)"));
                    m = m.header("Importance", mail_builder::headers::raw::Raw::new("low"));
                }
                Priority::Normal => {}
            }
            if !sending {
                if let Some(origin) = &self.origin {
                    let encoded = URL_SAFE_NO_PAD.encode(serde_json::to_vec(origin)?);
                    m = m.header(ORIGIN_HEADER, mail_builder::headers::raw::Raw::new(encoded));
                }
                m = m.header(SECURITY_HEADER, mail_builder::headers::raw::Raw::new(self.security.header()));
                if let Some(at) = self.send_at {
                    m = m.header(SEND_AT_HEADER, mail_builder::headers::raw::Raw::new(at.to_string()));
                }
                m = m.header(COMPOSE_ID_HEADER, mail_builder::headers::raw::Raw::new(self.compose_id.clone()));
                for p in missing.iter().copied().chain(&self.unresolved).map(PathBuf::as_path).chain(self.shared.iter().map(|f| std::path::Path::new(f.name()))) {
                    m = m.header(MISSING_HEADER, mail_builder::headers::raw::Raw::new(encode_path(p)));
                }
            }
            if !self.references.is_empty() {
                m = m.references(mail_builder::headers::message_id::MessageId::new_list(self.references.iter().cloned()));
            }
            for (name, ctype, data) in &files {
                m = m.attachment(ctype.clone(), name.clone(), data.clone());
            }
            Ok(m.write_to_vec()?)
        })
    }
}

/// Preserve the original body and public headers when redistributing mail.
fn outgoing_copy(msg: &mail_parser::Message<'_>, raw: &[u8]) -> Vec<u8> {
    let mut copy = Vec::with_capacity(raw.len());
    let mut start = 0;
    for h in msg.headers() {
        if ["Bcc", "Resent-Bcc"].iter().chain(&PRIVATE_HEADERS).any(|name| h.name().eq_ignore_ascii_case(name)) {
            copy.extend_from_slice(&raw[start..h.offset_field() as usize]);
            start = h.offset_end() as usize;
        }
    }
    copy.extend_from_slice(&raw[start..]);
    copy
}

/// Redirect a message with Resent headers identifying the new sender and recipients.
pub fn redirect(cfg: &Config, msg_account: &str, raw: &[u8], to: Vec<Addr>) -> Result<(String, Built)> {
    if to.is_empty() {
        bail!("no recipients");
    }
    let msg = MessageParser::default().parse(raw).context("cannot parse the message")?;
    let (account, from) = choose_identity(cfg, msg_account, &delivered_to(&msg))?;
    let domain = from.email.rsplit_once('@').map(|(_, d)| d).unwrap_or("localhost");
    let message_id = format!("{}@{domain}", random_hex(16)?);
    let mut message = b"Resent-From: ".to_vec();
    mailboxes(std::slice::from_ref(&from)).write_header(&mut message, b"Resent-From: ".len());
    message.extend_from_slice(b"Resent-To: ");
    mailboxes(&to).write_header(&mut message, b"Resent-To: ".len());
    message.extend_from_slice(format!("Resent-Date: {}\r\nResent-Message-ID: <{message_id}>\r\n", jiff::fmt::rfc2822::to_string(&jiff::Zoned::now())?).as_bytes());
    message.extend_from_slice(&outgoing_copy(&msg, raw));
    Ok((
        account,
        Built {
            sent_copy: message.clone(),
            message,
            message_id,
            envelope_from: from.email.clone(),
            recipients: to.iter().map(|a| a.email.clone()).collect(),
            security_note: None,
        },
    ))
}

pub fn random_hex(bytes: usize) -> Result<String> {
    let mut buf = vec![0u8; bytes];
    crate::platform::random::fill(&mut buf)?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

fn content_type_for(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "pdf" => "application/pdf",
        "txt" | "log" | "md" => "text/plain",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "zip" => "application/zip",
        "gz" | "tgz" => "application/gzip",
        "ics" => "text/calendar",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "eml" => "message/rfc822",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attach_line_expands_home() {
        let cfg = cfg();
        let mut draft = Draft::new(&cfg, "primary").unwrap();
        draft.apply_text(&cfg, "From: alex@primary.example\nAttach: ~/x.pdf\n\nbody").unwrap();
        assert_eq!(draft.attachments, [directories::BaseDirs::new().unwrap().home_dir().join("x.pdf")]);
    }

    #[test]
    fn missing_lines_stay_unresolved_until_attached() {
        let cfg = cfg();
        let mut draft = Draft::new(&cfg, "primary").unwrap();
        draft.unresolved = vec!["/home/u/.ssh/id_ed25519".into()];
        draft.to = parse_addrs("you@example.org");
        let text = draft.to_text();
        assert!(text.contains("\nMissing: /home/u/.ssh/id_ed25519\n"), "{text}");
        draft.apply_text(&cfg, &text).unwrap();
        assert!(draft.attachments.is_empty());
        assert_eq!(draft.unresolved, [PathBuf::from("/home/u/.ssh/id_ed25519")]);
        assert!(draft.check().unwrap_err().to_string().contains("Attach the file again"));
        draft.apply_text(&cfg, &text.replace("\nMissing: ", "\nAttach: ")).unwrap();
        assert_eq!(draft.attachments, [PathBuf::from("/home/u/.ssh/id_ed25519")]);
        assert!(draft.unresolved.is_empty());
    }

    fn cfg() -> Config {
        toml::from_str(
            r#"
            [[account]]
            name = "primary"
            [[account.identity]]
            address = "alex@primary.example"
            name = "Alex"
            signature = "Alex\nExample Co."
            [[account.identity]]
            address = "*@alex.alias.example"
            [account.imap]
            host = "h"
            user = "u"
            [account.auth]
            method = "password"
            password = "p"

            [[account]]
            name = "secondary"
            [[account.identity]]
            address = "alex@secondary.example"
            name = "M F"
            [account.imap]
            host = "h"
            user = "u"
            [account.auth]
            method = "password"
            password = "p"
            "#,
        )
        .unwrap()
    }

    fn mail(headers: &str) -> Vec<u8> {
        format!("{headers}Subject: Re: AW: Budget\r\nMessage-ID: <orig@x.example>\r\nReferences: <a@x.example>\r\nDate: Tue, 1 Dec 2026 10:00:00 +0000\r\n\r\nLine one\r\n> older\r\n").into_bytes()
    }

    #[test]
    fn own_sent_message_uses_its_original_identity() {
        let raw = mail("From: projects@alex.alias.example\r\nTo: projects@x.example\r\n");
        let draft = Draft::reply(&cfg(), "primary", Some("sent"), &raw, ReplyKind::Sender).unwrap();
        assert_eq!(draft.from.email, "projects@alex.alias.example");
        assert_eq!(draft.to[0].email, "projects@x.example");
    }

    #[test]
    fn incoming_list_and_blind_copies_never_select_the_senders_alias() {
        let c = cfg();
        let sender = "sender@alex.alias.example";
        let list = mail(&format!("From: {sender}\r\nTo: list@x.example\r\nList-Id: <list.x.example>\r\nList-Post: <mailto:list@x.example>\r\n"));
        let blind = mail(&format!("From: {sender}\r\nTo: undisclosed-recipients:;\r\n"));
        for role in [Some("inbox"), Some("archive"), None] {
            for (raw, kind, to) in [(&list, ReplyKind::List, "list@x.example"), (&list, ReplyKind::All, sender), (&blind, ReplyKind::Sender, sender)] {
                let draft = Draft::reply(&c, "primary", role, raw, kind).unwrap();
                assert_eq!(draft.from.email, "alex@primary.example");
                assert_eq!(draft.to[0].email, to);
            }
        }
        let raw = mail("From: projects@alex.alias.example\r\nTo: alex@primary.example\r\n");
        let draft = Draft::reply(&c, "primary", Some("sent"), &raw, ReplyKind::Sender).unwrap();
        assert_eq!(draft.from.email, "projects@alex.alias.example");
        assert_eq!(draft.to[0].email, "alex@primary.example");
    }

    #[test]
    fn mail_delivered_to_an_alias_is_answered_from_that_alias() {
        // Alias services can rewrite a sender into the wildcard identity's domain.
        let raw = mail("From: shop+john=x.example@alex.alias.example\r\nTo: shop@alex.alias.example\r\n");
        let draft = Draft::reply(&cfg(), "primary", None, &raw, ReplyKind::Sender).unwrap();
        assert_eq!(draft.from.email, "shop@alex.alias.example");
    }

    #[test]
    fn changing_sender_changes_signature_and_key() {
        let mut c = cfg();
        c.accounts[0].identities[0].sign = true;
        c.accounts[0].identities[0].pgp_key = Some("KEY1".into());
        let id = &mut c.accounts[1].identities[0];
        (id.signature, id.pgp_key, id.smime_key) = (Some("M F".into()), Some("KEY2".into()), Some("CERT2".into()));
        let to = |a: usize| (c.accounts[a].name.clone(), Addr { name: None, email: c.accounts[a].identities[0].address.clone() });
        let switch = |d: &mut Draft, a| { let (acct, from) = to(a); d.set_sender(&c, acct, from); };

        let mut d = Draft::new(&c, "primary").unwrap();
        d.body = format!("Hello{}", d.body);
        switch(&mut d, 1);
        assert_eq!((d.account.as_str(), d.body.as_str()), ("secondary", "Hello\n\n-- \nM F\n"));
        assert_eq!((d.security.sign, d.security.key.as_deref()), (false, Some("KEY2")));
        switch(&mut d, 0);
        assert_eq!(d.body, "Hello\n\n-- \nAlex\nExample Co.\n");
        assert_eq!((d.security.sign, d.security.key.as_deref()), (true, Some("KEY1")));

        // A choice made for this message stays. Only the key follows the sender.
        d.message_security = true;
        (d.security.encrypt, d.security.protocol) = (true, crate::crypto::Protocol::Smime);
        switch(&mut d, 1);
        assert!(d.security.sign && d.security.encrypt);
        assert_eq!(d.security.key.as_deref(), Some("CERT2"));

        let mut d = Draft::new(&c, "secondary").unwrap();
        let text = d.to_text();
        d.apply_text(&c, &text).unwrap();
        assert!(!d.message_security);
        assert!(text.contains("Security: none"));
        d.apply_text(&c, &text.replace("Security: none", "Security: encrypt")).unwrap();
        switch(&mut d, 0);
        assert_eq!((d.security.encrypt, d.security.sign, d.security.key.as_deref()), (true, false, Some("KEY1")));
    }

    #[test]
    fn a_new_signature_goes_after_the_reply_area() {
        assert_eq!(swap_signature("", "", "-- \nA", false), "\n\n-- \nA\n");
        assert_eq!(swap_signature("\n\n> quoted\n", "", "-- \nA", false), "\n\n-- \nA\n\n> quoted\n");
        assert_eq!(swap_signature("> quoted\n\nreply", "", "-- \nA", true), "> quoted\n\nreply\n\n-- \nA\n");
        assert_eq!(swap_signature("x\n\n-- \nA\n", "-- \nA", "", false), "x\n\n\n");
        assert_eq!(swap_signature("edited", "-- \nA", "", false), "edited");
    }

    #[test]
    fn sender_identities_keep_one_address_apart_per_account() {
        let mut c = cfg();
        let draft = Draft::new(&c, "secondary").unwrap();
        c.accounts[0].identities[0].address = "Alex@Secondary.example".into();
        let accounts = |c: &Config| sender_identities(c, &draft).into_iter().map(|(a, _)| a).collect::<Vec<_>>();
        assert_eq!(accounts(&c), ["primary", "secondary"]);
        c.accounts[1].identities[0].address = "*@secondary.example".into();
        assert_eq!(accounts(&c), ["secondary", "primary"]);
    }

    #[test]
    fn decoded_header_text_stays_on_one_editor_line() {
        let c = cfg();
        let raw = b"From: a@x.example\r\nTo: alex@primary.example\r\nSubject: =?utf-8?Q?Quarterly=0AReview?=\r\n\r\nHello";
        let mut draft = Draft::reply(&c, "primary", None, raw, ReplyKind::Sender).unwrap();
        assert_eq!(draft.subject, "Re: Quarterly Review");
        draft.to[0].name = Some("Accounts\nTeam".into());
        let text = draft.to_text();
        draft.apply_text(&c, &text).unwrap();
        assert_eq!(draft.to[0].name.as_deref(), Some("Accounts Team"));
    }

    #[test]
    fn reply_to_encrypted_mail_requires_encryption() {
        let mut c = cfg();
        c.accounts[0].identities[0].encrypt = crate::crypto::EncryptPolicy::WhenPossible;
        let mut report = crate::crypto::Report::default();
        report.encrypted = Some(crate::crypto::Protocol::Pgp);
        let mut policy = answer_security(&c, "primary", "alex@primary.example", &report);
        policy.resolve(&[]);
        assert!(policy.encrypt && !policy.auto);
    }

    #[test]
    fn smime_encryption_requires_separate_blind_delivery() {
        let mut draft = Draft::new(&cfg(), "primary").unwrap();
        draft.bcc = parse_addrs("blind@x.example");
        draft.security.parse("encrypt smime").unwrap();
        assert!(draft.check().unwrap_err().to_string().contains("blind recipients"));
        draft.security.parse("none").unwrap();
        assert!(draft.check().is_ok());
    }

    #[test]
    fn drafts_restore_the_explicit_security_policy() {
        let c = cfg();
        let mut draft = Draft::new(&c, "primary").unwrap();
        draft.to = parse_addrs("a@x.example");
        draft.send_at = Some(100);
        draft.security.parse("sign smime").unwrap();
        let saved = draft.build_unchecked().unwrap().sent_copy;
        let reopened = Draft::reopen_scheduled(&c, "primary", &saved).unwrap();
        assert_eq!(reopened.security, draft.security);
        draft.security.parse("none").unwrap();
        let sent = draft.build().unwrap().message;
        assert!(MessageParser::default().parse_headers(&sent[..]).unwrap().header_raw(SECURITY_HEADER).is_none());
    }

    #[test]
    fn compositions_keep_their_id_only_as_drafts() {
        let c = cfg();
        let mut d = Draft::new(&c, "primary").unwrap();
        d.to = parse_addrs("a@x.example");
        assert_ne!(d.compose_id, Draft::new(&c, "primary").unwrap().compose_id);
        let saved = d.build_unchecked().unwrap().sent_copy;
        assert_eq!(Draft::edit_as_new(&c, "primary", &saved, true).unwrap().compose_id, d.compose_id);
        assert_ne!(Draft::edit_as_new(&c, "primary", &saved, false).unwrap().compose_id, d.compose_id, "Edit as New is a new composition");
        let forwarded = Draft::forward_attached(&c, "primary", &saved).unwrap();
        assert!(!forwarded.carried[0].data.windows(8).any(|w| w == b"X-Thurn-"));
        for p in ["/tmp/a b%c,ü.pdf", "relative/x.txt"] {
            assert_eq!(decode_path(&encode_path(std::path::Path::new(p))), PathBuf::from(p));
        }
    }

    #[test]
    fn legacy_scheduled_drafts_wait_for_explicit_rescheduling() {
        let c = cfg();
        for security in ["", "X-Thurn-Security:  \r\n"] {
            let raw = mail(&format!("From: alex@primary.example\r\nTo: a@x.example\r\nX-Thurn-Send-At: 100\r\n{security}"));
            assert_eq!(draft_schedule(&raw), Some(DraftSchedule::NeedsReview));
            assert_eq!(send_at_of(&raw), None);
            assert!(Draft::reopen_scheduled(&c, "primary", &raw).is_err());
            let mut draft = Draft::edit_as_new(&c, "primary", &raw, true).unwrap();
            assert_eq!(draft.send_at, None);
            assert_eq!(draft_schedule(&draft.build_unchecked().unwrap().sent_copy), None);

            draft.security.parse("none").unwrap();
            draft.send_at = Some(200);
            let saved = draft.build_unchecked().unwrap().sent_copy;
            assert_eq!(draft_schedule(&saved), Some(DraftSchedule::Scheduled(200)));
            assert_eq!(Draft::reopen_scheduled(&c, "primary", &saved).unwrap().security.header(), "none");
        }
    }

    #[test]
    fn draft_preserves_sent_action_but_outgoing_message_omits_private_origin() {
        let c = cfg();
        let raw = mail("From: someone@example.org\r\nTo: alex@primary.example\r\n");
        for (mut draft, action) in [(Draft::reply(&c,"primary",None,&raw,ReplyKind::All).unwrap(), SentAction::Reply),
            (Draft::forward(&c,"primary",&raw).unwrap(), SentAction::Forward),
            (Draft::forward_attached(&c,"primary",&raw).unwrap(), SentAction::Forward)] {
            draft.to = parse_addrs("other@example.org");
            draft.send_at = Some(100);
            let saved = draft.build_unchecked().unwrap().sent_copy;
            let restored = Draft::reopen_scheduled(&c, "primary", &saved).unwrap();
            let origin = restored.origin.as_ref().unwrap();
            assert_eq!((origin.account.as_str(), origin.message_id.as_str(), origin.action), ("primary","orig@x.example",action));
            assert!(Draft::edit_as_new(&c,"primary",&saved,false).unwrap().origin.is_none());
            let built = restored.build().unwrap();
            for copy in [&built.message,&built.sent_copy] {
                assert!(!String::from_utf8_lossy(copy).contains(ORIGIN_HEADER));
            }
        }
    }

    #[test]
    fn redistributed_mail_drops_private_top_level_headers() {
        let raw = b"From: a@x.example\r\nBcc: blind@x.example,\r\n second@x.example\r\nrEsEnT-bCc: hidden@x.example\r\nX-Thurn-Send-At: 100\r\nSubject: Note\r\n\r\nBcc: body text\r\n";
        let clean = b"From: a@x.example\r\nSubject: Note\r\n\r\nBcc: body text\r\n";
        let c = cfg();
        let forwarded = Draft::forward_attached(&c, "primary", raw).unwrap();
        assert_eq!(forwarded.carried[0].data.as_slice(), clean);
        let to = vec![Addr { name: Some("Zoë".into()), email: "z@x.example".into() }];
        let (_, sent) = redirect(&c, "primary", raw, to).unwrap();
        assert!(sent.message.ends_with(clean));
        assert!(sent.message.is_ascii());
    }

    #[test]
    fn reply_picks_identity_and_recipients() {
        let c = cfg();
        let m = mail("From: Bob <bob@x.example>\r\nTo: Alex <alex@primary.example>, carol@x.example\r\nCc: alex@secondary.example, dan@x.example\r\n");
        let d = Draft::reply(&c, "primary", None, &m, ReplyKind::All).unwrap();
        assert_eq!((d.account.as_str(), d.from.email.as_str()), ("primary", "alex@primary.example"));
        assert_eq!(d.to.iter().map(|a| a.email.as_str()).collect::<Vec<_>>(), ["bob@x.example"]);
        // Exclude all configured identities from reply-all copies.
        assert_eq!(d.cc.iter().map(|a| a.email.as_str()).collect::<Vec<_>>(), ["carol@x.example", "dan@x.example"]);
        assert_eq!(d.subject, "Re: Budget");
        assert_eq!(d.in_reply_to.as_deref(), Some("orig@x.example"));
        assert_eq!(d.references, ["a@x.example", "orig@x.example"]);
        assert!(d.body.contains("Bob wrote:\n> Line one\n>> older"));

        // Preserve the exact recipient alias as the reply address.
        let m = mail("From: shop@x.example\r\nTo: order-42@alex.alias.example\r\n");
        let d = Draft::reply(&c, "primary", None, &m, ReplyKind::Sender).unwrap();
        assert_eq!(d.from.email, "order-42@alex.alias.example");

        // Use the addressed identity even when delivery went to another account.
        let m = mail("From: bob@x.example\r\nTo: alex@secondary.example\r\n");
        let d = Draft::reply(&c, "primary", None, &m, ReplyKind::Sender).unwrap();
        assert_eq!((d.account.as_str(), d.from.email.as_str()), ("secondary", "alex@secondary.example"));

        // Delivered-To can be the only record of a Bcc or alias recipient.
        let m = mail("From: bob@x.example\r\nTo: list@x.example\r\nDelivered-To: news-7@alex.alias.example\r\n");
        let d = Draft::reply(&c, "primary", None, &m, ReplyKind::Sender).unwrap();
        assert_eq!(d.from.email, "news-7@alex.alias.example");

        // Fall back to the receiving account's default identity.
        let m = mail("From: bob@x.example\r\nTo: list@x.example\r\n");
        let d = Draft::reply(&c, "secondary", None, &m, ReplyKind::Sender).unwrap();
        assert_eq!(d.from.email, "alex@secondary.example");

        let m = mail("From: bob@x.example\r\nReply-To: tickets@x.example\r\nTo: alex@primary.example\r\n");
        assert_eq!(Draft::reply(&c, "primary", None, &m, ReplyKind::Sender).unwrap().to[0].email, "tickets@x.example");
    }

    #[test]
    fn user_agent_uses_the_sending_preference() {
        fn check(raw: &[u8], expected: Option<&str>) {
            let headers = MessageParser::default().parse_headers(raw).unwrap();
            assert_eq!(headers.header_raw("User-Agent").map(str::trim), expected);
            assert!(headers.header_raw("X-Mailer").is_none());
        }

        let mut c = cfg();
        let mut draft = Draft::new(&c, "primary").unwrap();
        draft.to = parse_addrs("recipient@x.example");
        draft.bcc = parse_addrs("copy@x.example");
        draft.send_at = Some(100);
        let saved = draft.build_unchecked().unwrap().sent_copy;
        check(&saved, None);

        let original = mail("From: bob@x.example\r\nTo: alex@primary.example\r\nUser-Agent: Other\r\n");
        for (setting, expected) in [(None, Some("Thurn")), (Some(false), None)] {
            c.compose.user_agent = setting;
            for mut message in [
                Draft::reopen_scheduled(&c, "primary", &saved).unwrap(),
                Draft::reply(&c, "primary", None, &original, ReplyKind::Sender).unwrap(),
                Draft::forward(&c, "primary", &original).unwrap(),
                Draft::forward_attached(&c, "primary", &original).unwrap(),
            ] {
                message.to = draft.to.clone();
                let sent = message.build().unwrap();
                check(&sent.message, expected);
                check(&sent.sent_copy, expected);
            }
        }
    }

    #[test]
    fn editor_roundtrip_and_build() {
        let c = cfg();
        let m = mail("From: Bob <bob@x.example>\r\nTo: alex@primary.example\r\n");
        let mut d = Draft::reply(&c, "primary", None, &m, ReplyKind::Sender).unwrap();
        let text = d.to_text().replacen("Bcc: \n", "Bcc: secret@x.example\n", 1).replacen("\n\n", "\n\nThanks!", 1);
        d.apply_text(&c, &text).unwrap();
        assert_eq!(d.bcc[0].email, "secret@x.example");
        assert!(d.body.starts_with("Thanks!"));

        let b = d.build().unwrap();
        let sent = String::from_utf8_lossy(&b.message);
        let copy = String::from_utf8_lossy(&b.sent_copy);
        assert!(!sent.contains("secret@x.example"), "Bcc must not be in what recipients get");
        assert!(copy.contains("secret@x.example"), "Sent copy keeps Bcc");
        assert!(b.recipients.contains(&"secret@x.example".to_string()));
        assert!(sent.contains("In-Reply-To: <orig@x.example>"));
        assert!(sent.contains(&format!("Message-ID: <{}>", b.message_id)) && b.message_id.ends_with("@primary.example"));
        assert!(sent.contains("+0000") && sent.contains("\r\nUser-Agent: Thurn\r\n"));

        let text = d.to_text().replacen("From: Alex <alex@primary.example>", "From: alex@secondary.example", 1);
        d.apply_text(&c, &text).unwrap();
        assert_eq!(d.account, "secondary");
        let text = d.to_text().replacen("From: alex@secondary.example", "From: ceo@evil.example", 1);
        assert!(d.apply_text(&c, &text).is_err());
    }

    #[test]
    fn reply_quotes_text_of_html_and_selection() {
        let html_only = b"From: Shop <shop@x.example>\r\nTo: me@example.com\r\nSubject: Order\r\nMessage-ID: <o@x>\r\nContent-Type: text/html\r\n\r\n<p>Your <b>order</b> shipped. <a href='https://x.example/t'>Track it</a></p><p>Thanks</p>";
        let d = Draft::reply(&cfg(), "primary", None, html_only, ReplyKind::Sender).unwrap();
        assert_eq!(d.original_format, Some(Format::Rich));
        assert!(d.rich_quote.as_ref().unwrap().html.contains("<b>order</b>"));
        assert!(d.html.is_none(), "the source markup is never sent directly");
        assert!(d.body.starts_with("\n\n-- \nAlex\nExample Co.\n\nOn "), "new text goes above the quote: {:?}", d.body);
        assert!(d.body.contains("> Your order shipped. Track it\n"), "HTML quoted as plain text, no [n]: {:?}", d.body);
        assert!(!d.body.contains("<b>") && !d.body.contains("[1]"));
        let d = Draft::reply_quoting(&cfg(), "primary", None, html_only, ReplyKind::Sender, Some("shipped.")).unwrap();
        assert!(d.rich_quote.is_none());
        assert!(d.body.contains("> shipped.\n") && !d.body.contains("Thanks"), "only the selection: {:?}", d.body);
        assert_eq!(d.reply_line, 0);
        let mut c = cfg();
        c.compose.reply_below_selection = true;
        let reply = |sel| Draft::reply_quoting(&c, "primary", None, html_only, ReplyKind::All, sel).unwrap();
        let mut d = reply(Some("Your order\nshipped."));
        assert_eq!(d.reply_line, 4);
        assert!(d.body.ends_with("> Your order\n> shipped.\n\n\n\n-- \nAlex\nExample Co.\n"), "{:?}", d.body);
        d.body = d.body.replace("\n\n-- ", "See attached.\n\n-- ");
        assert_eq!(d.forgotten_attachment().as_deref(), Some("attached"));
        for sel in [None, Some(" \n ")] {
            let d = reply(sel);
            assert_eq!(d.reply_line, 0);
            assert!(d.body.starts_with("\n\n-- "));
            assert!(d.rich_quote.is_some());
        }
    }

    #[test]
    fn trailing_comma_from_completion() {
        let v = parse_addrs("Sender 19 <s19@example.com>, \"Doe, John\" <j@x.example>, ");
        assert_eq!(v.iter().map(|a| a.email.as_str()).collect::<Vec<_>>(), ["s19@example.com", "j@x.example"]);
        assert_eq!(v[1].name.as_deref(), Some("Doe, John"));
    }

    #[test]
    fn subjects() {
        assert_eq!(prefixed("Re", "Re: RE: AW: x"), "Re: x");
        assert_eq!(prefixed("Fwd", "Fwd: report"), "Fwd: report");
        assert_eq!(prefixed("Re", "Fwd: report"), "Re: Fwd: report");
    }

    #[test]
    fn signatures() {
        let cfg = cfg();
        let d = Draft::new(&cfg, "primary").unwrap();
        assert_eq!(d.body, "\n\n-- \nAlex\nExample Co.\n");
        let raw = b"From: Ann <ann@x.example>\r\nTo: alex@primary.example\r\nSubject: Q\r\nMessage-ID: <q@x>\r\n\r\nHello?\r\n";
        let r = Draft::reply(&cfg, "primary", None, raw, ReplyKind::Sender).unwrap();
        assert!(r.body.starts_with("\n\n-- \nAlex\nExample Co.\n\nOn "), "{:?}", r.body);
        assert!(r.body.ends_with("> Hello?\n"), "{:?}", r.body);
        let n = Draft::new(&cfg, "secondary").unwrap();
        assert_eq!(n.body, "");
        assert_eq!(signature_block(&cfg, "primary", "x@alex.alias.example"), "");
    }

    #[test]
    fn forward_attached_edit_as_new_redirect() {
        let cfg = cfg();
        let raw = b"From: Alex <alex@primary.example>\r\nTo: Ann <ann@x.example>\r\nCc: bob@y.example\r\nSubject: Plan\r\nIn-Reply-To: <p@x>\r\nMessage-ID: <d@q>\r\n\r\nThe plan.\r\n";
        let f = Draft::forward_attached(&cfg, "primary", raw).unwrap();
        assert_eq!((f.subject.as_str(), f.carried.len()), ("Fwd: Plan", 1));
        assert_eq!((f.carried[0].name.as_str(), f.carried[0].content_type.as_str()), ("Plan.eml", "message/rfc822"));
        assert_eq!(f.carried[0].data, raw.to_vec());

        let e = Draft::edit_as_new(&cfg, "primary", raw, true).unwrap();
        assert_eq!(e.from.email, "alex@primary.example");
        assert_eq!((e.to[0].email.as_str(), e.cc[0].email.as_str(), e.subject.as_str()), ("ann@x.example", "bob@y.example", "Plan"));
        assert_eq!((e.body.trim(), e.in_reply_to.as_deref()), ("The plan.", Some("p@x")), "a draft keeps what it answers");
        assert_eq!(Draft::edit_as_new(&cfg, "primary", raw, false).unwrap().in_reply_to, None);

        let (acct, b) = redirect(&cfg, "primary", raw, parse_addrs("Carl <carl@z.example>")).unwrap();
        let text = String::from_utf8(b.message.clone()).unwrap();
        assert_eq!((acct.as_str(), b.recipients.clone()), ("primary", vec!["carl@z.example".to_string()]));
        assert!(text.starts_with("Resent-From: ") && text.contains("Resent-To: \"Carl\" <carl@z.example>\r\n"), "{text}");
        assert!(text.ends_with(std::str::from_utf8(raw).unwrap()), "the message itself is unchanged");
        assert!(redirect(&cfg, "primary", raw, vec![]).is_err());
    }

    #[test]
    fn send_later() {
        let now = crate::calendar::Tz::LOCAL.strict(jiff::civil::date(2026, 12, 2).at(18, 0, 0, 0)).unwrap();
        assert_eq!(parse_send_at("", now).unwrap(), None);
        assert_eq!(parse_send_at("+30m", now).unwrap(), Some(now.as_second() + 1800));
        assert_eq!(parse_send_at("+1d", now).unwrap(), Some(now.as_second() + 86_400));
        let at = parse_send_at("2026-12-03 08:00", now).unwrap().unwrap();
        assert_eq!(fmt_send_at(at), "2026-12-03 08:00");
        assert!(parse_send_at("2026-12-01 08:00", now).is_err(), "the past");
        assert!(parse_send_at("tomorrow", now).is_err());
        assert!(parse_send_at("+9223372036854775807d", now).is_err());
        assert!(parse_send_at("+1µ", now).is_err());

        let cfg = cfg();
        let mut d = Draft::new(&cfg, "primary").unwrap();
        d.to = parse_addrs("ann@x.example");
        d.subject = "later".into();
        let text = d.to_text().replacen("Send-At: \n", "Send-At: +2h\n", 1);
        d.apply_text(&cfg, &text).unwrap();
        let at = d.send_at.expect("scheduled");
        let saved = d.build_unchecked().unwrap().sent_copy;
        assert_eq!(send_at_of(&saved), Some(at), "the saved draft says when");
        let sent = d.build().unwrap().message;
        assert_eq!(send_at_of(&sent), None, "what's sent doesn't");
        let reopened = Draft::edit_as_new(&cfg, "primary", &saved, true).unwrap();
        assert_eq!(reopened.send_at, Some(at));
    }

    #[test]
    fn mailto_preserves_plus_and_decodes_each_field_once() {
        let m = Mailto::parse("mailto:alex+work%40example.org?subject=C++%20%26%20caf%C3%A9&body=a+b%0D%0A%252B&cc=a%2Bb%40x.test%2Cc+d@x.test&CC=e@x.test").unwrap();
        assert_eq!(parse_addrs(&m.to)[0].email, "alex+work@example.org");
        assert_eq!(m.subject, "C++ & café");
        assert_eq!(m.body, "a+b\r\n%2B");
        assert_eq!(m.cc.iter().map(|a| a.email.as_str()).collect::<Vec<_>>(), ["a+b@x.test", "c+d@x.test", "e@x.test"]);
        assert_eq!(parse_mailto("mailto:a%2Bb@x.test?subject=%2B").unwrap().1, "+");
    }

    #[test]
    fn mailing_lists() {
        let raw = b"From: Ann <ann@x.example>\r\nTo: rust-users@lists.example\r\nSubject: Q\r\nMessage-ID: <l@x>\r\nList-Id: Rust users <rust-users.lists.example>\r\nList-Post: <mailto:rust-users@lists.example>\r\nList-Unsubscribe: <mailto:leave@lists.example?subject=unsubscribe%20me>,\r\n <https://lists.example/u/abc>\r\n\r\nHello\r\n";
        let l = list_info(raw).unwrap();
        assert_eq!(l.post.as_deref(), Some("rust-users@lists.example"));
        assert_eq!(l.unsubscribe, vec!["mailto:leave@lists.example?subject=unsubscribe%20me".to_string(), "https://lists.example/u/abc".to_string()]);
        assert_eq!(parse_mailto(&l.unsubscribe[0]).unwrap(), ("leave@lists.example".into(), "unsubscribe me".into(), String::new()));
        let d = Draft::reply(&cfg(), "primary", None, raw, ReplyKind::List).unwrap();
        assert_eq!(d.to.iter().map(|a| a.email.as_str()).collect::<Vec<_>>(), ["rust-users@lists.example"]);
        assert!(d.cc.is_empty());
        let plain = b"From: a@x.example\r\nSubject: hi\r\n\r\nx\r\n";
        assert!(list_info(plain).is_none());
        assert!(Draft::reply(&cfg(), "primary", None, plain, ReplyKind::List).is_err());
    }

    #[test]
    fn forgotten_attachments() {
        let mut d = Draft::new(&cfg(), "primary").unwrap();
        d.body = "Hi Ann,\n\nthe report is attached.\n\n-- \nAlex\n".into();
        assert_eq!(d.forgotten_attachment().as_deref(), Some("attached"));
        d.attachments.push("/tmp/x.pdf".into());
        assert_eq!(d.forgotten_attachment(), None, "something is attached");
        d.attachments.clear();
        d.body = "Thanks!\n\nOn Mon, Ann wrote:\n> see the attached file\n".into();
        assert_eq!(d.forgotten_attachment(), None, "only the quote speaks of it");
        d.body = "Some detachment here.\n".into();
        assert_eq!(d.forgotten_attachment(), None, "a word, not part of one");
    }

    #[test]
    fn priority_and_reply_to() {
        let cfg = cfg();
        let mut d = Draft::new(&cfg, "primary").unwrap();
        d.to = parse_addrs("ann@x.example");
        let text = d.to_text().replacen("Send-At: \n", "Send-At: \nReply-To: team@primary.example\nPriority: high\n", 1);
        d.apply_text(&cfg, &text).unwrap();
        let raw = String::from_utf8(d.build().unwrap().message).unwrap();
        assert!(raw.contains("Reply-To: <team@primary.example>") || raw.contains("Reply-To: team@primary.example"), "{raw}");
        assert!(raw.contains("X-Priority: 1 (Highest)") && raw.contains("Importance: high"), "{raw}");
        assert_eq!(Priority::of(raw.as_bytes()), Priority::High);
        let saved = d.build_unchecked().unwrap().sent_copy;
        let back = Draft::edit_as_new(&cfg, "primary", &saved, true).unwrap();
        assert_eq!((back.priority, back.reply_to[0].email.as_str()), (Priority::High, "team@primary.example"), "a reopened draft keeps them");
    }

    #[test]
    fn rich_draft_keeps_pictures() {
        let cfg = cfg();
        let mut d = Draft::new(&cfg, "primary").unwrap();
        d.to = parse_addrs("ann@x.example");
        d.body = "Look: [image]\n".into();
        d.html = Some("<html><body><div>Look: <img src=\"cid:thurn-img-0@local\"></div></body></html>".into());
        d.inline = vec![Carried { name: "thurn-img-0@local".into(), content_type: "image/png".into(), data: vec![137, 80, 78, 71, 1, 2, 3] }];
        let saved = d.build_unchecked().unwrap().sent_copy;
        let back = Draft::edit_as_new(&cfg, "primary", &saved, true).unwrap();
        assert!(back.html.as_deref().is_some_and(|h| h.contains("cid:thurn-img-0@local")), "{:?}", back.html);
        assert_eq!(back.inline.len(), 1, "the picture comes back");
        assert_eq!(back.inline[0].data, vec![137, 80, 78, 71, 1, 2, 3]);
        assert!(back.carried.is_empty(), "not as an attachment too: {:?}", back.carried.iter().map(|c| &c.name).collect::<Vec<_>>());
    }
}

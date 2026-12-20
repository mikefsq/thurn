//! Evaluate messages offline. Trust SPF, DKIM, and DMARC results only from
//! Authentication-Results headers added by a trusted server. Check sender history,
//! display names, lookalike domains, Reply-To mismatches, and attachment types.

use crate::config::Account;
use crate::crypto::Tone;
use mail_parser::{HeaderValue, MessageParser, MimeHeaders};
use std::collections::{HashMap, HashSet};

/// Select the account's trusted source of Authentication-Results.
#[derive(Clone, Debug, PartialEq)]
pub enum Trust {
    /// Headers whose authserv-id ends with this (Fastmail: messagingengine.com).
    Server(String),
    /// Exchange's own header can omit authserv-id. Incoming headers are renamed
    /// Authentication-Results-Original.
    Exchange,
    /// No configured or recognized authentication source.
    Unknown,
}

/// Microsoft 365 IMAP servers, including the US government and China clouds.
const MICROSOFT_IMAP: &[&str] = &[
    "outlook.office365.com", "outlook.office.com", "imap-mail.outlook.com",
    "outlook.office365.us", "outlook-dod.office365.us", "partner.outlook.cn",
];
const GOOGLE_IMAP: &[&str] = &["imap.gmail.com", "imap.googlemail.com"];

/// Configure trusted_auth for the receiving service. Its topmost result is
/// meaningful only if the service strips incoming headers claiming its ID.
/// Without it, trust only a provider's own servers, named exactly: a server
/// that merely resembles one would pass on whatever results the sender wrote.
pub fn trust_for(acct: &Account) -> Trust {
    if let Some(t) = &acct.trusted_auth {
        return if t.eq_ignore_ascii_case("exchange") { Trust::Exchange } else { Trust::Server(t.to_ascii_lowercase()) };
    }
    if acct.receives_graph() || acct.is_microsoft() {
        return Trust::Exchange;
    }
    if acct.fastmail_server() {
        return Trust::Server("messagingengine.com".into());
    }
    let imap = acct.imap.as_ref().filter(|i| i.security != crate::config::Security::Plain).map_or("", |i| i.host.trim_end_matches('.'));
    let on = |hosts: &[&str]| hosts.iter().any(|h| imap.eq_ignore_ascii_case(h));
    if on(MICROSOFT_IMAP) {
        Trust::Exchange
    } else if on(GOOGLE_IMAP) {
        Trust::Server("mx.google.com".into())
    } else {
        Trust::Unknown
    }
}

/// One finding, for display next to the signature lines.
#[derive(Clone, Debug, PartialEq)]
pub struct Finding {
    pub tone: Tone,
    pub bogofilter_spam: bool,
    pub text: String,
    /// Severity ranges from 0 (informational or verified) to 3 (failed or dangerous), with 1 for
    /// notices and 2 for suspicion.
    pub level: u8,
}

impl Finding {
    pub fn is_malware(&self) -> bool {
        self.text.starts_with("Virus found: ")
    }

    pub(crate) fn from_cache(tag: &str, text: &str) -> Self {
        if let Some(level) = tag.strip_suffix(":bogofilter") {
            return Self { bogofilter_spam: true, ..found(level.parse().unwrap_or(2), text.into()) };
        }
        // Older caches stored severity and the displayed sentence only.
        let level = tag.parse().unwrap_or(1);
        if level == 2
            && let Some(score) = text.strip_prefix("The spam filter thinks this is spam (bogofilter").and_then(|s| s.strip_suffix(')'))
        {
            return crate::filters::spam_finding(score.strip_prefix(", ").and_then(|s| s.parse().ok()));
        }
        let text = if let Some(domain) = text.strip_prefix("Your mail server couldn't confirm this email really came from ") {
            format!("{UNCONFIRMED}{domain}")
        } else if let Some(attachment) = text.strip_prefix("The attachment ") {
            let old_name = attachment.strip_suffix(" contains macros (programs inside an Office file)")
                .or_else(|| attachment.strip_suffix(" is a disk image, often used to sneak in programs"))
                .or_else(|| attachment.strip_suffix(" is a program or script"))
                .or_else(|| attachment.strip_suffix(", which can run as a program")?.rsplit_once(" pretends to be a .").map(|(name, _)| name));
            match old_name.and_then(attachment_finding) {
                Some(finding) => finding.text,
                None => text.into(),
            }
        } else {
            text.into()
        };
        found(level, text)
    }
}

pub fn finding(level: u8, text: String) -> Finding {
    found(level, text)
}

fn found(level: u8, text: String) -> Finding {
    let tone = match level {
        0 => Tone::Good,
        1 | 2 => Tone::Warn,
        _ => Tone::Bad,
    };
    Finding { tone, text, level, bogofilter_spam: false }
}

/// Webmail domains used to flag business messages that redirect replies to a personal mailbox.
const WEBMAIL: &[&str] = &[
    "gmail.com", "googlemail.com", "outlook.com", "hotmail.com", "live.com", "msn.com", "yahoo.com", "aol.com", "icloud.com",
    "me.com", "proton.me", "protonmail.com", "gmx.com", "gmx.net", "mail.com", "yandex.com", "yandex.ru", "mail.ru", "zoho.com",
];

/// Highest finding severity for display and search.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    pub findings: Vec<Finding>,
    pub level: u8,
    /// First message from this sender, or from anyone at their domain.
    pub new_sender: bool,
}

// Existing caches store only the level and sentence for these findings.
// Keep the prefixes shared with authentication() so cached and fresh mail
// follow the same display rules without rechecking a whole mailbox.
const DMARC_PASS: &str = "Sender verified by your server (DMARC pass for ";
const DMARC_FAILURE: &str = "This email failed the sender check (DMARC)";
const UNCONFIRMED: &str = "Your mail server couldn't verify the sender domain ";

const FIRST_CONTACT: &str = "This is the first email from ";

/// Presentation only. Never use these cached descriptions to authorize an action.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SenderNotice<'a> {
    FirstContact(&'a str),
    Unconfirmed(&'a str),
    Failed,
}

impl Finding {
    pub fn sender_notice(&self) -> Option<SenderNotice<'_>> {
        match self.level {
            3 if self.text.starts_with(DMARC_FAILURE) => Some(SenderNotice::Failed),
            1 | 2 => self.text.strip_prefix(FIRST_CONTACT).map(SenderNotice::FirstContact)
                .or_else(|| self.text.strip_prefix(UNCONFIRMED).map(SenderNotice::Unconfirmed)),
            _ => None,
        }
    }
}

impl Report {
    /// A trusted pass is silent. A failed or unconfirmed check has its own
    /// warning. A DKIM, SPF or Microsoft result alone isn't a DMARC pass.
    pub fn needs_dmarc_notice(&self) -> bool {
        !self.findings.iter().any(|f| (f.level == 0 && f.text.starts_with(DMARC_PASS))
            || matches!(f.sender_notice(), Some(SenderNotice::Unconfirmed(_) | SenderNotice::Failed)))
    }
}

/// Local message history used to evaluate senders.
#[derive(Default)]
pub struct History {
    indexed: bool,
    /// Known recipient addresses grouped by lowercase display name.
    pub names: HashMap<String, Vec<String>>,
    /// Sites (example.com) you correspond with.
    pub sites: HashSet<String>,
    /// Addresses you've written to.
    pub written: HashSet<String>,
}

impl History {
    /// Resolve only the relationships needed by each message from SQLite.
    pub fn database() -> Self { Self { indexed: true, ..Self::default() } }

    pub fn for_store(store: &crate::store::Store, cfg: &crate::config::Config) -> anyhow::Result<Self> {
        store.refresh_contacts(cfg, false)?;
        Ok(Self::database())
    }

    pub fn from_contacts(contacts: &[crate::contacts::Contact]) -> Self {
        let mut h = History::default();
        for c in contacts {
            let email = c.email.to_ascii_lowercase();
            if !c.members.is_empty() {
                continue;
            }
            // Address-book membership counts as an established sender relationship.
            if c.sent > 0 || c.in_book {
                h.written.insert(email.clone());
                if let Some(n) = &c.name {
                    h.names.entry(n.trim().to_lowercase()).or_default().push(email.clone());
                }
            }
            if (c.sent > 0 || c.in_book || c.received >= 5)
                && let Some((_, d)) = email.rsplit_once('@') {
                    h.sites.insert(site(d));
                }
        }
        h
    }
}

/// Reference domains used to detect lookalikes of common brands.
const BRANDS: &[(&str, &[&str])] = &[
    ("paypal", &["paypal.com"]),
    ("microsoft", &["microsoft.com", "office.com", "office365.com", "outlook.com", "live.com"]),
    ("office 365", &["microsoft.com", "office.com", "office365.com"]),
    ("apple", &["apple.com", "icloud.com"]),
    ("amazon", &["amazon.com", "amazon.co.uk", "amazon.de", "amazonses.com"]),
    ("google", &["google.com", "gmail.com", "youtube.com"]),
    ("docusign", &["docusign.com", "docusign.net"]),
    ("dropbox", &["dropbox.com", "dropboxmail.com"]),
    ("fedex", &["fedex.com"]),
    ("ups", &["ups.com"]),
    ("dhl", &["dhl.com"]),
    ("chase", &["chase.com", "jpmorgan.com"]),
    ("wells fargo", &["wellsfargo.com"]),
    ("bank of america", &["bankofamerica.com", "bofa.com"]),
    ("goldman sachs", &["gs.com", "goldmansachs.com", "goldman.com", "gs-enotification.com", "marquee.gs.com"]),
    ("fastmail", &["fastmail.com", "messagingengine.com"]),
    ("netflix", &["netflix.com"]),
    ("irs", &["irs.gov"]),
];

/// example.com from mail.example.com (and example.co.uk from x.example.co.uk).
pub fn site(domain: &str) -> String {
    let d = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    let labels: Vec<&str> = d.split('.').collect();
    let n = labels.len();
    let take = if n >= 3 && labels[n - 2].len() <= 3 && labels[n - 1].len() == 2 { 3 } else { 2 };
    labels[n.saturating_sub(take)..].join(".")
}

/// The part that names the site: "paypal" of paypal.co.uk.
fn label(site: &str) -> &str {
    site.split('.').next().unwrap_or(site)
}

/// Letters that look alike, folded together (rn→m, 0→o, Cyrillic а→a…).
pub(crate) fn skeleton(s: &str) -> String {
    let mut out = String::new();
    for c in s.to_lowercase().chars() {
        out.push(match c {
            '0' => 'o',
            '1' | 'i' | '|' => 'l',
            '5' => 's',
            'а' => 'a',
            'е' => 'e',
            'о' | 'ο' => 'o',
            'р' | 'ρ' => 'p',
            'с' => 'c',
            'х' => 'x',
            'у' => 'y',
            'і' | 'ι' => 'l',
            'ѕ' => 's',
            'ԁ' => 'd',
            'ɡ' => 'g',
            c => c,
        });
    }
    out.replace("rn", "m").replace("vv", "w").replace("cl", "d").replace('-', "")
}

/// Accept a single insertion, deletion, substitution or transposition.
fn one_edit(a: &str, b: &str) -> bool {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if a == b || a.len().abs_diff(b.len()) > 1 {
        return false;
    }
    let mut i = 0;
    while i < a.len().min(b.len()) && a[i] == b[i] {
        i += 1;
    }
    let (ra, rb) = (&a[i..], &b[i..]);
    ra.get(1..) == rb.get(1..)
        || ra == rb.get(1..).unwrap_or(&[])
        || ra.get(1..).unwrap_or(&[]) == rb
        || (ra.len() >= 2 && rb.len() >= 2 && ra[0] == rb[1] && ra[1] == rb[0] && ra[2..] == rb[2..])
}

/// Return the known site whose spelling resembles the supplied domain.
fn lookalike<'a>(s: &str, known: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let (l, sk) = (label(s), skeleton(label(s)));
    known.filter(|k| *k != s).find(|k| {
        let kl = label(k);
        kl.len() >= 4 && kl != l && (skeleton(kl) == sk || (kl.len() >= 5 && one_edit(kl, l)))
    })
}

fn addr_of(v: &HeaderValue) -> Option<(Option<String>, String)> {
    let a = v.as_address()?.first()?;
    Some((a.name().map(str::to_string), a.address()?.to_string()))
}

/// One Authentication-Results entry: method, result, properties.
type AuthResult = (String, String, HashMap<String, String>);

/// Group authentication results and method properties by the server's authserv-id.
fn parse_ar(v: &str) -> (Option<String>, Vec<AuthResult>) {
    let mut clean = String::new();
    let mut depth = 0;
    for c in v.chars() {
        match c {
            '(' => depth += 1,
            ')' if depth > 0 => depth -= 1,
            c if depth == 0 => clean.push(c),
            _ => {}
        }
    }
    let mut parts = clean.split(';').map(str::trim).filter(|p| !p.is_empty());
    let mut id = None;
    let mut out = vec![];
    let mut first = parts.next();
    if let Some(f) = first {
        let head = f.split_whitespace().next().unwrap_or("");
        if !head.contains('=') {
            id = Some(head.to_ascii_lowercase());
            // The authserv-id may include a numeric version before ';'.
            // Also accept servers that omit this first separator.
            let rest = f[head.len()..].trim();
            first = (!rest.bytes().all(|b| b.is_ascii_digit())).then_some(rest);
        }
    }
    for p in first.into_iter().chain(parts) {
        let mut words = p.split_whitespace();
        // "none" and malformed clauses cannot be discarded as auxiliary results.
        let Some((method, result)) = words.next().and_then(|w| w.split_once('=')) else { return (id, vec![]) };
        let props = words.filter_map(|w| w.split_once('=')).map(|(k, v)| (k.to_ascii_lowercase(), v.trim_matches('"').to_ascii_lowercase())).collect();
        out.push((method.to_ascii_lowercase(), result.to_ascii_lowercase(), props));
    }
    (id, out)
}

/// Only the receiving hop can vouch for the sender. Stay in its contiguous
/// block, even if an older hop used the same provider. Never pool properties
/// across fields. Exchange owns only the first field, including a malformed one.
fn verdicts<'a>(msg: &'a mail_parser::Message, trust: &'a Trust, about: About<'a>) -> impl Iterator<Item = Verdict> + 'a {
    trusted_fields(msg, trust)
        // Fastmail splits reputation, logo and ARC checks into separate
        // fields. They say nothing about From. An explicit "none", malformed
        // field or inconclusive sender check must still block authorization.
        .filter(|results| results.is_empty() || !results.iter().all(|(method, _, _)|
            matches!(method.as_str(), "x-csa" | "x-me-sender" | "x-ptr" | "bimi" | "arc" | "iprev"
                | "x-arc-dkim" | "x-arc-dmarc" | "x-arc-spf")))
        .map(move |results| verdict(&results, about))
}

/// Index of the first header after the receiving server's leading
/// Authentication-Results block.
fn after_results(msg: &mail_parser::Message) -> usize {
    let headers = msg.headers();
    let start = headers.iter().position(|h| h.name().eq_ignore_ascii_case("Authentication-Results")).unwrap_or(headers.len());
    start + headers[start..].iter().take_while(|h| h.name().eq_ignore_ascii_case("Authentication-Results")).count()
}

/// The trusted server's leading Authentication-Results fields, parsed.
fn trusted_fields<'a>(msg: &'a mail_parser::Message, trust: &'a Trust) -> impl Iterator<Item = Vec<AuthResult>> + 'a {
    let limit = if matches!(trust, Trust::Exchange) { 1 } else { usize::MAX };
    let mut server = None;
    msg.headers().iter()
        .skip_while(|h| !h.name().eq_ignore_ascii_case("Authentication-Results"))
        .take_while(|h| h.name().eq_ignore_ascii_case("Authentication-Results"))
        .take(limit)
        .map_while(move |h| {
            let HeaderValue::Text(v) = h.value() else { return None };
            let (id, results) = parse_ar(v);
            match (trust, id.as_deref()) {
                (Trust::Server(suffix), Some(id)) if id == suffix || id.ends_with(&format!(".{suffix}")) => {
                    if server.get_or_insert_with(|| id.to_owned()) != id { return None; }
                }
                (Trust::Exchange, None | Some("mx.microsoft.com")) => {}
                _ => return None,
            }
            Some(results)
        })
}

/// Largest brand logo accepted. BIMI asks senders for 32 KiB at most.
pub const MAX_BRAND_LOGO: usize = 32 << 10;

/// The sender's brand logo (BIMI) as SVG, if Fastmail vouched for it.
/// Fastmail checks the sender's mark certificate when mail arrives and puts the
/// logo in the message, so showing it needs no network access. Accept only:
/// - a Fastmail account and a verified sender;
/// - one passing result for the From domain or its parent, backed by a certificate;
/// - the logo field directly after Fastmail's results, where a sender cannot place one.
pub fn brand_logo(msg: &mail_parser::Message, trust: &Trust) -> Option<Vec<u8>> {
    use base64::Engine;
    if *trust != Trust::Server("messagingengine.com".into()) { return None; }
    let sender = verified_sender(msg, trust)?;
    let from = exact_domain(sender.rsplit_once('@')?.1);
    let mut marks = trusted_fields(msg, trust).flatten().filter(|(method, ..)| method == "bimi");
    let (_, result, props) = marks.next()?;
    let domain = exact_domain(props.get("header.d")?);
    let covers = from == domain || (from.ends_with(&format!(".{domain}")) && site(&from) == site(&domain));
    if marks.next().is_some() || result != "pass" || props.get("policy.authority").map(String::as_str) != Some("pass") || !covers {
        return None;
    }
    let field = msg.headers().get(after_results(msg)).filter(|h| h.name().eq_ignore_ascii_case("BIMI-Indicator"))?;
    let HeaderValue::Text(text) = field.value() else { return None };
    let encoded: String = text.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    if encoded.len() > MAX_BRAND_LOGO.div_ceil(3) * 4 { return None; }
    let svg = base64::engine::general_purpose::STANDARD.decode(encoded).ok()?;
    let start = std::str::from_utf8(&svg).ok()?.trim_start_matches('\u{feff}').trim_start();
    (start.starts_with("<?xml") || start.starts_with("<svg")).then_some(svg)
}

/// What the account's own server said about a message's From domain.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Verdict {
    /// DMARC passed.
    Dmarc,
    /// DMARC, or Microsoft's composite check, failed.
    Failed,
    /// No DMARC verdict; a DKIM signature of the From domain passed.
    Dkim,
    /// Microsoft's composite check passed (`soft`: only "softpass").
    Compauth { soft: bool },
    /// No DMARC verdict; SPF passed for the From domain.
    Spf,
    /// The server supplied results without verifying the From domain.
    Unconfirmed,
}

/// Which domain a result must name to count for the From domain.
#[derive(Clone, Copy)]
enum About<'a> {
    /// For display: the same site (`site()`), a heuristic that also groups
    /// unrelated tenants under a shared suffix (a.github.io, b.github.io).
    Site(&'a str),
    /// For acting on a message: exactly the From domain, and DMARC must
    /// name it.
    Exact(&'a str),
}

/// Normalize case, trailing dots and international names. Extract domains from mailbox-valued
/// properties.
fn exact_domain(d: &str) -> String {
    let d = d.trim();
    let d = d.rsplit_once('@').map_or(d, |(_, d)| d).trim_end_matches('.').to_ascii_lowercase();
    idna::domain_to_unicode(&d).0.to_lowercase()
}

impl About<'_> {
    fn names(self, d: &str) -> bool {
        match self {
            About::Site(from_site) => site(&exact_domain(d)) == from_site,
            About::Exact(from) => exact_domain(d) == exact_domain(from),
        }
    }
}

fn verdict(results: &[AuthResult], about: About) -> Verdict {
    let get = |m: &'static str| results.iter().filter(move |(method, ..)| method == m);
    let dmarc = get("dmarc").map(|(_, r, _)| r.as_str()).next();
    let compauth = get("compauth").map(|(_, r, _)| r.as_str()).next();
    let aligned = |props: &HashMap<String, String>, key: &str| props.get(key).is_some_and(|d| about.names(d));
    // Gmail often reports only the signing identity. Its domain can be a
    // subdomain of the signer, so never use it for automatic actions.
    let dkim_ok = get("dkim").any(|(_, r, p)| r == "pass" && (aligned(p, "header.d")
        || (matches!(about, About::Site(_)) && !p.contains_key("header.d") && aligned(p, "header.i"))));
    let spf_ok = get("spf").any(|(_, r, p)| r == "pass" && (aligned(p, "smtp.mailfrom") || aligned(p, "smtp.mail")));
    // An unnamed DMARC domain is sufficient for display only. A different domain cannot
    // authenticate this sender.
    let dmarc_about_from = get("dmarc").next().is_none_or(|(_, _, p)| match p.get("header.from") {
        Some(d) => about.names(d),
        None => matches!(about, About::Site(_)),
    });
    match (dmarc, compauth) {
        (Some("pass"), _) if dmarc_about_from => Verdict::Dmarc,
        (Some("pass"), _) => Verdict::Unconfirmed,
        (Some("fail"), _) | (_, Some("fail")) => Verdict::Failed,
        _ if dkim_ok => Verdict::Dkim,
        (_, Some("pass")) => Verdict::Compauth { soft: false },
        (_, Some("softpass")) => Verdict::Compauth { soft: true },
        _ if spf_ok => Verdict::Spf,
        _ => Verdict::Unconfirmed,
    }
}

/// Automatic actions require one From address and an exact domain match from the trusted server.
/// Accept a DMARC pass or a full Microsoft composite pass. Without a DMARC verdict, accept aligned DKIM
/// or SPF. Exact matching avoids trusting unrelated tenants on shared domains.
pub fn verified_sender(msg: &mail_parser::Message, trust: &Trust) -> Option<String> {
    let address = message_sender(msg)?;
    let mut confirmed = false;
    for result in verdicts(msg, trust, About::Exact(address.rsplit_once('@')?.1)) {
        match result {
            Verdict::Dmarc | Verdict::Dkim | Verdict::Spf | Verdict::Compauth { soft: false } => confirmed = true,
            _ => return None,
        }
    }
    confirmed.then_some(address)
}

/// An unverified VIP may be allowed, but a failed or conflicting trusted
/// result must never trigger a VIP notification, even in the permissive mode.
pub(crate) fn allow_vip_alert(msg: &mail_parser::Message, trust: &Trust, vip: &str, strict: bool) -> bool {
    let Some(address) = message_sender(msg) else { return false };
    if !address.eq_ignore_ascii_case(vip) { return false; }
    let Some((_, domain)) = address.rsplit_once('@') else { return false };
    if matches!(sender_verdict(msg, trust, &site(domain)), Some((Verdict::Failed, _) | (_, true))) { return false; }
    !strict || verified_sender(msg, trust).is_some()
}

/// Display only. A matching domain or a Google trace header alone cannot
/// distinguish a local submission from an unverified incoming message.
pub fn internal_delivery(store: &crate::store::Store, id: i64, account: &Account, msg: &mail_parser::Message) -> bool {
    match trust_for(account) {
        Trust::Exchange => internal_exchange_delivery(account, msg),
        Trust::Server(server) if server == "mx.google.com" => {
            msg.header("Authentication-Results").is_none()
                && message_sender(msg).is_some_and(|addr| account.is_me(&addr) || account.user().eq_ignore_ascii_case(&addr))
                && store.has_sent_copy(id).unwrap_or(false)
        }
        _ => false,
    }
}

/// Exchange can deliver mail within the organization without running DMARC.
/// This only controls the missing-result notice. It never authorizes an action.
pub fn internal_exchange_delivery(account: &Account, msg: &mail_parser::Message) -> bool {
    if trust_for(account) != Trust::Exchange || msg.header("Authentication-Results").is_some() {
        return false;
    }
    let unique = |name: &str| {
        let mut fields = msg.headers().iter().filter(|h| h.name().eq_ignore_ascii_case(name));
        let value = fields.next()?.value().as_text()?.trim();
        fields.next().is_none().then_some(value)
    };
    if !unique("X-MS-Exchange-Organization-AuthAs").is_some_and(|v| v.eq_ignore_ascii_case("Internal"))
        || !unique("X-MS-Exchange-Organization-AuthSource").is_some_and(|v| v.to_ascii_lowercase().ends_with(".prod.outlook.com"))
    {
        return false;
    }
    let Some((_, domain)) = account.user().trim().rsplit_once('@') else { return false };
    !domain.is_empty() && message_sender(msg).is_some_and(|addr| {
        addr.rsplit_once('@').is_some_and(|(_, from)| from.eq_ignore_ascii_case(domain))
    })
}

/// The single mailbox named by the message's From header.
pub(crate) fn message_sender(msg: &mail_parser::Message) -> Option<String> {
    // Require one unambiguous From address before trusting the server verdict.
    if msg.headers().iter().filter(|h| h.name().eq_ignore_ascii_case("From")).count() != 1 {
        return None;
    }
    let mut from = msg.from()?.iter();
    let (one, None) = (from.next()?, from.next()) else { return None };
    let address = one.address()?.trim().to_ascii_lowercase();
    address.rsplit_once('@')?;
    Some(address)
}

fn sender_verdict(msg: &mail_parser::Message, trust: &Trust, from_site: &str) -> Option<(Verdict, bool)> {
    let mut checks = verdicts(msg, trust, About::Site(from_site));
    let first = checks.next()?;
    // Complementary passes can be split across fields. Prefer DMARC when
    // they agree, but retain the receiver's first verdict on a conflict.
    let outcome = |v| match v { Verdict::Failed => -1, Verdict::Unconfirmed => 0, _ => 1 };
    let mut verdict = first;
    for other in checks {
        if outcome(other) != outcome(first) { return Some((first, true)); }
        if other == Verdict::Dmarc { verdict = other; }
    }
    Some((verdict, false))
}

fn authentication(msg: &mail_parser::Message, trust: &Trust, from_site: &str, out: &mut Vec<Finding>) {
    let Some((verdict, conflict)) = sender_verdict(msg, trust, from_site) else { return };
    out.push(match verdict {
        Verdict::Dmarc => found(0, format!("{DMARC_PASS}{from_site})")),
        Verdict::Failed => {
            found(3, format!("{DMARC_FAILURE}: it may not really be from {from_site}, or it was changed on the way"))
        }
        Verdict::Dkim => found(0, format!("Signed by {from_site} (DKIM, checked by your server)")),
        Verdict::Compauth { .. } => found(0, "Sender checked by Microsoft (compauth pass)".into()),
        Verdict::Spf => found(0, format!("Sent from a server {from_site} allows (SPF)")),
        Verdict::Unconfirmed => found(1, format!("{UNCONFIRMED}{from_site}")),
    });
    if conflict {
        out.push(found(2, AUTH_CONFLICT.into()));
    }
    if matches!(trust, Trust::Exchange)
        && let Some(scl) = msg.header("X-MS-Exchange-Organization-SCL").and_then(|v| v.as_text()).and_then(|t| t.trim().parse::<i32>().ok())
        && scl >= 5
    {
        out.push(found(2, format!("Microsoft rates this email as spam (score {scl} of 9)")));
    }
}

const RISKY: &[&str] = &[
    "exe", "scr", "com", "pif", "bat", "cmd", "vbs", "vbe", "js", "jse", "wsf", "wsh", "hta", "msi", "msp", "jar", "ps1", "psm1",
    "lnk", "reg", "cpl", "iso", "img", "vhd", "vhdx", "html", "htm", "shtml", "svg", "docm", "xlsm", "pptm", "dotm", "xlam",
    "one", "chm",
];

fn attachments(msg: &mail_parser::Message, out: &mut Vec<Finding>) {
    for a in msg.attachments() {
        let Some(name) = a.attachment_name() else { continue };
        if let Some(finding) = attachment_finding(name) {
            out.push(finding);
        }
    }
}

fn attachment_finding(name: &str) -> Option<Finding> {
    let lower = name.to_lowercase();
    let parts: Vec<&str> = lower.rsplit('.').collect();
    let ext = parts.first().copied().unwrap_or("");
    if parts.len() >= 3 && RISKY.contains(&ext) && ["pdf", "doc", "docx", "xls", "xlsx", "jpg", "png", "txt", "zip"].contains(&parts[1]) {
        Some(found(3, format!("The filename {name} ends in .{ext}. The .{} before it is part of the name.", parts[1])))
    } else if RISKY.contains(&ext) {
        let what = match ext {
            "html" | "htm" | "shtml" | "svg" => "can show a fake sign-in page",
            "docm" | "xlsm" | "pptm" | "dotm" | "xlam" => "has a file type that can contain macros",
            "iso" | "img" | "vhd" | "vhdx" => "has a disk image extension and may contain programs",
            _ => "has a potentially unsafe file extension",
        };
        Some(found(2, format!("The attachment {name} {what}")))
    } else {
        None
    }
}

/// Earlier messages from this address and from anyone at its domain
/// (from the index); None when unknown.
#[derive(Clone, Copy, Debug, Default)]
pub struct Seen {
    pub address: Option<u64>,
    pub domain: Option<u64>,
}

/// Run the offline checks on a message.
pub fn check(raw: &[u8], trust: &Trust, history: &History, seen: Seen) -> Report {
    let mime = crate::attachments::PreviewMime::for_checks(raw);
    let Some(msg) = MessageParser::default().parse(mime.raw()) else { return Report::default() };
    check_parsed(&msg, trust, history, seen)
}

fn check_parsed(msg: &mail_parser::Message, trust: &Trust, history: &History, seen: Seen) -> Report {
    let seen_before = seen.address;
    let Some((name, from)) = msg.header("From").and_then(addr_of) else { return Report::default() };
    let from_l = from.to_ascii_lowercase();
    let from_domain = from_l.rsplit_once('@').map(|(_, d)| d.to_string()).unwrap_or_default();
    let from_domain = idna::domain_to_unicode(&from_domain).0;
    let from_site = site(&from_domain);
    let mut f = vec![];

    authentication(msg, trust, &from_site, &mut f);

    if let Some(n) = name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
        let nl = n.to_lowercase();
        // Ignore parenthesized usernames in GitLab display names.
        let email_like = |w: &&str| {
            w.split_once('@').is_some_and(|(local, d)| !local.is_empty() && d.contains('.') && !d.ends_with('.') && !d.starts_with('.'))
        };
        let new_address = seen_before.is_some_and(|n| n < 3) && !history.written.contains(&from_l);
        if let Some(shown) = nl.split(|c: char| c.is_whitespace() || "<>()\"',;".contains(c)).find(email_like)
            && let Some((_, d)) = shown.rsplit_once('@')
            && site(d) != from_site
        {
            f.push(found(3, format!("The sender's name shows the address {shown}, but this email was sent from {from}")));
        } else if let Some(theirs) = history.names.get(&nl)
            && new_address
            && !theirs.contains(&from_l)
            && !theirs.iter().any(|e| e.rsplit_once('@').is_some_and(|(_, d)| site(d) == from_site))
        {
            // A familiar display name on an unfamiliar address can indicate impersonation.
            f.push(found(2, format!("This email from {n} is coming from {from}, but their mail has come from {} in the past", theirs[0])));
        } else if let Some((brand, sites)) = BRANDS.iter().find(|(b, _)| {
            let words: Vec<&str> = nl.split(|c: char| !c.is_alphanumeric()).collect();
            let bw: Vec<&str> = b.split(' ').collect();
            words.windows(bw.len()).any(|w| w == bw.as_slice())
        }) && !sites.contains(&from_site.as_str())
            && !history.sites.contains(&from_site)
        {
            f.push(found(2, format!("The sender's name says {brand}, but this email comes from {from_site}, not a {brand} address")));
        }
    }

    if !history.sites.contains(&from_site) && !BRANDS.iter().any(|(_, s)| s.contains(&from_site.as_str())) {
        let known = history.sites.iter().map(String::as_str).chain(BRANDS.iter().flat_map(|(_, s)| s.iter().copied()));
        if let Some(k) = lookalike(&from_site, known) {
            f.push(found(3, format!("This email comes from {from_site}, which looks like {k} but is a different site")));
        } else if let Some(k) = history.sites.iter().map(String::as_str).chain(BRANDS.iter().flat_map(|(_, s)| s.iter().copied())).find(|k| from_domain.starts_with(&format!("{k}.")))
        {
            f.push(found(3, format!("This email's address starts with {k}, but the site it comes from is {from_site}")));
        }
    }
    if from_domain.split('.').any(|l| l.starts_with("xn--")) || !from_domain.is_ascii() {
        f.push(found(2, format!("This email's sender address uses international letters, which can imitate other sites: {from_domain}")));
    }

    // Limit this warning to webmail destinations because legitimate systems often redirect
    // replies.
    if msg.header("List-Id").is_none()
        && let Some((_, rt)) = msg.header("Reply-To").and_then(addr_of)
        && let Some((_, rd)) = rt.to_ascii_lowercase().rsplit_once('@')
        && site(rd) != from_site
        && WEBMAIL.contains(&site(rd).as_str())
        && !WEBMAIL.contains(&from_site.as_str())
        && !history.written.contains(&rt.to_ascii_lowercase())
    {
        f.push(found(1, format!("Replies to this email go to {rt}, a webmail address, not to {from_site}")));
    }

    attachments(msg, &mut f);

    // Distinguish a new address from an entirely unfamiliar domain.
    let mut new_sender = false;
    if seen_before == Some(0) && !history.written.contains(&from_l) {
        new_sender = true;
        let new_domain = seen.domain == Some(0) && !history.sites.contains(&from_site) && !WEBMAIL.contains(&from_site.as_str());
        if new_domain {
            // An unfamiliar domain strengthens an existing warning.
            let other = f.iter().any(|x| x.level >= 1);
            f.push(found(if other { 2 } else { 1 }, format!("{FIRST_CONTACT}anyone at {from_domain}")));
        } else {
            f.push(found(1, format!("{FIRST_CONTACT}{from}")));
        }
    }

    let level = f.iter().map(|x| x.level).max().unwrap_or(0);
    Report { findings: f, level, new_sender }
}

/// Wake the existing checker between batches, without starting another scanner.
pub struct Background {
    changed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    work: std::sync::mpsc::SyncSender<()>,
}

impl Background {
    /// A single pending pass covers all messages committed before it starts.
    pub fn notify(&self) {
        let _ = self.work.try_send(());
    }

    pub fn reload(&self) {
        self.changed.store(true, std::sync::atomic::Ordering::Release);
        self.notify();
    }
}

/// Check previously unexamined messages in the background, newest first.
pub fn start_background(book: crate::contacts::Book, paths: &crate::Paths, dirty: impl Fn() + Send + 'static) -> Background {
    let paths = paths.clone();
    let changed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reload = changed.clone();
    let (work, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        use std::{time::Duration, sync::mpsc::RecvTimeoutError};
        std::thread::sleep(Duration::from_secs(5));  // Give startup and initial sync priority over background checks.
        loop {
            let _ = rx.try_recv();
            reload.store(false, std::sync::atomic::Ordering::Release);
            let pass = (|| -> anyhow::Result<usize> {
                let store = crate::store::Store::open(&paths)?;
                let (cfg, history) = book.refresh(&store, &paths)?;
                // The sync engine handles optional daemon scans independently.
                let filters = crate::filters::Filters::spam_only(&cfg, &paths);
                while !reload.load(std::sync::atomic::Ordering::Acquire) && crate::filters::pass(&store, &filters, 200)? == 200 {}
                let mut done = 0;
                loop {
                    if reload.load(std::sync::atomic::Ordering::Acquire) { return Ok(done); }
                    let n = crate::checks::backfill(&store, &cfg, &history, 300)?;
                    done += n;
                    if n > 0 {
                        dirty();
                    }
                    if n < 300 {
                        return Ok(done);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            })();
            // Read mail ages into ham training even with no incoming mail.
            let maintenance = if pass.is_err() { 30 } else { 3600 };
            match pass {
                Ok(n) if n > 0 => log::info!("checked {n} messages"),
                Ok(_) => {}
                Err(e) => log::warn!("message checks: {e:#}"),
            }
            match rx.recv_timeout(Duration::from_secs(maintenance)) {
                Err(RecvTimeoutError::Disconnected) => return,
                Ok(()) if !reload.load(std::sync::atomic::Ordering::Acquire) => {
                    // Coalesce bursts without continually postponing work during a long sync.
                    std::thread::sleep(Duration::from_secs(2));
                }
                _ => {}
            }
        }
    });
    Background { changed, work }
}

/// Reuse cached findings when available and persist newly computed results.
pub fn get(store: &crate::store::Store, cfg: &crate::config::Config, history: &History, id: i64, raw: &[u8]) -> anyhow::Result<Report> {
    match cached(store, cfg, id, || evaluate(store, cfg, history, id, raw))? {
        Some(r) => Ok(r),
        None => run(store, cfg, history, id, raw),
    }
}

pub(crate) const AUTH_VERSION: i64 = 3;
pub(crate) const AUTH_CONFLICT: &str = "Your server reported conflicting authentication results.";

/// Refresh older authentication rules on access. The background checker
/// also revisits cached conflicts so unopened rows lose stale warnings.
pub fn cached(
    store: &crate::store::Store,
    cfg: &crate::config::Config,
    id: i64,
    evaluate: impl FnOnce() -> anyhow::Result<Report>,
) -> anyhow::Result<Option<Report>> {
    let Some((mut report, version)) = store.versioned_checks(id)? else { return Ok(None) };
    if version < AUTH_VERSION {
        let report = evaluate()?;
        // A read-only preview or another writer must not block display.
        if let Err(e) = store.refresh_legacy_checks(id, &report) {
            log::debug!("could not cache refreshed sender checks: {e}");
        }
        return Ok(Some(report));
    }
    if cfg.filters.virus == crate::config::ClamMode::Off {
        report.findings.retain(|f| !f.is_malware());
        report.level = report.findings.iter().map(|f| f.level).max().unwrap_or(0);
    }
    Ok(Some(report))
}

/// Check a stored message and remember the result (for the list and search).
pub fn run(store: &crate::store::Store, cfg: &crate::config::Config, history: &History, id: i64, raw: &[u8]) -> anyhow::Result<Report> {
    let report = evaluate(store, cfg, history, id, raw)?;
    store.save_checks(id, &report)?;
    Ok(report)
}

/// Compute the report without waiting for a database writer. The desktop can
/// display an unchecked message immediately; background backfill caches it.
pub fn evaluate(store: &crate::store::Store, cfg: &crate::config::Config, history: &History, id: i64, raw: &[u8]) -> anyhow::Result<Report> {
    let mime = crate::attachments::PreviewMime::for_checks(raw);
    let msg = MessageParser::default().parse(mime.raw());
    evaluate_parsed(store, cfg, history, id, msg.as_ref())
}

/// Use the outer message for authentication, even when the preview is decrypted.
pub fn evaluate_parsed(store: &crate::store::Store, cfg: &crate::config::Config, history: &History, id: i64,
                       msg: Option<&mail_parser::Message>) -> anyhow::Result<Report> {
    let account = store.account_of(id)?.unwrap_or_default();
    let trust = cfg.account(&account).map(trust_for).unwrap_or(Trust::Unknown);
    let from = msg.and_then(|m| m.header("From")).and_then(addr_of).map(|(_, a)| a);
    let date = msg.and_then(|m| m.date()).map(|d| d.to_timestamp()).unwrap_or(i64::MAX);
    let seen = match &from {
        Some(a) => Seen {
            address: Some(store.count_from(a, date)?),
            domain: match a.rsplit_once('@') {
                Some((_, d)) => Some(store.count_from_domain(d, date)?),
                None => None,
            },
        },
        None => Seen::default(),
    };
    let relevant;
    let history = if history.indexed {
        if !store.contact_index_ready()? { store.refresh_contacts(cfg, false)?; }
        let sender = msg.and_then(|m| m.header("From")).and_then(addr_of);
        let reply = msg.and_then(|m| m.header("Reply-To")).and_then(addr_of);
        relevant = store.sender_history(sender.as_ref().and_then(|(n,_)| n.as_deref()),
            sender.as_ref().map_or("", |(_,a)| a.as_str()), reply.as_ref().map(|(_,a)| a.as_str()))?;
        &relevant
    } else { history };
    let mut report = msg.map(|msg| check_parsed(msg, &trust, history, seen)).unwrap_or_default();
    for f in crate::filters::findings(store, id, cfg.filters.virus, msg)? {
        report.level = report.level.max(f.level);
        report.findings.push(f);
    }
    Ok(report)
}

/// Check up to `limit` local messages with missing or stale results,
/// newest first. Returns how many were done.
pub fn backfill(store: &crate::store::Store, cfg: &crate::config::Config, history: &History, limit: usize) -> anyhow::Result<usize> {
    store.queue_auth_conflicts()?;
    let todo = store.unchecked(limit)?;
    for (id, _, _) in &todo {
        if let Some(raw) = store.load_body(*id)? {
            run(store, cfg, history, *id, &raw)?;
        } else {
            store.skip_missing_check(*id)?;
        }
    }
    Ok(todo.len())
}


#[cfg(test)]
mod tests {
    use super::*;

    fn seen(n: u64) -> Seen {
        Seen { address: Some(n), domain: Some(n) }
    }

    fn msg(headers: &str) -> Vec<u8> {
        format!("{headers}\r\nSubject: s\r\nMessage-ID: <x@y>\r\nContent-Type: text/plain\r\n\r\nhi\r\n").into_bytes()
    }

    const TRUSTED_HEADER: &str = "Authentication-Results: mx1.mailhost.example; dkim=pass (1024-bit rsa key sha256) header.d=fieldnotes.example header.i=x@fieldnotes.example; dmarc=pass policy.published-domain-policy=quarantine header.from=fieldnotes.example; iprev=pass";

    #[test]
    fn a_sender_is_verified_only_when_your_server_vouches_for_it() {
        let trust = Trust::Server("test.example".into());
        let sender = |headers: &str| {
            let raw = format!("{headers}To: me@example.org\r\nSubject: s\r\n\r\nx\r\n");
            verified_sender(&MessageParser::default().parse(raw.as_bytes()).unwrap(), &trust)
        };
        let ours = "Authentication-Results: mx.test.example; dkim=pass header.d=bank.example; dmarc=pass header.from=bank.example\r\n";
        assert_eq!(sender(&format!("{ours}From: Alice <Alice@bank.example>\r\n")).as_deref(), Some("alice@bank.example"));
        assert_eq!(sender("From: alice@bank.example\r\n"), None);
        assert_eq!(sender("Authentication-Results: mx.evil.example; dmarc=pass header.from=bank.example\r\nFrom: alice@bank.example\r\n"), None);
        assert_eq!(sender("Authentication-Results: mx.test.example; dmarc=fail header.from=bank.example\r\nFrom: alice@bank.example\r\n"), None);
        assert_eq!(sender(&format!("{ours}From: alice@other.example\r\n")), None);
        // Multiple senders make the authenticated identity ambiguous.
        assert_eq!(sender(&format!("{ours}From: alice@bank.example\r\nFrom: mallory@bank.example\r\n")), None);
        assert_eq!(sender(&format!("{ours}From: alice@bank.example, mallory@bank.example\r\n")), None);
        let raw = format!("{ours}From: alice@bank.example\r\n\r\nx\r\n");
        assert_eq!(verified_sender(&MessageParser::default().parse(raw.as_bytes()).unwrap(), &Trust::Unknown), None);
    }

    #[test]
    fn a_neighbour_under_a_shared_suffix_does_not_vouch_for_the_sender() {
        let trust = Trust::Server("test.example".into());
        let sender = |ar: &str, from: &str| {
            let raw = format!("Authentication-Results: mx.test.example; {ar}\r\nFrom: {from}\r\nTo: me@example.org\r\nSubject: s\r\n\r\nx\r\n");
            verified_sender(&MessageParser::default().parse(raw.as_bytes()).unwrap(), &trust)
        };
        for (evil, victim) in [("attacker.onmicrosoft.com", "victim.onmicrosoft.com"), ("x.github.io", "y.github.io"), ("evil.co.uk", "bank.co.uk")] {
            let from = format!("boss@{victim}");
            assert_eq!(sender(&format!("dmarc=pass header.from={evil}"), &from), None, "{evil}");
            assert_eq!(sender(&format!("dkim=pass header.d={evil}"), &from), None, "{evil}");
            assert_eq!(sender(&format!("spf=pass smtp.mailfrom=bounce@{evil}"), &from), None, "{evil}");
            assert_eq!(sender(&format!("spf=pass smtp.mailfrom={evil}; dmarc=none"), &from), None, "{evil}");
        }
        // DNS names compare independently of case and a trailing dot.
        let from = "boss@victim.onmicrosoft.com";
        assert_eq!(sender("dmarc=pass header.from=Victim.onmicrosoft.com.", from).as_deref(), Some(from));
        assert_eq!(sender("dkim=pass header.d=victim.onmicrosoft.com", from).as_deref(), Some(from));
        assert_eq!(sender("spf=pass smtp.mailfrom=bounce@victim.onmicrosoft.com", from).as_deref(), Some(from));
        assert_eq!(sender("dmarc=pass", from), None);
        // A parent domain signature cannot authorize an arbitrary subdomain.
        assert_eq!(sender("dkim=pass header.d=bank.example; dmarc=pass header.from=mail.bank.example", "a@mail.bank.example").as_deref(), Some("a@mail.bank.example"));
        assert_eq!(sender("dkim=pass header.d=bank.example", "a@mail.bank.example"), None);
        // Display checks permit a broader domain match.
        let r = check(&msg("Authentication-Results: mx.test.example; dkim=pass header.d=bank.example\r\nFrom: a@mail.bank.example"), &trust, &History::default(), seen(3));
        assert!(r.findings[0].text.starts_with("Signed by bank.example"), "{r:?}");
    }

    #[test]
    fn only_a_providers_own_servers_are_trusted() {
        let account = |host: &str, extra: &str| -> Account {
            let cfg: crate::config::Config = toml::from_str(&format!(
                "[[account]]\nname='a'\n{extra}\n[[account.identity]]\naddress='me@example.org'\n[account.imap]\nhost='{host}'\nuser='me'\n[account.auth]\nmethod='password'\npassword='p'\n")).unwrap();
            cfg.accounts[0].clone()
        };
        let exchange = Trust::Exchange;
        let (google, fastmail) = (Trust::Server("mx.google.com".into()), Trust::Server("messagingengine.com".into()));
        for (host, trust) in [
            ("outlook.office365.com", &exchange), ("OUTLOOK.OFFICE.COM", &exchange), ("imap-mail.outlook.com", &exchange),
            ("outlook.office365.us", &exchange), ("outlook-dod.office365.us", &exchange), ("partner.outlook.cn", &exchange),
            ("imap.gmail.com", &google), ("imap.googlemail.com.", &google), ("imap.fastmail.com", &fastmail),
            ("outlook.company.com", &Trust::Unknown), ("mail.office365.example", &Trust::Unknown),
            ("gmail.example.org", &Trust::Unknown), ("imap.google.example", &Trust::Unknown),
            ("fastmail.example.net", &Trust::Unknown), ("messagingengine.example", &Trust::Unknown),
        ] {
            assert_eq!(&trust_for(&account(host, "")), trust, "{host}");
        }
        // A forged result on a server that only resembles Microsoft 365 verifies nobody.
        let bytes = msg("Authentication-Results: dmarc=pass header.from=bank.example\r\nFrom: bank@bank.example");
        let forged = MessageParser::default().parse_headers(&bytes[..]).unwrap();
        assert!(verified_sender(&forged, &trust_for(&account("outlook.company.com", ""))).is_none());
        // Naming the server is the way to trust one that strips incoming results.
        assert_eq!(trust_for(&account("outlook.company.com", "trusted_auth='exchange'")), Trust::Exchange);
        assert_eq!(trust_for(&account("mail.example.org", "trusted_auth='MX.Example.org'")), Trust::Server("mx.example.org".into()));
    }

    #[test]
    fn internal_exchange_delivery_only_silences_missing_results() {
        let cfg: crate::config::Config = toml::from_str(r#"
            [[account]]
            name="work"
            [[account.identity]]
            address="me@example.org"
            [account.imap]
            host="outlook.office365.com"
            user="me@example.org"
            [account.auth]
            method="password"
            password="unused"
        "#).unwrap();
        let mut account = cfg.accounts[0].clone();
        let internal = "From: coworker@EXAMPLE.org\r\nX-MS-Exchange-Organization-AuthAs: Internal\r\nX-MS-Exchange-Organization-AuthSource: mx.prod.outlook.com";
        let test = |account: &Account, headers: &str| {
            let bytes = msg(headers);
            let m = MessageParser::default().parse_headers(&bytes[..]).unwrap();
            assert!(verified_sender(&m, &trust_for(account)).is_none());
            internal_exchange_delivery(account, &m)
        };
        assert!(test(&account, internal));
        assert!(!test(&account, "From: coworker@example.org"));
        assert!(!test(&account, &internal.replace("Internal", "Anonymous")));
        assert!(!test(&account, &internal.replace("EXAMPLE.org", "other.example.org")));
        assert!(!test(&account, &internal.replace("mx.prod.outlook.com", "mx.example.org")));
        assert!(!test(&account, &format!("{internal}\r\nX-MS-Exchange-Organization-AuthAs: Anonymous")));
        assert!(!test(&account, &format!("{internal}\r\nFrom: other@example.org")));
        assert!(!test(&account, &format!("{internal}\r\nAuthentication-Results: dmarc=fail header.from=example.org")));
        account.trusted_auth = Some("mx.example.org".into());
        assert!(!test(&account, internal));
    }

    #[test]
    fn missing_dmarc_notice_does_not_duplicate_sender_warnings() {
        let trust = Trust::Server("mailhost.example".into());
        for (result, missing) in [
            ("", true),
            ("mx.evil.example; dmarc=pass header.from=shop.example", true),
            ("mailhost.example; dkim=pass header.d=shop.example", true),
            ("mailhost.example; dmarc=pass header.from=shop.example", false),
            ("mailhost.example; dmarc=fail header.from=shop.example", false),
            ("mailhost.example; dmarc=none", false),
        ] {
            let raw = msg(&format!("Authentication-Results: {result}\r\nFrom: Studio Shop <service@shop.example>"));
            let r = check(&raw, &trust, &History::default(), seen(3));
            assert_eq!(r.needs_dmarc_notice(), missing, "{result}: {r:?}");
            if !missing && !result.contains("dmarc=pass") {
                assert!(r.findings.iter().any(|f| f.level > 0));
            }
        }
    }

    #[test]
    fn matching_headers_must_each_verify_the_sender() {
        let trust = Trust::Server("test.example".into());
        let mail = |a, b| msg(&format!("Authentication-Results: mx.test.example; {a}\r\nAuthentication-Results: mx.test.example; {b}\r\nFrom: alice@bank.example"));
        let verify = |raw: &[u8]| verified_sender(&MessageParser::default().parse(raw).unwrap(), &trust);
        let pass = "dkim=pass header.d=bank.example";
        let dmarc = "dmarc=pass header.from=bank.example";
        for bad in ["dmarc=none; dkim=fail header.d=bank.example", "none", "dmarc=fail", "dkim=pass header.d=elsewhere.example"] {
            assert_eq!(verify(&mail(bad, pass)), None);
            assert_eq!(verify(&mail(dmarc, bad)), None);
        }
        assert_eq!(verify(&mail(dmarc, dmarc)).as_deref(), Some("alice@bank.example"));
        assert!(verify(&mail(pass, dmarc)).is_some());
        for (first, second, expected) in [(dmarc, "dmarc=fail", DMARC_PASS), ("dmarc=fail", dmarc, DMARC_FAILURE)] {
            let r = check(&mail(first, second), &trust, &History::default(), seen(3));
            assert!(r.findings[0].text.starts_with(expected));
            assert!(r.findings.iter().any(|f| f.text.contains("conflicting authentication results")));
        }
    }

    #[test]
    fn fastmail_separates_sender_checks_from_arc_and_reputation() {
        let trust = Trust::Server("messagingengine.com".into());
        let mx = "Authentication-Results: mx1.messagingengine.com;";
        let pass = "dkim2=none; dkim=pass header.d=bank.example;\r\n dmarc=pass header.from=bank.example; spf=fail";
        let aux = format!("{mx} x-csa=none; x-me-sender=none; x-ptr=pass\r\n{mx} bimi=none\r\n{mx} arc=pass (i=1);\r\n x-arc-dkim=pass; x-arc-dmarc=pass header.from=bank.example; x-arc-spf=pass");
        let mail = |headers: &str| msg(&format!("{headers}\r\nFrom: Alice <alice@bank.example>"));
        let verify = |raw: &[u8]| verified_sender(&MessageParser::default().parse(raw).unwrap(), &trust);
        let report = |raw: &[u8]| check(raw, &trust, &History::default(), seen(3));
        let direct = mail(&format!("{aux}\r\n{mx} {pass}"));
        assert_eq!(verify(&direct).as_deref(), Some("alice@bank.example"));
        assert_eq!(report(&direct).level, 0);
        assert!(!report(&direct).needs_dmarc_notice());
        assert_eq!(verify(&mail(&aux)), None);
        assert!(report(&mail(&aux)).needs_dmarc_notice());

        let fail = "dmarc=fail header.from=bank.example";
        for previous in [mx, "Authentication-Results: mx.google.com;"] {
            let relay = "Received: from relay.example by mx1.messagingengine.com";
            let forwarded = mail(&format!("{aux}\r\n{mx} {pass}\r\n{relay}\r\n{previous} {fail}"));
            assert_eq!(report(&forwarded).level, 0);
            assert!(verify(&forwarded).is_some());
            let bad = mail(&format!("{aux}\r\n{mx} {fail}\r\n{relay}\r\n{previous} {pass}"));
            assert_eq!(report(&bad).level, 3);
            assert_eq!(verify(&bad), None);
            assert_eq!(verify(&mail(&format!("{aux}\r\n{relay}\r\n{previous} {pass}"))), None);
        }
        for other in ["mx2.messagingengine.com", "mx.google.com"] {
            let raw = mail(&format!("{aux}\r\nAuthentication-Results: {other}; {pass}"));
            assert_eq!(verify(&raw), None);
        }
        let raw = mail(&format!("{mx} dkim=pass header.d=bank.example\r\n{mx} {pass}"));
        assert_eq!(report(&raw).level, 0);
        assert!(!report(&raw).needs_dmarc_notice());
        assert!(verify(&raw).is_some());
        assert_eq!(verify(&mail(&format!("{mx} arc=pass; none\r\n{mx} {pass}"))), None);
    }

    #[test]
    fn a_brand_logo_is_shown_only_as_fastmail_vouched_for_it() {
        use base64::Engine;
        let fastmail = Trust::Server("messagingengine.com".into());
        let mx = "Authentication-Results: phl-mx-02.messagingengine.com;";
        let svg = r#"<?xml version="1.0"?><svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><rect width="10" height="10"/></svg>"#;
        let encoded = base64::engine::general_purpose::STANDARD.encode(svg);
        // Fastmail folds the logo over many lines.
        let folded: Vec<&str> = encoded.as_bytes().chunks(40).map(|c| std::str::from_utf8(c).unwrap()).collect();
        let indicator = format!("BIMI-Indicator: {}", folded.join("\r\n "));
        let sender = format!("{mx}\r\n dkim=pass header.d=bank.example;\r\n dmarc=pass header.from=bank.example");
        let certified = format!("{mx}\r\n bimi=pass header.d=bank.example header.selector=default policy.authority=pass\r\n policy.mark-type=\"Registered Mark\" policy.authority-uri= https://bank.example/vmc.pem");
        let arrival = "BIMI-Location: v=BIMI1;\r\n l=https://bank.example/logo.svg\r\nX-ME-VSScore: 0\r\nReceived: from out.bank.example by phl-mx-02.messagingengine.com";
        let raw = |results: &str, after: &str, from: &str, below: &str| {
            format!("Received: from phl-mx-02 by phl-compute-04.internal\r\n{results}\r\n{after}{arrival}\r\n{below}From: {from}\r\nSubject: s\r\n\r\nx\r\n")
        };
        let logo = |raw: &str, trust: &Trust| brand_logo(&MessageParser::default().parse(raw.as_bytes()).unwrap(), trust);
        let usual = |results: &str| raw(results, &format!("{indicator}\r\n"), "Bank <news@bank.example>", "");
        assert_eq!(logo(&usual(&format!("{sender}\r\n{certified}")), &fastmail).as_deref(), Some(svg.as_bytes()));
        // A logo published for the parent domain covers its subdomains, but not other sites.
        let parent = certified.replace("header.d=bank.example", "header.d=example");
        let for_mail = raw(&format!("{}\r\n{certified}", sender.replace("=bank.example", "=mail.bank.example")), &format!("{indicator}\r\n"), "news@mail.bank.example", "");
        assert!(logo(&for_mail, &fastmail).is_some());
        assert_eq!(logo(&usual(&format!("{sender}\r\n{parent}")), &fastmail), None);

        // Only Fastmail's verified sender with a certified mark gets a logo.
        for results in [
            certified.clone(),
            format!("{}\r\n{certified}", sender.replace("dmarc=pass", "dmarc=fail")),
            format!("{sender}\r\n{}", certified.replace("policy.authority=pass", "policy.authority=none")),
            format!("{sender}\r\n{mx} bimi=pass header.d=bank.example header.selector=default"),
            format!("{sender}\r\n{}", certified.replace("bimi=pass", "bimi=fail")),
            format!("{sender}\r\n{}", certified.replace("header.d=bank.example", "header.d=other.example")),
            format!("{sender}\r\n{certified}\r\n{certified}"),
        ] {
            assert_eq!(logo(&usual(&results), &fastmail), None, "{results}");
        }
        let good = format!("{sender}\r\n{certified}");
        for trust in [Trust::Server("mx.google.com".into()), Trust::Exchange, Trust::Unknown] {
            assert_eq!(logo(&usual(&good.replace("phl-mx-02.messagingengine.com", "mx.google.com")), &trust), None);
        }
        assert_eq!(logo(&raw(&good, &format!("{indicator}\r\n"), "news@other.example", ""), &fastmail), None);

        // The logo must sit directly below Fastmail's results. Anything further
        // down could have come from the sender.
        let planted = format!("BIMI-Indicator: {}", base64::engine::general_purpose::STANDARD.encode("<svg/>"));
        assert_eq!(logo(&raw(&good, "", "news@bank.example", &format!("{indicator}\r\n")), &fastmail), None);
        assert_eq!(logo(&raw(&good, &format!("X-ME-VSScore: 0\r\n{indicator}\r\n"), "news@bank.example", ""), &fastmail), None);
        assert_eq!(logo(&raw(&good, &format!("{indicator}\r\n"), "news@bank.example", &format!("{planted}\r\n")), &fastmail).as_deref(), Some(svg.as_bytes()));

        // Oversized or non-SVG content is refused.
        let big = format!("<svg>{}</svg>", " ".repeat(MAX_BRAND_LOGO));
        let big = format!("BIMI-Indicator: {}\r\n", base64::engine::general_purpose::STANDARD.encode(big));
        assert_eq!(logo(&raw(&good, &big, "news@bank.example", ""), &fastmail), None);
        let png = format!("BIMI-Indicator: {}\r\n", base64::engine::general_purpose::STANDARD.encode("\u{89}PNG"));
        assert_eq!(logo(&raw(&good, &png, "news@bank.example", ""), &fastmail), None);
    }

    #[test]
    fn gmail_signing_identity_is_only_a_display_hint() {
        let trust = Trust::Server("mx.google.com".into());
        for (result, expected, verified) in [
            ("dkim=pass header.i=@bank.example", "Signed by", false),
            ("dkim=pass header.i=jane@bank.example header.d=other.example", UNCONFIRMED, false),
            ("spf=pass smtp.mailfrom=bounce@bank.example", "Sent from", true),
            ("dkim=pass header.i=@bank.example; dmarc=fail header.from=bank.example", DMARC_FAILURE, false),
        ] {
            let raw = msg(&format!("Authentication-Results: mx.google.com; {result}\r\nFrom: Jane <jane@bank.example>"));
            let report = check(&raw, &trust, &History::default(), seen(3));
            assert!(report.findings[0].text.starts_with(expected), "{report:?}");
            assert_eq!(verified_sender(&MessageParser::default().parse(&raw[..]).unwrap(), &trust).is_some(), verified);
        }
    }

    #[test]
    fn trusts_only_your_server() {
        let trust = Trust::Server("mailhost.example".into());
        let r = check(&msg(&format!("{TRUSTED_HEADER}\r\nFrom: Field Notes <subscriptions@fieldnotes.example>")), &trust, &History::default(), seen(3));
        assert_eq!(r.findings[0].text, "Sender verified by your server (DMARC pass for fieldnotes.example)");
        assert_eq!(r.level, 0);
        // Only the receiving account's trusted server can vouch for this sender.
        let forged = "Authentication-Results: mx.evil.example; dmarc=pass header.from=shop.example";
        let r = check(&msg(&format!("{forged}\r\nFrom: Studio Shop <service@shop.example>")), &trust, &History::default(), seen(3));
        assert!(r.findings.iter().all(|f| !f.text.contains("verified")), "{r:?}");
        let fail = "Authentication-Results: mx2.mailhost.example; dkim=fail; dmarc=fail header.from=shop.example";
        let r = check(&msg(&format!("{fail}\r\nFrom: Studio Shop <service@shop.example>")), &trust, &History::default(), seen(3));
        assert_eq!((r.findings[0].tone, r.level), (Tone::Bad, 3));
    }

    #[test]
    fn exchange_trusts_only_its_own_first_result() {
        let sender = |headers: &str| {
            let raw = msg(&format!("{headers}\r\nFrom: Alice <a@ledger.example>"));
            verified_sender(&MessageParser::default().parse(&raw[..]).unwrap(), &Trust::Exchange)
        };
        let pass = "Authentication-Results: mx.microsoft.com 1;\r\n dmarc=pass action=none header.from=ledger.example";
        assert_eq!(sender(pass).as_deref(), Some("a@ledger.example"));
        assert_eq!(sender(&pass.replace("mx.microsoft.com 1", "MX.MICROSOFT.COM")).as_deref(), Some("a@ledger.example"));
        assert_eq!(sender(&pass.replace("mx.microsoft.com", "other.mx.microsoft.com")), None);
        assert_eq!(sender(&pass.replace("ledger.example", "different.example")), None);
        assert_eq!(sender(&format!("Authentication-Results: mx.google.com; spf=none\r\n{pass}")), None);
        assert_eq!(sender(&format!("Authentication-Results: mx.microsoft.com 1; spf=none\r\n{pass}")), None);
        assert_eq!(sender(&format!("Authentication-Results: spf=none\r\n{pass}")), None);
    }

    #[test]
    fn microsoft_365() {
        let ex = "Authentication-Results: spf=pass (sender IP is 192.0.2.71) smtp.mailfrom=mg.ledger.example; dkim=pass (signature was verified) header.d=mg.ledger.example;dmarc=pass action=none header.from=ledger.example;compauth=pass reason=100";
        let r = check(&msg(&format!("{ex}\r\nX-MS-Exchange-Organization-SCL: 6\r\nFrom: Studio Ledger <hello@ledger.example>")), &Trust::Exchange, &History::default(), seen(1));
        assert!(r.findings[0].text.contains("DMARC pass for ledger.example"), "{r:?}");
        assert!(r.findings.iter().any(|f| f.text.contains("score 6 of 9")));
    }

    #[test]
    fn microsoft_display_name_on_unrelated_authenticated_domain() {
        let raw = msg("From: Microsoft <noreply@microsoft-suppport.com>\r\nAuthentication-Results: spf=pass smtp.mailfrom=microsoft-suppport.com; dkim=pass header.d=microsoft-suppport.com; dmarc=pass action=none header.from=microsoft-suppport.com; compauth=pass reason=100");
        let report = check(&raw, &Trust::Exchange, &History::default(), seen(0));
        assert!(!report.needs_dmarc_notice());
        assert_eq!(report.findings.iter().filter(|f| f.level > 0).map(|f| f.text.as_str()).collect::<Vec<_>>(), [
            "The sender's name says microsoft, but this email comes from microsoft-suppport.com, not a microsoft address",
            "This is the first email from anyone at microsoft-suppport.com",
        ]);
    }

    #[test]
    fn names_lookalikes_reply_to_attachments_first_time() {
        let mut h = History::default();
        h.names.insert("david rowan".into(), vec!["david@north.example".into()]);
        h.sites.insert("north.example".into());
        let check1 = |headers: &str, seen: Seen| check(&msg(headers), &Trust::Unknown, &h, seen);
        let r = check1("From: \"service@paypal.com\" <x@evil.example>", seen(5));
        assert!(r.findings.iter().any(|f| f.text == "The sender's name shows the address service@paypal.com, but this email was sent from x@evil.example"));
        let r = check1("From: David Rowan <ceo.office@personal.example>", seen(0));
        assert!(r.findings.iter().any(|f| f.text.contains("has come from david@north.example in the past")), "{r:?}");
        // Recognize alternate addresses already associated with the same correspondent.
        assert!(check1("From: David Rowan <drowan@personal.example>", seen(40)).findings.is_empty());
        assert!(check1("From: \"Alex (@alex.dev)\" <gitlab@git.north.example>", seen(9)).findings.is_empty());
        let r = check1("From: PayPal <support@pay-pal-help.example>", seen(5));
        assert!(r.findings.iter().any(|f| f.text.contains("The sender's name says paypal")), "{r:?}");
        let r = check1("From: Billing <billing@norty.example>", seen(5));
        assert!(r.findings.iter().any(|f| f.text == "This email comes from norty.example, which looks like north.example but is a different site"), "{r:?}");
        let r = check1("From: Billing <billing@paypa1.com>", seen(5));
        assert!(r.findings.iter().any(|f| f.text == "This email comes from paypa1.com, which looks like paypal.com but is a different site"), "{r:?}");
        let r = check1("From: Billing <billing@rnicrosoft.com>", seen(5));
        assert!(r.findings.iter().any(|f| f.text.contains("looks like microsoft.com")), "{r:?}");
        let r = check1("From: x <a@paypal.com.secure-login.example>", seen(5));
        assert!(r.findings.iter().any(|f| f.text.contains("starts with paypal.com")), "{r:?}");
        let r = check1("From: Billing <billing@vendor.example>\r\nReply-To: <vendor.billing@gmail.com>", seen(5));
        assert!(r.findings.iter().any(|f| f.text == "Replies to this email go to vendor.billing@gmail.com, a webmail address, not to vendor.example"), "{r:?}");
        assert!(check1("From: School <news@school.example>\r\nReply-To: <office@school2.example>", seen(5)).findings.is_empty(), "ordinary Reply-To");
        let r = check1("From: x <a@shop.example>\r\nReply-To: <collect@gmail.com>\r\nList-Id: <l.shop.example>", seen(5));
        assert!(r.findings.is_empty(), "lists set Reply-To on purpose: {r:?}");
        // An unfamiliar domain alone warrants an informational notice.
        let r = check1("From: New Person <new@somewhere.example>", seen(0));
        assert_eq!((r.findings[0].text.as_str(), r.level, r.new_sender), ("This is the first email from anyone at somewhere.example", 1, true));
        let r = check1("From: New Colleague <new@north.example>", Seen { address: Some(0), domain: Some(12) });
        assert_eq!((r.findings[0].text.as_str(), r.level), ("This is the first email from new@north.example", 1));
        let r = check1("From: PayPal <service@paypal-billing.example>", seen(0));
        assert!(r.findings.iter().any(|f| f.text == "This is the first email from anyone at paypal-billing.example" && f.level == 2), "{r:?}");
        // Shared webmail domains provide little sender-history evidence.
        let r = check1("From: Someone <thurn-fictional-sender@gmail.com>", Seen { address: Some(0), domain: Some(0) });
        assert_eq!(r.findings[0].text, "This is the first email from thurn-fictional-sender@gmail.com");
        assert!(check1("From: David Rowan <david@north.example>", seen(40)).findings.is_empty());
    }

    #[test]
    fn risky_attachments() {
        let raw = b"From: a <a@b.example>\r\nContent-Type: multipart/mixed; boundary=B\r\n\r\n--B\r\nContent-Type: text/plain\r\n\r\nhi\r\n--B\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"invoice.pdf.exe\"\r\n\r\nMZ\r\n--B\r\nContent-Type: text/html\r\nContent-Disposition: attachment; filename=\"login.html\"\r\n\r\n<form>\r\n--B--\r\n";
        let r = check(raw, &Trust::Unknown, &History::default(), seen(3));
        assert!(r.findings.iter().any(|f| f.tone == Tone::Bad && f.text.contains("ends in .exe. The .pdf before it")), "{r:?}");
        assert!(r.findings.iter().any(|f| f.text.contains("login.html can show a fake sign-in page")));
    }
}

//! Verify, decrypt, sign, and encrypt OpenPGP and S/MIME messages with GPGME using the
//! user's GnuPG keyrings and agent. Message processing runs offline without keyserver, WKD, CRL,
//! or OCSP lookups. Decrypted content stays out of disk storage and the search index.

use anyhow::{Context as _, Result, anyhow};
use gpgme::{Context, Protocol as GProto, SignatureSummary, Validity};
use mail_parser::{MessageParser, MimeHeaders};

#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    #[default]
    Pgp,
    Smime,
}

impl Protocol {
    fn gpgme(self) -> GProto {
        match self {
            Protocol::Pgp => GProto::OpenPgp,
            Protocol::Smime => GProto::Cms,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Protocol::Pgp => "OpenPGP",
            Protocol::Smime => "S/MIME",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum SigState {
    Good,
    Bad,
    UnknownKey,
    Expired,
    Revoked,
    Error(String),
}

#[derive(Clone, Debug)]
pub struct SigInfo {
    pub protocol: Protocol,
    pub state: SigState,
    /// "Name <email>" from the local keyring, or the fingerprint.
    pub signer: String,
    pub emails: Vec<String>,
    pub fingerprint: String,
    /// The key is valid (trusted) in the user's keyring.
    pub trusted: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub signatures: Vec<SigInfo>,
    pub encrypted: Option<Protocol>,
    /// Encrypted, but we couldn't decrypt (no secret key, etc.).
    pub decrypt_error: Option<String>,
    /// Attachments are still on the server: verify after `thurn-cli complete`.
    pub partial: bool,
    /// Old-style inline PGP in the text, not PGP/MIME.
    pub inline: bool,
    /// Signer address doesn't match the From address.
    pub from_mismatch: bool,
    /// Decryption requires a passphrase prompt that the active terminal view suppressed.
    pub locked: bool,
    /// Never ask for a passphrase (input).
    quiet: bool,
    refuse_decryption: bool,
}

impl Report {
    /// One line per finding, for display outside the message body.
    pub fn lines(&self) -> Vec<(Tone, String)> {
        let mut out = vec![];
        if self.partial {
            out.push((Tone::Warn, "Signature/encryption not checked: attachments are still on the server (thurn-cli complete)".into()));
        }
        match (self.encrypted, &self.decrypt_error) {
            (Some(p), None) if self.locked => {
                out.push((Tone::Warn, format!("Encrypted ({}) — needs your passphrase: D to decrypt", p.label())))
            }
            (Some(p), Some(e)) => out.push((Tone::Bad, format!("Encrypted ({}), cannot decrypt: {e}", p.label()))),
            (None, Some(e)) => out.push((Tone::Bad, format!("Encrypted, cannot decrypt: {e}"))),
            (Some(p), None) => out.push((Tone::Good, format!("Encrypted ({}) — decrypted for display only", p.label()))),
            (None, None) => {}
        }
        for s in &self.signatures {
            let (tone, what) = match &s.state {
                SigState::Good if s.trusted => (Tone::Good, "Good signature"),
                SigState::Good => (Tone::Warn, "Good signature, but the key is not trusted"),
                SigState::Bad => (Tone::Bad, "BAD signature — the message was changed"),
                SigState::UnknownKey => (Tone::Warn, "Signed with a key you don't have (K looks it up)"),
                SigState::Expired => (Tone::Warn, "Signature or key expired"),
                SigState::Revoked => (Tone::Bad, "Signed with a revoked key"),
                SigState::Error(e) => (Tone::Bad, e.as_str()),
            };
            out.push((tone, format!("{what} ({}) from {}  [{}]", s.protocol.label(), s.signer, short(&s.fingerprint))));
        }
        if self.from_mismatch {
            out.push((Tone::Bad, "The signer is not the sender shown in From".into()));
        }
        if self.inline {
            out.push((Tone::Warn, "Inline PGP: only the text is covered, not attachments or headers".into()));
        }
        out
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Tone {
    Good,
    Warn,
    Bad,
}

fn short(fpr: &str) -> String {
    let f = fpr.replace(' ', "");
    if f.len() > 16 { f[f.len() - 16..].to_string() } else { f }
}

/// Hold the verification report and any decrypted display bytes in memory.
pub struct Opened {
    pub report: Report,
    pub display: Option<Vec<u8>>,
}

pub(crate) fn context(p: Protocol) -> Result<Context> {
    let mut ctx = Context::from_protocol(p.gpgme()).context("GnuPG (gpgme) not available")?;
    ctx.set_offline(true);  // Keep verification offline, including certificate revocation checks.
    Ok(ctx)
}

/// Decrypting failed only because we didn't let gpg-agent ask for the passphrase.
fn needs_passphrase(e: &gpgme::Error) -> bool {
    [gpgme::Error::CANCELED, gpgme::Error::NO_PASSPHRASE, gpgme::Error::BAD_PASSPHRASE].iter().any(|c| c.code() == e.code())
}

/// Byte offset just past the header block's blank line.
fn header_end(raw: &[u8]) -> Option<usize> {
    raw.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4).or_else(|| raw.windows(2).position(|w| w == b"\n\n").map(|i| i + 2))
}

/// The parts of a multipart body, byte-exact (each without the line break
/// that precedes the next boundary; RFC 2046).
pub(crate) fn split_parts<'a>(body: &'a [u8], boundary: &str) -> Vec<&'a [u8]> {
    let delim = format!("--{boundary}");
    let d = delim.as_bytes();
    let mut starts = vec![];
    let mut i = 0;
    while let Some(off) = body[i..].windows(d.len()).position(|w| w == d) {
        let at = i + off;
        if at == 0 || body[at - 1] == b'\n' {
            starts.push(at);
        }
        i = at + d.len();
    }
    let mut parts = vec![];
    for w in starts.windows(2) {
        let (a, b) = (w[0], w[1]);
        let line_end = body[a..b].iter().position(|&c| c == b'\n').map(|p| a + p + 1).unwrap_or(b);
        let mut end = b;
        if end > line_end && body[end - 1] == b'\n' {
            end -= 1;
            if end > line_end && body[end - 1] == b'\r' {
                end -= 1;
            }
        }
        parts.push(&body[line_end..end]);
    }
    parts
}

/// Outer headers (From, To, Subject …) with an inner MIME entity, for display.
pub(crate) fn splice(outer: &[u8], entity: &[u8]) -> Vec<u8> {
    let end = header_end(outer).unwrap_or(outer.len());
    let head = String::from_utf8_lossy(&outer[..end]);
    let mut out = Vec::with_capacity(end + entity.len());
    let mut skip = false;
    for line in head.split_inclusive('\n') {
        let folded = line.starts_with(' ') || line.starts_with('\t');
        if !folded {
            let name = line.split(':').next().unwrap_or("").trim().to_ascii_lowercase();
            // Content headers describe the encrypted wrapper and must be replaced when exposing
            // its payload.
            skip = name.starts_with("content-") || name == "mime-version" || line.trim().is_empty();
        }
        if !skip {
            out.extend_from_slice(line.as_bytes());
        }
    }
    out.extend_from_slice(b"MIME-Version: 1.0\r\n");
    // Only the entity's Content-* headers describe the payload. Its other headers are
    // unauthenticated text that would override the outer From, Reply-To or Subject, which
    // the sender checks evaluate.
    let (head, body) = if entity.starts_with(b"\r\n") || entity.starts_with(b"\n") {
        (&entity[..0], entity.strip_prefix(b"\r\n").or_else(|| entity.strip_prefix(b"\n")).unwrap_or(entity))
    } else {
        match header_end(entity) {
            Some(end) => (&entity[..end], &entity[end..]),
            None => (entity, &entity[entity.len()..]),
        }
    };
    let mut keep = false;
    let mut kept = false;
    for line in head.split_inclusive(|&b| b == b'\n') {
        if line.trim_ascii().is_empty() {
            break;
        }
        if !matches!(line[0], b' ' | b'\t') {
            let name = line.split(|&b| b == b':').next().unwrap_or_default();
            keep = line.contains(&b':') && name.trim_ascii().to_ascii_lowercase().starts_with(b"content-");
        }
        if keep {
            out.extend_from_slice(line);
            kept |= !line.ends_with(b"\n");
        }
    }
    if kept {
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(body);
    out
}

fn signer_info(ctx: &mut Context, p: Protocol, sig: &gpgme::results::Signature<'_>) -> SigInfo {
    let fingerprint = sig.fingerprint().unwrap_or("").to_string();
    let summary = sig.summary();
    let state = match sig.status() {
        _ if summary.contains(SignatureSummary::KEY_MISSING) => SigState::UnknownKey,
        _ if summary.contains(SignatureSummary::KEY_REVOKED) => SigState::Revoked,
        Ok(()) if summary.intersects(SignatureSummary::KEY_EXPIRED | SignatureSummary::SIG_EXPIRED) => SigState::Expired,
        Ok(()) => SigState::Good,
        Err(e) if e.code() == gpgme::Error::NO_PUBKEY.code() => SigState::UnknownKey,
        Err(e) if e.code() == gpgme::Error::BAD_SIGNATURE.code() => SigState::Bad,
        Err(e) => SigState::Error(e.to_string()),
    };
    let (mut signer, mut emails) = (fingerprint.clone(), vec![]);
    if let Ok(key) = ctx.get_key(fingerprint.as_str()) {
        for uid in key.user_ids() {
            if let Ok(e) = uid.email()
                && !e.is_empty()
            {
                // gpgsm encloses S/MIME addresses in angle brackets.
                emails.push(e.trim_matches(['<', '>']).to_ascii_lowercase());
            }
        }
        if let Some(uid) = key.user_ids().find(|u| u.email().is_ok_and(|e| !e.is_empty())).or_else(|| key.user_ids().next()) {
            signer = uid.id().unwrap_or(&fingerprint).to_string();
        }
        // Extract the common name from the S/MIME subject distinguished name for display.
        if p == Protocol::Smime
            && let Some(cn) = key.user_ids().next().and_then(|u| u.id().ok()).and_then(|dn| {
                dn.split(',').find_map(|part| part.trim().strip_prefix("CN=").map(str::to_string))
            })
            && let Some(addr) = emails.first()
        {
            signer = format!("{cn} <{addr}>");
        }
    }
    let trusted = matches!(sig.validity(), Validity::Full | Validity::Ultimate);
    SigInfo { protocol: p, state, signer, emails, fingerprint, trusted }
}

fn verify_detached(p: Protocol, sig: &[u8], signed: &[u8]) -> Result<Vec<SigInfo>> {
    let mut ctx = context(p)?;
    let result = ctx.verify_detached(sig, signed)?;
    let sigs: Vec<_> = result.signatures().collect();
    Ok(sigs.iter().map(|s| signer_info(&mut ctx, p, s)).collect())
}

/// Largest plaintext accepted for `input` bytes of signed or encrypted data. OpenPGP data can be
/// compressed, so a few kilobytes can expand to gigabytes.
fn output_limit(input: usize) -> usize {
    input.saturating_mul(32).clamp(64 << 20, 1 << 30)
}

/// Collects gpgme output and fails the operation once it exceeds `limit`.
struct Capped<'a> {
    out: &'a mut Vec<u8>,
    limit: usize,
    exceeded: &'a mut bool,
}

impl std::io::Write for Capped<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.out.len().saturating_add(buf.len()) > self.limit {
            *self.exceeded = true;
            return Err(std::io::Error::other("output too large"));
        }
        self.out.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Run a gpgme operation writing into a capped buffer.
fn capped_output<T>(
    input: &[u8],
    run: impl FnOnce(gpgme::Data<'_>) -> std::result::Result<T, gpgme::Error>,
) -> (std::result::Result<T, gpgme::Error>, Vec<u8>, bool) {
    let (mut out, mut exceeded) = (Vec::new(), false);
    let result = match gpgme::Data::from_writer(Capped { out: &mut out, limit: output_limit(input.len()), exceeded: &mut exceeded }) {
        Ok(data) => run(data),
        Err(e) => Err(e.error()),
    };
    (result, out, exceeded)
}

fn too_large() -> anyhow::Error {
    anyhow!("The protected content expands to more than this message can hold. It was not opened.")
}

fn verify_opaque(p: Protocol, signed: &[u8]) -> Result<(Vec<SigInfo>, Vec<u8>)> {
    let mut ctx = context(p)?;
    let (result, plain, exceeded) = capped_output(signed, |out| ctx.verify_opaque(signed, out));
    if exceeded {
        return Err(too_large());
    }
    let result = result?;
    let sigs: Vec<_> = result.signatures().collect();
    Ok((sigs.iter().map(|s| signer_info(&mut ctx, p, s)).collect(), plain))
}

/// Mark the report locked if quiet decryption requires a passphrase.
fn decrypt(p: Protocol, cipher: &[u8], report: &mut Report) -> Result<(Vec<SigInfo>, Vec<u8>)> {
    anyhow::ensure!(!report.refuse_decryption, "Decryption disabled");
    let mut ctx = context(p)?;
    if report.quiet {
        ctx.set_pinentry_mode(gpgme::PinentryMode::Cancel)?;
    }
    let (result, plain, exceeded) = capped_output(cipher, |out| ctx.decrypt_and_verify(cipher, out));
    if exceeded {
        return Err(too_large());
    }
    let (_, verify) = result.map_err(|e| {
        report.locked |= report.quiet && needs_passphrase(&e);
        anyhow!("{e}")
    })?;
    let sigs: Vec<_> = verify.signatures().collect();
    Ok((sigs.iter().map(|s| signer_info(&mut ctx, p, s)).collect(), plain))
}

/// Decoded content of a single MIME entity (headers + body).
fn entity_content(entity: &[u8]) -> Vec<u8> {
    MessageParser::default().parse(entity).and_then(|m| m.parts.first().map(|p| p.contents().to_vec())).unwrap_or_default()
}

fn from_addr(raw: &[u8]) -> Option<String> {
    let m = MessageParser::default().parse_headers(raw)?;
    m.from()?.first()?.address().map(str::to_ascii_lowercase)
}

/// Verify and/or decrypt a message for reading (gpg-agent may ask for a passphrase).
pub fn open(raw: &[u8]) -> Opened {
    open_with(raw, false, false)
}

/// Suppress terminal pinentry and set `report.locked` when decryption needs a passphrase.
pub fn open_quiet(raw: &[u8]) -> Opened {
    open_with(raw, true, false)
}

/// Reconstruct the reader's signed MIME without ever asking GPG to decrypt.
pub fn for_drag(raw: &[u8]) -> Result<std::borrow::Cow<'_, [u8]>> {
    let opened = open_with(raw, true, true);
    anyhow::ensure!(opened.report.encrypted.is_none(), "Encrypted attachments cannot be dragged. Use Save As.");
    anyhow::ensure!(!opened.report.locked && opened.report.decrypt_error.is_none(), "Could not open the signed message.");
    Ok(opened.display.map_or(std::borrow::Cow::Borrowed(raw), std::borrow::Cow::Owned))
}

fn open_with(raw: &[u8], quiet: bool, refuse_decryption: bool) -> Opened {
    let mut report = Report { quiet, refuse_decryption, ..Default::default() };
    if looks_protected(raw) && !crate::partial::omitted(raw).is_empty() {
        report.partial = true;
        return Opened { report, display: None };
    }
    let display = unwrap(raw, raw, &mut report, 0);
    if let Some(from) = from_addr(raw)
        && !report.signatures.is_empty()
        && report.signatures.iter().all(|s| !s.emails.is_empty() && !s.emails.contains(&from))
    {
        report.from_mismatch = true;
    }
    Opened { report, display }
}

fn looks_protected(raw: &[u8]) -> bool {
    let end = header_end(raw).unwrap_or(raw.len());
    let head = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
    head.contains("multipart/signed") || head.contains("multipart/encrypted") || head.contains("pkcs7-mime")
}

/// Peel protection layers. `outer` keeps the original headers for display.
fn unwrap(outer: &[u8], entity: &[u8], report: &mut Report, depth: u8) -> Option<Vec<u8>> {
    if depth > 4 {
        return None;
    }
    // Inspect the envelope without decoding ordinary multipart attachments.
    let msg = MessageParser::default().parse_headers(entity)?;
    let ct = msg.content_type()?;
    let (ty, sub) = (ct.ctype().to_ascii_lowercase(), ct.subtype().unwrap_or("").to_ascii_lowercase());
    let attr = |k: &str| ct.attribute(k).map(str::to_ascii_lowercase);
    let body_at = header_end(entity)?;
    match (ty.as_str(), sub.as_str()) {
        ("multipart", "signed") => {
            let boundary = ct.attribute("boundary")?;
            let parts = split_parts(&entity[body_at..], boundary);
            let (signed, sigpart) = (parts.first()?, parts.get(1)?);
            let p = match attr("protocol").as_deref() {
                Some("application/pgp-signature") => Protocol::Pgp,
                Some("application/pkcs7-signature" | "application/x-pkcs7-signature") => Protocol::Smime,
                _ => return None,
            };
            match verify_detached(p, &entity_content(sigpart), signed) {
                Ok(sigs) => report.signatures.extend(sigs),
                Err(e) => report.signatures.push(SigInfo {
                    protocol: p,
                    state: SigState::Error(format!("cannot verify: {e}")),
                    signer: "?".into(),
                    emails: vec![],
                    fingerprint: String::new(),
                    trusted: false,
                }),
            }
            let inner = splice(outer, signed);
            Some(unwrap(outer, signed, report, depth + 1).unwrap_or(inner))
        }
        ("multipart", "encrypted") if attr("protocol").as_deref() == Some("application/pgp-encrypted") => {
            let boundary = ct.attribute("boundary")?;
            let parts = split_parts(&entity[body_at..], boundary);
            report.encrypted = Some(Protocol::Pgp);
            match decrypt(Protocol::Pgp, &entity_content(parts.get(1)?), report) {
                Ok((sigs, plain)) => {
                    report.signatures.extend(sigs);
                    Some(unwrap(outer, &plain, report, depth + 1).unwrap_or_else(|| splice(outer, &plain)))
                }
                Err(e) => {
                    if !report.locked {
                        report.decrypt_error = Some(e.to_string());
                    }
                    None
                }
            }
        }
        ("application", "pkcs7-mime" | "x-pkcs7-mime") => {
            let data = entity_content(entity);
            let kind = attr("smime-type");
            let opened = if kind.as_deref() == Some("signed-data") {
                verify_opaque(Protocol::Smime, &data).map(|(s, p)| (s, p, false))
            } else {
                report.encrypted = Some(Protocol::Smime);
                decrypt(Protocol::Smime, &data, report).map(|(s, p)| (s, p, true))
            };
            match opened {
                Ok((sigs, plain, _)) => {
                    report.signatures.extend(sigs);
                    Some(unwrap(outer, &plain, report, depth + 1).unwrap_or_else(|| splice(outer, &plain)))
                }
                Err(e) => {
                    if !report.locked {
                        report.decrypt_error = Some(e.to_string());
                    }
                    None
                }
            }
        }
        ("text", "plain") if depth == 0 => {
            let text = MessageParser::default().parse(entity)?.body_text(0)?.into_owned();
            let (sigs, plain, encrypted) = if text.contains("-----BEGIN PGP MESSAGE-----") {
                report.inline = true;
                report.encrypted = Some(Protocol::Pgp);
                match decrypt(Protocol::Pgp, text.as_bytes(), report) {
                    Ok((s, p)) => (s, p, true),
                    Err(e) => {
                        if !report.locked {
                            report.decrypt_error = Some(e.to_string());
                        }
                        return None;
                    }
                }
            } else if text.contains("-----BEGIN PGP SIGNED MESSAGE-----") {
                verify_opaque(Protocol::Pgp, text.as_bytes()).map(|(s, p)| (s, p, false)).ok()?
            } else {
                return None;
            };
            report.inline = true;
            report.signatures.extend(sigs);
            if encrypted {
                report.encrypted = Some(Protocol::Pgp);
            }
            let mut ent = b"Content-Type: text/plain; charset=utf-8\r\n\r\n".to_vec();
            ent.extend_from_slice(&plain);
            Some(splice(outer, &ent))
        }
        _ => None,
    }
}

/// When an identity encrypts new messages.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EncryptPolicy {
    #[default]
    Never,
    Always,
    /// Whenever every recipient has a key in your keyring.
    WhenPossible,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Security {
    pub sign: bool,
    pub encrypt: bool,
    /// Encrypt if every recipient has a key (`encrypt` follows, see `resolve`).
    pub auto: bool,
    pub protocol: Protocol,
    /// Key to sign with and encrypt to self (fingerprint, key id or address).
    /// None: the key for the From address.
    pub key: Option<String>,
}

impl Security {
    /// For the editor's `Security:` line: "none", "sign pgp", "sign encrypt smime"…
    pub fn header(&self) -> String {
        if !self.sign && !self.encrypt && !self.auto {
            return "none".into();
        }
        let mut w = vec![];
        if self.sign {
            w.push("sign");
        }
        if self.auto {
            w.push("auto");
        } else if self.encrypt {
            w.push("encrypt");
        }
        w.push(if self.protocol == Protocol::Smime { "smime" } else { "pgp" });
        w.join(" ")
    }

    /// Read the editor's `Security:` line. Returns the protocol if one was named.
    pub fn parse(&mut self, v: &str) -> Result<Option<Protocol>> {
        let (mut sign, mut encrypt, mut auto, mut proto) = (false, false, false, None);
        for w in v.split([' ', ',', '+']).filter(|w| !w.is_empty()) {
            match w.to_ascii_lowercase().as_str() {
                "none" | "off" | "plain" => {}
                "sign" | "signed" => sign = true,
                "encrypt" | "encrypted" => encrypt = true,
                "auto" | "when-possible" => auto = true,
                "pgp" | "openpgp" | "gpg" => proto = Some(Protocol::Pgp),
                "smime" | "s/mime" => proto = Some(Protocol::Smime),
                other => anyhow::bail!("Security: unknown word {other:?} (use: none, sign, encrypt, auto, pgp, smime)"),
            }
        }
        (self.sign, self.encrypt, self.auto) = (sign, encrypt, auto && !encrypt);
        if let Some(p) = proto {
            self.protocol = p;
        }
        Ok(proto)
    }

    /// "auto": encrypt exactly when every recipient has a usable key.
    pub fn resolve(&mut self, recipients: &[String]) {
        if self.auto {
            self.encrypt = !recipients.is_empty() && missing_keys(self.protocol, recipients).is_ok_and(|m| m.is_empty());
        }
    }

    /// The send prompt's toggle: none → sign → sign + encrypt → none.
    pub fn cycle(&mut self) {
        (self.sign, self.encrypt) = match (self.sign, self.encrypt) {
            (false, _) => (true, false),
            (true, false) => (true, true),
            (true, true) => (false, false),
        };
        self.auto = false;
    }
}

impl Report {
    /// OpenPGP keys that signed this but aren't in the keyring (to look up).
    pub fn unknown_pgp_keys(&self) -> Vec<String> {
        self.signatures
            .iter()
            .filter(|s| s.protocol == Protocol::Pgp && s.state == SigState::UnknownKey && !s.fingerprint.is_empty())
            .map(|s| s.fingerprint.clone())
            .collect()
    }
}

/// Recipients without a usable key (local keyring only).
pub fn missing_keys(p: Protocol, recipients: &[String]) -> Result<Vec<String>> {
    let mut ctx = context(p)?;
    Ok(recipients.iter().filter(|r| find_recipient(&mut ctx, r).is_none()).cloned().collect())
}

fn find_recipient(ctx: &mut Context, r: &str) -> Option<gpgme::Key> {
    ctx.find_keys([r]).ok().and_then(|mut it| it.find_map(|k| k.ok().filter(|k| usable(k) && k.can_encrypt() && has_address(k, r))))
}

pub const DEFAULT_KEYSERVER: &str = "hkps://keys.openpgp.org";

/// The gpg command that looks up one address, fingerprint or key ID. Addresses come from
/// messages: a valid address can start with `--` and contain `=` and `/`, so it must never be
/// read as an option.
fn fetch_command(item: &str, keyserver: &str) -> Result<std::process::Command> {
    anyhow::ensure!(
        !item.is_empty() && !item.starts_with('-') && !item.chars().any(char::is_control),
        "{} is not an address or key ID",
        item.escape_debug()
    );
    let mut cmd = std::process::Command::new("gpg");
    cmd.args(["--batch", "--status-fd", "1", "--keyserver", keyserver]);
    if item.contains('@') {
        cmd.args(["--auto-key-locate", "clear,nodefault,wkd,keyserver", "--locate-external-keys", "--", item]);
    } else {
        cmd.args(["--recv-keys", "--", item]);
    }
    Ok(cmd)
}

/// Import keys on user request. Try WKD before the keyserver for addresses. Fingerprints and key
/// IDs go directly to the keyserver. Return imported fingerprints per query.
pub fn fetch_keys(items: &[String], keyserver: &str) -> Vec<(String, Result<Vec<String>>)> {
    items
        .iter()
        .map(|item| {
            let res = fetch_command(item, keyserver).and_then(|mut cmd| cmd.output().context("running gpg")).and_then(|out| {
                let status = String::from_utf8_lossy(&out.stdout);
                let fprs: Vec<String> = status
                    .lines()
                    .filter_map(|l| l.strip_prefix("[GNUPG:] IMPORT_OK "))
                    .filter_map(|l| l.split_whitespace().nth(1).map(str::to_string))
                    .collect();
                if fprs.is_empty() {
                    let err = String::from_utf8_lossy(&out.stderr);
                    let why = err.lines().rfind(|l| !l.trim().is_empty()).unwrap_or("no key found").trim().to_string();
                    Err(anyhow!("{why}"))
                } else {
                    Ok(fprs)
                }
            });
            (item.clone(), res)
        })
        .collect()
}

/// Bare LF → CRLF (signatures are made over canonical text).
fn crlf(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + data.len() / 40);
    for (i, &b) in data.iter().enumerate() {
        if b == b'\n' && (i == 0 || data[i - 1] != b'\r') {
            out.push(b'\r');
        }
        out.push(b);
    }
    out
}

/// Split a built message into its outer headers (From, To, Subject…) and the
/// MIME entity (Content-* headers and body) that gets signed or encrypted.
fn split_entity(raw: &[u8]) -> Result<(Vec<u8>, Vec<u8>)> {
    let end = header_end(raw).context("message has no header block")?;
    let (mut outer, mut entity) = (vec![], vec![]);
    let mut field: Vec<u8> = vec![];
    let mut flush = |field: &mut Vec<u8>| {
        if field.is_empty() {
            return;
        }
        let name = field.split(|&b| b == b':').next().unwrap_or(b"").to_ascii_lowercase();
        if name.starts_with(b"content-") {
            entity.extend_from_slice(field);
        } else if name != b"mime-version" {
            outer.extend_from_slice(field);
        }
        field.clear();
    };
    for line in raw[..end].split_inclusive(|&b| b == b'\n') {
        if line == b"\r\n" || line == b"\n" {
            break;
        }
        if !matches!(line.first(), Some(b' ' | b'\t')) {
            flush(&mut field);
        }
        field.extend_from_slice(line);
    }
    flush(&mut field);
    let mut ent = crlf(&entity);
    ent.extend_from_slice(b"\r\n");
    ent.extend_from_slice(&crlf(&raw[end..]));
    Ok((crlf(&outer), ent))
}

fn base64_lines(data: &[u8]) -> Vec<u8> {
    use base64::Engine;
    let b = base64::engine::general_purpose::STANDARD.encode(data);
    let mut out = Vec::with_capacity(b.len() + b.len() / 38);
    for chunk in b.as_bytes().chunks(76) {
        out.extend_from_slice(chunk);
        out.extend_from_slice(b"\r\n");
    }
    out
}

fn usable(k: &gpgme::Key) -> bool {
    !(k.is_revoked() || k.is_expired() || k.is_disabled() || k.is_invalid())
}

/// The key has a user id for exactly this address (find_keys matches substrings).
fn has_address(k: &gpgme::Key, addr: &str) -> bool {
    k.user_ids().any(|u| u.email().is_ok_and(|e| e.trim_matches(['<', '>']).eq_ignore_ascii_case(addr)))
}

/// Sender addresses with usable local private keys. Listing keys is offline and does not unlock them.
pub fn personal_key_addresses() -> std::collections::HashSet<String> {
    let mut addresses = std::collections::HashSet::new();
    for protocol in [Protocol::Pgp, Protocol::Smime] {
        let Ok(mut ctx) = context(protocol) else { continue };
        let Ok(keys) = ctx.secret_keys() else { continue };
        for key in keys.flatten().filter(|k| usable(k) && (k.can_sign() || k.can_encrypt())) {
            for uid in key.user_ids() {
                if let Ok(email) = uid.email() {
                    addresses.insert(email.trim_matches(['<', '>']).to_ascii_lowercase());
                }
            }
        }
    }
    addresses
}

/// Include the sender's key so encrypted Sent copies remain readable.
fn own_key(ctx: &mut Context, sec: &Security, from: &str) -> Result<gpgme::Key> {
    let label = sec.protocol.label();
    let pattern = sec.key.as_deref().unwrap_or(from);
    let by_address = sec.key.is_none();
    let fpr = ctx
        .find_secret_keys([pattern])
        .with_context(|| format!("looking up your {label} key"))?
        .filter_map(|k| k.ok())
        .find(|k| usable(k) && (!sec.sign || k.can_sign()) && (!by_address || has_address(k, from)))
        .and_then(|k| k.fingerprint().ok().map(str::to_string))
        .ok_or_else(|| {
            let hint = if by_address { "set pgp_key / smime_key for this identity, or " } else { "" };
            anyhow!("no usable {label} secret key for {pattern} ({hint}send without Security)")
        })?;
    ctx.get_key(&fpr).with_context(|| format!("loading key {fpr}"))
}

/// Local editor records include unfinished headers, so protect the entire
/// record instead of just the MIME entity used for outgoing mail.
pub(crate) fn encrypt_editor(sec: &Security, from: &str, plain: &[u8]) -> Result<Vec<u8>> {
    let mut ctx = context(sec.protocol)?;
    let key = own_key(&mut ctx, sec, from)?;
    let mut flags = gpgme::EncryptFlags::ALWAYS_TRUST;
    if sec.protocol == Protocol::Pgp {
        flags |= gpgme::EncryptFlags::NO_COMPRESS;
    }
    let mut cipher = Vec::new();
    ctx.encrypt_with_flags([&key], plain, &mut cipher, flags).context("Cannot encrypt the recovery copy")?;
    // Never publish a record the bounded reader cannot reopen.
    anyhow::ensure!(plain.len() <= output_limit(cipher.len()), "This draft is too large for encrypted recovery.");
    Ok(cipher)
}

pub(crate) fn decrypt_editor(protocol: Protocol, cipher: &[u8]) -> Result<Vec<u8>> {
    let mut ctx = context(protocol)?;
    let (result, plain, exceeded) = capped_output(cipher, |out| ctx.decrypt(cipher, out));
    if exceeded { return Err(too_large()); }
    result.context("Cannot unlock the recovery copy. Check your decryption key.")?;
    Ok(plain)
}

/// Every recipient's key, from the local keyring only. Missing keys are an
/// error: the message is never sent in plain text by surprise.
fn recipient_keys(ctx: &mut Context, p: Protocol, recipients: &[String]) -> Result<Vec<gpgme::Key>> {
    let (mut keys, mut missing) = (vec![], vec![]);
    for r in recipients {
        match find_recipient(ctx, r) {
            Some(k) => keys.push(k),
            None => missing.push(r.as_str()),
        }
    }
    if !missing.is_empty() {
        let how = if p == Protocol::Pgp { "gpg --import" } else { "gpgsm --import" };
        anyhow::bail!(
            "no {} key for {} (k at the send prompt looks it up, or import it with {how}, or send without encryption: Security: sign)",
            p.label(),
            missing.join(", ")
        );
    }
    Ok(keys)
}

/// Probe signing without prompting so the TUI can release the terminal before pinentry.
pub fn needs_unlock(sec: &Security, from: &str) -> bool {
    if !sec.sign {
        return false;
    }
    let attempt = || -> std::result::Result<(), Option<gpgme::Error>> {
        let mut ctx = context(sec.protocol).map_err(|_| None)?;
        ctx.set_pinentry_mode(gpgme::PinentryMode::Cancel).map_err(Some)?;
        let me = own_key(&mut ctx, sec, from).map_err(|_| None)?;
        ctx.add_signer(&me).map_err(Some)?;
        let mut sig = vec![];
        ctx.sign_detached(&b"thurn unlock"[..], &mut sig).map(|_| ()).map_err(Some)
    };
    // Leave missing keys and other failures to the pre-send checks.
    matches!(attempt(), Err(Some(e)) if needs_passphrase(&e))
}

/// Prime the agent's passphrase cache before returning to the full-screen editor.
pub fn unlock(sec: &Security, from: &str) -> Result<()> {
    if !sec.sign {
        return Ok(());
    }
    let mut ctx = context(sec.protocol)?;
    let me = own_key(&mut ctx, sec, from)?;
    ctx.add_signer(&me)?;
    let mut sig = vec![];
    ctx.sign_detached(&b"thurn unlock"[..], &mut sig).context("unlocking your key")?;
    Ok(())
}

/// Check required keys before submitting so missing keys can be resolved in the editor.
pub fn check_keys(sec: &Security, from: &str, recipients: &[String]) -> Result<()> {
    if !sec.sign && !sec.encrypt {
        return Ok(());
    }
    let mut ctx = context(sec.protocol)?;
    own_key(&mut ctx, sec, from)?;
    if sec.encrypt {
        recipient_keys(&mut ctx, sec.protocol, recipients)?;
    }
    Ok(())
}

/// micalg parameter from the hash gpg used: pgp-sha512, sha-256…
fn micalg(p: Protocol, r: &gpgme::SigningResult) -> String {
    let name = r.new_signatures().next().and_then(|s| s.hash_algorithm().name().ok()).unwrap_or("SHA256").to_ascii_lowercase();
    match p {
        Protocol::Pgp => format!("pgp-{name}"),
        Protocol::Smime => name.replacen("sha", "sha-", 1),
    }
}

fn boundary() -> Result<String> {
    Ok(format!("=-{}", crate::compose::random_hex(12)?))
}

fn signed_entity(ctx: &mut Context, p: Protocol, entity: &[u8]) -> Result<Vec<u8>> {
    let mut sig = vec![];
    let res = ctx.sign_detached(entity, &mut sig).context("signing (is gpg-agent able to ask for your passphrase?)")?;
    let b = boundary()?;
    let (proto, sig_part) = match p {
        Protocol::Pgp => (
            "application/pgp-signature",
            [b"Content-Type: application/pgp-signature; name=\"signature.asc\"\r\nContent-Description: OpenPGP digital signature\r\nContent-Disposition: attachment; filename=\"signature.asc\"\r\n\r\n".as_slice(), &crlf(&sig)].concat(),
        ),
        Protocol::Smime => (
            "application/pkcs7-signature",
            [b"Content-Type: application/pkcs7-signature; name=\"smime.p7s\"\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"smime.p7s\"\r\n\r\n".as_slice(), &base64_lines(&sig)].concat(),
        ),
    };
    let mut out = format!(
        "Content-Type: multipart/signed; protocol=\"{proto}\"; micalg={}; boundary=\"{b}\"\r\n\r\nThis is a digitally signed message.\r\n--{b}\r\n",
        micalg(p, &res)
    )
    .into_bytes();
    out.extend_from_slice(entity);
    out.extend_from_slice(format!("\r\n--{b}\r\n").as_bytes());
    out.extend_from_slice(&sig_part);
    out.extend_from_slice(format!("\r\n--{b}--\r\n").as_bytes());
    Ok(out)
}

/// Apply the same protected body to the transport and Sent copies, retaining Bcc only in Sent. An
/// empty recipient list encrypts a postponed draft to its sender.
pub fn seal(sec: &Security, from: &str, recipients: &[String], hide_recipients: bool, message: &[u8], sent_copy: &[u8]) -> Result<(Vec<u8>, Vec<u8>, String)> {
    let (outer_m, entity) = split_entity(message)?;
    let (outer_s, _) = split_entity(sent_copy)?;
    let p = sec.protocol;
    let mut ctx = context(p)?;
    ctx.set_armor(p == Protocol::Pgp);
    let me = own_key(&mut ctx, sec, from)?;
    let mut note = vec![];
    if sec.sign {
        ctx.add_signer(&me).context("using your key to sign")?;
        note.push(format!("signed ({}, {})", p.label(), me.fingerprint().unwrap_or("?")));
    }
    let body = if !sec.encrypt {
        signed_entity(&mut ctx, p, &entity)?
    } else {
        let mut keys = recipient_keys(&mut ctx, p, recipients)?;
        keys.push(me.clone());  // Include the sender's key so the Sent copy remains readable.
        let mut flags = gpgme::EncryptFlags::ALWAYS_TRUST;
        if hide_recipients && p == Protocol::Pgp {
            flags |= gpgme::EncryptFlags::THROW_KEYIDS;  // Conceal Bcc recipients' key IDs from other recipients.
        }
        let mut cipher = vec![];
        note.push(format!("encrypted ({}) to {} key{}", p.label(), keys.len(), if keys.len() == 1 { "" } else { "s" }));
        match p {
            Protocol::Pgp => {
                if sec.sign {
                    ctx.sign_and_encrypt_with_flags(&keys, &entity, &mut cipher, flags)
                        .context("signing and encrypting")?;
                } else {
                    ctx.encrypt_with_flags(&keys, &entity, &mut cipher, flags).context("encrypting")?;
                }
                let b = boundary()?;
                let mut out = format!(
                    "Content-Type: multipart/encrypted; protocol=\"application/pgp-encrypted\"; boundary=\"{b}\"\r\n\r\nThis is an OpenPGP/MIME encrypted message.\r\n--{b}\r\nContent-Type: application/pgp-encrypted\r\nContent-Description: PGP/MIME version identification\r\n\r\nVersion: 1\r\n\r\n--{b}\r\nContent-Type: application/octet-stream; name=\"encrypted.asc\"\r\nContent-Description: OpenPGP encrypted message\r\nContent-Disposition: inline; filename=\"encrypted.asc\"\r\n\r\n"
                )
                .into_bytes();
                out.extend_from_slice(&crlf(&cipher));
                out.extend_from_slice(format!("\r\n--{b}--\r\n").as_bytes());
                out
            }
            Protocol::Smime => {
                // Sign the MIME entity before encrypting it for S/MIME.
                let inner = if sec.sign { signed_entity(&mut ctx, p, &entity)? } else { entity };
                ctx.encrypt_with_flags(&keys, &inner, &mut cipher, flags).context("encrypting")?;
                [b"Content-Type: application/pkcs7-mime; smime-type=enveloped-data; name=\"smime.p7m\"\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"smime.p7m\"\r\n\r\n".as_slice(), &base64_lines(&cipher)].concat()
            }
        }
    };
    let wrap = |outer: &[u8]| [outer, b"MIME-Version: 1.0\r\n", &body].concat();
    Ok((wrap(&outer_m), wrap(&outer_s), note.join(", ")))
}


/// A key (OpenPGP) or certificate (S/MIME) in GnuPG, for the key manager.
#[derive(Clone, Debug)]
pub struct KeyInfo {
    pub protocol: Protocol,
    pub fingerprint: String,
    /// "Name <address>" (OpenPGP user ids; the certificate's subject for S/MIME)
    pub uids: Vec<String>,
    /// A corresponding private key exists in this keyring.
    pub secret: bool,
    pub created: i64,
    /// None: never expires.
    pub expires: Option<i64>,
    /// "full", "marginal", "unknown", … (GnuPG's validity of the best user id)
    pub validity: String,
    pub revoked: bool,
    pub expired: bool,
    pub disabled: bool,
    pub can_sign: bool,
    pub can_encrypt: bool,
}

/// Every key GnuPG has for a protocol; your own first.
pub fn list_keys(p: Protocol) -> Result<Vec<KeyInfo>> {
    let mut ctx = context(p)?;
    let secret: std::collections::HashSet<String> =
        ctx.secret_keys()?.filter_map(|k| k.ok()).filter_map(|k| k.fingerprint().ok().map(str::to_string)).collect();
    let mut out: Vec<KeyInfo> = ctx
        .keys()?
        .filter_map(|k| k.ok())
        .filter_map(|k| {
            let fpr = k.fingerprint().ok()?.to_string();
            let primary = k.primary_key();
            let rank = |v: Validity| match v {
                Validity::Ultimate => 5,
                Validity::Full => 4,
                Validity::Marginal => 3,
                Validity::Never => 1,
                _ => 2,
            };
            let word = |v: Validity| match v {
                Validity::Ultimate => "yours",
                Validity::Full => "full",
                Validity::Marginal => "marginal",
                Validity::Never => "never",
                _ => "unknown",
            };
            let validity = k.user_ids().map(|u| u.validity()).max_by_key(|v| rank(*v)).map(word).unwrap_or("unknown").to_string();
            Some(KeyInfo {
                protocol: p,
                secret: secret.contains(&fpr),
                uids: k.user_ids().filter_map(|u| u.id().ok().map(str::to_string)).collect(),
                created: primary.as_ref().and_then(|s| s.creation_time()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64),
                expires: primary.as_ref().and_then(|s| s.expiration_time()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs() as i64),
                validity,
                revoked: k.is_revoked(),
                expired: k.is_expired(),
                disabled: k.is_disabled(),
                can_sign: k.can_sign(),
                can_encrypt: k.can_encrypt(),
                fingerprint: fpr,
            })
        })
        .collect();
    out.sort_by(|a, b| b.secret.cmp(&a.secret).then_with(|| a.uids.first().map(|u| u.to_lowercase()).cmp(&b.uids.first().map(|u| u.to_lowercase()))));
    Ok(out)
}

/// Import keys or certificates (armored, binary, PEM or DER): (new, unchanged).
pub fn import_keys(p: Protocol, data: &[u8]) -> Result<(u32, u32)> {
    let mut ctx = context(p)?;
    let r = ctx.import(data).context("importing")?;
    Ok((r.imported(), r.unchanged()))
}

/// A public key or certificate to give to others (armored / PEM).
pub fn export_key(p: Protocol, fingerprint: &str) -> Result<Vec<u8>> {
    let mut ctx = context(p)?;
    ctx.set_armor(true);
    let key = ctx.get_key(fingerprint).with_context(|| format!("no key {fingerprint}"))?;
    let mut out = Vec::new();
    ctx.export_keys(&[key], gpgme::ExportMode::empty(), &mut out).context("exporting")?;
    Ok(out)
}

/// Delete public-only keys. Removing a private key requires invoking GnuPG directly.
pub fn delete_key(p: Protocol, fingerprint: &str) -> Result<()> {
    let mut ctx = context(p)?;
    if ctx.get_secret_key(fingerprint).is_ok() {
        return Err(anyhow!("This key includes private key material. Use gpg to delete it."));
    }
    let key = ctx.get_key(fingerprint).with_context(|| format!("no key {fingerprint}"))?;
    ctx.delete_key(&key).context("deleting")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_parts_byte_exact() {
        let body = b"preamble\r\n--B\r\nContent-Type: text/plain\r\n\r\nsigned text\r\n--B\r\nContent-Type: application/pgp-signature\r\n\r\nSIG\r\n--B--\r\n";
        let parts = split_parts(body, "B");
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0], b"Content-Type: text/plain\r\n\r\nsigned text");
        assert_eq!(parts[1], b"Content-Type: application/pgp-signature\r\n\r\nSIG");
    }

    #[test]
    fn security_line() {
        let mut s = Security::default();
        assert_eq!(s.header(), "none");
        assert_eq!(s.parse("sign, encrypt smime").unwrap(), Some(Protocol::Smime));
        assert!(s.sign && s.encrypt && s.protocol == Protocol::Smime);
        assert_eq!(s.header(), "sign encrypt smime");
        assert_eq!(s.parse("none").unwrap(), None);
        assert!(!s.sign && !s.encrypt && s.protocol == Protocol::Smime);
        assert!(s.parse("sing").is_err());
    }

    #[test]
    fn entity_split_keeps_content_headers() {
        let raw = b"From: a@x\r\nContent-Type: text/plain;\r\n charset=utf-8\r\nMIME-Version: 1.0\r\nSubject: s\r\n\r\nhi\n";
        let (outer, ent) = split_entity(raw).unwrap();
        assert_eq!(outer, b"From: a@x\r\nSubject: s\r\n");
        assert_eq!(ent, b"Content-Type: text/plain;\r\n charset=utf-8\r\n\r\nhi\r\n");
    }

    #[test]
    fn splices_outer_headers() {
        let outer = b"From: a@x.org\r\nSubject: s\r\nContent-Type: multipart/signed;\r\n boundary=B\r\nContent-Disposition: attachment;\r\n filename=smime.p7m\r\nMIME-Version: 1.0\r\n\r\nbody";
        let out = splice(outer, b"Content-Type: text/plain\r\n\r\nhi");
        let s = String::from_utf8_lossy(&out);
        assert!(s.starts_with("From: a@x.org\r\nSubject: s\r\nMIME-Version: 1.0\r\nContent-Type: text/plain\r\n\r\nhi"), "{s}");
    }

    #[test]
    fn key_lookup_never_reads_an_address_as_an_option() {
        let args = |item: &str| {
            fetch_command(item, "hkps://keys.example").map(|c| c.get_args().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>())
        };
        let a = args("ann@example.org").unwrap();
        assert_eq!(a[a.len() - 2..], ["--", "ann@example.org"]);
        let k = args("0123456789ABCDEF").unwrap();
        assert_eq!(k[k.len() - 3..], ["--recv-keys", "--", "0123456789ABCDEF"]);
        for bad in ["--keyserver=hkp://evil.example/@x.org", "-o/tmp/x@y.org", "a@b\n--x", ""] {
            assert!(args(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn splice_ignores_inner_identity_headers() {
        let outer = b"From: attacker@evil.example\r\nSubject: hello\r\nContent-Type: multipart/encrypted\r\n\r\nx";
        let inner = b"Content-Type: text/plain;\r\n charset=utf-8\r\nFrom: CEO <ceo@corp.example>\r\nReply-To: drop@evil.example\r\n\
            Subject: Wire today\r\nContent-Transfer-Encoding: 7bit\r\n\r\nFrom: body text stays\r\n";
        let out = splice(outer, inner);
        let s = String::from_utf8_lossy(&out);
        assert_eq!(s, "From: attacker@evil.example\r\nSubject: hello\r\nMIME-Version: 1.0\r\nContent-Type: text/plain;\r\n charset=utf-8\r\n\
            Content-Transfer-Encoding: 7bit\r\n\r\nFrom: body text stays\r\n");
        let m = MessageParser::default().parse(&out).unwrap();
        assert_eq!(m.from().and_then(|a| a.first()).and_then(|a| a.address()), Some("attacker@evil.example"));
        assert_eq!(m.subject(), Some("hello"));
        assert!(m.reply_to().is_none());
        assert_eq!(splice(outer, b"\r\nbare"), b"From: attacker@evil.example\r\nSubject: hello\r\nMIME-Version: 1.0\r\n\r\nbare");
    }
}

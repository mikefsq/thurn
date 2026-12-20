//! Private editor checkpoints are never part of Maildir or the scheduled outbox.
use super::*;
use crate::crypto::{self, Protocol};
use crate::platform::{filesystem, permissions};
use crate::store::outbox::saved_source;
use std::{fs, io::ErrorKind};

fn directory(paths: &Paths) -> PathBuf {
    paths.data_dir.join("editor-recovery")
}

// Use an independent filename per window, even for two edits of the same draft.
// Neither an account label nor a message-supplied composition ID is a path.
#[derive(Default)]
pub struct EditorCopy {
    file: PathBuf,
    current: Option<DraftSource>,
    // Restored Pending files can still refer to the first manifest after a save.
    original: Option<DraftSource>,
}

// The old format starts with the JSON metadata array. For protected
// messages seal that metadata and the whole MIME, including Subject and Bcc.
const PGP: &[u8] = b"thurn-editor-pgp\n";
const SMIME: &[u8] = b"thurn-editor-smime\n";

fn write_copy(
    path: &std::path::Path,
    draft: &Draft,
    fields: [String; 4],
    raw: &[u8],
) -> Result<()> {
    let mut bytes = serde_json::to_vec(&(&draft.account, fields))?;
    bytes.push(b'\n');
    let sec = &draft.security;
    if !sec.encrypt {
        return Ok(filesystem::replace_parts(path, &[&bytes, raw])?);
    }
    bytes.extend_from_slice(raw);
    let ciphertext = crypto::encrypt_editor(sec, &draft.from.email, &bytes)?;
    let header = match sec.protocol {
        Protocol::Pgp => PGP,
        Protocol::Smime => SMIME,
    };
    Ok(filesystem::replace_parts(path, &[header, &ciphertext])?)
}

fn decode(bytes: Vec<u8>) -> Result<Vec<u8>> {
    for (header, protocol) in [(PGP, Protocol::Pgp), (SMIME, Protocol::Smime)] {
        if let Some(ciphertext) = bytes.strip_prefix(header) {
            return crypto::decrypt_editor(protocol, ciphertext);
        }
    }
    Ok(bytes)
}

impl EditorCopy {
    pub fn pending(paths: &Paths) -> Result<Vec<Self>> {
        let entries = match fs::read_dir(directory(paths)) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(e.into()),
        };
        let mut out = vec![];
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_file()
                && entry.path().extension().is_some_and(|s| s == "draft")
            {
                out.push(Self {
                    file: entry.path(),
                    ..Self::default()
                });
            }
        }
        Ok(out)
    }

    pub fn save(&mut self, paths: &Paths, mut draft: Draft, fields: [String; 4]) -> Result<()> {
        draft.send_at = None;
        anyhow::ensure!(
            !draft.security.encrypt || draft.shared.is_empty(),
            "Remove shared links and attach files directly to protect this draft."
        );
        let raw = draft.editor_mime()?;
        let dir = directory(paths);
        permissions::private_dir().recursive(true).create(&dir)?;
        if self.file.as_os_str().is_empty() {
            self.file = dir.join(format!("{}.draft", crate::compose::random_hex(16)?));
        }
        crate::sharing::preserve(&draft, &raw)?;
        if let Err(e) = write_copy(&self.file, &draft, fields, &raw) {
            crate::sharing::discard_staging(&draft, &raw);
            return Err(e);
        }
        let old = self.current.replace(saved_source(&draft.account, &raw));
        filesystem::sync_dir(&dir)?;
        if let Some(old) = old {
            crate::sharing::forget(paths, &old);
        }
        Ok(())
    }

    pub fn open(
        &mut self,
        paths: &Paths,
        cfg: &crate::config::Config,
    ) -> Result<(Draft, Option<[String; 4]>)> {
        let bytes = decode(fs::read(&self.file)?)?;
        let i = bytes
            .iter()
            .position(|&b| b == b'\n')
            .context("Incomplete recovery file")?;
        let (account, fields): (String, Option<[String; 4]>) = serde_json::from_slice(&bytes[..i])?;
        let raw = &bytes[i + 1..];
        let source = saved_source(&account, raw);
        self.original = Some(source.clone());
        cfg.account(&account)
            .context("The original account is no longer configured.")?
            .require_mail()?;
        let mut draft = Draft::recover_editor(cfg, &account, raw)?;
        anyhow::ensure!(draft.account == account, "The sending account changed");
        draft.send_at = None;
        crate::sharing::restore(paths, &mut draft, &source)?;
        Ok((draft, fields))
    }

    pub fn clear(&mut self, paths: &Paths) -> Result<()> {
        if self.file.as_os_str().is_empty() {
            return Ok(());
        }
        match fs::remove_file(&self.file) {
            Ok(()) => filesystem::sync_dir(&directory(paths))?,
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        for source in self.current.take().into_iter().chain(self.original.take()) {
            crate::sharing::forget(paths, &source);
        }
        Ok(())
    }
}

// An immediate send can lose its acknowledgement just like a scheduled
// one. Persist the outgoing Message-ID before handing bytes to a transport.
fn receipt(paths: &Paths, draft: &Draft) -> PathBuf {
    directory(paths).join(format!(
        "{}.attempt",
        store::digest(recovery_key(draft).as_bytes())
    ))
}

pub fn unconfirmed_id(paths: &Paths, draft: &Draft) -> Result<Option<String>> {
    match fs::read_to_string(receipt(paths, draft)) {
        Ok(id) => Ok(Some(id)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub(super) fn record(paths: &Paths, draft: &Draft, id: Option<&str>) -> Result<()> {
    let path = receipt(paths, draft);
    if let Some(id) = id {
        permissions::private_dir()
            .recursive(true)
            .create(directory(paths))?;
        filesystem::replace_private(&path, id.as_bytes())?;
    } else {
        fs::remove_file(path)?;
    }
    filesystem::sync_dir(&directory(paths))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Result<(tempfile::TempDir, Paths, crate::config::Config, Draft)> {
        let tmp = tempfile::tempdir()?;
        let paths = Paths {
            data_dir: tmp.path().join("data"),
            config_file: tmp.path().join("config.toml"),
        };
        let cfg = toml::from_str(
            r#"[[account]]
            name = "work"
            identity = [{address="test@example.com"}]
            imap = {host="unused.invalid", user="test"}
            auth = {method="password"}"#,
        )?;
        let draft = Draft::new(&cfg, "work")?;
        Ok((tmp, paths, cfg, draft))
    }

    #[test]
    fn recovery_owns_attachments_and_requires_original_sender() -> Result<()> {
        let (_tmp, paths, mut cfg, mut draft) = fixture()?;
        let file = paths.config_file.with_extension("bin");
        let data = vec![42; 8 * 1024 * 1024];
        fs::write(&file, &data)?;
        draft.attachments.push(file.clone());
        record(&paths, &draft, Some("pending"))?;
        let mut copy = EditorCopy::default();
        copy.save(&paths, draft.clone(), Default::default())?;
        fs::remove_file(file)?;
        let mut recovered = EditorCopy::pending(&paths)?.pop().unwrap();
        let (d, _) = recovered.open(&paths, &cfg)?;
        assert_eq!(d.carried[0].data, data);
        let mut account = cfg.accounts.pop().unwrap();
        assert!(recovered.open(&paths, &cfg).is_err());
        account.identities[0].address = "other@example.org".into();
        cfg.accounts.push(account);
        assert!(recovered.open(&paths, &cfg).is_err());
        recovered.clear(&paths)?;
        assert!(EditorCopy::pending(&paths)?.is_empty());
        assert_eq!(unconfirmed_id(&paths, &draft)?.as_deref(), Some("pending"));
        Ok(())
    }

    #[test]
    fn legacy_editor_record_is_readable() -> Result<()> {
        let (_tmp, paths, cfg, draft) = fixture()?;
        let raw = draft.build_unchecked()?.sent_copy;
        fs::create_dir_all(directory(&paths))?;
        let file = directory(&paths).join("old.draft");
        filesystem::replace_parts(&file, &[b"[\"work\",null]\n", &raw])?;
        let mut copy = EditorCopy::pending(&paths)?.pop().unwrap();
        let (d, fields) = copy.open(&paths, &cfg)?;
        assert!(fields.is_none());
        assert_eq!(d.compose_id, draft.compose_id);
        copy.clear(&paths)?;
        assert!(!file.exists());
        Ok(())
    }

    #[test]
    #[ignore = "needs the isolated keyring from scripts/test_gnupg.sh"]
    fn protected_checkpoint() -> Result<()> {
        let (_tmp, paths, cfg, mut draft) = fixture()?;
        draft.subject = "private subject".into();
        draft.body = "confidential content".into();
        draft.security.encrypt = true;
        let mut fields = [String::new(), String::new(), String::new(), String::new()];
        fields[2] = "incomplete@".into();
        for protocol in [Protocol::Pgp, Protocol::Smime] {
            draft.security.protocol = protocol;
            let mut copy = EditorCopy::default();
            copy.save(&paths, draft.clone(), fields.clone())?;
            let bytes = fs::read(&copy.file)?;
            let visible = String::from_utf8_lossy(&bytes);
            for value in [&draft.from.email, &draft.subject, &draft.body, &fields[2]] {
                assert!(!visible.contains(value));
            }
            let mut bad = draft.clone();
            bad.security.key = Some("nonexistent@example.invalid".into());
            assert!(copy.save(&paths, bad, fields.clone()).is_err());
            assert_eq!(bytes, fs::read(&copy.file)?);
            let (restored, edits) = copy.open(&paths, &cfg)?;
            assert_eq!(restored.subject, draft.subject);
            assert_eq!(restored.body.trim(), draft.body);
            assert!(restored.security.encrypt);
            filesystem::replace_private(&copy.file, &bytes[..bytes.len() / 2])?;
            assert!(copy.open(&paths, &cfg).is_err());
            assert!(copy.file.exists());
            assert_eq!(edits.as_ref(), Some(&fields));
            copy.clear(&paths)?;
        }
        Ok(())
    }
}

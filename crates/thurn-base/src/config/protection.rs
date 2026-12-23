//! OpenPGP and S/MIME choices for an identity or a message.
use anyhow::Result;

#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    #[default]
    Pgp,
    Smime,
}

impl Protocol {
    pub fn label(self) -> &'static str {
        match self {
            Protocol::Pgp => "OpenPGP",
            Protocol::Smime => "S/MIME",
        }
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
    /// Encrypt if every recipient has a key (`encrypt` follows, see `crypto::resolve`).
    pub auto: bool,
    pub protocol: Protocol,
    /// Key to sign with and encrypt to self (fingerprint, key id or address).
    /// None: the key for the From address.
    pub key: Option<String>,
}

pub const DEFAULT_KEYSERVER: &str = "hkps://keys.openpgp.org";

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

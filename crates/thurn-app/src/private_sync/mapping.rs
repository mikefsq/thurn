//! The provider login and endpoint identify candidates. The chosen scope is
//! what actually addresses records, including records from case-sensitive v1 clients.
use super::*;
use crate::{calendar, config::Account, store::sha_hex};
use base64::{Engine, engine::general_purpose::STANDARD};

pub(super) const DIRECTORY: &str = "encrypted-accounts-v1";

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Mail,
    Calendar,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Remote {
    kind: Kind,
    label: String,
    identity: String,
    scope: String,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Directory {
    format: String,
    areas: Vec<String>,
    accounts: Vec<Remote>,
}

#[derive(PartialEq, Eq)]
struct Local {
    kind: Kind,
    label: String,
    login: String,
    key: String,
    identity: String,
    legacy: String,
}

fn label(s: &str) -> String {
    s.chars()
        .filter(|c| {
            !c.is_control() && !matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .take(120)
        .collect()
}

impl Local {
    fn new(a: &Account, kind: Kind) -> Result<Option<Self>> {
        let (user, endpoint, service) = match kind {
            Kind::Mail => {
                let (endpoint, service) = if let Some(i) = &a.imap {
                    (
                        format!("imap://{}:{}", i.host.to_ascii_lowercase(), i.port()),
                        "IMAP",
                    )
                } else if let Some(j) = &a.jmap {
                    (format!("jmap:{}", j.url), "JMAP")
                } else if a.receives_graph() {
                    ("graph".to_owned(), "Graph")
                } else {
                    return Ok(None);
                };
                if a.user().is_empty() {
                    return Ok(None);
                }
                (a.user(), endpoint, service)
            }
            Kind::Calendar => {
                let cal = a.cal.as_ref();
                let principal = cal
                    .and_then(|c| c.user.as_deref())
                    .unwrap_or_else(|| a.user());
                let endpoint = cal
                    .and_then(|c| c.url.as_deref())
                    .or_else(|| a.jmap.as_ref().map(|j| j.url.as_str()))
                    .unwrap_or("");
                (principal, endpoint.to_owned(), "Calendar & Tasks")
            }
        };
        let hash = |login: &str| -> Result<String> {
            Ok(sha_hex(&match kind {
                Kind::Mail => serde_json::to_vec(&(&endpoint, login))?,
                Kind::Calendar => serde_json::to_vec(&(login, &endpoint))?,
            }))
        };
        let identity = hash(&user.to_lowercase())?;
        let key = sha_hex(&serde_json::to_vec(&(kind, &a.name, &identity))?);
        Ok(Some(Self {
            kind,
            label: format!("{} · {service}", label(a.label())),
            login: label(user),
            key,
            identity,
            legacy: hash(user)?,
        }))
    }
}

fn accounts(cfg: &Config, areas: &[&str]) -> Result<Vec<Local>> {
    let mut rows = vec![];
    if areas.iter().any(|a| matches!(*a, "annotations" | "links")) {
        for a in cfg.mail_accounts() {
            if let Some(local) = Local::new(a, Kind::Mail)? {
                rows.push(local);
            }
        }
    }
    if areas
        .iter()
        .any(|a| matches!(*a, "calendar" | "visibility" | "tasks" | "links"))
    {
        for a in calendar::accounts(cfg) {
            if let Some(local) = Local::new(&a, Kind::Calendar)? {
                rows.push(local);
            }
        }
    }
    Ok(rows)
}

// Missing means use the folded identity. An explicit None skips this service.
#[derive(Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Bindings(BTreeMap<String, Option<String>>);

impl Bindings {
    fn key(target: &str) -> String {
        format!("{ENROLLMENT}.{target}.bindings")
    }

    fn load(db: &Store, target: &str) -> Result<Option<Self>> {
        db.state("", &Self::key(target))?
            .map(|s| serde_json::from_str(&s))
            .transpose()
            .map_err(Into::into)
    }

    pub(super) fn current(db: &Store, cfg: &Config) -> Result<Self> {
        let Some(e) = enrolled(db)? else {
            return Ok(Self::default());
        };
        // Backups and recovery can run before the first scheduled sync after upgrade.
        match Self::load(db, &e.target)? {
            Some(b) => Ok(b),
            None => Ok(Self::legacy(&accounts(cfg, &e.areas(Services::ALL, true))?)),
        }
    }

    fn scope(&self, a: &Local) -> Option<String> {
        self.0
            .get(&a.key)
            .cloned()
            .unwrap_or_else(|| Some(a.identity.clone()))
    }

    pub(super) fn mail(&self, a: &Account) -> Result<Option<String>> {
        Ok(Local::new(a, Kind::Mail)?.and_then(|v| self.scope(&v)))
    }

    pub(super) fn calendar(&self, a: &Account, remote: bool) -> Result<Option<String>> {
        Ok(Local::new(a, Kind::Calendar)?
            .filter(|v| remote || !v.login.is_empty())
            .and_then(|v| self.scope(&v)))
    }

    fn save(&self, db: &Store, target: &str) -> Result<()> {
        checks::write(db, &Self::key(target), self)
    }

    // Upgrade in place without renaming existing log records or task IDs.
    fn legacy(local: &[Local]) -> Self {
        Self(
            local
                .iter()
                .map(|a| (a.key.clone(), Some(a.legacy.clone())))
                .collect(),
        )
    }
}

/// Publish only the selected services. Keep the ciphertext stable until the
/// directory changes so a quiet pass doesn't write to storage or rerun the KDF.
pub(super) fn directory(
    db: &Store,
    paths: &Paths,
    entry: &Enrollment,
    database: bool,
    password: &str,
    index: &mut checks::Index,
) -> Result<()> {
    let areas = entry.areas(Services::ALL, database);
    let local = accounts(&Config::existing(&paths.config_file)?, &areas)?;
    let bindings = match Bindings::load(db, &entry.target)? {
        Some(b) => b,
        None => {
            let b = Bindings::legacy(&local);
            b.save(db, &entry.target)?;
            b
        }
    };
    let accounts = local
        .iter()
        .filter_map(|a| {
            Some(Remote {
                kind: a.kind,
                label: a.label.clone(),
                identity: a.identity.clone(),
                scope: bindings.scope(a)?,
            })
        })
        .collect();
    let data = serde_json::to_vec(&Directory {
        format: DIRECTORY.into(),
        areas: areas.into_iter().map(str::to_owned).collect(),
        accounts,
    })?;
    let digest = sha_hex(&data);
    if index.directory != digest || !index.own.contains_key(DIRECTORY) {
        index.own.insert(
            DIRECTORY.into(),
            STANDARD.encode(secrets::seal_backup(password, &data)?),
        );
        index.directory = digest;
        index.directory_pending = true;
    }
    Ok(())
}

#[derive(Default, PartialEq, Eq)]
struct Peers {
    areas: BTreeSet<String>,
    accounts: BTreeSet<Remote>,
    legacy: bool,
}

impl Peers {
    async fn read(storage: &Storage, pass: &str) -> Result<Self> {
        let mut peers = Self::default();
        for (_, bytes) in storage.sync_manifests().await? {
            let manifest: BTreeMap<String, String> = serde_json::from_slice(&bytes)?;
            let Some(value) = manifest.get(DIRECTORY) else {
                peers.legacy = true;
                peers.areas.extend(manifest.into_keys());
                continue;
            };
            let data = secrets::open_backup(pass, &STANDARD.decode(value)?)?;
            let d: Directory = serde_json::from_slice(&data)?;
            ensure!(
                d.format == DIRECTORY,
                "Unexpected private sync account list"
            );
            peers.areas.extend(d.areas);
            for mut a in d.accounts {
                ensure!(
                    [&a.scope, &a.identity]
                        .iter()
                        .all(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())),
                    "Invalid sync account ID"
                );
                a.label = label(&a.label);
                peers.accounts.insert(a);
            }
        }
        Ok(peers)
    }
}

/// Choices are indices into a reviewed list. Clients never supply wire IDs.
pub struct MatchRow {
    pub account: String,
    pub login: String,
    pub choices: Vec<String>,
    pub selected: usize,
    pub status: String,
    scopes: Vec<Option<String>>,
}

pub struct JoinReview {
    pub rows: Vec<MatchRow>,
    pub areas: Vec<String>,
    pub legacy: bool,
    entry: Enrollment,
    pass: secrets::MasterPassword,
    local: Vec<Local>,
    peers: Peers,
    previous: Option<String>,
    bindings: Bindings,
    joining: bool,
}

impl JoinReview {
    pub fn joining(&self) -> bool {
        self.joining
    }

    pub fn choices(&self) -> Vec<usize> {
        self.rows.iter().map(|r| r.selected).collect()
    }

    fn selected(&self, choices: &[usize]) -> Result<Bindings> {
        ensure!(
            choices.len() == self.rows.len(),
            "Review all account matches"
        );
        let mut bindings = self.bindings.clone();
        let mut used = BTreeSet::new();
        for ((a, row), &choice) in self.local.iter().zip(&self.rows).zip(choices) {
            let scope = row
                .scopes
                .get(choice)
                .context("Choose an account or skip it")?
                .clone();
            if let Some(s) = &scope {
                ensure!(
                    used.insert((a.kind, s.clone())),
                    "Two accounts use the same sync account. Choose another match or skip one."
                );
            }
            bindings.0.insert(a.key.clone(), scope);
        }
        Ok(bindings)
    }

    pub fn unmatched(&self, choices: &[usize]) -> Result<Vec<String>> {
        let b = self.selected(choices)?;
        let used: BTreeSet<_> = self
            .local
            .iter()
            .filter_map(|a| Some((a.kind, b.scope(a)?)))
            .collect();
        let mut seen = BTreeSet::new();
        Ok(self
            .peers
            .accounts
            .iter()
            .filter(|r| {
                let key = (r.kind, r.scope.clone());
                !used.contains(&key) && seen.insert(key)
            })
            .map(|r| r.label.clone())
            .collect())
    }

    pub fn confirm(self, paths: &Paths, choices: &[usize]) -> Result<()> {
        let bindings = self.selected(choices)?;
        let db = Store::open(paths)?;
        let _guard = lock(paths)?;
        let current = Accounts::load(paths)?;
        let s = current.find(&self.entry.storage)?;
        validate_target(s, paths, &self.entry)?;
        let areas = self.entry.areas(Services::ALL, s.tasks_database);
        ensure!(
            self.previous == db.state("", ENROLLMENT)?
                && self.local == accounts(&Config::existing(&paths.config_file)?, &areas)?,
            "Local accounts changed. Review sync setup again."
        );
        if self.joining {
            let remote = s.open(paths)?;
            let mut current = block_on(Peers::read(&remote, &self.pass))?;
            if self.legacy && current.areas.is_empty() {
                current.legacy = true;
            }
            ensure!(
                current == self.peers,
                "The sync account list changed. Review sync setup again."
            );
        }
        secrets::set(KEY_KIND, &self.entry.target, &self.pass)?;
        db.transaction(|db| {
            bindings.save(db, &self.entry.target)?;
            db.set_state("", ENROLLMENT, Some(&serde_json::to_string(&self.entry)?))
        })
    }
}

fn row(a: &Local, peers: &Peers, saved: &Bindings) -> MatchRow {
    let mut choices = vec!["Skip on this device".to_owned()];
    let mut scopes = vec![None];
    let mut exact = BTreeSet::new();
    for r in peers.accounts.iter().filter(|r| r.kind == a.kind) {
        let value = Some(r.scope.clone());
        let i = scopes.iter().position(|s| s == &value).unwrap_or_else(|| {
            let name = if choices.contains(&r.label) {
                format!("{} ({})", r.label, &r.scope[..6])
            } else {
                r.label.clone()
            };
            choices.push(name);
            scopes.push(value);
            choices.len() - 1
        });
        if r.identity == a.identity {
            exact.insert(i);
        }
    }
    let (selected, status) = if let Some(saved) = saved.0.get(&a.key) {
        let i = scopes.iter().position(|s| s == saved).unwrap_or_else(|| {
            choices.push("Use saved mapping".into());
            scopes.push(saved.clone());
            choices.len() - 1
        });
        (i, "Saved choice")
    } else if exact.len() == 1 {
        (*exact.first().unwrap(), "Matched")
    } else if !exact.is_empty() {
        (0, "Multiple matches")
    } else {
        let scope = if peers.legacy { &a.legacy } else { &a.identity };
        let i = scopes
            .iter()
            .position(|s| s.as_ref() == Some(scope))
            .unwrap_or_else(|| {
                scopes.push(Some(scope.clone()));
                choices.push(if peers.legacy {
                    "Use original login and server".into()
                } else {
                    "Share as a new account".into()
                });
                choices.len() - 1
            });
        (i, "No automatic match")
    };
    MatchRow {
        account: a.label.clone(),
        login: a.login.clone(),
        choices,
        scopes,
        selected,
        status: status.into(),
    }
}

pub(super) fn review(
    paths: &Paths,
    db: &Store,
    entry: Enrollment,
    pass: &str,
    storage: &Storage,
    history: bool,
) -> Result<JoinReview> {
    let previous = db.state("", ENROLLMENT)?;
    let mut peers = if previous.is_none() {
        block_on(Peers::read(storage, pass))?
    } else {
        Peers::default()
    };
    let joining = previous.is_none() && (history || peers.legacy || !peers.areas.is_empty());
    if history && peers.areas.is_empty() && joining {
        peers.legacy = true;
    }
    let areas = entry.areas(Services::ALL, true);
    let local = accounts(&Config::existing(&paths.config_file)?, &areas)?;
    let bindings = Bindings::load(db, &entry.target)?.unwrap_or_else(|| {
        if previous.is_some() {
            Bindings::legacy(&local)
        } else {
            Bindings::default()
        }
    });
    let rows = local.iter().map(|a| row(a, &peers, &bindings)).collect();
    Ok(JoinReview {
        rows,
        areas: peers.areas.iter().map(|s| label(s)).collect(),
        legacy: peers.legacy,
        entry,
        pass: secrets::MasterPassword::new(pass.to_owned()),
        local,
        peers,
        previous,
        bindings,
        joining,
    })
}

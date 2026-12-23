//! Review a vCard file against one book. Only a UID can identify a replacement.
//! An email address may be shared by unrelated people.
use super::*;
use crate::config::Config;
use anyhow::{Context, ensure};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, Default, PartialEq)]
pub struct ImportOptions {
    pub replace: bool,
    pub separate: bool,
}

pub struct CardImport {
    book: Book,
    changes: Vec<(Option<Entry>, Card)>,
    pub matches: usize,
    pub similar: usize,
    pub skipped: usize,
    pub details: String,
}

fn emails(card: &Card) -> impl Iterator<Item = String> {
    card.emails().into_iter().map(|(_, e)| e.trim().to_lowercase()).filter(|e| !e.is_empty())
}

impl CardImport {
    pub fn review(paths: &Paths, cfg: &Config, book: &Book, cards: &[Card], options: ImportOptions) -> Result<Self> {
        let store = Store::open_reader(paths)?;
        let lists = !uses_graph(&cfg.pim_account(&book.account)?);
        let mut existing = HashMap::new();
        let mut known = HashSet::new();
        let mut ambiguous = HashSet::new();
        for entry in entries(&store, std::slice::from_ref(book))? {
            known.extend(emails(&entry.card));
            let uid = entry.card.uid();
            if existing.insert(uid.clone(), entry).is_some() { ambiguous.insert(uid); }
        }
        let mut seen = HashSet::new();
        for card in cards {
            let uid = card.uid();
            if !uid.is_empty() && !seen.insert(uid.clone()) { ambiguous.insert(uid); }
        }
        let mut plan = Self { book: book.clone(), changes: vec![], matches: 0, similar: 0, skipped: 0, details: String::new() };
        // Process lists after contacts, so skipped contacts never create dangling new references.
        let mut available: HashSet<_> = existing.iter().filter(|(_, e)| !e.card.is_group()).map(|(id, _)| id.clone()).collect();
        let mut report = Vec::new();
        for card in cards.iter().filter(|c| !c.is_group()).chain(cards.iter().filter(|c| c.is_group())) {
            let uid = card.uid();
            let old = existing.get(&uid).filter(|_| !uid.is_empty());
            let name = card.name().replace(['\n', '\r'], " ");
            let mut label = if name.is_empty() { "Unnamed card".into() } else { name };
            for value in std::iter::once(card.org()).chain(card.emails().into_iter().chain(card.phones()).map(|(_, v)| v)) {
                if !value.is_empty() && value != label { label += &format!(" · {}", value.replace(['\r', '\n'], " ")); }
            }
            let skip = if !uid.is_empty() && ambiguous.contains(&uid) {
                Some("conflicting IDs")
            } else if card.is_group() && !lists {
                Some("this book does not support lists")
            } else if old.is_some_and(|e| e.card.is_group() != card.is_group()) {
                Some("ID belongs to another kind of card")
            } else if card.is_group() && card.members().iter().any(|id| !available.contains(id) || ambiguous.contains(id)) {
                Some("missing or ambiguous list member")
            } else if let Some(e) = old {
                plan.matches += 1;
                label = format!("{} → {label}", e.card.name().replace(['\n','\r'], " "));
                (!options.replace).then_some("matching ID")
            } else if emails(card).any(|email| known.contains(&email)) {
                plan.similar += 1;
                (!options.separate).then_some("email already used")
            } else {
                None
            };
            if let Some(reason) = skip {
                plan.skipped += 1;
                report.push(format!("Skip · {label} ({reason})"));
                continue;
            }
            let mut card = card.clone();
            if uid.is_empty() { card.set_text("UID", &new_uid()); }
            if !card.is_group() { available.insert(card.uid()); }
            known.extend(emails(&card));
            let action = if old.is_some() { "Replace" } else { "Add" };
            report.push(format!("{action} · {label}"));
            plan.changes.push((old.cloned(), card));
        }
        plan.details = report.join("\n");
        Ok(plan)
    }

    pub fn total(&self) -> usize { self.changes.len() }

    pub async fn apply(self, paths: &Paths, cfg: &Config) -> Result<usize> {
        let book = &self.book;
        let store = Store::open_reader(paths)?;
        ensure!(books(&store, cfg)?.iter().any(|b| b.id == book.id && b.account == book.account && b.url == book.url),
            "The address book changed. Review the file again.");
        drop(store);
        if book.account == LOCAL_PIM {
            return local_pim::import_reviewed_cards(paths, book, self.changes);
        }
        let acct = cfg.pim_account(&book.account)?;
        let total = self.total();
        for (i, (old, card)) in self.changes.into_iter().enumerate() {
            save(&acct, paths, book, old.as_ref(), &card).await
                .with_context(|| format!("Imported {i} of {total} into {}. Could not import {}", book.name, card.name()))?;
        }
        Ok(total)
    }
}

#[test]
fn scoped_import_guards_replacements_and_list_members() -> Result<()> {
    use crate::send::block_on;
    let dir = tempfile::tempdir()?;
    let paths = Paths { config_file: dir.path().join("config.toml"), data_dir: dir.path().join("data") };
    let cfg = Config::load_for_setup(&paths.config_file)?;
    for name in ["A", "B"] { local_pim::create_book(&paths, name)?; }
    let store = Store::open(&paths)?;
    let books = books(&store, &cfg)?;
    let (book, other) = (&books[0], &books[1]);
    let mut original = Card::new("stable", "Robin");
    original.set_list("EMAIL", &[(vec![], "robin@example.org".into())]);
    local_pim::import_cards(&paths, book, vec![original.clone()])?;
    let mut similar = Card::new("similar", "Other");
    similar.set_list("EMAIL", &[(vec![], "ROBIN@example.org".into())]);
    let mut group = Card::new_group("group", "Team");
    group.set_members(&["similar".into()]);
    let cards = [group, similar, Card::new("new", "New"), Card::new("stable", "Updated")];
    let review = |book, options| CardImport::review(&paths, &cfg, book, &cards, options);
    let default = review(book, ImportOptions::default())?;
    assert_eq!((default.matches, default.similar, default.total(), default.skipped), (1,1,1,3));
    assert_eq!(review(other, ImportOptions::default())?.total(), 4);
    let all = ImportOptions { replace: true, separate: true };
    let stale = review(book, all)?;
    let e = &entries(&store, std::slice::from_ref(book))?[0];
    local_pim::save_card(&paths, book, Some(e), &original)?;
    assert!(block_on(stale.apply(&paths, &cfg)).is_err());
    assert_eq!(store.cards(Some(book.id))?.len(), 1);
    assert_eq!(block_on(review(book, all)?.apply(&paths, &cfg))?, 4);
    let saved = entries(&store, std::slice::from_ref(book))?;
    assert!(saved.iter().any(|e| e.card.uid() == "stable" && e.card.name() == "Updated"));
    assert!(saved.iter().any(|e| e.card.members() == ["similar"]));
    assert!(store.cards(Some(other.id))?.is_empty());
    let duplicate = CardImport::review(&paths, &cfg, book, &[original.clone(), original], all)?;
    assert_eq!((duplicate.total(), duplicate.skipped), (0,2));
    Ok(())
}

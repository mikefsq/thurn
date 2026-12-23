//! Spelling of drafts with Hunspell dictionaries from /usr/share/hunspell, /usr/share/myspell or the
//! data directory's dict folder. Own words go to dict/personal.txt.
use std::{cell::RefCell, ops::Range, path::{Path, PathBuf}, rc::{Rc, Weak}};
use futures_util::{FutureExt, future::{LocalBoxFuture, Shared, WeakShared}};

pub struct Speller { dict: spellbook::Dictionary, personal: PathBuf }

pub type Dictionary = Rc<RefCell<Speller>>;
type Loading = LocalBoxFuture<'static, Option<Dictionary>>;

struct Cached {
    own: PathBuf,
    lang: String,
    loaded: Weak<RefCell<Speller>>,
    pending: Option<WeakShared<Loading>>,
}

thread_local! {
    static SPELLER: RefCell<Option<Cached>> = const { RefCell::new(None) };
}

/// The locale without its encoding, such as en_US. None when spelling is off.
fn language(setting: Option<&str>) -> Option<String> {
    match setting.map(str::trim) {
        Some("off") => None,
        Some(l) if !l.is_empty() => Some(l.to_string()),
        _ => {
            let lang = std::env::var("LC_ALL").ok().filter(|s| !s.is_empty()).or_else(|| std::env::var("LANG").ok()).unwrap_or_default();
            let l = lang.split(['.', '@']).next().unwrap_or("");
            Some(if matches!(l, "" | "C" | "POSIX") { "en_US" } else { l }.into())
        }
    }
}

/// Hunspell needs both the .aff and the .dic file.
fn find_dictionary(lang: &str, own: &Path) -> Option<(PathBuf, PathBuf)> {
    [own, Path::new("/usr/share/hunspell"), Path::new("/usr/share/myspell"), Path::new("/usr/share/myspell/dicts")].iter().find_map(|d| {
        let (a, b) = (d.join(format!("{lang}.aff")), d.join(format!("{lang}.dic")));
        (a.is_file() && b.is_file()).then_some((a, b))
    })
}

fn load(own: &Path, lang: &str) -> Option<Speller> {
    let Some((aff, dic)) = find_dictionary(lang, own) else {
        log::info!(path:% = own.display(); "Spelling dictionary missing for {lang}. Install hunspell/myspell dictionaries or add {lang}.aff and {lang}.dic to the dictionary directory.");
        return None;
    };
    let (aff, dic) = (std::fs::read_to_string(aff).ok()?, std::fs::read_to_string(dic).ok()?);
    let mut dict = spellbook::Dictionary::new(&aff, &dic).inspect_err(|e| log::warn!("spelling: the {lang} dictionary didn't load: {e}")).ok()?;
    let personal = own.join("personal.txt");
    for w in std::fs::read_to_string(&personal).unwrap_or_default().lines().map(str::trim).filter(|w| !w.is_empty()) {
        let _ = dict.add(w);
    }
    log::info!("spelling: {lang}");
    Some(Speller { dict, personal })
}

/// Shared by all editors, freed with the last one. None when spelling is off or has no dictionary.
pub async fn dictionary(data_dir: &Path, setting: Option<&str>) -> Option<Dictionary> {
    let lang = language(setting)?;
    share(data_dir.join("dict"), lang).await
}

fn share(own: PathBuf, lang: String) -> Shared<Loading> {
    SPELLER.with_borrow_mut(|slot| {
        if let Some(cache) = slot && cache.own == own && cache.lang == lang {
            if let Some(sp) = cache.loaded.upgrade() { return futures_util::future::ready(Some(sp)).boxed_local().shared(); }
            if let Some(job) = cache.pending.as_ref().and_then(WeakShared::upgrade) { return job; }
        }
        let (dir, l) = (own.clone(), lang.clone());
        let job = async move {
            let (load_dir, load_lang) = (dir.clone(), l.clone());
            let sp = thurn_app::jobs::work("dictionary", move || load(&load_dir, &load_lang)).await.ok().flatten().map(|s| Rc::new(RefCell::new(s)));
            SPELLER.with_borrow_mut(|slot| if let Some(cache) = slot && cache.own == dir && cache.lang == l {
                cache.loaded = sp.as_ref().map(Rc::downgrade).unwrap_or_default();
            });
            sp
        }.boxed_local().shared();
        *slot = Some(Cached { own, lang, loaded: Weak::new(), pending: job.downgrade() });
        job
    })
}

impl Speller {
    fn knows(&self, word: &str) -> bool {
        let w = word.replace('’', "'");
        self.dict.check(&w) || self.dict.check(&w.to_lowercase())
    }

    pub fn misspelled(&self, line: &str) -> Vec<Range<usize>> {
        words(line).into_iter().filter(|r| !self.knows(&line[r.clone()])).collect()
    }

    pub fn suggest(&self, word: &str) -> Vec<String> {
        let mut out = vec![];
        self.dict.suggest(word, &mut out);
        out.truncate(8);
        out
    }

    pub fn add(&mut self, word: &str) {
        let _ = self.dict.add(word);
        if let Some(dir) = self.personal.parent() { let _ = std::fs::create_dir_all(dir); }
        use std::io::Write;
        let saved = std::fs::OpenOptions::new().create(true).append(true).open(&self.personal).and_then(|mut f| writeln!(f, "{word}"));
        if let Err(e) = saved { log::warn!("spelling: cannot save a word: {e}"); }
    }
}

/// No acronyms, no words with digits.
fn checkable(w: &str) -> bool {
    w.chars().filter(|c| c.is_alphabetic()).count() >= 2 && !w.chars().any(|c| c.is_ascii_digit()) && w.chars().any(char::is_lowercase)
}

/// Byte ranges to check in one line, without links and addresses.
fn words(line: &str) -> Vec<Range<usize>> {
    let mut out = vec![];
    let mut rest = 0;
    while let Some(skip) = line[rest..].find(|c: char| !c.is_whitespace()) {
        let start = rest + skip;
        let end = line[start..].find(char::is_whitespace).map_or(line.len(), |n| start + n);
        rest = end;
        let token = &line[start..end];
        if token.contains("://") || token.contains('@') || token.starts_with("www.") { continue; }
        let mut from = None;
        let mut chars = token.char_indices().peekable();
        while let Some((i, c)) = chars.next() {
            // Apostrophes and hyphens only inside a word.
            let inside = c.is_alphanumeric() || (matches!(c, '\'' | '’' | '-') && chars.peek().is_some_and(|(_, n)| n.is_alphabetic()));
            match from {
                None if c.is_alphabetic() => from = Some(i),
                Some(a) if !inside => { out.push(start + a..start + i); from = None; }
                _ => {}
            }
        }
        if let Some(a) = from { out.push(start + a..end); }
    }
    out.retain(|r| checkable(&line[r.clone()]));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_to_check() {
        let line = "Hello wrold, see https://x.example/a and me@x.example. NASA 2026 don't re-send 'quoted'";
        let got: Vec<_> = words(line).into_iter().map(|r| &line[r]).collect();
        assert_eq!(got, ["Hello", "wrold", "see", "and", "don't", "re-send", "quoted"]);
    }

    #[test]
    fn editors_share_one_dictionary_and_the_last_frees_it() -> anyhow::Result<()> {
        let s = crate::testing::Session::new(0)?;
        let dir = s.dir.path().join("dict");
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("test.aff"), "SET UTF-8\nTRY esianrtolcdugmphbyfvkwzxjq\n")?;
        std::fs::write(dir.join("test.dic"), "2\nhello\nworld\n")?;
        let got = Rc::new(RefCell::new(Vec::new()));
        let load = || {
            let (got, root) = (got.clone(), s.dir.path().to_owned());
            thurn_app::runtime::spawn(async move { let d = dictionary(&root, Some("test")).await; got.borrow_mut().push(d.unwrap()); });
        };
        load();
        load();
        s.wait(|| got.borrow().len() == 2);
        assert!(Rc::ptr_eq(&got.borrow()[0], &got.borrow()[1]));
        let weak = {
            let d = got.borrow()[0].clone();
            assert_eq!(d.borrow().misspelled("Hello wrold"), vec![6..11]);
            assert!(d.borrow().suggest("wrold").contains(&"world".to_owned()));
            d.borrow_mut().add("wrold");
            assert!(d.borrow().misspelled("Hello wrold").is_empty());
            Rc::downgrade(&d)
        };
        got.borrow_mut().clear();
        s.wait(|| weak.upgrade().is_none());
        load();
        s.wait(|| !got.borrow().is_empty());
        assert!(got.borrow()[0].borrow().misspelled("wrold").is_empty(), "own words are kept");
        Ok(())
    }
}

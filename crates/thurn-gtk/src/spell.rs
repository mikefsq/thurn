//! Check drafts with Hunspell dictionaries from /usr/share/hunspell, /usr/share/myspell,
//! or the application's dict directory. Offer corrections and save custom words in
//! dict/personal.txt. Skip quotations, signatures, links, addresses, uppercase words,
//! and words containing digits.

use gtk::prelude::*;
use gtk::{gio, glib};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

struct Speller {
    dict: spellbook::Dictionary,
    personal: PathBuf,
}

type Dictionary = Rc<RefCell<Speller>>;
type Loading = futures_util::future::LocalBoxFuture<'static, Option<Dictionary>>;
type Load = futures_util::future::Shared<Loading>;

struct CachedDictionary {
    own: PathBuf,
    lang: String,
    loaded: Weak<RefCell<Speller>>,
    pending: Option<futures_util::future::WeakShared<Loading>>,
}

thread_local! {
    static SPELLER: RefCell<Option<CachedDictionary>> = const { RefCell::new(None) };
}

/// Default to the locale without its encoding suffix (e.g. en_US).
fn language(setting: Option<&str>) -> Option<String> {
    match setting.map(str::trim) {
        Some("off") => None,
        Some(l) if !l.is_empty() => Some(l.to_string()),
        _ => {
            let lang = std::env::var("LC_ALL").ok().filter(|s| !s.is_empty()).or_else(|| std::env::var("LANG").ok()).unwrap_or_default();
            let l = lang.split(['.', '@']).next().unwrap_or("").to_string();
            Some(if l.is_empty() || l == "C" || l == "POSIX" { "en_US".into() } else { l })
        }
    }
}

/// Hunspell requires matching .aff and .dic files.
pub fn find_dictionary(lang: &str, own: &Path) -> Option<(PathBuf, PathBuf)> {
    let dirs = [own.to_path_buf(), "/usr/share/hunspell".into(), "/usr/share/myspell".into(), "/usr/share/myspell/dicts".into()];
    dirs.iter().find_map(|d| {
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
    let mut dict = match spellbook::Dictionary::new(&aff, &dic) {
        Ok(d) => d,
        Err(e) => {
            log::warn!("spelling: the {lang} dictionary didn't load: {e}");
            return None;
        }
    };
    let personal = own.join("personal.txt");
    for w in std::fs::read_to_string(&personal).unwrap_or_default().lines().filter(|w| !w.trim().is_empty()) {
        let _ = dict.add(w.trim());
    }
    log::info!("spelling: {lang}");
    Some(Speller { dict, personal })
}

/// Exclude tokens such as addresses and acronyms from dictionary lookup.
fn checkable(w: &str) -> bool {
    let letters = w.chars().filter(|c| c.is_alphabetic()).count();
    letters >= 2 && !w.chars().any(|c| c.is_ascii_digit()) && !(w.chars().all(|c| !c.is_lowercase()) && letters > 1)
}

/// Return character ranges for spell checking, skipping quotes, signatures, links and addresses.
pub fn words(text: &str) -> Vec<(usize, usize)> {
    let mut out = vec![];
    let mut offset = 0;
    let mut in_signature = false;
    for line in text.split('\n') {
        let n = line.chars().count();
        if line.trim_end() == "--" {
            in_signature = true;
        }
        if !in_signature && !line.starts_with('>') {
            let chars: Vec<char> = line.chars().collect();
            let mut i = 0;
            while i < chars.len() {
                let start = i;
                while i < chars.len() && !chars[i].is_whitespace() {
                    i += 1;
                }
                let token: String = chars[start..i].iter().collect();
                if !(token.contains("://") || token.contains('@') || token.starts_with("www.")) {
                    // Allow apostrophes and hyphens inside a word.
                    let mut j = start;
                    while j < i {
                        while j < i && !chars[j].is_alphabetic() {
                            j += 1;
                        }
                        let ws = j;
                        while j < i && (chars[j].is_alphanumeric() || ((chars[j] == '\'' || chars[j] == '’' || chars[j] == '-') && j + 1 < i && chars[j + 1].is_alphabetic())) {
                            j += 1;
                        }
                        if j > ws {
                            let w: String = chars[ws..j].iter().collect();
                            if checkable(&w) {
                                out.push((offset + ws, offset + j));
                            }
                        }
                    }
                }
                while i < chars.len() && chars[i].is_whitespace() {
                    i += 1;
                }
            }
        }
        offset += n + 1;
    }
    out
}

/// Attach live spelling feedback to a draft.
pub fn attach(view: &gtk::TextView, data_dir: &Path, setting: Option<&str>) {
    let Some(lang) = language(setting) else { return };
    let own = data_dir.join("dict");
    let pending = dictionary(own, lang);
    let view = view.downgrade();
    glib::spawn_future_local(async move {
        if let (Some(sp), Some(view)) = (pending.await, view.upgrade()) { install(&view, sp); }
    });
}

// Editors own the dictionary. The cache only shares live dictionaries and in-flight
// loads, so closing the last editor also releases the dictionary without a timer.
fn dictionary(own: PathBuf, lang: String) -> Load {
    use futures_util::FutureExt;
    SPELLER.with_borrow_mut(|slot| {
        if let Some(cache) = slot && cache.own == own && cache.lang == lang {
            if let Some(sp) = cache.loaded.upgrade() {
                return futures_util::future::ready(Some(sp)).boxed_local().shared();
            }
            if let Some(job) = cache.pending.as_ref().and_then(|job| job.upgrade()) {
                return job;
            }
        }
        let (dir, l) = (own.clone(), lang.clone());
        let job = async move {
            let (load_dir, load_lang) = (dir.clone(), l.clone());
            let sp = gio::spawn_blocking(move || crate::profile::timed("gtk_dictionary", || load(&load_dir, &load_lang)))
                .await.ok().flatten().map(|s| Rc::new(RefCell::new(s)));
            SPELLER.with_borrow_mut(|slot| {
                if let Some(cache) = slot && cache.own == dir && cache.lang == l {
                    cache.loaded = sp.as_ref().map(Rc::downgrade).unwrap_or_default();
                }
            });
            sp
        }.boxed_local().shared();
        *slot = Some(CachedDictionary { own, lang, loaded: Weak::new(), pending: job.downgrade() });
        job
    })
}

fn install(view: &gtk::TextView, sp: Dictionary) {
    let buf = view.buffer();
    let tag = gtk::TextTag::builder().name("misspelled").underline(gtk::pango::Underline::Error).underline_rgba(&gtk::gdk::RGBA::new(0.9, 0.2, 0.2, 1.0)).build();
    buf.tag_table().add(&tag);

    // Debounce edits so dictionary lookups run between typing bursts.
    let pending: Rc<RefCell<Option<glib::SourceId>>> = Default::default();
    let run = {
        let (sp, buf) = (sp.clone(), buf.downgrade());
        Rc::new(move || { if let Some(buf) = buf.upgrade() { recheck(&sp, &buf); } })
    };
    run();
    let (p, r) = (pending.clone(), run.clone());
    buf.connect_changed(move |_| {
        if let Some(id) = p.borrow_mut().take() {
            id.remove();
        }
        let (p2, r2) = (p.clone(), r.clone());
        *p.borrow_mut() = Some(glib::timeout_add_local_once(std::time::Duration::from_millis(350), move || {
            p2.borrow_mut().take();
            r2();
        }));
    });

    let actions = gio::SimpleActionGroup::new();
    let replace = gio::SimpleAction::new("replace", Some(glib::VariantTy::STRING));
    let target: Rc<RefCell<Option<(i32, i32)>>> = Default::default();
    let (t, b2) = (target.clone(), buf.clone());
    replace.connect_activate(move |_, v| {
        let (Some(word), Some((a, z))) = (v.and_then(|v| v.get::<String>()), *t.borrow()) else { return };
        let (mut s, mut e) = (b2.iter_at_offset(a), b2.iter_at_offset(z));
        b2.begin_user_action();
        b2.delete(&mut s, &mut e);
        b2.insert(&mut s, &word);
        b2.end_user_action();
    });
    actions.add_action(&replace);
    let add = gio::SimpleAction::new("add", None);
    let (t, b3, sp2, r3) = (target.clone(), buf.clone(), sp.clone(), run.clone());
    add.connect_activate(move |_, _| {
        let Some((a, z)) = *t.borrow() else { return };
        let word = b3.text(&b3.iter_at_offset(a), &b3.iter_at_offset(z), false).to_string();
        let mut s = sp2.borrow_mut();
        let _ = s.dict.add(&word);
        if let Some(dir) = s.personal.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&s.personal) {
            let _ = writeln!(f, "{word}");
        }
        drop(s);
        r3();
    });
    actions.add_action(&add);
    view.insert_action_group("spell", Some(&actions));

    let click = gtk::GestureClick::new();
    click.set_button(3);
    click.set_propagation_phase(gtk::PropagationPhase::Capture);
    let (v, sp3) = (view.downgrade(), sp.clone());
    click.connect_pressed(move |_, _, x, y| {
        let Some(v) = v.upgrade() else { return };
        let (bx, by) = v.window_to_buffer_coords(gtk::TextWindowType::Widget, x as i32, y as i32);
        let menu = gio::Menu::new();
        *target.borrow_mut() = None;
        if let Some(it) = v.iter_at_location(bx, by)
            && it.has_tag(&v.buffer().tag_table().lookup("misspelled").expect("tag"))
        {
            let (mut a, mut z) = (it, it);
            let tag = v.buffer().tag_table().lookup("misspelled").expect("tag");
            if !a.starts_tag(Some(&tag)) {
                a.backward_to_tag_toggle(Some(&tag));
            }
            z.forward_to_tag_toggle(Some(&tag));
            let word = v.buffer().text(&a, &z, false).to_string();
            *target.borrow_mut() = Some((a.offset(), z.offset()));
            let mut sugg = vec![];
            sp3.borrow().dict.suggest(&word, &mut sugg);
            let s = gio::Menu::new();
            for w in sugg.iter().take(8) {
                let item = gio::MenuItem::new(Some(w), None);
                item.set_action_and_target_value(Some("spell.replace"), Some(&w.to_variant()));
                s.append_item(&item);
            }
            if sugg.is_empty() {
                s.append(Some("(no suggestions)"), None);
            }
            menu.append_section(None, &s);
            let a2 = gio::Menu::new();
            a2.append(Some(&format!("Add “{word}” to Dictionary")), Some("spell.add"));
            menu.append_section(None, &a2);
        }
        v.set_extra_menu(Some(&menu));
    });
    view.add_controller(click);
}

fn recheck(sp: &Rc<RefCell<Speller>>, buf: &gtk::TextBuffer) {
    let (start, end) = buf.bounds();
    buf.remove_tag_by_name("misspelled", &start, &end);
    let text = buf.text(&start, &end, false).to_string();
    let chars: Vec<char> = text.chars().collect();
    let s = sp.borrow();
    for (a, z) in words(&text) {
        let w: String = chars[a..z].iter().collect::<String>().replace('’', "'");
        if !s.dict.check(&w) && !s.dict.check(&w.to_lowercase()) {
            buf.apply_tag_by_name("misspelled", &buf.iter_at_offset(a as i32), &buf.iter_at_offset(z as i32));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_to_check() {
        let text = "Hello wrold, see https://x.example/a and me@x.example.\nNASA 2026 don't re-send\n> quoted mistaek\n-- \nSignatur";
        let got: Vec<String> = words(text).into_iter().map(|(a, z)| text.chars().skip(a).take(z - a).collect()).collect();
        assert_eq!(got, ["Hello", "wrold", "see", "and", "don't", "re-send"]);
    }

    fn load_now(own: PathBuf) -> Dictionary {
        glib::MainContext::new().block_on(dictionary(own, "test".into())).unwrap()
    }

    #[test]
    fn checks_with_a_dictionary() {
        let aff = "SET UTF-8\nTRY esianrtolcdugmphbyfvkwzxjq\n";
        let dic = "3\nhello\nworld\nsee\n";
        let dir = std::env::temp_dir().join(format!("thurn-dict-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("test.aff"), aff).unwrap();
        std::fs::write(dir.join("test.dic"), dic).unwrap();
        let sp = load_now(dir.clone());
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(Rc::ptr_eq(&sp, &load_now(dir)));
        let d = &mut sp.borrow_mut().dict;
        assert!(d.check("hello") && !d.check("wrold"));
        let mut s = vec![];
        d.suggest("wrold", &mut s);
        assert!(s.contains(&"world".to_string()), "{s:?}");
        d.add("thurn").unwrap();
        assert!(d.check("thurn"));
    }

    #[test]
    fn dictionaries_share_in_flight_and_release_after_last_owner() {
        let dir = std::env::temp_dir().join(format!("thurn-dict-lifetime-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("test.aff"), "SET UTF-8\n").unwrap();
        std::fs::write(dir.join("test.dic"), "1\nhello\n").unwrap();
        let context = glib::MainContext::new();
        let a = dictionary(dir.clone(), "test".into());
        let b = dictionary(dir.clone(), "test".into());
        let (a, b) = context.block_on(async { futures_util::join!(a, b) });
        let (a, b) = (a.unwrap(), b.unwrap());
        assert!(Rc::ptr_eq(&a, &b));
        let weak = Rc::downgrade(&a);
        drop(a);
        assert!(weak.upgrade().is_some());
        drop(b);
        assert!(weak.upgrade().is_none(), "cache must not own completed dictionaries");
        std::fs::write(dir.join("personal.txt"), "thurn\n").unwrap();
        let reloaded = load_now(dir.clone());
        assert!(reloaded.borrow().dict.check("thurn"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore = "requires isolated GTK"]
    fn closing_editors_releases_views_buffers_and_dictionary() {
        gtk::init().unwrap();
        let sp = Rc::new(RefCell::new(Speller {
            dict: spellbook::Dictionary::new("SET UTF-8\n", "1\nhello\n").unwrap(),
            personal: std::env::temp_dir().join("unused-personal.txt"),
        }));
        let dict = Rc::downgrade(&sp);
        let first = gtk::TextView::new();
        let second = gtk::TextView::new();
        install(&first, sp.clone());
        install(&second, sp.clone());
        let (view, buf) = (first.downgrade(), first.buffer().downgrade());
        first.buffer().set_text("hello"); // Also exercise the pending debounce.
        drop(sp);
        drop(first);
        assert!(view.upgrade().is_none(), "gesture must not keep its owning view alive");
        assert!(buf.upgrade().is_none());
        assert!(dict.upgrade().is_some(), "the second editor still needs the dictionary");
        drop(second);
        crate::live::tests::wait(|| dict.upgrade().is_none());
    }

}

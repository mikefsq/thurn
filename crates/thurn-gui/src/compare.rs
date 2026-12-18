//! Compare visible text in Clean and Original views using WebKit's offscreen layout.
//! Report the messages with the most text loss. Run `thurn --compare-clean LIST OUT`
//! with one message path per line in LIST.

use gtk::glib;
use gtk::prelude::*;
use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use webkit6::prelude::*;

struct State {
    files: Vec<String>,
    next: usize,
    results: Vec<(f64, usize, usize, String, Vec<String>)>,
    out: std::path::PathBuf,
}

fn words(t: &str) -> Vec<String> {
    t.split_whitespace().filter(|w| w.chars().any(char::is_alphanumeric)).map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase()).collect()
}

pub fn run(app: &gtk::Application, list: std::path::PathBuf, out: std::path::PathBuf) {
    let files: Vec<String> = std::fs::read_to_string(&list).unwrap_or_default().lines().map(str::to_string).collect();
    let view = crate::htmlview::bare_view();
    let holder = gtk::Window::new();  // Offscreen comparison needs a desktop-width allocation to measure visible text.
    holder.set_application(Some(app));
    holder.set_default_size(1000, 800);
    holder.set_child(Some(&view));
    let state = Rc::new(RefCell::new(State { files, next: 0, results: vec![], out }));
    glib::spawn_future_local(async move {
        if crate::htmlview::protect(&view).await { step(view, state, holder); }
        else { holder.destroy(); }
    });
}

/// Pass the page’s visible text to the callback.
fn text_of(view: &webkit6::WebView, page: String, done: impl FnOnce(String) + 'static) {
    let done = Rc::new(RefCell::new(Some(done)));
    let id: Rc<RefCell<Option<glib::SignalHandlerId>>> = Default::default();
    let id2 = id.clone();
    let h = view.connect_load_changed(move |v, ev| {
        if ev != webkit6::LoadEvent::Finished {
            return;
        }
        if let Some(i) = id2.borrow_mut().take() {
            v.disconnect(i);
        }
        let d = done.clone();
        v.evaluate_javascript("document.body ? document.body.innerText : ''", None, None, None::<&gtk::gio::Cancellable>, move |r| {
            let t = r.ok().filter(|v| v.is_string()).map(|v| v.to_str().to_string()).unwrap_or_default();
            if let Some(f) = d.borrow_mut().take() {
                f(t);
            }
        });
    });
    *id.borrow_mut() = Some(h);
    view.load_html(&page, Some("about:blank"));
}

fn step(view: webkit6::WebView, state: Rc<RefCell<State>>, holder: gtk::Window) {
    let (path, raw, html) = loop {
        let mut s = state.borrow_mut();
        if s.next >= s.files.len() {
            drop(s);
            report(&state.borrow());
            holder.close();
            return;
        }
        let path = s.files[s.next].clone();
        s.next += 1;
        if let Ok(raw) = std::fs::read(&path)
            && let Some(h) = thurn_render::bodies(&raw).html
        {
            break (path, raw, h);
        }
    };
    let inline = thurn_render::inline_parts(&raw);
    let original = thurn_render::browser::for_viewer(&html, &inline);
    let clean = thurn_render::browser::for_clean(&html, &inline, "");
    let (v2, s2, h2) = (view.clone(), state.clone(), holder.clone());
    text_of(&view, original, move |orig_text| {
        let (v3, s3, h3) = (v2.clone(), s2.clone(), h2.clone());
        text_of(&v2, clean, move |clean_text| {
            let o = words(&orig_text);
            let c: HashSet<String> = words(&clean_text).into_iter().collect();
            let kept = o.iter().filter(|w| c.contains(*w)).count();
            if o.len() >= 10 {
                let lost: Vec<String> = o.iter().filter(|w| !c.contains(*w)).take(30).cloned().collect();
                s3.borrow_mut().results.push((kept as f64 / o.len() as f64, o.len(), kept, path, lost));
            }
            let n = s3.borrow().next;
            if n % 50 == 0 {
                eprintln!("{n}…");
            }
            glib::idle_add_local_once(move || step(v3, s3, h3));
        });
    });
}

fn report(s: &State) {
    let mut r = s.results.clone();
    r.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
    let under = |p: f64| r.iter().filter(|x| x.0 < p).count();
    let mut t = format!(
        "{} messages compared: Clean shows under 95% of Original's words in {}, under 80% in {}, under 50% in {}\n\n",
        r.len(),
        under(0.95),
        under(0.8),
        under(0.5)
    );
    for (ratio, o, k, path, lost) in r.iter().take(60) {
        t.push_str(&format!("{:5.0}%  {k:5}/{o:<5}  {path}\n        lost: {}\n", ratio * 100.0, lost.join(" ")));
    }
    let _ = std::fs::write(&s.out, &t);
    eprintln!("report: {}", s.out.display());
}

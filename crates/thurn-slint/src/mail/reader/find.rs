//! Find in the shown message.
use super::pane::{Pane, on};
use std::rc::Rc;

pub fn connect(pane: &Rc<Pane>) {
    on!(pane, on_find_edited, |p, _text| p.find_text());
    on!(pane, on_find_next, |p, forward| p.find_again(forward));
}

fn note(n: usize) -> slint::SharedString { if n == 0 { "not found".into() } else { format!("{n} found").into() } }

/// Case-insensitive hits as byte ranges.
pub fn hits(text: &str, term: &str) -> Vec<(usize, usize)> {
    let term: Vec<char> = term.chars().flat_map(char::to_lowercase).collect();
    if term.is_empty() { return vec![]; }
    let chars: Vec<(usize, usize, char)> = text.char_indices().flat_map(|(at, c)| c.to_lowercase().map(move |l| (at, at + c.len_utf8(), l))).collect();
    let (mut found, mut i) = (vec![], 0);
    while i + term.len() <= chars.len() {
        if chars[i..i + term.len()].iter().zip(&term).all(|(a, b)| a.2 == *b) {
            found.push((chars[i].0, chars[i + term.len() - 1].1));
            i += term.len();
        } else { i += 1; }
    }
    found
}

/// The hit after or before the selection, round the end.
pub fn step(hits: &[(usize, usize)], (from, to): (usize, usize), forward: bool) -> Option<(usize, usize)> {
    if forward { hits.iter().find(|h| h.0 >= to).or(hits.first()) } else { hits.iter().rev().find(|h| h.1 <= from).or(hits.last()) }.copied()
}

impl Pane {
    pub fn open_find(&self) {
        if !self.ui.get_shown() { return; }
        self.ui.set_find_open(true);
        self.ui.set_find_rev(self.ui.get_find_rev() + 1);
    }

    /// From the top. Repeats go on from the active hit.
    pub fn find_text(&self) {
        let term = self.ui.get_find_text();
        self.ui.set_find_note("".into());
        if self.ui.get_page() { return self.find_page(&term); }
        let found = hits(&self.ui.get_text(), &term);
        if term.is_empty() { return; }
        self.ui.set_find_note(note(found.len()));
        self.mark(found.first().copied());
    }

    pub fn find_again(&self, forward: bool) {
        if self.ui.get_page() { return self.find_page_next(forward); }
        let (a, b) = self.picked.get();
        let at = (a.min(b).max(0) as usize, a.max(b).max(0) as usize);
        self.mark(step(&hits(&self.ui.get_text(), &self.ui.get_find_text()), at, forward));
    }

    pub fn found(&self, term: &str, count: u32) {
        self.ui.set_find_note(if term.is_empty() { "".into() } else { note(count as usize) });
    }

    fn mark(&self, hit: Option<(usize, usize)>) {
        let Some((from, to)) = hit else { return };
        self.ui.set_mark_start(from as i32);
        self.ui.set_mark_end(to as i32);
        self.ui.set_mark_rev(self.ui.get_mark_rev() + 1);
    }
}

#[test]
fn hits_ignore_case_and_wrap_around() {
    let text = "Über uns. über alles, ÜBER";
    let found = hits(text, "ÜBER");
    assert_eq!(found.iter().map(|&(a, b)| &text[a..b]).collect::<Vec<_>>(), ["Über", "über", "ÜBER"]);
    assert_eq!(step(&found, (0, 0), true), Some(found[0]));
    assert_eq!(step(&found, found[2], true), Some(found[0]));
    assert_eq!(step(&found, found[0], false), Some(found[2]));
    assert_eq!(step(&found, found[2], false), Some(found[1]));
    assert!(hits(text, "").is_empty() && hits("İ", "i").len() == 1);
}

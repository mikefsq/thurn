//! Read .eml or Maildir paths from stdin and compare text retention in Clean and
//! Original views. Report messages with the greatest text loss.
//!
//!   find ~/.local/share/thurn/mail -type f | shuf -n 2000 | cargo run -q --release -p thurn-render --example clean_compare

use std::io::BufRead;

fn words(text: &str) -> usize {
    text.split_whitespace().filter(|w| w.chars().any(char::is_alphanumeric)).count()
}

fn main() {
    let mut rows = vec![];
    let (mut n, mut html_n) = (0, 0);
    let show = std::env::var_os("SHOW").is_some();
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        let Ok(raw) = std::fs::read(&line) else { continue };
        n += 1;
        let Some(html) = thurn_render::bodies(&raw).html else { continue };
        html_n += 1;
        let inline = thurn_render::inline_parts(&raw);
        let original = thurn_render::html_to_text(&thurn_render::browser::for_viewer(&html, &inline), 100).plain_text();
        let clean = thurn_render::html_to_text(&thurn_render::browser::for_clean(&html, &inline, ""), 100).plain_text();
        // Exclude generated image notices when measuring how much sender text survives.
        let strip = |t: &str| {
            let mut out = String::new();
            let mut rest = t;
            while let Some(i) = rest.find("[image from ") {
                out.push_str(&rest[..i]);
                rest = rest[i..].find("not loaded]").map_or("", |j| &rest[i + j + 11..]);
            }
            out.push_str(rest);
            out
        };
        let original = strip(&original);
        let (o, c) = (words(&original), words(&clean));
        if show {
            let cw: std::collections::HashSet<&str> = clean.split_whitespace().collect();
            let lost: Vec<&str> = original.split_whitespace().filter(|w| !cw.contains(w)).take(60).collect();
            println!("LOST from {line}:\n{}\n", lost.join(" "));
        }
        if o >= 10 {
            rows.push((c as f64 / o as f64, o, c, line));
        }
    }
    rows.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
    let bad = rows.iter().filter(|r| r.0 < 0.8).count();
    println!("{n} messages, {html_n} with HTML, {} compared; {bad} keep under 80% of the words in Clean", rows.len());
    for (ratio, o, c, path) in rows.iter().take(40) {
        println!("{:5.0}%  {c:5}/{o:<5}  {path}", ratio * 100.0);
    }
}

#[allow(dead_code)]
fn unused() {}

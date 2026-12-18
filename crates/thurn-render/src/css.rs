//! Filter decoded CSS tokens, retaining the original spelling of harmless styles.
use cssparser::{Parser, ParserInput, Token};

pub(crate) fn inert(css: &str) -> (String, bool) {
    let mut input = ParserInput::new(css);
    let mut out = String::with_capacity(css.len());
    let mut removed = false;
    match walk(&mut Parser::new(&mut input), &mut out, &mut removed, 0) {
        Ok(()) => (out, removed),
        Err(_) => (String::new(), true),
    }
}

fn walk<'i>(p: &mut Parser<'i, '_>, out: &mut String, removed: &mut bool, depth: u8)
    -> Result<(), cssparser::ParseError<'i, ()>>
{
    if depth > 64 { return Err(p.new_custom_error(())); }
    loop {
        let start = p.position();
        let Ok(token) = p.next_including_whitespace_and_comments() else { return Ok(()) };
        let closer = match token {
            Token::AtKeyword(name) if name.eq_ignore_ascii_case("import") => {
                while let Ok(t) = p.next_including_whitespace_and_comments() {
                    if matches!(t, Token::Semicolon) { break; }
                }
                *removed = true;
                out.push(' ');
                continue;
            }
            Token::Function(name) if matches!(name.to_ascii_lowercase().as_str(),
                "url" | "image-set" | "-webkit-image-set" | "image" | "cross-fade" |
                "-webkit-cross-fade" | "element" | "-moz-element" | "paint" | "src" | "expression") => {
                p.parse_nested_block(|nested| {
                    while nested.next_including_whitespace_and_comments().is_ok() {}
                    Ok(())
                })?;
                *removed = true;
                out.push_str("none");
                continue;
            }
            Token::UnquotedUrl(_) => { *removed = true; out.push_str("none"); continue; }
            Token::Comment(_) => { out.push(' '); continue; }
            Token::ParenthesisBlock | Token::Function(_) => Some(')'),
            Token::CurlyBracketBlock => Some('}'),
            Token::SquareBracketBlock => Some(']'),
            // Matching closers are consumed by parse_nested_block. Leave a
            // separator so a stray closer cannot splice two tokens together.
            Token::CloseParenthesis | Token::CloseSquareBracket | Token::CloseCurlyBracket => {
                *removed = true;
                out.push(' ');
                continue;
            }
            t if t.is_parse_error() => return Err(p.new_custom_error(())),
            _ => None,
        };
        out.push_str(p.slice_from(start));
        if let Some(end) = closer {
            p.parse_nested_block(|inner| walk(inner, out, removed, depth + 1))?;
            out.push(end);
        }
    }
}

#[test]
fn styles_survive_stray_closers_without_reintroducing_loads() {
    for harmless in ["p{color:red}", "@media screen { a:hover { font-size: calc(1em + 1px) } }",
                     r#"p[title=")"]::after{content:"}"}"#] {
        assert_eq!(inert(harmless), (harmless.into(), false));
    }
    for load in [r"u\72l(https://probe.invalid)", "url('https://probe.invalid')",
                 r#"image-set("https://probe.invalid" 1x)"#, r#"var(--a,src("https://probe.invalid"))"#,
                 r#"@media all { @\69mport "https://probe.invalid"; }"#] {
        let (out, changed) = inert(&format!("a{{color:red}}}})] {load}; b{{color:blue}}"));
        assert!(changed && out.contains("color:red") && out.contains("color:blue") && !out.contains("probe.invalid"), "{out}");
    }
    assert_eq!(inert("ur)l(x)").0, "ur l(x)");
}

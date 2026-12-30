//! Text made safe or readable for display.

/// Characters that reorder or hide the text around them in sender-supplied names, subjects and
/// file names (`invoice\u{202E}fdp.html` shows as `invoicelmth.pdf`).
fn invisible(ch: char) -> bool {
    matches!(ch, '\u{061C}' | '\u{180E}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
        | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
}

/// Remove bidirectional controls and zero-width characters. Keep a zero-width joiner or
/// non-joiner between two non-ASCII characters, where emoji sequences and several scripts need it.
pub fn visible_text(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.chars().any(invisible) {
        return text.into();
    }
    let chars: Vec<char> = text.chars().collect();
    let joins = |i: usize| i > 0 && chars.get(i - 1).is_some_and(|c| !c.is_ascii() && !c.is_whitespace() && !invisible(*c))
        && chars.get(i + 1).is_some_and(|c| !c.is_ascii() && !c.is_whitespace() && !invisible(*c));
    chars.iter().enumerate().filter(|&(i, &c)| !invisible(c) || (matches!(c, '\u{200C}' | '\u{200D}') && joins(i)))
        .map(|(_, c)| c).collect::<String>().into()
}

/// Make text safe for a terminal. Multiline output keeps line breaks and tabs.
pub fn terminal_text(text: &str, multiline: bool) -> std::borrow::Cow<'_, str> {
    match visible_text(text) {
        std::borrow::Cow::Borrowed(text) => controls_replaced(text, multiline),
        std::borrow::Cow::Owned(text) => controls_replaced(&text, multiline).into_owned().into(),
    }
}

fn controls_replaced(text: &str, multiline: bool) -> std::borrow::Cow<'_, str> {
    let replace = |ch: char| ch.is_control() && !(multiline && matches!(ch, '\n' | '\t'));
    if !text.chars().any(replace) {
        return text.into();
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if multiline && ch == '\r' && chars.peek() == Some(&'\n') {
            continue;
        }
        out.push(if replace(ch) { ' ' } else { ch });
    }
    out.into()
}

/// Format a Unix timestamp in the system time zone. Invalid message dates display as blank.
pub fn format_local(seconds: i64, format: &str) -> String {
    jiff::Timestamp::from_second(seconds)
        .map(|t| t.to_zoned_datetime(jiff::tz::TimeZone::system()).strftime(format).to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod terminal_output_tests {
    use super::terminal_text;

    #[test]
    fn text_cannot_reorder_or_hide_itself() {
        use super::visible_text;
        assert_eq!(terminal_text("invoice\u{202E}fdp.html", false), "invoicefdp.html");
        assert_eq!(visible_text("pay\u{200D}pal \u{2066}x\u{2069}\u{200B}\u{FEFF}\u{200F}"), "paypal x");
        // Joiners that shape emoji and scripts stay.
        let family = "👨\u{200D}👩\u{200D}👧";
        assert_eq!(visible_text(family), family);
        assert_eq!(visible_text("می\u{200C}خواهم"), "می\u{200C}خواهم");
        assert_eq!(visible_text("a\u{200C}\u{202E}"), "a");
        assert!(matches!(visible_text("plain"), std::borrow::Cow::Borrowed(_)));
    }

    #[test]
    fn fields_stay_on_one_line_and_bodies_keep_their_layout() {
        let input = "Résumé\tA\r\nB\rC\u{0007}D\u{0085}E\u{001b}";
        assert_eq!(terminal_text(input, false), "Résumé A  B C D E ");
        assert_eq!(terminal_text(input, true), "Résumé\tA\nB C D E ");
    }
}

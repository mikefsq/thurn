use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub(crate) fn fmt_date(ts: i64) -> String {
    jiff::Timestamp::from_second(ts).ok()
        .map(|d| d.to_zoned(jiff::tz::TimeZone::system()).strftime("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "?".into())
}

/// Truncate or pad by display columns so wide characters align.
pub(crate) fn fit(s: &str, w: usize) -> String {
    if w == 0 { return String::new(); }
    let clean;
    let s = if s.contains(char::is_control) {
        clean = s.replace(char::is_control, " ");
        &clean
    } else { s };
    let truncate = s.width() > w;
    let mut remaining = w - usize::from(truncate);
    let mut out = String::new();
    for cluster in s.graphemes(true) {
        let Some(left) = remaining.checked_sub(cluster.width()) else { break };
        remaining = left;
        out.push_str(cluster);
    }
    if truncate { out.push('…'); }
    out.extend(std::iter::repeat_n(' ', remaining));
    out
}

#[test]
fn fit_pads_and_truncates() {
    assert_eq!(fit("abc", 5), "abc  ");
    assert_eq!(fit("abcdef", 4), "abc…");
    assert_eq!(fit("日本語テキスト", 6), "日本… ");
    for symbol in ["❤️", "👩‍💻"] {
        assert_eq!(fit(symbol, 2), symbol);
        assert_eq!(fit(&format!("a{symbol}b"), 3), "a… ");
        assert_eq!(fit(&format!("{symbol}ab"), 3), format!("{symbol}…"));
    }
    assert_eq!(fit("a\nb", 3), "a b");
    assert_eq!(fit("a", 0), "");
}

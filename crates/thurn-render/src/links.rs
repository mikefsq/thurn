//! Extract link destinations for inspection and copying. The application does not open
//! message links.

use url::Url;

/// A numbered destination and its inspection results.
#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    /// One-based reference printed beside the link.
    pub n: usize,
    /// Visible label. Empty for a URL detected in plain text.
    pub text: String,
    /// Destination before redirect decoding.
    pub url: String,
    /// Destination after decoding recognized redirects.
    pub target: String,
    /// Redirect services in traversal order, outermost first.
    pub wrappers: Vec<&'static str>,
    /// ASCII hostname, including Punycode for internationalized domains.
    pub host: String,
    /// Unicode spelling when it differs from the ASCII hostname.
    pub host_unicode: Option<String>,
    /// Warnings in descending order of severity.
    pub warnings: Vec<String>,
}

impl Link {
    /// Only offer a web destination that still matches the inspected host.
    pub fn is_web_target(&self) -> bool {
        let Some((scheme, _)) = self.target.split_once("://") else { return false };
        !self.host.is_empty()
            && (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
            && Url::parse(&self.target).is_ok_and(|url| url.host_str() == Some(self.host.as_str()))
    }
}

fn query_param(u: &Url, name: &str) -> Option<String> {
    u.query_pairs().find(|(k, _)| k == name).map(|(_, v)| v.into_owned())
}

/// Proofpoint v2 substitutes hyphens and underscores before percent decoding.
fn proofpoint_v2(u: &Url) -> Option<String> {
    let enc = query_param(u, "u")?.replace('-', "%").replace('_', "/");
    let bytes: Vec<u8> = percent_decode(&enc);
    String::from_utf8(bytes).ok()
}

/// Proofpoint v3 encloses the destination in double underscores.
fn proofpoint_v3(u: &Url) -> Option<String> {
    let s = u.as_str();
    let start = s.find("/v3/__")? + 6;
    let rest = &s[start..];
    let end = rest.find("__;").unwrap_or(rest.len());
    Some(rest[..end].to_string())
}

/// Decode URI escapes once, leaving literal plus signs intact.
pub fn percent_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Some(x) = std::str::from_utf8(&b[i + 1..(i + 3).min(b.len())]).ok().and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(x);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}

/// Return the redirect service and its embedded destination without a network request.
fn unwrap_once(u: &Url) -> Option<(&'static str, String)> {
    let host = u.host_str()?.to_ascii_lowercase();
    if host.ends_with(".safelinks.protection.outlook.com") {
        return Some(("Microsoft Safe Links", query_param(u, "url")?));
    }
    if (host == "www.google.com" || host == "google.com") && u.path() == "/url" {
        return Some(("Google redirect", query_param(u, "q").or_else(|| query_param(u, "url"))?));
    }
    if host == "urldefense.proofpoint.com" && u.path().starts_with("/v2/url") {
        return Some(("Proofpoint URL Defense", proofpoint_v2(u)?));
    }
    if host == "urldefense.com" && u.path().starts_with("/v3/") {
        return Some(("Proofpoint URL Defense", proofpoint_v3(u)?));
    }
    if host == "l.facebook.com" && u.path() == "/l.php" {
        return Some(("Facebook redirect", query_param(u, "u")?));
    }
    None
}

/// Extract a hostname from a link label for comparison with its destination.
fn host_in_text(text: &str) -> Option<String> {
    let t = text.trim_matches(['<', '>', '(', ')', '[', ']', '"', '\'', '.', ',', ';', ':', '!', '?']);
    if !t.contains('.') {
        return None;
    }
    let with_scheme = if t.contains("://") { t.to_string() } else { format!("http://{t}") };
    let u = Url::parse(&with_scheme).ok()?;
    let h = u.host_str()?.to_ascii_lowercase();
    // Exclude abbreviations and version numbers such as “e.g.” and “v1.2”.
    let tld = h.rsplit('.').next()?;
    if tld.len() < 2 || !tld.chars().all(|c| c.is_ascii_alphabetic()) && !tld.starts_with("xn--") {
        return None;
    }
    Some(h.trim_start_matches("www.").to_string())
}

/// Common extensions that resemble domain suffixes in prose.
const FILE_ENDINGS: &[&str] = &[
    "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods", "txt", "csv", "rtf", "md", "log", "zip", "gz", "tar", "tgz", "7z", "rar",
    "png", "jpg", "jpeg", "gif", "svg", "webp", "heic", "mp3", "mp4", "mov", "wav", "ics", "vcf", "eml", "js", "ts", "json", "xml", "yaml",
    "yml", "toml", "html", "htm", "css", "py", "rs", "go", "sh", "c", "h", "cpp", "java", "exe", "msi", "dmg", "iso", "apk", "deb", "rpm",
];

/// An explicit URL prefix or path takes precedence over a filename extension.
fn names_a_file(word: &str) -> bool {
    let w = word.trim_matches(['<', '>', '(', ')', '[', ']', '"', '\'', '.', ',', ';', ':', '!', '?']).to_ascii_lowercase();
    !w.contains("://") && !w.starts_with("www.") && !w.contains('/') && w.rsplit_once('.').is_some_and(|(_, end)| FILE_ENDINGS.contains(&end))
}

/// Include private hosting suffixes. Treat SharePoint customers separately too.
fn same_site(a: &str, b: &str) -> bool {
    fn site(host: &str) -> String {
        let h = host.trim_end_matches('.').to_ascii_lowercase();
        if h.parse::<std::net::IpAddr>().is_ok() { return h; }
        if let Some(prefix) = h.strip_suffix(".sharepoint.com") {
            let tenant = prefix.rsplit('.').next().unwrap();
            return format!("{}.sharepoint.com", tenant.strip_suffix("-my").unwrap_or(tenant));
        }
        let host = h.strip_prefix("www.").unwrap_or(&h);
        psl::domain_str(host).unwrap_or(host).to_owned()
    }
    site(a) == site(b)
}

#[test]
fn shared_hosts_have_separate_tenants() {
    for suffix in ["github.io","blogspot.com","web.app","sharepoint.com","k12.ca.us","s3.amazonaws.com"] {
        assert!(!same_site(&format!("x.{suffix}"), &format!("y.{suffix}")), "{suffix}");
    }
    assert!(same_site("www.Example.co.uk.", "mail.example.co.uk"));
    assert!(!same_site("192.168.1.1", "10.0.1.1"));
    for (label, dest, mismatch) in [
        ("blogspot.com", "www.blogspot.com", false),
        ("bank.co.uk", "secure.bank.co.uk", false),
        ("bank.co.uk", "fakebank.co.uk", true),
        ("bücher.de", "xn--bcher-kva.de", false),
        ("apple.com", "xn--pple-43d.com", true),
        ("contoso.sharepoint.com", "contoso-my.sharepoint.com", false),
        ("contoso.sharepoint.com", "other-my.sharepoint.com", true),
    ] {
        let link = inspect(1, label, &format!("https://{dest}/"));
        assert_eq!(link.warnings.iter().any(|w| w.contains("text says")), mismatch, "{label} → {dest}");
    }
}

/// Decode known redirects and flag suspicious destinations or misleading labels.
pub fn inspect(n: usize, text: &str, url: &str) -> Link {
    let mut wrappers = vec![];
    let mut target = url.trim().to_string();
    for _ in 0..5 {
        match Url::parse(&target).ok().as_ref().and_then(unwrap_once) {
            Some((name, inner)) => {
                wrappers.push(name);
                target = inner;
            }
            None => break,
        }
    }
    let mut warnings = vec![];
    let parsed = Url::parse(&target).ok();
    let (host, host_unicode) = match parsed.as_ref().and_then(|u| u.host_str().map(str::to_string)) {
        Some(h) => {
            let (uni, _) = idna::domain_to_unicode(&h);
            let uni = (uni != h).then_some(uni);
            (h, uni)
        }
        None => (String::new(), None),
    };
    if let Some(u) = &parsed {
        match u.scheme() {
            "https" | "mailto" | "tel" | "sms" => {}
            "http" => warnings.push("not encrypted (http, not https)".to_string()),
            s @ ("javascript" | "data" | "file" | "vbscript") => warnings.push(format!("{s}: link — not a web page")),
            s => warnings.push(format!("unusual kind of link ({s}:)")),
        }
        if !u.username().is_empty() {
            warnings.push(format!(
                "Destination: {host} (username: {})",
                u.username()
            ));
        }
        if matches!(u.host(), Some(url::Host::Ipv4(_) | url::Host::Ipv6(_))) {
            warnings.push("goes to a bare IP address, not a named site".to_string());
        }
    } else if !target.starts_with('#') {
        warnings.push("not a valid address".to_string());
    }
    if let Some(uni) = &host_unicode {
        warnings.push(format!("Domain: {uni} (encoded: {host})"));
    }
    // Treat filename-like words as hostnames only when they occupy the entire label.
    let words: Vec<&str> = text.split_whitespace().collect();
    if !host.is_empty()
        && let Some(shown) = words
            .iter()
            .filter(|w| words.len() == 1 || !names_a_file(w))
            .filter_map(|w| host_in_text(w))
            .find(|shown| !same_site(shown, &host))
    {
        warnings.insert(0, format!("the text says {shown}, but the link goes to {host}"));
    }
    Link { n, text: text.trim().to_string(), url: url.to_string(), target, wrappers, host, host_unicode, warnings }
}

/// Return byte ranges for URLs found in plain text.
pub fn find_in_text(text: &str) -> Vec<(usize, usize)> {
    let mut out = vec![];
    let lower = text.to_ascii_lowercase();
    // Keep each prefix's next position, so one long line is scanned once rather than once per link.
    let prefixes = ["https://", "http://", "www."];
    // None: not searched yet. Some(None): no further occurrence.
    let mut next: [Option<Option<usize>>; 3] = [None; 3];
    let mut i = 0;
    while i < text.len() {
        for (slot, p) in next.iter_mut().zip(prefixes) {
            if slot.is_none_or(|at| at.is_some_and(|at| at < i)) {
                *slot = Some(lower[i..].find(p).map(|off| i + off));
            }
        }
        let Some(start) = next.iter().flatten().flatten().min().copied() else { break };
        // Avoid matching www. in the middle of another word.
        if lower[start..].starts_with("www.") && start > 0 && !text[..start].ends_with(|c: char| c.is_whitespace() || "<(\"'".contains(c)) {
            i = start + 4;
            continue;
        }
        let mut end = start;
        for (j, c) in text[start..].char_indices() {
            if c.is_whitespace() || "<>\"'`".contains(c) {
                break;
            }
            end = start + j + c.len_utf8();
        }
        // Exclude sentence punctuation from the copied URL.
        let parenthesized = text[start..end].contains('(');
        while end > start && text[..end].ends_with(['.', ',', ';', ':', '!', '?', ')', ']']) {
            if parenthesized && text[..end].ends_with(')') {
                break;
            }
            end -= 1;
        }
        if end > start + 4 {
            out.push((start, end));
        }
        i = end.max(start + 1);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_lines_are_scanned_once() {
        let line = "https://a ".repeat(200_000);
        let started = std::time::Instant::now();
        assert_eq!(find_in_text(&line).len(), 200_000);
        let tail = format!("see https://a.example/x({})", ")".repeat(200_000));
        assert_eq!(find_in_text(&tail), [(4, tail.len())]);
        let trimmed = format!("see https://a.example/x{}", ".".repeat(200_000));
        assert_eq!(find_in_text(&trimmed), [(4, 23)]);
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "{:?}", started.elapsed());
        assert_eq!(find_in_text("a www.x.org and http://y.org, then https://z.org."), [(2, 11), (16, 28), (35, 48)]);
    }

    #[test]
    fn unwraps_safe_links_and_flags_mismatch() {
        let l = inspect(
            1,
            "www.paypal.com",
            "https://nam12.safelinks.protection.outlook.com/?url=https%3A%2F%2Fpaypa1-login.example%2Fx&data=05%7C01",
        );
        assert_eq!(l.wrappers, ["Microsoft Safe Links"]);
        assert_eq!(l.target, "https://paypa1-login.example/x");
        assert_eq!(l.host, "paypa1-login.example");
        assert!(l.warnings[0].contains("the text says paypal.com"), "{:?}", l.warnings);
    }

    #[test]
    fn proofpoint_and_google() {
        let l = inspect(1, "", "https://urldefense.proofpoint.com/v2/url?u=https-3A__example.com_a-2Db&d=x");
        assert_eq!(l.target, "https://example.com/a-b");
        let l = inspect(1, "", "https://urldefense.com/v3/__https://example.com/p__;!!abc");
        assert_eq!(l.target, "https://example.com/p");
        let l = inspect(1, "", "https://www.google.com/url?q=https://example.org/&sa=D");
        assert_eq!((l.target.as_str(), l.wrappers[0]), ("https://example.org/", "Google redirect"));
    }

    #[test]
    fn international_names_userinfo_and_ip() {
        let l = inspect(1, "", "https://xn--pple-43d.com/");
        assert_eq!(l.host_unicode.as_deref(), Some("аpple.com")); // Cyrillic а
        assert!(l.warnings.iter().any(|w| w.contains("encoded: xn--pple-43d.com")));
        let l = inspect(1, "", "https://www.paypal.com@evil.example/");
        assert!(l.warnings.iter().any(|w| w.contains("Destination: evil.example")) && l.host == "evil.example");
        let l = inspect(1, "", "http://192.0.2.7/login");
        assert!(l.warnings.iter().any(|w| w.contains("IP address")) && l.warnings.iter().any(|w| w.contains("http")));
        assert!(inspect(1, "example.com", "https://www.example.com/x").warnings.is_empty());
        assert!(inspect(1, "Click here", "https://example.com/").warnings.is_empty());
        assert!(inspect(1, "Visit (example.com).", "https://example.com/").warnings.is_empty());
        assert!(inspect(1, "Sign in at (example.org).", "https://example.com/").warnings[0].contains("the text says example.org"));
        assert!(inspect(1, "Download report.pdf", "https://example.com/files/1").warnings.is_empty());
        assert!(inspect(1, "Learn Node.js today", "https://nodejs.org/").warnings.is_empty());
        assert!(inspect(1, "Open www.example.org/report.pdf", "https://example.com/").warnings[0].contains("the text says example.org"));
    }

    #[test]
    fn finds_addresses_in_plain_text() {
        let t = "See https://example.com/a(b). Or www.example.org, and (http://x.example/y).";
        let found: Vec<&str> = find_in_text(t).into_iter().map(|(a, b)| &t[a..b]).collect();
        assert_eq!(found, ["https://example.com/a(b)", "www.example.org", "http://x.example/y"]);
    }
}

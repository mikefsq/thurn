//! Locate a matching Hunspell dictionary for draft editors.
use std::path::{Path, PathBuf};

/// The locale without its encoding, such as en_US. None when spelling is off.
pub fn language(setting: Option<&str>) -> Option<String> {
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

/// Prefer a profile dictionary. Both files must come from the same directory.
pub fn find_dictionary(lang: &str, own: &Path) -> Option<(PathBuf, PathBuf)> {
    if lang.is_empty() || lang.contains(['/', '\\']) || lang.contains(':') { return None; }
    let pair = |dir: &Path| {
        let (aff, dic) = (dir.join(format!("{lang}.aff")), dir.join(format!("{lang}.dic")));
        (aff.is_file() && dic.is_file()).then_some((aff, dic))
    };
    if let Some(files) = pair(own) { return Some(files); }
    #[cfg(target_os = "macos")]
    {
        if let Some(files) = std::env::home_dir().and_then(|home| pair(&home.join("Library/Spelling"))) { return Some(files); }
        for path in ["/Library/Spelling", "/opt/homebrew/share/hunspell", "/usr/local/share/hunspell"] {
            if let Some(files) = pair(Path::new(path)) { return Some(files); }
        }
        let code = lang.split(['_', '-']).next()?;
        let extensions = Path::new("/Applications/LibreOffice.app/Contents/Resources/extensions");
        if let Some(files) = pair(&extensions.join(format!("dict-{code}"))) { return Some(files); }
    }
    ["/usr/share/hunspell", "/usr/share/myspell", "/usr/share/myspell/dicts"].into_iter().find_map(|p| pair(Path::new(p)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_requires_a_pair_and_language_is_not_a_path() -> std::io::Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let aff = dir.join("test_TH.aff");
        let dic = dir.join("test_TH.dic");
        std::fs::write(&aff, "")?;
        assert_eq!(find_dictionary("test_TH", dir), None);
        std::fs::write(&dic, "")?;
        assert_eq!(find_dictionary("test_TH", dir), Some((aff, dic)));
        std::fs::create_dir(dir.join("sub"))?;
        assert_eq!(find_dictionary("../test_TH", &dir.join("sub")), None);
        assert_eq!(language(Some(" off ")), None);
        Ok(())
    }
}

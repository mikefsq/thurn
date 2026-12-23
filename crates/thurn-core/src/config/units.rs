use super::*;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Attachments {
    All,
    /// Keep attachments up to this many bytes (0 = none).
    UpTo(u64),
}

pub(super) fn parse_attachments(s: &str) -> Result<Attachments> {
    match s.trim().to_ascii_lowercase().as_str() {
        "all" => Ok(Attachments::All),
        "none" => Ok(Attachments::UpTo(0)),
        other => parse_size(other).map(Attachments::UpTo).with_context(|| "attachments: all, none, or a size like 1M"),
    }
}

pub(super) fn de_attachments<'de, D: Deserializer<'de>>(d: D) -> Result<Attachments, D::Error> {
    parse_attachments(&String::deserialize(d)?).map_err(serde::de::Error::custom)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Window {
    All,
    None,
    Days(u32),
}

impl Window {
    /// Earliest unix timestamp inside the window (None = no limit).
    pub fn since(self) -> Option<i64> {
        match self {
            Window::All => None,
            Window::None => Some(i64::MAX),
            Window::Days(d) => Some(jiff::Timestamp::now().as_second() - d as i64 * 86400),
        }
    }
}

pub fn parse_window(s: &str) -> Result<Window> {
    let s = s.trim().to_ascii_lowercase();
    match s.as_str() {
        "all" => return Ok(Window::All),
        "none" => return Ok(Window::None),
        _ => {}
    }
    let (n, unit) = number_unit(&s)?;
    let n = u32::try_from(n).context("sync window too large")?;
    let scale = match unit {
        "d" => 1,
        "w" => 7,
        "m" | "mo" => 30,
        "y" => 365,
        _ => bail!("bad window {s:?}: use all, none, or e.g. 30d, 12w, 6m, 2y"),
    };
    Ok(Window::Days(n.checked_mul(scale).context("sync window too large")?))
}

pub fn parse_size(s: &str) -> Result<u64> {
    let s = s.trim().to_ascii_uppercase();
    let s = s.trim_end_matches('B');
    let (n, unit) = number_unit(s)?;
    let mult = match unit { "K" => 1 << 10, "M" => 1 << 20, "G" => 1 << 30, "" => 1, _ => bail!("bad size {s:?}") };
    n.checked_mul(mult).filter(|&size| size <= i64::MAX as u64).context("size too large")
}

pub fn parse_duration(s: &str) -> Result<Duration> {
    let s = s.trim();
    let (n, unit) = number_unit(s)?;
    let scale = match unit {
        "s" | "" => 1,
        "m" => 60,
        "h" => 3600,
        _ => bail!("bad duration {s:?}: use e.g. 30s, 5m, 1h"),
    };
    let interval = Duration::from_secs(n.checked_mul(scale).context("duration too large")?);
    std::time::Instant::now().checked_add(interval).context("poll deadline out of range")?;
    Ok(interval)
}

#[test]
fn unit_parsers_reject_overflow() {
    assert!(parse_window("99999999y").is_err());
    assert!(parse_size("99999999999G").is_err());
    assert!(parse_size("9223372036854775808").is_err());
    assert_eq!(parse_size("9223372036854775807").unwrap(), i64::MAX as u64);
    assert!(parse_duration("18446744073709551615s").is_err());
    assert!(parse_duration("9999999999999999h").is_err());
}

pub(super) fn de_window<'de, D: Deserializer<'de>>(d: D) -> Result<Window, D::Error> {
    parse_window(&String::deserialize(d)?).map_err(serde::de::Error::custom)
}
pub(super) fn de_size<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    parse_size(&String::deserialize(d)?).map_err(serde::de::Error::custom)
}
pub(super) fn de_duration<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
    let interval = parse_duration(&String::deserialize(d)?).map_err(serde::de::Error::custom)?;
    if interval.is_zero() {
        return Err(serde::de::Error::custom("Polling intervals must be at least 1s. Remove this setting to use the default."));
    }
    Ok(interval)
}

#[test]
fn polling_intervals_must_be_positive() {
    for field in ["poll_interval", "graph_inbox_interval"] {
        let parse = |v| toml::from_str::<super::SyncPolicy>(&format!("{field} = '{v}'"));
        for zero in ["0", "0s", "0m", "0h"] {
            assert!(parse(zero).err().unwrap().to_string().contains("at least 1s"));
        }
        assert!(parse("1s").is_ok());
    }
}

pub(crate) fn number_unit(s: &str) -> Result<(u64, &str)> {
    let s = s.trim();
    let (n, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    Ok((n.parse().with_context(|| format!("Invalid quantity {s:?}"))?, unit.trim_start()))
}

/// Setup accepts a single mailbox, without display names or address lists.
pub fn valid_mailbox(address: &str) -> bool {
    address.parse::<lettre::Address>().is_ok()
}

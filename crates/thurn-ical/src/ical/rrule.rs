//! Ordered RRULE fields for lossless edits. Calendar expansion is separate.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct RRule(Vec<(String, String)>);

impl RRule {
    pub fn parse(value: &str) -> Option<Self> {
        if value.contains(['\r', '\n']) { return None; }
        let mut rule = Self::default();
        for field in value.split(';') {
            let (key, value) = field.split_once('=')?;
            if key.is_empty() || value.is_empty() || rule.get(key).is_some() { return None; }
            rule.0.push((key.to_owned(), value.to_owned()));
        }
        if rule.get("COUNT").is_some() && rule.count().is_none() ||
            rule.get("INTERVAL").is_some() && rule.interval().is_none() { return None; }
        Some(rule)
    }
    pub fn fields(&self) -> impl Iterator<Item=(&str, &str)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }
    pub fn get(&self, key: &str) -> Option<&str> {
        self.fields().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v)
    }
    pub fn count(&self) -> Option<u32> { self.get("COUNT")?.parse().ok().filter(|&n| n > 0) }
    pub fn interval(&self) -> Option<u16> { self.get("INTERVAL")?.parse().ok().filter(|&n| n > 0) }
    pub fn remove(&mut self, key: &str) { self.0.retain(|(k, _)| !k.eq_ignore_ascii_case(key)); }
    pub fn set(&mut self, key: &str, value: impl ToString) {
        match self.0.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case(key)) {
            Some((_, v)) => *v = value.to_string(),
            None => self.0.push((key.to_owned(), value.to_string())),
        }
    }
}

impl std::fmt::Display for RRule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (i, (key, value)) in self.fields().enumerate() {
            if i > 0 { f.write_str(";")?; }
            write!(f, "{key}={value}")?;
        }
        Ok(())
    }
}

#[test]
fn ordered_edits() {
    for bad in ["=A", "COUNT=0", "COUNT=-1", "COUNT=2;COUNT=3", "FREQ=DAILY;freq=WEEKLY", "INTERVAL=65536", "COUNT=1\n"] {
        assert!(RRule::parse(bad).is_none());
    }
    let mut r = RRule::parse("FREQ=DAILY;COUNT=7;X-Test=mIx;INTERVAL=2").unwrap();
    r.remove("interval");
    r.set("count", 5);
    assert_eq!(r.to_string(), "FREQ=DAILY;COUNT=5;X-Test=mIx");
}

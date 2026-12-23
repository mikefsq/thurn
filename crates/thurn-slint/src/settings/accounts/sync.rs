//! How much mail stays offline and how often Thurn checks.
use super::{Account, AccountSettings, Edits, Form, Kind, Value};
use thurn_app::{config::Attachments, settings::{Amount, Units}};

pub struct Quantity {
    key: &'static str,
    label: &'static str,
    initial: Amount,
    units: Units,
    /// All and None are choices.
    modes: bool,
}

pub fn load(form: &mut Form, account: &Account, values: &AccountSettings, folders: &[String]) -> Vec<Quantity> {
    let policy = &account.sync;
    let attachments = match policy.attachments {
        Attachments::All => Amount::All,
        Attachments::UpTo(0) => Amount::None,
        Attachments::UpTo(n) => Amount::Limit(n),
    };
    let graph = account.receives_graph();
    let mut all = vec![
        Quantity { key: "headers", label: "Show in message list", initial: policy.headers.into(), units: Units::Age, modes: true },
        Quantity { key: "bodies", label: "Download message bodies", initial: policy.bodies.into(), units: Units::Age, modes: true },
        Quantity { key: "attachments", label: "Download attachments", initial: attachments, units: Units::Size, modes: true },
        Quantity { key: "max_body_size", label: "Maximum message size for offline download", initial: Amount::Limit(policy.max_body_size), units: Units::Size, modes: false },
    ];
    if graph {
        all.push(Quantity { key: "graph_inbox_interval", label: "Check Inbox every", initial: Amount::Limit(policy.graph_inbox_interval.as_secs()), units: Units::Interval, modes: false });
    }
    all.push(Quantity {
        key: "poll_interval", label: if graph { "Check other folders every" } else { "Check for new mail every" },
        initial: Amount::Limit(policy.poll_interval.as_secs()), units: Units::Interval, modes: false,
    });
    for q in &all { q.load(form); }
    let watch = account.imap.is_some() && !graph;
    for (key, chosen) in watch.then_some(("sync.watch", &policy.watch)).into_iter().chain([("sync.exclude", &policy.exclude)]) {
        let mut names = [folders, chosen].concat();
        names.sort();
        names.dedup();
        form.field(values, key, Kind::Picks).picks(names.into_iter().map(|n| (n.clone(), n)).collect(), chosen);
        name_picks(form, key);
    }
    form.field(values, "sync.local_delete", Kind::Choice(&["trash", "expunge", "ignore"]));
    all
}

fn name_picks(form: &mut Form, key: &str) {
    let text = match form.chosen(key) { [] => "None".into(), [one] => one.clone(), all => format!("{} folders", all.len()) };
    form.set_hint(key, &text);
}

pub fn edited(all: &[Quantity], form: &mut Form, key: &str) {
    if matches!(key, "sync.watch" | "sync.exclude") { return name_picks(form, key); }
    for q in all { q.name_units(form); }
}

impl Quantity {
    fn key(&self, part: &str) -> String { format!("sync.{}{part}", self.key) }

    fn load(&self, form: &mut Form) {
        let n = match (self.initial, self.units) {
            (Amount::Limit(n), _) => n,
            (_, Units::Age) => 30,
            (_, Units::Size) => 1 << 20,
            (_, Units::Interval) => 300,
        };
        let choices = self.units.choices();
        let unit = choices.iter().rposition(|(_, scale)| n > 0 && n % scale == 0).unwrap_or(0);
        if self.modes { form.extra(&self.key("")).at(match self.initial { Amount::All => 0, Amount::None => 1, Amount::Limit(_) => 2 }); }
        form.extra(&self.key(".n")).starts_as((n / choices[unit].1).to_string());
        form.extra(&self.key(".unit")).at(unit as i32);
        self.name_units(form);
    }

    /// "1 week", but "2 weeks".
    fn names(&self, form: &Form) -> Vec<&'static str> {
        let one = form.text(&self.key(".n")).trim() == "1";
        self.units.choices().iter().map(|(label, _)| if one { label.trim_end_matches('s') } else { *label }).collect()
    }

    fn name_units(&self, form: &mut Form) { form.set_labels(&self.key(".unit"), &self.names(form)); }

    fn amount(&self, form: &Form) -> anyhow::Result<Amount> {
        if self.modes {
            match form.index(&self.key("")) { 0 => return Ok(Amount::All), 1 => return Ok(Amount::None), _ => {} }
        }
        let scale = self.units.choices().get(form.index(&self.key(".unit")) as usize)
            .ok_or_else(|| anyhow::anyhow!("Choose a unit for {}.", self.label))?.1;
        let n = form.text(&self.key(".n")).trim().parse::<u64>().ok().and_then(|n| n.checked_mul(scale))
            .ok_or_else(|| anyhow::anyhow!("{} requires a whole number in range.", self.label))?;
        anyhow::ensure!(!matches!(self.units, Units::Age) || n <= u32::MAX.into(), "{} exceeds the supported date range.", self.label);
        anyhow::ensure!(!matches!(self.units, Units::Interval) || n != 0 || self.initial == Amount::Limit(0),
            "Choose a mail check interval of at least one second.");
        Ok(Amount::Limit(n))
    }
}

/// Folder lists and the local delete choice are plain fields, so the form writes those.
pub fn edits(all: &[Quantity], form: &Form) -> anyhow::Result<Edits> {
    let mut edits = vec![];
    for q in all {
        let value = q.amount(form)?;
        if value != q.initial { edits.push((vec!["sync".into(), q.key.into()], Value::Str(q.units.encode(value)))); }
    }
    Ok(edits)
}

pub fn summary(all: &[Quantity], form: &Form) -> String { describe(all, form).unwrap_or_else(|e| e.to_string()) }

fn describe(all: &[Quantity], form: &Form) -> anyhow::Result<String> {
    let mut parts: Vec<String> = vec![];
    for q in all.iter().filter(|q| !matches!(q.units, Units::Interval)) {
        let amount = q.amount(form)?;
        let limit = format!("{} {}", form.text(&q.key(".n")).trim(), q.names(form)[form.index(&q.key(".unit")) as usize]);
        parts.push(match (q.key, amount) {
            ("headers", Amount::All) => "List all messages.".into(),
            ("headers", Amount::None) => return Ok("No new message headers will be downloaded.".into()),
            ("headers", _) => format!("List messages from the last {limit}."),
            ("bodies", Amount::None) => {
                parts.push("Download messages when you open them.".into());
                break;
            }
            ("bodies", Amount::All) => "Keep all listed messages offline.".into(),
            ("bodies", _) => format!("Keep the last {limit} offline."),
            ("attachments", Amount::All) => "Include all attachments.".into(),
            ("attachments", Amount::None | Amount::Limit(0)) => "Download attachments on demand.".into(),
            ("attachments", _) => format!("Include attachments up to {limit} each."),
            _ => format!("Messages over {limit} download when opened."),
        });
    }
    Ok(parts.join(" "))
}

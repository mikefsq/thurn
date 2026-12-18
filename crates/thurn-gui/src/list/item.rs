use super::*;

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub row: Row,
    /// Thread size on the summary row. Individual messages have a count of one.
    pub count: usize,
    /// Reply depth inside the thread (0 for the first line).
    pub depth: u16,
    /// Thread summaries use their newest member's date. Reply rows retain their own date.
    pub date: i64,
    /// Anything unread in the thread (bold when folded).
    pub thread_unread: bool,
    pub open: bool,
}

impl Item {
    pub(super) fn new(row: Row, depth: u16) -> Self {
        Item { date: row.date, count: 1, depth, thread_unread: false, open: false, row }
    }

    pub(super) fn apply_header(&mut self, row: &Row, summary: Option<(i64, bool)>) -> bool {
        let header_changed = self.row.id == row.id && self.row != *row;
        if header_changed { self.row = row.clone(); }
        if let Some((root, unread)) = summary
            && self.depth == 0 && root == self.row.id && unread != self.thread_unread
        {
            self.thread_unread = unread;
            return true;
        }
        header_changed
    }

}

/// "Ann Example <ann@x.example>, bob@y.example" → "Ann Example, bob@y.example"
pub(super) fn names_only(list: &str) -> String {
    list.split(',')
        .map(|a| {
            let a = a.trim();
            match a.split_once('<') {
                Some((n, _)) if !n.trim().is_empty() => n.trim().trim_matches('"').to_string(),
                Some((_, addr)) => addr.trim_end_matches('>').to_string(),
                None => a.to_string(),
            }
        })
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

/// 1234 → "1.2 KB"
pub(super) fn human_size(n: i64) -> String {
    match n {
        n if n < 1024 => format!("{n} B"),
        n if n < 1024 * 1024 => format!("{:.0} KB", n as f64 / 1024.0),
        n => format!("{:.1} MB", n as f64 / 1048576.0),
    }
}

pub(super) fn sort_key(key: &str) -> Option<SortKey> {
    Some(match key {
        "flag" => SortKey::Flag,
        "priority" => SortKey::Priority,
        "attach" => SortKey::Attach,
        "subject" => SortKey::Subject,
        "status" => SortKey::Status,
        "from" => SortKey::From,
        "to" => SortKey::To,
        "date" => SortKey::Date,
        "size" => SortKey::Size,
        "tags" => SortKey::Tags,
        "account" => SortKey::Account,
        "mailbox" => SortKey::Mailbox,
        _ => return None,
    })
}

pub(super) fn compare(key: SortKey, a: &Item, b: &Item, names: &HashMap<i64, (String, String)>) -> std::cmp::Ordering {
    match key {
        SortKey::Flag => (a.row.flags & store::FLAGGED).cmp(&(b.row.flags & store::FLAGGED)),
        SortKey::Priority => a.row.priority.cmp(&b.row.priority),
        SortKey::Attach => a.row.attachment.cmp(&b.row.attachment),
        SortKey::Subject => thurn_core::threads::base_subject(&a.row.subject).cmp(&thurn_core::threads::base_subject(&b.row.subject)),
        SortKey::Status => (a.row.flags & store::SEEN).cmp(&(b.row.flags & store::SEEN)),
        SortKey::From => a.row.sender.to_lowercase().cmp(&b.row.sender.to_lowercase()),
        SortKey::Date => a.date.cmp(&b.date).then(a.row.id.cmp(&b.row.id)),
        SortKey::To => a.row.recipients.to_lowercase().cmp(&b.row.recipients.to_lowercase()),
        SortKey::Size => a.row.size.cmp(&b.row.size),
        SortKey::Tags => a.row.keywords.cmp(&b.row.keywords),
        SortKey::Account => names.get(&a.row.folder_id).map(|x| x.0.split('/').next()).cmp(&names.get(&b.row.folder_id).map(|x| x.0.split('/').next())),
        SortKey::Mailbox => names.get(&a.row.folder_id).map(|x| &x.0).cmp(&names.get(&b.row.folder_id).map(|x| &x.0)),
    }
    .then(b.date.cmp(&a.date))  // Break sort ties by newest message first.
}

/// Summarize the thread by its newest member, total size and whether any member is unread.
pub(super) fn summarize(root: &mut Item, kids: &[Item]) {
    root.count = kids.len();
    root.date = kids.iter().map(|k| k.row.date).chain([root.row.date]).max().unwrap_or(root.row.date);
    root.thread_unread = kids.iter().any(|k| k.row.flags & store::SEEN == 0);
}

pub(super) fn item_of(obj: &glib::Object) -> Option<Rc<Item>> {
    obj.downcast_ref::<RowObject>()?.item()
}

/// Conversation summaries use just the time for today's messages.
pub fn short_date(ts: i64) -> String {
    format_short_date(ts, true)
}

pub(super) fn column_date(ts: i64) -> String {
    format_short_date(ts, false)
}

pub(super) fn format_short_date(ts: i64, time_only_today: bool) -> String {
    let Ok(t) = jiff::Timestamp::from_second(ts) else { return String::new() };
    let zone = jiff::tz::TimeZone::system();
    let t = zone.to_datetime(t);
    let today = zone.to_datetime(jiff::Timestamp::now()).date();
    let format = if time_only_today && t.date() == today { "%H:%M" } else if t.year() == today.year() { "%b %d  %H:%M" } else { "%Y-%m-%d" };
    t.strftime(format).to_string()
}

pub(super) fn sorter(key: impl Fn(&Item, &Item) -> std::cmp::Ordering + 'static) -> gtk::CustomSorter {
    gtk::CustomSorter::new(move |a, b| match (item_of(a), item_of(b)) {
        (Some(a), Some(b)) => key(&a, &b).into(),
        _ => gtk::Ordering::Equal,
    })
}

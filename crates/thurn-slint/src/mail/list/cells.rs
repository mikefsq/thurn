//! Text, colours and marks of one row.
use super::area::{MessageRow, SenderTone, SentMark};
use slint::{Color, ModelRc, SharedString, VecModel};
use std::collections::HashSet;
use thurn_app::mailbox::{list::{Item, Mailboxes, human_size, names_only, short_date}, marks};
use thurn_mail::compose::{Priority, SentAction::{self, Forward, Reply}};
use thurn_store::store::{self, Row};

/// What rows show besides their own header.
#[derive(Default)]
pub struct Look {
    pub names: Mailboxes,
    /// Folders whose rows show recipients.
    pub sent: HashSet<i64>,
    /// Keyword, colour and name.
    pub tags: Vec<(String, Color, String)>,
}

pub fn color(hex: &str) -> Color { crate::mail::folders::hex(hex) }

pub fn full_date(date: i64) -> String { thurn_base::format_local(date, "%a %Y-%m-%d %H:%M") }

fn text(value: &str) -> SharedString { (&*thurn_base::visible_text(value)).into() }

/// Flags have no date. Prefer a dated copy, then reply when both flags are set.
fn sent_action(row: &Row) -> Option<SentAction> {
    row.latest_sent_action.or_else(|| {
        if row.sent_actions & Reply as u8 != 0 || row.flags & store::ANSWERED != 0 { return Some(Reply); }
        (row.sent_actions & Forward as u8 != 0 || row.flags & store::FORWARDED != 0
            || row.keywords.split_whitespace().any(|k| k.eq_ignore_ascii_case("$forwarded"))).then_some(Forward)
    })
}

impl Look {
    pub fn cell(&self, i: &Item, excerpt: SharedString) -> MessageRow {
        let r = &i.row;
        let flagged = r.flags & store::FLAGGED != 0;
        let (sent, sent_tip) = match (sent_action(r), r.sent_actions != 0) {
            (None, _) => (SentMark::None, ""),
            (Some(Reply), true) => (SentMark::Reply, "Replied · Show replies and forwards"),
            (Some(Forward), true) => (SentMark::Forward, "Forwarded · Show replies and forwards"),
            (Some(Reply), false) => (SentMark::Reply, "Replied · Sent copy unavailable"),
            (Some(Forward), false) => (SentMark::Forward, "Forwarded · Sent copy unavailable"),
        };
        let tags: Vec<_> = self.tags.iter().filter(|(key, ..)| r.keywords.split_whitespace().any(|k| k == key)).collect();
        let mailbox = self.names.get(&r.folder_id);
        let sender = if self.sent.contains(&r.folder_id) { text(&format!("→ {}", names_only(&r.recipients))) }
            else if r.check >= 2 { text(&format!("⚠ {}", r.sender)) }
            else if r.new_sender { text(&format!("✱ {}", r.sender)) }
            else { text(&r.sender) };
        MessageRow {
            loaded: true,
            selected: false,
            current: false,
            depth: i.depth.into(),
            count: i.count as i32,
            open: i.open,
            unread: r.flags & store::SEEN == 0 || i.count > 1 && i.thread_unread,
            flagged,
            flag_color: color(marks::color_hex(r.flag_color)),
            flag_tip: if flagged { format!("Remove {} flag", r.flag_color.name().to_lowercase()).into() } else { "Flag message".into() },
            sent,
            sent_tip: sent_tip.into(),
            subject: text(&r.display_subject()),
            tag_colors: ModelRc::new(VecModel::from_iter(tags.iter().map(|(_, color, _)| *color))),
            tags: text(&tags.iter().map(|(.., name)| name.as_str()).collect::<Vec<_>>().join(", ")),
            sender,
            tone: match (r.check, r.new_sender) {
                (3, _) => SenderTone::Bad,
                (2, _) => SenderTone::Warn,
                (_, true) => SenderTone::New,
                _ => SenderTone::Plain,
            },
            vip: r.vip,
            recipients: text(&names_only(&r.recipients)),
            date: short_date(i.date).into(),
            full_date: full_date(i.date).into(),
            size: human_size(r.size).into(),
            account: mailbox.map_or_else(Default::default, |m| text(&m.account)),
            account_color: mailbox.map_or_else(Default::default, |m| color(&m.color)),
            mailbox: mailbox.map_or_else(Default::default, |m| text(&m.name)),
            attachment: r.attachment,
            priority: match r.priority { Priority::High => 1, Priority::Low => -1, Priority::Normal => 0 },
            excerpt,
        }
    }
}

#[test]
fn status_uses_thread_unread_and_prefers_dated_actions() {
    let mut item = Item::new(super::tests::row(7), 0);
    let look = Look::default();
    let cell = |i: &Item| look.cell(i, Default::default());
    assert!(cell(&item).unread && cell(&item).sent == SentMark::None);
    item.row.flags = store::SEEN;
    assert!(!cell(&item).unread);
    (item.count, item.thread_unread) = (3, true);
    item.row.keywords = "$Forwarded".into();
    assert!(cell(&item).unread && cell(&item).sent == SentMark::Forward);
    assert!(cell(&item).sent_tip.contains("unavailable"));
    item.row.flags |= store::ANSWERED;
    assert_eq!(cell(&item).sent, SentMark::Reply);
    item.row.sent_actions = Reply as u8 | Forward as u8;
    item.row.latest_sent_action = Some(Forward);
    assert!(cell(&item).sent == SentMark::Forward && cell(&item).sent_tip.contains("replies and forwards"));
    (item.row.check, item.row.new_sender) = (2, true);
    assert!(cell(&item).tone == SenderTone::Warn && cell(&item).sender.starts_with("⚠ "));
}

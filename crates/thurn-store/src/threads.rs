//! Group replies by References and In-Reply-To headers. Matching subjects alone do not
//! establish a thread.

use crate::store::Row;
use std::collections::HashMap;

#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    /// Index into the original input rows.
    pub row: usize,
    /// Reply depth relative to the thread root.
    pub depth: u16,
    /// Total thread size, repeated on each row for display.
    pub count: usize,
    /// Thread indices are valid only within one build.
    pub thread: usize,
}

/// Subject without reply/forward prefixes, lowercased.
pub fn base_subject(s: &str) -> String {
    subject_without_prefix(s).to_lowercase()
}

/// Keep the original spelling for editable titles.
pub fn subject_without_prefix(s: &str) -> &str {
    let mut s = s.trim();
    loop {
        let lower = s.to_ascii_lowercase();
        let Some(p) = ["re:", "aw:", "sv:", "antw:", "fwd:", "fw:", "wg:", "tr:"].iter().find(|p| lower.starts_with(*p)) else {
            break;
        };
        s = s[p.len()..].trim_start();
    }
    s
}

fn find(parent: &mut [usize], mut i: usize) -> usize {
    while parent[i] != i {
        parent[i] = parent[parent[i]];
        i = parent[i];
    }
    i
}

fn union(parent: &mut [usize], a: usize, b: usize) {
    let (ra, rb) = (find(parent, a), find(parent, b));
    if ra != rb {
        parent[rb] = ra;
    }
}

/// Order threads by the first input row in each thread. Within a thread, indent replies under
/// their parents and show older replies first.
pub fn build(rows: &[Row]) -> Vec<Line> {
    group(rows.len(), |i| (rows[i].message_id.as_deref(), &rows[i].refs), |i| (rows[i].date, rows[i].id))
}

/// Paged lists can group messages without loading full headers.
pub(crate) fn group<'a>(n: usize, links: impl Fn(usize) -> (Option<&'a str>, &'a str), order: impl Fn(usize) -> (i64, i64)) -> Vec<Line> {
    let mut parent: Vec<usize> = (0..n).collect();
    let mut by_id: HashMap<&str, usize> = HashMap::new();
    for i in 0..n {
        if let Some(m) = links(i).0 {
            by_id.entry(m).or_insert(i);
        }
    }
    // Sibling replies can share a thread even when their common parent is missing locally.
    let mut seen_ref: HashMap<&str, usize> = HashMap::new();
    for i in 0..n {
        for rf in links(i).1.split_whitespace() {
            match by_id.get(rf) {
                Some(&j) => union(&mut parent, i, j),
                None => {
                    let j = *seen_ref.entry(rf).or_insert(i);
                    union(&mut parent, i, j);
                }
            }
        }
    }
    // Order each thread by its earliest position in the caller’s sorted input.
    let mut thread_of_root = vec![usize::MAX; n];
    let mut threads: Vec<Vec<usize>> = Vec::new();
    for i in 0..n {
        let root = find(&mut parent, i);
        if thread_of_root[root] == usize::MAX {
            thread_of_root[root] = threads.len();
            threads.push(Vec::with_capacity(1));
        }
        threads[thread_of_root[root]].push(i);
    }

    let mut out = Vec::with_capacity(n);
    for (t, members) in threads.into_iter().enumerate() {
        if members.len() == 1 {
            out.push(Line { row: members[0], depth: 0, count: 1, thread: t });
            continue;
        }
        // The last available References entry is the nearest known ancestor.
        let in_thread: HashMap<&str, usize> = members
            .iter()
            .filter_map(|&i| links(i).0.map(|m| (m, i)))
            .collect();
        let mut children: HashMap<Option<usize>, Vec<usize>> = HashMap::new();
        for &i in &members {
            let p = links(i).1.split_whitespace().rev().find_map(|rf| in_thread.get(rf).copied()).filter(|&p| p != i);
            children.entry(p).or_default().push(i);
        }
        for list in children.values_mut() {
            list.sort_by_key(|&i| order(i));
        }
        let count = members.len();
        let mut stack: Vec<(usize, u16)> = children.get(&None).into_iter().flatten().rev().map(|&i| (i, 0)).collect();
        let mut placed = 0;
        while let Some((i, depth)) = stack.pop() {
            out.push(Line { row: i, depth, count, thread: t });
            placed += 1;
            if let Some(kids) = children.get(&Some(i)) {
                stack.extend(kids.iter().rev().map(|&k| (k, depth + 1)));
            }
        }
        // Emit cyclic references as flat rows so malformed mail remains visible.
        if placed < count {
            let done: std::collections::HashSet<usize> = out.iter().rev().take(placed).map(|l| l.row).collect();
            let mut rest: Vec<usize> = members.iter().copied().filter(|i| !done.contains(i)).collect();
            rest.sort_by_key(|&i| order(i).0);
            out.extend(rest.into_iter().map(|row| Line { row, depth: 0, count, thread: t }));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: i64, date: i64, sender: &str, subject: &str, msgid: &str, refs: &str) -> Row {
        Row {
            keywords: String::new(),
            recipients: String::new(),
            size: 0,
            id,
            folder_id: 1,
            date,
            sender: sender.into(),
            subject: subject.into(),
            flags: 0,
            draft_schedule: None,
            sent_actions: 0,
            latest_sent_action: None,
            has_body: true,
            check: 0,
            vip: false,
            new_sender: false,
            attachment: false,
            flag_color: Default::default(),
            priority: Default::default(),
            message_id: Some(msgid.into()),
            refs: refs.into(),
        }
    }

    #[test]
    fn threads_by_references_then_subject() {
        let mut rows = vec![
            row(1, 100, "Bob", "Budget", "a", ""),
            row(2, 300, "Me", "Re: Budget", "b", "a"),
            row(3, 200, "Carol", "Lunch?", "c", ""),
            row(4, 400, "Dan", "Re: Budget", "d", "a b"),
            row(5, 150, "cron", "backup OK", "e", ""),
            row(6, 250, "cron", "backup OK", "f", ""),
            row(7, 500, "Eve", "Re: Old thing", "g", "missing-root"),
            row(8, 450, "Fay", "Re: Old thing", "h", "missing-root"),
        ];
        rows.sort_by_key(|r| std::cmp::Reverse(r.date));
        let lines = build(&rows);
        let order: Vec<(i64, u16)> = lines.iter().map(|l| (rows[l.row].id, l.depth)).collect();
        assert_eq!(
            order,
            vec![
                (8, 0), (7, 0),  // Group siblings even when their parent is missing.
                (1, 0), (2, 1), (4, 2),
                (6, 0), (3, 0), (5, 0),  // Messages without references remain independent.
            ]
        );
        assert_eq!(lines.iter().find(|l| rows[l.row].id == 1).unwrap().count, 3);
        assert_eq!(lines.iter().find(|l| rows[l.row].id == 5).unwrap().count, 1);
        // Sorting by sender moves whole threads while preserving reply order.
        rows.sort_by_key(|r| r.sender.clone());
        let lines = build(&rows);
        let firsts: Vec<i64> = lines.iter().filter(|l| l.depth == 0).map(|l| rows[l.row].id).collect();
        assert_eq!(firsts[..2], [1, 3]);
    }

    #[test]
    fn same_subject_alone_is_not_a_thread() {
        let day = 86_400;
        let mut rows = vec![
            row(1, 1000 * day, "Google", "Security alert", "a", ""),
            row(2, 1001 * day, "Google", "Security alert", "b", ""),
            row(3, 3000 * day, "Google", "Security alert", "c", ""),
            row(4, 3020 * day, "Google", "Security alert", "d", ""),
        ];
        rows.sort_by_key(|r| std::cmp::Reverse(r.date));
        let lines = build(&rows);
        let count = |id| lines.iter().find(|l| rows[l.row].id == id).unwrap().count;
        assert_eq!((count(1), count(2), count(3), count(4)), (1, 1, 1, 1));
    }

    #[test]
    fn cycles_dont_lose_messages() {
        let rows = vec![row(1, 1, "a", "x", "a", "b"), row(2, 2, "b", "x", "b", "a")];
        assert_eq!(build(&rows).len(), 2);
    }

    #[test]
    fn subjects() {
        assert_eq!(base_subject("Re: AW: Fwd: Hello World"), "hello world");
    }
}

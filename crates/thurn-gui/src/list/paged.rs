//! Selection over the paged model, in GTK positions.
use thurn_app::mailbox::list::{Open, Paged};

pub(super) trait PagedSelection {
    fn selection_count(&self, set: &gtk::Bitset) -> usize;
    fn select_conversations(&mut self, selected: &gtk::Bitset) -> anyhow::Result<gtk::Bitset>;
}

impl PagedSelection for Paged {
    // Expanded summaries also appear among their own children. Count them
    // once, without paging headers into memory on Select All.
    fn selection_count(&self, set: &gtk::Bitset) -> usize {
        let rows = set.size() as usize;
        if rows == self.len() { return rows - self.opened.len(); }
        let duplicates = self.opened.iter().filter(|o| {
            let line = o.line as u32;
            if !set.contains(line) { return false; }
            match set.size_in_range(line + 1, line + o.count as u32) as usize {
                0 => false,
                n if n == o.count => true,
                _ => self.index.summary_offset(o.id).ok().flatten()
                    .is_some_and(|i| set.contains(line + 1 + i as u32)),
            }
        }).count();
        rows - duplicates
    }

    fn select_conversations(&mut self, selected: &gtk::Bitset) -> anyhow::Result<gtk::Bitset> {
        let groups = self.index.groups()?;
        let result = selected.copy();
        let mut opened = Vec::new();
        let mut added = 0;
        for (root, id, count) in groups {
            let line = self.root_line(root) as u32;
            let open = self.opened.binary_search_by_key(&root, |o| o.root).is_ok();
            let include = selected.contains(line) ||
                (open && selected.size_in_range(line + 1, line + count as u32) != 0);
            if include || open {
                let start = line + added;
                if !open {
                    result.splice(start + 1, 0, count as u32);
                    added += count as u32;
                }
                if include { result.add_range(start, count as u32 + 1); }
                opened.push(Open { root, line: 0, id, count });
            }
        }
        self.opened = opened;
        self.reindex();
        Ok(result)
    }
}

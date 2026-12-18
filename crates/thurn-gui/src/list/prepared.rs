use super::*;

#[derive(Default)]
pub(crate) struct PreparedRows {
    pub(super) page: Option<Paged>,
    pub(super) roots: Vec<Item>,
    pub(super) kids: HashMap<i64, Vec<Item>>,
}

impl PreparedRows {
    pub(crate) fn paged(index: Browse, paths: thurn_core::Paths, known: &[Row]) -> anyhow::Result<Self> {
        let mut page = Paged::new(index);
        page.prepare(paths, known)?;
        Ok(Self { page: Some(page), ..Default::default() })
    }

    pub(crate) fn discard(self) {
        if self.page.is_some() || self.roots.len() > 128 {
            std::thread::spawn(move || drop(self));
        }
    }
    pub(crate) fn build(rows: Vec<Row>, threaded: bool, sort: Option<(SortKey, bool)>, names: &HashMap<i64, (String, String)>) -> Self {
        let mut kids: HashMap<i64, Vec<Item>> = HashMap::new();
        let mut roots = Vec::with_capacity(rows.len());
        if threaded {
            // Input is newest first, so the first member sets each thread's position.
            let lines = thurn_core::threads::build(&rows);
            let mut rows: Vec<Option<Row>> = rows.into_iter().map(Some).collect();
            let mut i = 0;
            while i < lines.len() {
                let start = i;
                while i < lines.len() && lines[i].thread == lines[start].thread {
                    i += 1;
                }
                let group = &lines[start..i];
                if group.len() == 1 {
                    if let Some(only) = rows[group[0].row].take() {
                        roots.push(Item::new(only, 0));
                    }
                    continue;
                }
                // Expanded threads repeat the summary message in chronological conversation order.
                let list: Vec<Item> = group.iter().filter_map(|l| Some(Item::new(rows[l.row].take()?, l.depth + 1))).collect();
                let Some(newest) = list.iter().max_by_key(|k| (k.row.date, k.row.id)).map(|k| k.row.clone()) else { continue };
                let mut root = Item::new(newest, 0);
                summarize(&mut root, &list);
                kids.insert(root.row.id, list);
                roots.push(root);
            }
        } else {
            roots = rows.into_iter().map(|r| Item::new(r, 0)).collect();
        }
        if let Some((key, asc)) = sort
            && (key != SortKey::Date || asc)
        {
            roots.sort_by(|a, b| {
                let o = compare(key, a, b, names);
                if asc { o } else { o.reverse() }
            });
        }
        Self { roots, kids, page: None }
    }
}

//! Sorted list positions, kept as ranges so Select All stays small.
use std::ops::Range;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Spans(Vec<Range<usize>>);

impl Spans {
    pub fn is_empty(&self) -> bool { self.0.is_empty() }
    pub fn len(&self) -> usize { self.0.iter().map(Range::len).sum() }
    pub fn ranges(&self) -> &[Range<usize>] { &self.0 }
    pub fn first(&self) -> Option<usize> { self.0.first().map(|r| r.start) }
    pub fn iter(&self) -> impl Iterator<Item = usize> + '_ { self.0.iter().cloned().flatten() }
    pub fn contains(&self, pos: usize) -> bool {
        self.0.get(self.0.partition_point(|r| r.end <= pos)).is_some_and(|r| r.contains(&pos))
    }

    pub fn count_in(&self, range: Range<usize>) -> usize {
        let from = self.0.partition_point(|r| r.end <= range.start);
        self.0[from..].iter().take_while(|r| r.start < range.end)
            .map(|r| r.end.min(range.end) - r.start.max(range.start)).sum()
    }

    pub fn add(&mut self, range: Range<usize>) {
        if range.is_empty() { return; }
        let from = self.0.partition_point(|r| r.end < range.start);
        let to = self.0.partition_point(|r| r.start <= range.end);
        let merged = if from < to {
            range.start.min(self.0[from].start)..range.end.max(self.0[to - 1].end)
        } else { range };
        self.0.splice(from..to, [merged]);
    }

    pub fn remove(&mut self, range: Range<usize>) {
        if range.is_empty() { return; }
        let from = self.0.partition_point(|r| r.end <= range.start);
        let to = self.0.partition_point(|r| r.start < range.end);
        if from >= to { return; }
        let rest = [self.0[from].start..range.start, range.end..self.0[to - 1].end];
        self.0.splice(from..to, rest.into_iter().filter(|r| r.start < r.end));
    }

    /// Follow rows after `removed` rows at `start` became `added` new ones. New rows are not included.
    pub fn splice(&mut self, start: usize, removed: usize, added: usize) {
        self.remove(start..start + removed);
        let shift = |pos: usize| pos - removed + added;
        let old = std::mem::take(&mut self.0);
        for r in old {
            if r.end <= start { self.0.push(r); }
            else if r.start >= start { self.0.push(shift(r.start)..shift(r.end)); }
            else { self.0.extend([r.start..start, start + added..shift(r.end)]); }
        }
        // Ranges on both sides of removed rows can touch now.
        self.0.dedup_by(|next, last| last.end == next.start && { last.end = next.end; true });
    }
}

#[test]
fn spans_match_a_plain_set() {
    use std::collections::BTreeSet;
    let mut seed = 7u64;
    let mut next = |n: usize| { seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407); (seed >> 33) as usize % n };
    let (mut spans, mut set) = (Spans::default(), BTreeSet::new());
    for _ in 0..4000 {
        let (start, len, added) = (next(60), next(9), next(6));
        match next(3) {
            0 => { spans.add(start..start + len); set.extend(start..start + len); }
            1 => { spans.remove(start..start + len); set.retain(|p| !(start..start + len).contains(p)); }
            _ => {
                spans.splice(start, len, added);
                set = set.into_iter().filter(|p| !(start..start + len).contains(p)).map(|p| if p < start { p } else { p - len + added }).collect();
            }
        }
        assert!(spans.iter().eq(set.iter().copied()), "{spans:?} {set:?}");
        assert_eq!(spans.len(), set.len());
        assert_eq!(spans.contains(start), set.contains(&start));
        assert_eq!(spans.count_in(start..start + len), set.range(start..start + len).count());
        assert!(spans.0.windows(2).all(|w| w[0].end < w[1].start));
    }
}

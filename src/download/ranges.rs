//! Sets of byte ranges: which parts of a file are already on disk.

/// Disjoint byte ranges `[start, end)`, sorted, and merged when they touch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RangeSet(Vec<(u64, u64)>);

impl RangeSet {
    /// The set holding `[start, end)` alone.
    #[cfg(test)]
    pub fn from_range(start: u64, end: u64) -> Self {
        let mut set = Self::default();
        set.insert(start, end);
        set
    }

    /// Adds `[start, end)`.
    pub fn insert(&mut self, start: u64, end: u64) {
        if start >= end {
            return;
        }
        // The first range that overlaps or touches the new one, then all those it reaches.
        let first = self.0.partition_point(|&(_, stop)| stop < start);
        let (mut start, mut end) = (start, end);
        let mut last = first;
        while let Some(&(other_start, other_end)) = self.0.get(last) {
            if other_start > end {
                break;
            }
            start = start.min(other_start);
            end = end.max(other_end);
            last += 1;
        }
        self.0.splice(first..last, [(start, end)]);
    }

    /// Number of bytes covered.
    pub fn covered(&self) -> u64 {
        self.0.iter().map(|(start, end)| end - start).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The ranges, in order.
    pub fn iter(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.0.iter().copied()
    }

    /// The parts of `[0, size)` not covered, in order.
    pub fn gaps(&self, size: u64) -> Vec<(u64, u64)> {
        let mut gaps = Vec::new();
        let mut at = 0;
        for &(start, end) in &self.0 {
            if start >= size {
                break;
            }
            if start > at {
                gaps.push((at, start));
            }
            at = at.max(end);
        }
        if at < size {
            gaps.push((at, size));
        }
        gaps
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ranges(set: &RangeSet) -> Vec<(u64, u64)> {
        set.iter().collect()
    }

    #[test]
    fn insert_merges_touching_and_overlapping_ranges() {
        let mut set = RangeSet::default();
        set.insert(10, 20);
        set.insert(30, 40);
        assert_eq!(ranges(&set), [(10, 20), (30, 40)]);
        set.insert(20, 25);
        assert_eq!(ranges(&set), [(10, 25), (30, 40)], "touching");
        set.insert(24, 31);
        assert_eq!(ranges(&set), [(10, 40)], "bridging");
        set.insert(0, 5);
        set.insert(50, 60);
        set.insert(12, 18);
        set.insert(7, 7);
        assert_eq!(ranges(&set), [(0, 5), (10, 40), (50, 60)]);
        assert_eq!(set.covered(), 5 + 30 + 10);
    }

    #[test]
    fn gaps_are_the_missing_parts() {
        let mut set = RangeSet::default();
        assert_eq!(set.gaps(100), [(0, 100)]);
        set.insert(0, 10);
        set.insert(40, 60);
        assert_eq!(set.gaps(100), [(10, 40), (60, 100)]);
        set.insert(60, 100);
        assert_eq!(set.gaps(100), [(10, 40)]);
        set.insert(10, 40);
        assert!(set.gaps(100).is_empty());
    }
}

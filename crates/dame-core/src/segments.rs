//! Which bytes exist, and which connection fetches which of the missing ones.

/// Byte ranges that are safely on disk: sorted, merged, end-exclusive.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Ranges(Vec<(u64, u64)>);

impl Ranges {
    pub fn add(&mut self, start: u64, end: u64) {
        if start >= end {
            return;
        }
        let first = self.0.partition_point(|r| r.1 < start);
        let last = self.0.partition_point(|r| r.0 <= end);
        let merged = self.0[first..last]
            .iter()
            .fold((start, end), |m, r| (m.0.min(r.0), m.1.max(r.1)));
        self.0.splice(first..last, [merged]);
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn as_slice(&self) -> &[(u64, u64)] {
        &self.0
    }

    pub fn total(&self) -> u64 {
        self.0.iter().map(|r| r.1 - r.0).sum()
    }

    /// End of the last range: the least the file must contain.
    pub fn end(&self) -> u64 {
        self.0.last().map_or(0, |r| r.1)
    }

    /// Missing ranges. With an unknown length, the last one is open-ended.
    pub fn gaps(&self, len: Option<u64>) -> Vec<(u64, u64)> {
        let mut gaps = Vec::new();
        let mut pos = 0;
        for &(start, end) in &self.0 {
            if pos < start {
                gaps.push((pos, start));
            }
            pos = end;
        }
        let len = len.unwrap_or(u64::MAX);
        if pos < len {
            gaps.push((pos, len));
        }
        gaps
    }

    /// `0-100,250-300`
    pub fn to_text(&self) -> String {
        let parts: Vec<_> = self.0.iter().map(|r| format!("{}-{}", r.0, r.1)).collect();
        parts.join(",")
    }

    pub fn parse(text: &str) -> Option<Self> {
        let mut ranges = Ranges::default();
        for part in text.split(',').filter(|p| !p.is_empty()) {
            let (start, end) = part.split_once('-')?;
            let (start, end) = (start.parse().ok()?, end.parse().ok()?);
            // Also rejects overlaps and wrong order, which we never write.
            if start >= end || (!ranges.is_empty() && start <= ranges.end()) {
                return None;
            }
            ranges.0.push((start, end));
        }
        Some(ranges)
    }
}

#[derive(Debug, PartialEq)]
struct Piece {
    id: usize,
    pos: u64,
    end: u64,
    /// A connection is reading this piece.
    live: bool,
}

/// Divides the missing bytes between connections.
///
/// Every request reads to the end of the file, so a live connection can take over
/// the piece that follows its own. That makes a failed connection cheap.
#[derive(Debug)]
pub(crate) struct Plan {
    pieces: Vec<Piece>,
    next_id: usize,
}

/// Part of a received chunk that belongs to the piece.
pub(crate) struct Take {
    pub offset: u64,
    pub len: usize,
    pub finished: bool,
}

impl Plan {
    pub fn new(gaps: &[(u64, u64)]) -> Self {
        let pieces: Vec<_> = gaps
            .iter()
            .enumerate()
            .map(|(id, &(pos, end))| Piece {
                id,
                pos,
                end,
                live: false,
            })
            .collect();
        Plan {
            next_id: pieces.len(),
            pieces,
        }
    }

    pub fn is_finished(&self) -> bool {
        self.pieces.is_empty()
    }

    /// Next piece for a new connection: one nobody is reading, or else the second
    /// half of the largest one if both halves would be at least `min_split` long.
    pub fn assign(&mut self, min_split: Option<u64>) -> Option<(usize, u64)> {
        if let Some(p) = self.pieces.iter_mut().find(|p| !p.live) {
            p.live = true;
            return Some((p.id, p.pos));
        }
        let min = min_split?.max(1);
        let largest = self.pieces.iter_mut().max_by_key(|p| p.end - p.pos)?;
        let left = largest.end - largest.pos;
        if left / 2 < min {
            return None;
        }
        let middle = largest.pos + left / 2;
        let id = self.next_id;
        self.next_id += 1;
        let piece = Piece {
            id,
            pos: middle,
            end: largest.end,
            live: true,
        };
        largest.end = middle;
        self.pieces.push(piece);
        Some((id, middle))
    }

    /// Claim the next `len` received bytes for a piece.
    pub fn take(&mut self, id: usize, len: usize) -> Take {
        let Some(i) = self.pieces.iter().position(|p| p.id == id) else {
            return Take {
                offset: 0,
                len: 0,
                finished: true,
            };
        };
        let p = &mut self.pieces[i];
        let offset = p.pos;
        let n = (len as u64).min(p.end - p.pos);
        p.pos += n;
        let finished = p.pos == p.end;
        if finished {
            self.pieces.remove(i);
        }
        Take {
            offset,
            len: n as usize,
            finished,
        }
    }

    /// The body ended. That is fine only if the length was unknown; otherwise
    /// returns how far the piece got and where it should have ended.
    pub fn end_of_body(&mut self, id: usize) -> Result<(), (u64, u64)> {
        match self.pieces.iter().position(|p| p.id == id) {
            Some(i) if self.pieces[i].end == u64::MAX => {
                self.pieces.remove(i);
                Ok(())
            }
            Some(i) => Err((self.pieces[i].pos, self.pieces[i].end)),
            None => Ok(()),
        }
    }

    /// A connection failed. The live neighbour before it carries on into its piece
    /// if possible; otherwise the piece waits for another connection.
    pub fn release(&mut self, id: usize) {
        let Some(i) = self.pieces.iter().position(|p| p.id == id) else {
            return;
        };
        self.pieces[i].live = false;
        let (pos, end) = (self.pieces[i].pos, self.pieces[i].end);
        if let Some(before) = self.pieces.iter_mut().find(|p| p.live && p.end == pos) {
            before.end = end;
            self.pieces.remove(i);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ranges(list: &[(u64, u64)]) -> Ranges {
        let mut r = Ranges::default();
        list.iter().for_each(|&(a, b)| r.add(a, b));
        r
    }

    #[test]
    fn ranges_merge() {
        assert_eq!(ranges(&[(5, 9), (0, 5)]).0, [(0, 9)]);
        assert_eq!(
            ranges(&[(0, 2), (6, 8), (4, 5)]).0,
            [(0, 2), (4, 5), (6, 8)]
        );
        assert_eq!(ranges(&[(0, 2), (4, 5), (6, 8), (1, 7)]).0, [(0, 8)]);
        assert_eq!(ranges(&[(3, 3)]).0, []);
        assert_eq!(ranges(&[(0, 9), (2, 4)]).total(), 9);
    }

    #[test]
    fn ranges_match_a_simple_model() {
        let mut x = 1u64;
        let mut next = |n| {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
            (x >> 33) % n
        };
        for _ in 0..200 {
            let (mut r, mut model) = (Ranges::default(), [false; 60]);
            for _ in 0..12 {
                let a = next(55);
                let b = a + next(6);
                r.add(a, b);
                model[a as usize..b as usize].fill(true);
            }
            let mut rebuilt = [true; 60];
            for (a, b) in r.gaps(Some(60)) {
                rebuilt[a as usize..b as usize].fill(false);
            }
            assert_eq!(rebuilt, model);
            assert_eq!(Ranges::parse(&r.to_text()), Some(r));
        }
    }

    #[test]
    fn ranges_text() {
        assert_eq!(ranges(&[(0, 5), (7, 9)]).to_text(), "0-5,7-9");
        assert_eq!(Ranges::parse(""), Some(Ranges::default()));
        for bad in ["5", "5-5", "9-5", "0-5,3-9", "7-9,0-5", "a-b"] {
            assert_eq!(Ranges::parse(bad), None, "{bad}");
        }
        assert_eq!(ranges(&[(0, 5)]).gaps(None), [(5, u64::MAX)]);
        assert_eq!(ranges(&[(0, 5)]).gaps(Some(5)), []);
    }

    #[test]
    fn splits_the_largest_piece_and_stops_at_the_minimum() {
        let mut p = Plan::new(&[(0, 1000)]);
        assert_eq!(p.assign(Some(200)), Some((0, 0)));
        assert_eq!(p.assign(Some(200)), Some((1, 500)));
        p.take(0, 300);
        assert_eq!(p.assign(Some(200)), Some((2, 750)));
        assert_eq!(p.assign(Some(200)), None);
        assert_eq!(p.assign(None), None);
        // Bytes past the new end belong to the other connection.
        let t = p.take(0, 300);
        assert_eq!((t.offset, t.len, t.finished), (300, 200, true));
    }

    #[test]
    fn a_neighbour_takes_over_a_failed_piece() {
        let mut p = Plan::new(&[(0, 1000)]);
        p.assign(None);
        p.assign(Some(1));
        p.release(1);
        assert_eq!(p.pieces.len(), 1);
        assert_eq!(p.take(0, 5000).len, 1000);
        assert!(p.is_finished());

        // Not possible once the failed one has made progress: that would fetch twice.
        let mut p = Plan::new(&[(0, 1000)]);
        p.assign(None);
        p.assign(Some(1));
        p.take(1, 10);
        p.release(1);
        assert_eq!(p.assign(None), Some((1, 510)));
    }

    #[test]
    fn end_of_body() {
        let mut p = Plan::new(&[(0, u64::MAX)]);
        p.assign(None);
        p.take(0, 10);
        assert_eq!(p.end_of_body(0), Ok(()));
        let mut p = Plan::new(&[(0, 100)]);
        p.assign(None);
        p.take(0, 10);
        assert_eq!(p.end_of_body(0), Err((10, 100)));
    }
}

//! What each connection of a running download is doing, for showing it to the user.

use std::sync::{Arc, Mutex};

/// Shared by the transfer, which fills it in, and whoever shows it. Cheap to clone.
#[derive(Debug, Clone, Default)]
pub struct Activity(Arc<Mutex<Vec<Connection>>>);

/// A connection's place in the list is its number. A new connection takes over the
/// first free place, so there are never more than were open at once.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Connection {
    pub open: bool,
    /// Bytes received in this place since the transfer began.
    pub received: u64,
    /// Which bytes those are. End-exclusive, in the order they were fetched.
    pub pieces: Vec<(u64, u64)>,
}

impl Activity {
    pub fn connections(&self) -> Vec<Connection> {
        self.0.lock().unwrap().clone()
    }

    pub(crate) fn clear(&self) {
        self.0.lock().unwrap().clear();
    }

    /// A connection starts reading at `offset`. It counts as open until dropped.
    pub(crate) fn open(&self, offset: u64) -> Reading {
        let mut all = self.0.lock().unwrap();
        let place = all.iter().position(|c| !c.open).unwrap_or(all.len());
        if place == all.len() {
            all.push(Connection::default());
        }
        let c = &mut all[place];
        c.open = true;
        // Often it continues right where the last one in this place ended.
        if c.pieces.last().is_none_or(|p| p.1 != offset) {
            c.pieces.push((offset, offset));
        }
        Reading {
            all: self.clone(),
            place,
        }
    }
}

pub(crate) struct Reading {
    all: Activity,
    place: usize,
}

impl Reading {
    pub fn received(&self, bytes: usize) {
        let c = &mut self.all.0.lock().unwrap()[self.place];
        c.received += bytes as u64;
        if let Some(piece) = c.pieces.last_mut() {
            piece.1 += bytes as u64;
        }
    }
}

impl Drop for Reading {
    fn drop(&mut self) {
        // Gone if the transfer was cleared in the meantime.
        if let Some(c) = self.all.0.lock().unwrap().get_mut(self.place) {
            c.open = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_are_reused() {
        let a = Activity::default();
        let (first, second) = (a.open(0), a.open(50));
        first.received(10);
        second.received(5);
        drop(first);
        let third = a.open(80);
        third.received(1);
        let all = a.connections();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].pieces, [(0, 10), (80, 81)]);
        assert_eq!((all[0].received, all[0].open), (11, true));
        drop(second);
        a.open(55).received(5);
        assert_eq!(a.connections()[1].pieces, [(50, 60)]);
        assert!(!a.connections()[1].open);
    }
}

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::oneshot;

use crate::{Priority, Result};

/// Hands out transfer slots by priority, then queue position, within the limits.
pub(crate) struct Gate {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    max_active: usize,
    max_per_host: usize,
    active: usize,
    per_host: HashMap<String, usize>,
    waiting: Vec<Waiter>,
}

struct Waiter {
    id: String,
    host: String,
    priority: Priority,
    position: i64,
    grant: oneshot::Sender<Slot>,
}

/// Permission to transfer. Dropping it lets the next download start.
pub(crate) struct Slot {
    gate: Arc<Gate>,
    host: String,
}

impl Gate {
    pub fn new(max_active: usize, max_per_host: usize) -> Arc<Self> {
        Arc::new(Gate {
            state: Mutex::new(State {
                max_active: max_active.max(1),
                max_per_host: max_per_host.max(1),
                ..Default::default()
            }),
        })
    }

    /// Lower limits take effect as running transfers finish.
    pub fn set_limits(self: &Arc<Self>, max_active: usize, max_per_host: usize) {
        {
            let mut state = self.state.lock().unwrap();
            state.max_active = max_active.max(1);
            state.max_per_host = max_per_host.max(1);
        }
        self.dispatch();
    }

    /// Join the queue. The receiver may be dropped at any time to leave it.
    ///
    /// `order` is read under the lock so that it cannot miss a priority change.
    pub fn join(
        self: &Arc<Self>,
        id: &str,
        host: &str,
        order: impl FnOnce() -> Result<(Priority, i64)>,
    ) -> Result<oneshot::Receiver<Slot>> {
        let (grant, slot) = oneshot::channel();
        {
            let mut state = self.state.lock().unwrap();
            let (priority, position) = order()?;
            state.waiting.push(Waiter {
                id: id.into(),
                host: host.into(),
                priority,
                position,
                grant,
            });
        }
        self.dispatch();
        Ok(slot)
    }

    pub fn set_priority(&self, id: &str, priority: Priority) {
        let mut state = self.state.lock().unwrap();
        for w in state.waiting.iter_mut().filter(|w| w.id == id) {
            w.priority = priority;
        }
    }

    fn dispatch(self: &Arc<Self>) {
        while let Some(w) = self.next() {
            let slot = Slot {
                gate: self.clone(),
                host: w.host,
            };
            // If the download left meanwhile, the slot comes back and is
            // dropped here, which releases it again.
            let _ = w.grant.send(slot);
        }
    }

    fn next(&self) -> Option<Waiter> {
        let mut state = self.state.lock().unwrap();
        state.waiting.retain(|w| !w.grant.is_closed());
        if state.active >= state.max_active {
            return None;
        }
        let (index, _) = state
            .waiting
            .iter()
            .enumerate()
            .filter(|(_, w)| state.per_host.get(&w.host).copied().unwrap_or(0) < state.max_per_host)
            .min_by_key(|(_, w)| (std::cmp::Reverse(w.priority), w.position))?;
        let w = state.waiting.remove(index);
        state.active += 1;
        *state.per_host.entry(w.host.clone()).or_default() += 1;
        Some(w)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        {
            let mut state = self.gate.state.lock().unwrap();
            state.active -= 1;
            if let Some(n) = state.per_host.get_mut(&self.host) {
                *n -= 1;
                if *n == 0 {
                    state.per_host.remove(&self.host);
                }
            }
        }
        self.gate.dispatch();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Priority::*;

    fn join(g: &Arc<Gate>, id: &str, host: &str, p: Priority, pos: i64) -> oneshot::Receiver<Slot> {
        g.join(id, host, || Ok((p, pos))).unwrap()
    }

    #[test]
    fn priority_then_position() {
        let g = Gate::new(1, 1);
        let running = join(&g, "a", "h", Normal, 1).try_recv().unwrap();
        let mut low = join(&g, "low", "h", Low, 2);
        let mut second = join(&g, "second", "h", Normal, 4);
        let mut first = join(&g, "first", "h", Normal, 3);
        let mut late = join(&g, "late", "h", Low, 5);
        g.set_priority("late", High);

        drop(running);
        for rx in [&mut late, &mut first, &mut second, &mut low] {
            drop(rx.try_recv().expect("next in order"));
        }
        assert_eq!(g.state.lock().unwrap().active, 0);
    }

    #[test]
    fn a_busy_host_does_not_block_others() {
        let g = Gate::new(3, 1);
        let a = join(&g, "a", "h1", Normal, 1).try_recv().unwrap();
        let mut b = join(&g, "b", "h1", High, 2);
        let _c = join(&g, "c", "h2", Low, 3).try_recv().unwrap();
        assert!(b.try_recv().is_err());
        drop(a);
        b.try_recv().unwrap();
    }

    #[test]
    fn limits_can_change() {
        let g = Gate::new(1, 1);
        let a = join(&g, "a", "h", Normal, 1).try_recv().unwrap();
        let mut b = join(&g, "b", "h", Normal, 2);
        assert!(b.try_recv().is_err());
        g.set_limits(2, 2);
        let b = b.try_recv().unwrap();
        g.set_limits(1, 1);
        let mut c = join(&g, "c", "h", Normal, 3);
        drop(a);
        assert!(c.try_recv().is_err());
        drop(b);
        c.try_recv().unwrap();
    }

    #[test]
    fn leaving_never_leaks_a_slot() {
        let g = Gate::new(1, 1);
        let running = join(&g, "a", "h", Normal, 1).try_recv().unwrap();
        drop(join(&g, "left while waiting", "h", High, 2));
        let granted_but_unread = join(&g, "b", "h", Normal, 3);
        drop(running);
        drop(granted_but_unread);
        join(&g, "c", "h", Normal, 4).try_recv().unwrap();
    }
}

use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;

/// Unused time that may be caught up on. Hides timer and network jitter without
/// allowing a noticeable burst.
const CREDIT: Duration = Duration::from_millis(50);

/// Shared speed limit. Every user waits for its own bytes, so any number of
/// connections together stay within the rate.
#[derive(Default)]
pub(crate) struct Limiter(Mutex<State>);

#[derive(Default)]
struct State {
    /// Bytes per second.
    rate: Option<u64>,
    /// When everything claimed so far has been paid for.
    paid_until: Option<Instant>,
}

impl Limiter {
    pub fn new(rate: Option<u64>) -> Self {
        let limiter = Limiter::default();
        limiter.set(rate);
        limiter
    }

    /// Applies from the next chunk on.
    pub fn set(&self, rate: Option<u64>) {
        *self.0.lock().unwrap() = State {
            rate: rate.map(|r| r.max(1)),
            paid_until: None,
        };
    }

    /// Wait until `bytes` more fit within the limit.
    pub async fn wait(&self, bytes: usize) {
        let until = {
            let mut state = self.0.lock().unwrap();
            let Some(rate) = state.rate else { return };
            let now = Instant::now();
            let from = match state.paid_until {
                Some(t) => t.max(now.checked_sub(CREDIT).unwrap_or(now)),
                None => now,
            };
            let until = from + Duration::from_secs_f64(bytes as f64 / rate as f64);
            state.paid_until = Some(until);
            until
        };
        tokio::time::sleep_until(until).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[tokio::test(start_paused = true)]
    async fn connections_share_one_limit() {
        let limiter = Arc::new(Limiter::new(Some(1_000_000)));
        let start = Instant::now();
        let mut all = tokio::task::JoinSet::new();
        for _ in 0..4 {
            let limiter = limiter.clone();
            all.spawn(async move {
                for _ in 0..50 {
                    limiter.wait(10_000).await;
                }
            });
        }
        all.join_all().await;
        let took = start.elapsed().as_secs_f64();
        assert!((1.99..2.05).contains(&took), "{took}");
    }

    #[tokio::test(start_paused = true)]
    async fn idle_time_cannot_be_saved_up() {
        let limiter = Limiter::new(Some(1000));
        limiter.wait(1).await;
        tokio::time::sleep(Duration::from_secs(60)).await;
        let start = Instant::now();
        limiter.wait(1000).await;
        assert!(start.elapsed() >= Duration::from_millis(949));
    }

    #[tokio::test(start_paused = true)]
    async fn can_change_and_be_removed() {
        let limiter = Limiter::new(Some(1));
        let start = Instant::now();
        limiter.set(Some(1000));
        limiter.wait(1000).await;
        limiter.set(None);
        limiter.wait(usize::MAX).await;
        assert!(start.elapsed() < Duration::from_millis(1100));
    }
}

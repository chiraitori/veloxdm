use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::Mutex;
use tokio::time::{Duration, Instant, sleep};

/// Smooth sub-millisecond token-bucket rate limiter shared across workers.
///
/// Replaces IDM's coarse registry-backed `CSpeedLimiter` (`sls_maxSpeed << 10`),
/// allowing live dynamic rate updates (`kbps == 0` disables throttling immediately)
/// with smooth 5-25ms pacing windows.
#[derive(Debug)]
pub struct TokenBucketLimiter {
    limit_bps: AtomicU64,
    state: Mutex<BucketState>,
}

#[derive(Debug)]
struct BucketState {
    tokens: f64,
    last_refill: Instant,
}

impl TokenBucketLimiter {
    /// Creates a new limiter with initial limit in kilobytes/sec (`0` = unlimited).
    pub fn new_kbps(kbps: u64) -> Arc<Self> {
        let bps = kbps.saturating_mul(1024);
        Arc::new(Self {
            limit_bps: AtomicU64::new(bps),
            state: Mutex::new(BucketState {
                tokens: bps as f64,
                last_refill: Instant::now(),
            }),
        })
    }

    /// Updates the rate limit live without dropping active network connections.
    pub fn set_kbps(&self, kbps: u64) {
        self.limit_bps
            .store(kbps.saturating_mul(1024), Ordering::Relaxed);
    }

    pub fn current_bps(&self) -> u64 {
        self.limit_bps.load(Ordering::Relaxed)
    }

    /// Consumes `bytes` tokens, asynchronously sleeping if the bucket is depleted.
    pub async fn acquire(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }

        loop {
            let rate = self.limit_bps.load(Ordering::Relaxed);
            if rate == 0 {
                return;
            }

            let wait_duration = {
                let mut guard = self.state.lock().await;
                let now = Instant::now();
                let elapsed = now.duration_since(guard.last_refill).as_secs_f64();
                let rate_f = rate as f64;
                // Cap burst capacity to 250ms of traffic so rate updates react rapidly.
                let burst_cap = (rate_f * 0.25).max(8192.0);
                guard.tokens = (guard.tokens + elapsed * rate_f).min(burst_cap);
                guard.last_refill = now;

                let need = (bytes as f64).min(burst_cap);
                if guard.tokens >= need {
                    guard.tokens -= bytes as f64;
                    None
                } else {
                    let deficit = need - guard.tokens;
                    let secs = (deficit / rate_f).clamp(0.002, 0.25);
                    Some(Duration::from_secs_f64(secs))
                }
            };

            match wait_duration {
                None => return,
                Some(dur) => sleep(dur).await,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unlimited_returns_immediately() {
        let limiter = TokenBucketLimiter::new_kbps(0);
        let t0 = Instant::now();
        limiter.acquire(10_000_000).await;
        assert!(t0.elapsed() < Duration::from_millis(50));
    }

    #[tokio::test]
    async fn enforces_rate_and_live_updates() {
        // Set 100 KB/s = 102400 B/s. After burst drain, acquiring 30720 B takes measurable time.
        let limiter = TokenBucketLimiter::new_kbps(100);
        // Drain initial 25% burst (~25.6 KB)
        limiter.acquire(26_000).await;
        let t0 = Instant::now();
        limiter.acquire(30_000).await;
        let elapsed = t0.elapsed();
        assert!(
            elapsed >= Duration::from_millis(120),
            "expected pacing delay >=120ms, got {:?}",
            elapsed
        );

        // Switching to unlimited should let huge acquires pass instantly.
        limiter.set_kbps(0);
        let t1 = Instant::now();
        limiter.acquire(1_000_000).await;
        assert!(t1.elapsed() < Duration::from_millis(20));
    }
}

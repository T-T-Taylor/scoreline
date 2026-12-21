//! A small in-process, per-tenant sliding-window rate limiter for the
//! mutating API endpoints (project/upload/render/feedback creation).
//!
//! One API process enforces its own budget; with a single API instance
//! that is the whole deployment. If the API is ever scaled horizontally,
//! swap the backing store for Redis/Postgres or move limits to the edge.
//! `limit_per_minute == 0` disables limiting.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(60);

pub struct RateLimiter {
    limit_per_minute: u32,
    buckets: Mutex<HashMap<(String, String), VecDeque<Instant>>>,
}

impl RateLimiter {
    pub fn new(limit_per_minute: u32) -> Self {
        Self {
            limit_per_minute,
            buckets: Mutex::new(HashMap::new()),
        }
    }

    pub fn limit_per_minute(&self) -> u32 {
        self.limit_per_minute
    }

    /// Records one request for `(tenant, action)` when under the limit.
    /// Returns `Err(retry_after_seconds)` when the budget is exhausted.
    pub fn check(&self, tenant: &str, action: &str) -> Result<(), u64> {
        if self.limit_per_minute == 0 {
            return Ok(());
        }
        let now = Instant::now();
        let mut buckets = self
            .buckets
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let key = (tenant.to_string(), action.to_string());
        let entry = buckets.entry(key).or_default();
        while let Some(oldest) = entry.front() {
            if now.duration_since(*oldest) >= WINDOW {
                entry.pop_front();
            } else {
                break;
            }
        }
        if entry.len() >= self.limit_per_minute as usize {
            let oldest = entry.front().copied().unwrap_or(now);
            let remaining = WINDOW.saturating_sub(now.duration_since(oldest));
            let seconds = (remaining.as_secs_f64().ceil() as u64).max(1);
            return Err(seconds);
        }
        entry.push_back(now);
        if buckets.len() > 1024 {
            buckets.retain(|_, queue| {
                queue
                    .back()
                    .is_some_and(|last| now.duration_since(*last) < WINDOW)
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_per_tenant_and_action() {
        let limiter = RateLimiter::new(2);
        assert!(limiter.check("a", "renders").is_ok());
        assert!(limiter.check("a", "renders").is_ok());
        let retry = limiter.check("a", "renders").unwrap_err();
        assert!(retry >= 1 && retry <= 60, "retry after {retry}s");

        // Another tenant or another action has its own budget.
        assert!(limiter.check("b", "renders").is_ok());
        assert!(limiter.check("a", "uploads").is_ok());
    }

    #[test]
    fn zero_limit_disables_limiting() {
        let limiter = RateLimiter::new(0);
        for _ in 0..1000 {
            assert!(limiter.check("a", "renders").is_ok());
        }
    }
}

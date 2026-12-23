//! Bounded exponential backoff. The default policy never retries.

use std::time::Duration;

use crate::error::Error;

/// Retry policy applied by [`crate::Client`] to non-streaming calls.
///
/// Only errors for which [`Error::is_retry_safe`] holds are retried, so a retry cannot
/// duplicate a billable request. Retrying at all is opt-in.
#[derive(Clone, Copy, Debug)]
pub struct RetryPolicy {
    pub max_attempts: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self::none()
    }
}

impl RetryPolicy {
    /// Single attempt.
    pub const fn none() -> Self {
        Self {
            max_attempts: 1,
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(30),
        }
    }

    /// Up to `max_attempts` attempts in total (clamped to 1..=10).
    pub const fn bounded(max_attempts: u32) -> Self {
        let max_attempts = if max_attempts == 0 {
            1
        } else if max_attempts > 10 {
            10
        } else {
            max_attempts
        };
        Self {
            max_attempts,
            ..Self::none()
        }
    }

    /// Delay before attempt number `attempt + 1`, or `None` when giving up.
    /// A server supplied `Retry-After` wins but is capped at `max_delay`.
    pub fn delay(&self, attempt: u32, error: &Error) -> Option<Duration> {
        if attempt >= self.max_attempts || !error.is_retry_safe() {
            return None;
        }
        let exponential = self
            .base_delay
            .saturating_mul(1u32 << attempt.saturating_sub(1).min(16));
        let chosen = error.retry_after().unwrap_or(exponential);
        Some(chosen.min(self.max_delay) + jitter(chosen.min(self.max_delay)))
    }
}

// Up to 10% extra, derived from the clock: enough to de-synchronize clients.
fn jitter(delay: Duration) -> Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    delay / 10 * (nanos % 100) / 100
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ProviderId;

    fn limited(after: Option<Duration>) -> Error {
        Error::RateLimited {
            provider: ProviderId::OpenAi,
            retry_after: after,
        }
    }

    #[test]
    fn default_never_retries() {
        assert!(RetryPolicy::default().delay(1, &limited(None)).is_none());
    }

    #[test]
    fn backs_off_exponentially_and_stops_at_the_bound() {
        let policy = RetryPolicy {
            base_delay: Duration::from_millis(100),
            ..RetryPolicy::bounded(3)
        };
        let first = policy.delay(1, &limited(None)).unwrap();
        let second = policy.delay(2, &limited(None)).unwrap();
        assert!(first >= Duration::from_millis(100) && first < Duration::from_millis(111));
        assert!(second >= Duration::from_millis(200) && second < Duration::from_millis(221));
        assert!(policy.delay(3, &limited(None)).is_none());
    }

    #[test]
    fn honors_retry_after_up_to_the_cap_and_skips_unsafe_errors() {
        let policy = RetryPolicy {
            max_delay: Duration::from_secs(2),
            ..RetryPolicy::bounded(5)
        };
        let long = policy
            .delay(1, &limited(Some(Duration::from_secs(600))))
            .unwrap();
        assert!(long >= Duration::from_secs(2) && long < Duration::from_millis(2300));
        assert!(
            policy
                .delay(
                    1,
                    &Error::Timeout {
                        provider: ProviderId::Gemini
                    }
                )
                .is_none()
        );
        assert!(
            policy
                .delay(
                    1,
                    &Error::Http {
                        provider: ProviderId::Gemini,
                        status: 500,
                        code: None,
                        message: String::new(),
                        request_id: None
                    }
                )
                .is_none()
        );
    }
}

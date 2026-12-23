//! Resource limits and timeouts shared by all providers.

use std::time::Duration;

/// Hard bounds on sizes. Anything bigger fails with [`crate::Error::TooLarge`].
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Total response body / CLI output / accumulated stream text.
    pub max_response_bytes: usize,
    /// One SSE event or NDJSON record.
    pub max_event_bytes: usize,
    /// Prompt plus system text sent to a provider.
    pub max_prompt_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_response_bytes: 16 * 1024 * 1024,
            max_event_bytes: 1024 * 1024,
            max_prompt_bytes: 8 * 1024 * 1024,
        }
    }
}

/// Default timeouts. A per-request timeout overrides `request`.
#[derive(Clone, Copy, Debug)]
pub struct Timeouts {
    pub connect: Duration,
    /// Whole request, including the full stream.
    pub request: Duration,
    /// Longest silence tolerated inside a stream.
    pub stream_idle: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(10),
            request: Duration::from_secs(180),
            stream_idle: Duration::from_secs(60),
        }
    }
}

/// Settings every provider constructor accepts.
#[derive(Clone, Copy, Debug, Default)]
pub struct Config {
    pub limits: Limits,
    pub timeouts: Timeouts,
}

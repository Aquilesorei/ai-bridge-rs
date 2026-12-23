//! Typed errors. Messages never contain prompts, responses or credentials.

use std::{fmt, time::Duration};

use crate::provider::ProviderId;

/// Crate result alias.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Everything that can go wrong. Match on the variant, not the message.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// Provider not configured, not installed or not reachable.
    Unavailable {
        provider: ProviderId,
        reason: String,
    },
    /// The request needs a capability the provider lacks. Never silently dropped.
    Unsupported {
        provider: ProviderId,
        capability: &'static str,
    },
    /// Missing, expired or rejected credentials / login.
    Auth {
        provider: ProviderId,
        message: String,
    },
    /// Provider asked us to slow down. The request was rejected, not processed.
    RateLimited {
        provider: ProviderId,
        retry_after: Option<Duration>,
    },
    /// Plan, subscription or billing quota exhausted.
    QuotaExceeded {
        provider: ProviderId,
        message: String,
    },
    /// A configured timeout elapsed. The provider may still have processed the request.
    Timeout { provider: ProviderId },
    /// The caller's cancellation token fired.
    Cancelled,
    /// Non-success HTTP answer.
    Http {
        provider: ProviderId,
        status: u16,
        code: Option<String>,
        message: String,
        request_id: Option<String>,
    },
    /// Connection level failure (DNS, TLS, reset).
    Network {
        provider: ProviderId,
        message: String,
        connect: bool,
    },
    /// Provider answer or stream was malformed or ended early.
    Protocol {
        provider: ProviderId,
        message: String,
    },
    /// Provider refused to answer (content policy).
    Refused { provider: ProviderId },
    /// Structured output failed local JSON Schema validation or parsing.
    SchemaViolation { errors: Vec<String> },
    /// Response, stream event or prompt exceeded a configured limit.
    TooLarge { what: &'static str, limit: usize },
    /// Bad request built by the caller.
    InvalidRequest(String),
    /// Credential store failure.
    Credential(String),
    /// Subprocess failure.
    Process {
        provider: ProviderId,
        message: String,
    },
}

impl Error {
    #[cfg(any(test, feature = "http", feature = "cli"))]
    pub(crate) fn protocol(provider: ProviderId, message: impl Into<String>) -> Self {
        Self::Protocol {
            provider,
            message: message.into(),
        }
    }
    pub(crate) fn unavailable(provider: ProviderId, reason: impl Into<String>) -> Self {
        Self::Unavailable {
            provider,
            reason: reason.into(),
        }
    }
    #[cfg(any(feature = "http", feature = "cli"))]
    pub(crate) fn auth(provider: ProviderId, message: impl Into<String>) -> Self {
        Self::Auth {
            provider,
            message: message.into(),
        }
    }

    /// True when the provider rejected the request before doing (billable) work,
    /// so repeating it cannot duplicate a charge. Only these errors are ever retried.
    pub fn is_retry_safe(&self) -> bool {
        match self {
            Self::RateLimited { .. } => true,
            Self::Network { connect, .. } => *connect,
            Self::Http { status, .. } => *status == 503,
            _ => false,
        }
    }

    /// True when another provider may be tried, if the caller authorized fallback.
    /// Timeouts and malformed answers are excluded: the first request may be in flight.
    pub fn allows_fallback(&self) -> bool {
        matches!(
            self,
            Self::Unavailable { .. }
                | Self::Unsupported { .. }
                | Self::Auth { .. }
                | Self::RateLimited { .. }
                | Self::QuotaExceeded { .. }
        ) || self.is_retry_safe()
    }

    /// Server suggested delay, if any.
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::RateLimited { retry_after, .. } => *retry_after,
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable { provider, reason } => {
                write!(f, "{provider} is unavailable: {reason}")
            }
            Self::Unsupported {
                provider,
                capability,
            } => {
                write!(f, "{provider} does not support {capability}")
            }
            Self::Auth { provider, message } => {
                write!(f, "{provider} authentication failed: {message}")
            }
            Self::RateLimited {
                provider,
                retry_after,
            } => match retry_after {
                Some(delay) => write!(
                    f,
                    "{provider} rate limit reached; retry after {}s",
                    delay.as_secs()
                ),
                None => write!(f, "{provider} rate limit reached"),
            },
            Self::QuotaExceeded { provider, message } => {
                write!(f, "{provider} quota exceeded: {message}")
            }
            Self::Timeout { provider } => write!(f, "{provider} timed out"),
            Self::Cancelled => f.write_str("request cancelled"),
            Self::Http {
                provider,
                status,
                code,
                message,
                request_id,
            } => {
                write!(f, "{provider} returned HTTP {status}")?;
                if let Some(code) = code {
                    write!(f, " [{code}]")?;
                }
                if !message.is_empty() {
                    write!(f, ": {message}")?;
                }
                if let Some(id) = request_id {
                    write!(f, " (request {id})")?;
                }
                Ok(())
            }
            Self::Network {
                provider, message, ..
            } => write!(f, "{provider} connection failed: {message}"),
            Self::Protocol { provider, message } => {
                write!(f, "{provider} protocol error: {message}")
            }
            Self::Refused { provider } => write!(f, "{provider} declined to answer"),
            Self::SchemaViolation { errors } => {
                write!(f, "structured output rejected: {}", errors.join("; "))
            }
            Self::TooLarge { what, limit } => write!(f, "{what} exceeded the {limit} byte limit"),
            Self::InvalidRequest(message) => write!(f, "invalid request: {message}"),
            Self::Credential(message) => write!(f, "credential store error: {message}"),
            Self::Process { provider, message } => write!(f, "{provider} process error: {message}"),
        }
    }
}

impl std::error::Error for Error {}

/// Truncate provider supplied text before it goes into an error.
#[cfg(any(feature = "http", feature = "cli"))]
pub(crate) fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

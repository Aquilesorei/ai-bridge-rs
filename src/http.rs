//! Shared HTTP plumbing: client construction, bounded bodies, error mapping, SSE reading.

use std::time::Duration;

#[cfg(feature = "rest")]
use reqwest::Url;
use reqwest::{Client, Response, StatusCode};
use serde_json::Value;

use crate::{
    config::Config,
    credentials::SecretString,
    error::{Error, Result, clip},
    provider::ProviderId,
};

/// One reusable client per provider instance (connection pooling, rustls).
pub(crate) fn build_client(config: &Config, https_only: bool, proxy: bool) -> Result<Client> {
    let mut builder = Client::builder()
        .https_only(https_only)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(config.timeouts.connect)
        .user_agent(concat!("ai-bridge/", env!("CARGO_PKG_VERSION")));
    if !proxy {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|_| Error::Credential("could not initialize the HTTP client".into()))
}

/// Cloud endpoints must be HTTPS; plain HTTP is accepted only for loopback (tests, proxies).
#[cfg(feature = "checked-base")]
pub(crate) fn checked_base(provider: ProviderId, base: &str) -> Result<Url> {
    let url = Url::parse(base.trim_end_matches('/'))
        .map_err(|_| Error::InvalidRequest(format!("{provider}: invalid base URL")))?;
    let host = url.host_str().unwrap_or("").trim_matches(['[', ']']);
    let loopback = host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    if !(url.scheme() == "https" || (url.scheme() == "http" && loopback))
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(Error::InvalidRequest(format!(
            "{provider}: base URL must be https (or loopback http) without credentials"
        )));
    }
    Ok(url)
}

#[cfg(feature = "rest")]
pub(crate) fn join(base: &Url, path: &str) -> String {
    format!(
        "{}/{}",
        base.as_str().trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}

pub(crate) fn transport(provider: ProviderId, error: reqwest::Error) -> Error {
    if error.is_timeout() {
        return Error::Timeout { provider };
    }
    let connect = error.is_connect();
    let message = if connect {
        "could not connect"
    } else if error.is_body() || error.is_decode() {
        "response body interrupted"
    } else {
        "request failed"
    };
    Error::Network {
        provider,
        message: message.into(),
        connect,
    }
}

/// Read a whole body, failing as soon as it exceeds `limit`.
pub(crate) async fn read_limited(
    provider: ProviderId,
    mut response: Response,
    limit: usize,
) -> Result<Vec<u8>> {
    if response.content_length().is_some_and(|n| n > limit as u64) {
        return Err(Error::TooLarge {
            what: "response",
            limit,
        });
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| transport(provider, e))? {
        if body.len() + chunk.len() > limit {
            return Err(Error::TooLarge {
                what: "response",
                limit,
            });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Check status, then read the body as JSON (bounded).
pub(crate) async fn json(
    provider: ProviderId,
    response: Response,
    limit: usize,
    secrets: &[&SecretString],
) -> Result<Value> {
    let response = check_status(provider, response, secrets).await?;
    let body = read_limited(provider, response, limit).await?;
    serde_json::from_slice(&body)
        .map_err(|_| Error::protocol(provider, "response is not valid JSON"))
}

fn diagnostic_id(value: &str) -> Option<String> {
    (!value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')))
    .then(|| value.to_owned())
}

fn redact(text: &str, secrets: &[&SecretString]) -> String {
    let mut out = text
        .split_whitespace()
        .map(|w| if w.contains("://") { "[url]" } else { w })
        .collect::<Vec<_>>()
        .join(" ");
    for secret in secrets.iter().filter(|s| s.expose().len() >= 8) {
        out = out.replace(secret.expose(), "[redacted]");
    }
    clip(&out, 300)
}

/// Map a non-success response to a typed error; pass success responses through.
pub(crate) async fn check_status(
    provider: ProviderId,
    response: Response,
    secrets: &[&SecretString],
) -> Result<Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s >= 0.0)
        .map(Duration::from_secs_f64);
    let request_id = response
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .and_then(diagnostic_id);
    let body = read_limited(provider, response, 256 * 1024)
        .await
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .unwrap_or(Value::Null);
    Err(status_error(
        provider,
        status,
        &body,
        retry_after,
        request_id,
        secrets,
    ))
}

pub(crate) fn status_error(
    provider: ProviderId,
    status: StatusCode,
    body: &Value,
    retry_after: Option<Duration>,
    request_id: Option<String>,
    secrets: &[&SecretString],
) -> Error {
    let code = body
        .pointer("/error/code")
        .map(|c| {
            c.as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| c.to_string())
        })
        .or_else(|| {
            body.pointer("/error/type")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .or_else(|| {
            body.pointer("/error/status")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .or_else(|| body.get("error").and_then(Value::as_str).map(str::to_owned))
        .and_then(|c| diagnostic_id(&c));
    let message = body
        .pointer("/error/message")
        .and_then(Value::as_str)
        .or_else(|| body.get("error").and_then(Value::as_str))
        .map(|m| redact(m, secrets))
        .unwrap_or_default();
    let lower = format!("{} {}", code.as_deref().unwrap_or(""), message).to_ascii_lowercase();
    let quota = lower.contains("insufficient_quota")
        || lower.contains("usage_limit")
        || lower.contains("usage limit")
        || lower.contains("billing")
        || lower.contains("credits");
    match status.as_u16() {
        429 if quota => Error::QuotaExceeded {
            provider,
            message: code.unwrap_or_else(|| "limit reached".into()),
        },
        429 => Error::RateLimited {
            provider,
            retry_after,
        },
        402 => Error::QuotaExceeded {
            provider,
            message: "payment or credits required".into(),
        },
        401 => Error::auth(provider, "credentials were rejected"),
        400 if lower.contains("api key not valid")
            || lower.contains("api_key_invalid")
            || lower.contains("api key expired") =>
        {
            Error::auth(provider, "the API key was rejected")
        }
        403 if lower.contains("api key")
            || lower.contains("api_key")
            || lower.contains("permission")
            || lower.contains("denied")
            || code.is_none() =>
        {
            Error::auth(provider, "access was denied for these credentials")
        }
        code_number => Error::Http {
            provider,
            status: code_number,
            code,
            message,
            request_id,
        },
    }
}

/// Stream SSE events from `response` until `on_event` returns `Some`.
/// Fails on idle gaps, oversized events and early disconnects.
#[cfg(feature = "sse")]
pub(crate) async fn read_sse<T>(
    provider: ProviderId,
    mut response: Response,
    config: &Config,
    mut on_event: impl FnMut(&[u8]) -> Result<Option<T>>,
) -> Result<T> {
    let mut sse = crate::streaming::Sse::default();
    loop {
        let chunk = tokio::time::timeout(config.timeouts.stream_idle, response.chunk())
            .await
            .map_err(|_| Error::Timeout { provider })?
            .map_err(|e| transport(provider, e))?;
        let Some(chunk) = chunk else {
            return Err(Error::protocol(
                provider,
                "stream ended before it completed",
            ));
        };
        if let Some(done) = sse.push(&chunk, config.limits.max_event_bytes, &mut on_event)? {
            return Ok(done);
        }
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! Minimal scripted HTTP/1.1 server for provider tests.
    use std::sync::{Arc, Mutex};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[derive(Clone, Debug)]
    pub struct Seen {
        pub request_line: String,
        pub headers: Vec<(String, String)>,
        pub body: String,
    }
    impl Seen {
        pub fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
        pub fn json(&self) -> serde_json::Value {
            serde_json::from_str(&self.body).unwrap()
        }
    }

    pub struct Reply {
        pub status: u16,
        pub content_type: &'static str,
        pub headers: Vec<(&'static str, String)>,
        pub body: String,
        /// Send the body in tiny chunks (exercise framing).
        pub trickle: bool,
    }
    impl Reply {
        pub fn json(status: u16, body: serde_json::Value) -> Self {
            Self {
                status,
                content_type: "application/json",
                headers: vec![],
                body: body.to_string(),
                trickle: false,
            }
        }
        pub fn sse(body: &str) -> Self {
            Self {
                status: 200,
                content_type: "text/event-stream",
                headers: vec![],
                body: body.into(),
                trickle: true,
            }
        }
        pub fn raw(status: u16, content_type: &'static str, body: &str) -> Self {
            Self {
                status,
                content_type,
                headers: vec![],
                body: body.into(),
                trickle: false,
            }
        }
        pub fn header(mut self, k: &'static str, v: &str) -> Self {
            self.headers.push((k, v.into()));
            self
        }
    }

    pub struct Server {
        pub url: String,
        pub seen: Arc<Mutex<Vec<Seen>>>,
    }

    /// Serve `handler(request_index, &Seen)` for every connection until dropped with the runtime.
    pub async fn serve(handler: impl Fn(usize, &Seen) -> Reply + Send + Sync + 'static) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let (log, handler) = (log.clone(), handler.clone());
                tokio::spawn(async move {
                    let mut data = Vec::new();
                    let mut buf = [0u8; 4096];
                    let header_end = loop {
                        let n = socket.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        data.extend_from_slice(&buf[..n]);
                        if let Some(p) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                            break p + 4;
                        }
                    };
                    let head = String::from_utf8_lossy(&data[..header_end]).to_string();
                    let mut lines = head.split("\r\n");
                    let request_line = lines.next().unwrap().to_owned();
                    let headers: Vec<(String, String)> = lines
                        .filter_map(|l| l.split_once(':'))
                        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
                        .collect();
                    let length = headers
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                        .and_then(|(_, v)| v.parse::<usize>().ok())
                        .unwrap_or(0);
                    while data.len() < header_end + length {
                        let n = socket.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        data.extend_from_slice(&buf[..n]);
                    }
                    let body = String::from_utf8_lossy(&data[header_end..]).to_string();
                    let seen = Seen {
                        request_line,
                        headers,
                        body,
                    };
                    let index = {
                        let mut l = log.lock().unwrap();
                        l.push(seen.clone());
                        l.len() - 1
                    };
                    let reply = handler(index, &seen);
                    let mut head = format!(
                        "HTTP/1.1 {} X\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                        reply.status,
                        reply.content_type,
                        reply.body.len()
                    );
                    for (k, v) in &reply.headers {
                        head.push_str(&format!("{k}: {v}\r\n"));
                    }
                    head.push_str("\r\n");
                    let _ = socket.write_all(head.as_bytes()).await;
                    if reply.trickle {
                        for chunk in reply.body.as_bytes().chunks(5) {
                            if socket.write_all(chunk).await.is_err() {
                                return;
                            }
                            tokio::task::yield_now().await;
                        }
                    } else {
                        let _ = socket.write_all(reply.body.as_bytes()).await;
                    }
                    let _ = socket.shutdown().await;
                });
            }
        });
        Server { url, seen }
    }
}
